//! Per-user Windows startup registration and launch presentation.
//! Registry state is authoritative for autorun. No registry changes occur on load.
use anyhow::{Context, Result};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartupPresentation {
    #[default]
    Normal,
    Minimized,
    Tray,
}

impl StartupPresentation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal window",
            Self::Minimized => "Minimized to taskbar",
            Self::Tray => "System tray",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        [Self::Normal, Self::Minimized, Self::Tray].into_iter().find(|mode| mode.label() == label)
    }
}

pub fn is_startup_launch() -> bool {
    std::env::args_os().skip(1).any(|arg| arg == "--windows-startup")
}

#[cfg(windows)]
mod registry {
    use super::*;
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
            RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        },
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const MAX_VALUE_BYTES: u32 = 65536;

    fn wide(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(Some(0)).collect()
    }

    fn expected_command() -> Result<Vec<u16>> {
        let exe = std::env::current_exe().context("locate the running executable")?;
        let path = exe.as_os_str().encode_wide().collect::<Vec<_>>();
        anyhow::ensure!(!path.contains(&(b'"' as u16)), "executable path contains a quote");
        let mut command = vec![b'"' as u16];
        command.extend(path);
        command.push(b'"' as u16);
        command.extend(" --windows-startup".encode_utf16());
        Ok(command)
    }

    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn open(create: bool) -> Result<Option<Key>> {
        let path = wide(OsStr::new(RUN_KEY));
        let mut key = ptr::null_mut();
        let status = unsafe {
            if create {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    path.as_ptr(),
                    0,
                    ptr::null(),
                    0,
                    KEY_QUERY_VALUE | KEY_SET_VALUE,
                    ptr::null(),
                    &mut key,
                    ptr::null_mut(),
                )
            } else {
                RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, KEY_QUERY_VALUE, &mut key)
            }
        };
        if !create && (status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND) {
            return Ok(None);
        }
        anyhow::ensure!(
            status == ERROR_SUCCESS,
            "open per-user startup registry key (Windows error {status})"
        );
        Ok(Some(Key(key)))
    }

    // Reject unfamiliar value types, malformed strings and oversized values.
    fn read_value(key: &Key) -> Result<Option<Vec<u16>>> {
        let name = wide(OsStr::new(env!("YT_SAVE_BUNDLE_IDENTIFIER")));
        let mut kind = 0;
        let mut bytes = 0;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                ptr::null(),
                &mut kind,
                ptr::null_mut(),
                &mut bytes,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        anyhow::ensure!(status == ERROR_SUCCESS, "read startup entry (Windows error {status})");
        anyhow::ensure!(
            kind == REG_SZ && (2..=MAX_VALUE_BYTES).contains(&bytes) && bytes % 2 == 0,
            "the startup entry has an unexpected format; it was left unchanged"
        );
        let mut value = vec![0u16; (bytes / 2) as usize];
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                name.as_ptr(),
                ptr::null(),
                &mut kind,
                value.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        anyhow::ensure!(
            status == ERROR_SUCCESS
                && kind == REG_SZ
                && bytes % 2 == 0
                && (bytes / 2) as usize <= value.len(),
            "read startup entry (Windows error {status})"
        );
        value.truncate((bytes / 2) as usize);
        while value.last() == Some(&0) {
            value.pop();
        }
        anyhow::ensure!(!value.contains(&0), "startup entry contains an embedded null");
        Ok(Some(value))
    }

    pub fn enabled() -> Result<bool> {
        let expected = expected_command()?;
        let Some(key) = open(false)? else {
            return Ok(false);
        };
        match read_value(&key)? {
            None => Ok(false),
            Some(value) if value == expected => Ok(true),
            Some(_) => anyhow::bail!(
                "the startup entry belongs to another executable or installation; it was left unchanged"
            ),
        }
    }

    pub fn set_enabled(enabled: bool) -> Result<()> {
        let expected = expected_command()?;
        let Some(key) = open(true)? else {
            anyhow::bail!("startup registry key unavailable");
        };
        let existing = read_value(&key)?;
        if let Some(value) = existing.as_ref() {
            anyhow::ensure!(
                *value == expected,
                "the startup entry belongs to another executable or installation; it was left unchanged"
            );
        }
        let name = wide(OsStr::new(env!("YT_SAVE_BUNDLE_IDENTIFIER")));
        let status = if enabled {
            if existing.is_some() {
                return Ok(());
            }
            let value: Vec<u16> = expected.into_iter().chain(Some(0)).collect();
            let byte_count = u32::try_from(value.len() * 2).context("startup command too long")?;
            unsafe {
                RegSetValueExW(key.0, name.as_ptr(), 0, REG_SZ, value.as_ptr().cast(), byte_count)
            }
        } else {
            if existing.is_none() {
                return Ok(());
            }
            unsafe { RegDeleteValueW(key.0, name.as_ptr()) }
        };
        anyhow::ensure!(
            status == ERROR_SUCCESS,
            "change per-user startup entry (Windows error {status})"
        );
        Ok(())
    }

    pub fn shell_available() -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
        let class = wide(OsStr::new("Shell_TrayWnd"));
        !unsafe { FindWindowW(class.as_ptr(), ptr::null()) }.is_null()
    }
}

#[cfg(windows)]
pub use registry::{enabled, set_enabled, shell_available};

#[cfg(not(windows))]
pub fn enabled() -> Result<bool> {
    Ok(false)
}

#[cfg(not(windows))]
pub fn set_enabled(_: bool) -> Result<()> {
    anyhow::bail!("Windows startup is unavailable on this platform")
}

#[cfg(not(windows))]
pub fn shell_available() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_labels_round_trip_and_default_is_visible() {
        assert_eq!(StartupPresentation::default(), StartupPresentation::Normal);
        for mode in
            [StartupPresentation::Normal, StartupPresentation::Minimized, StartupPresentation::Tray]
        {
            assert_eq!(StartupPresentation::from_label(mode.label()), Some(mode));
        }
        assert_eq!(StartupPresentation::from_label("unknown"), None);
    }
}

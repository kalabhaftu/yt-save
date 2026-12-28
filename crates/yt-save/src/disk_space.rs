use std::{io, path::Path};

const MIB: u64 = 1024 * 1024;

/// Check the destination before starting a download. Media processing may need
/// space for both the source and a temporary output. An unknown size still
/// requires the fixed reserve; callers can show that the estimate is unknown.
pub(crate) fn check_available_space(
    available: u64,
    estimated: Option<u64>,
    media: bool,
) -> Result<(), String> {
    let required = required_space(estimated, media);
    if available < required {
        let detail = if estimated.is_some() {
            "the estimated output and processing reserve"
        } else {
            "the processing reserve; output size is unavailable"
        };
        return Err(format!(
            "Not enough disk space for {detail}. Available: {available} bytes. Required: at least {required} bytes."
        ));
    }
    Ok(())
}

/// The same threshold must be used when a preflight pause is recovered.
pub(crate) fn required_space(estimated: Option<u64>, media: bool) -> u64 {
    let estimate = estimated.unwrap_or(0);
    if media {
        estimate.saturating_mul(2).saturating_add(64 * MIB)
    } else {
        estimate.saturating_add(8 * MIB)
    }
}

/// Bytes available to the current user on the destination's filesystem.
/// The destination must be an existing directory. Errors are retained so callers
/// can distinguish an inaccessible destination from a disk with zero free bytes.
#[cfg(windows)]
pub(crate) fn available_bytes(destination: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut path = destination.as_os_str().encode_wide().collect::<Vec<_>>();
    if path.is_empty() || path.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid destination path"));
    }
    path.push(0);
    let mut available = 0u64;
    let result = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(available) }
}

#[cfg(not(windows))]
pub(crate) fn available_bytes(_: &Path) -> io::Result<u64> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "disk space probing requires Windows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_reserves_space_for_processing_and_unknown_sizes() {
        assert!(check_available_space(84 * MIB, Some(10 * MIB), true).is_ok());
        let error = check_available_space(83 * MIB, Some(10 * MIB), true).unwrap_err();
        assert!(error.contains("Not enough disk space"));
        assert!(check_available_space(18 * MIB, Some(10 * MIB), false).is_ok());
        assert!(check_available_space(17 * MIB, Some(10 * MIB), false).is_err());
        assert!(check_available_space(64 * MIB, None, true).is_ok());
        assert!(check_available_space(8 * MIB, None, false).is_ok());
        assert!(
            check_available_space(63 * MIB, None, true)
                .unwrap_err()
                .contains("size is unavailable")
        );
        assert!(check_available_space(u64::MAX - 1, Some(u64::MAX), true).is_err());
        assert!(check_available_space(u64::MAX - 1, Some(u64::MAX), false).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn existing_directory_reports_space_and_missing_directory_reports_error() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-space-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        assert!(available_bytes(&directory).unwrap() > 0);
        assert!(available_bytes(&directory.join("missing")).is_err());
        std::fs::remove_dir(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn rejects_embedded_nulls_and_empty_paths() {
        assert_eq!(available_bytes(Path::new("")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            available_bytes(Path::new("C:\\bad\0path")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn reports_unsupported_platform() {
        assert_eq!(available_bytes(Path::new(".")).unwrap_err().kind(), io::ErrorKind::Unsupported);
    }
}

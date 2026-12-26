use anyhow::Result;

use crate::model::{MediaMetadata, format_duration};

/// Format only display metadata. Never include stream URLs, headers or cookies.
pub(super) fn format_media_information(metadata: &MediaMetadata) -> String {
    let mut lines = vec![format!("Title: {}", metadata.title)];
    if !metadata.source.is_empty() {
        lines.push(format!("Source: {}", metadata.source));
    }
    if let Some(creator) = metadata.creator.as_deref() {
        lines.push(format!("Creator: {creator}"));
    }
    if metadata.duration_seconds.is_some() {
        lines.push(format!("Duration: {}", format_duration(metadata.duration_seconds)));
    }
    if let Some(date) = metadata.upload_date.as_deref() {
        lines.push(format!("Uploaded: {date}"));
    }
    if let Ok(url) = url::Url::parse(&metadata.webpage_url)
        && matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
    {
        // Preserve the public YouTube watch ID, while dropping tracking and
        // potentially signed query parameters from other URLs.
        let video_id = url
            .host_str()
            .filter(|host| *host == "youtube.com" || host.ends_with(".youtube.com"))
            .filter(|_| url.path() == "/watch" && url.scheme() == "https" && url.port().is_none())
            .and_then(|_| {
                url.query_pairs()
                    .find(|(key, value)| {
                        key == "v"
                            && !value.is_empty()
                            && value.len() <= 64
                            && value.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
                            })
                    })
                    .map(|(_, value)| value.into_owned())
            });
        // Paths can themselves contain signed tokens. Only emit the origin
        // unless this is a canonical YouTube watch link with a validated ID.
        let safe_url = if let Some(id) = video_id {
            format!("https://www.youtube.com/watch?v={id}")
        } else {
            url.origin().ascii_serialization()
        };
        lines.push(format!("URL: {safe_url}"));
    }
    lines.join("\n")
}

#[cfg(windows)]
pub(super) fn copy_text_to_clipboard(text: &str) -> Result<()> {
    use std::{
        ffi::c_void,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::{GlobalFree, HGLOBAL, HWND},
        System::{
            DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        },
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE},
    };

    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }
    struct Clipboard;
    impl Drop for Clipboard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }
    struct Memory(HGLOBAL);
    impl Drop for Memory {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    GlobalFree(self.0);
                }
            }
        }
    }
    if text.contains('\0') {
        anyhow::bail!("Clipboard text contains a null character.");
    }
    let units = text.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let bytes = units
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or_else(|| anyhow::anyhow!("Clipboard text is too large."))?;
    // EmptyClipboard needs a real owner window for SetClipboardData to succeed.
    let class = "STATIC\0".encode_utf16().collect::<Vec<_>>();
    let window = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null::<c_void>(),
        )
    };
    if window.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let _window = Window(window);
    let mut memory = Memory(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) });
    if memory.0.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let target = unsafe { GlobalLock(memory.0) } as *mut u16;
    if target.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr(), target, units.len());
        GlobalUnlock(memory.0);
    }
    if unsafe { OpenClipboard(window) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let _clipboard = Clipboard;
    if unsafe { EmptyClipboard() } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    const CF_UNICODETEXT: u32 = 13;
    if unsafe { SetClipboardData(CF_UNICODETEXT, memory.0) }.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    // Windows owns the allocation after SetClipboardData succeeds.
    memory.0 = null_mut();
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn copy_text_to_clipboard(_text: &str) -> Result<()> {
    anyhow::bail!("Copying media information is available on Windows.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn formatted_url(url: &str) -> String {
        let metadata = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &serde_json::json!({ "title": "Clip", "webpage_url": url }),
            url,
            None,
        );
        format_media_information(&metadata)
    }

    #[test]
    fn copied_urls_exclude_credentials_paths_and_tokens() {
        let origin = formatted_url("https://media.example/private/token?sig=secret#fragment");
        assert!(origin.contains("URL: https://media.example"));
        for secret in ["private", "token", "secret", "fragment"] {
            assert!(!origin.contains(secret));
        }
        let credentials = formatted_url("https://user:password@media.example/private?sig=secret");
        assert!(!credentials.contains("URL:"));
        let watch = formatted_url("https://m.youtube.com/watch?v=abc_123&token=secret#fragment");
        assert!(watch.contains("URL: https://www.youtube.com/watch?v=abc_123"));
        assert!(!watch.contains("secret"));
        let path = formatted_url("https://youtube.com/private/secret?v=abc_123");
        assert!(path.contains("URL: https://youtube.com"));
        assert!(!path.contains("secret"));
        assert!(!path.contains("abc_123"));
    }
}

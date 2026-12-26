use std::path::{Path, PathBuf};

use crate::model::{DownloadMode, normalized_host_key};
use anyhow::{Context, Result};

pub(super) fn organized_download_directory(
    directory: &Path,
    mode: DownloadMode,
    separate_media_types: bool,
    group_by_site: bool,
    url: &str,
) -> PathBuf {
    let mut organized = directory.to_path_buf();
    if group_by_site && let Some(site) = site_folder_component(url) {
        organized.push(site);
    }
    if separate_media_types {
        organized = match mode {
            DownloadMode::AudioOnly => organized.join("Music"),
            DownloadMode::Video | DownloadMode::VideoOnly => organized.join("Videos"),
            DownloadMode::SubtitlesOnly
            | DownloadMode::MetadataOnly
            | DownloadMode::ThumbnailOnly => organized,
        };
    }
    organized
}

pub(super) fn site_folder_component(url: &str) -> Option<String> {
    let hostname = normalized_host_key(url)?;
    let mut component = hostname
        .chars()
        .map(|character| {
            if character.is_control() || "<>:\"/\\|?*".contains(character) {
                '_'
            } else {
                character
            }
        })
        .take(240)
        .collect::<String>();
    component =
        component.trim().trim_matches(|character| character == '.' || character == ' ').to_owned();
    if component.is_empty() || component == "." || component == ".." {
        component = "site".to_owned();
    }

    let device_name = component.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let reserved_device = matches!(device_name.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (device_name.len() == 4
            && (device_name.starts_with("COM") || device_name.starts_with("LPT"))
            && device_name.as_bytes()[3].is_ascii_digit()
            && device_name.as_bytes()[3] != b'0');
    if reserved_device {
        component.insert(0, '_');
    }
    Some(component)
}

pub(super) fn ensure_organized_directory_exists(directory: &Path) -> Result<()> {
    std::fs::create_dir_all(directory)
        .with_context(|| format!("create organized download folder {}", directory.display()))
}

#[cfg(test)]
mod tests {
    use super::{organized_download_directory, site_folder_component};
    use crate::model::DownloadMode;
    use std::path::Path;

    #[test]
    fn site_folder_uses_normalized_hostname_as_one_safe_component() {
        assert_eq!(
            site_folder_component("https://Example.COM:8443/watch"),
            Some("example.com".to_owned())
        );
        assert_eq!(site_folder_component("https://CON/video"), Some("_con".to_owned()));
        assert_eq!(
            site_folder_component("https://[2001:db8::1]/video"),
            Some("[2001_db8__1]".to_owned())
        );
        assert_eq!(site_folder_component("file:///C:/private.mp4"), None);
    }

    #[test]
    fn site_and_media_type_folders_are_composed_once_under_the_selected_root() {
        assert_eq!(
            organized_download_directory(
                Path::new("C:/Media"),
                DownloadMode::AudioOnly,
                true,
                true,
                "https://media.example/audio",
            ),
            Path::new("C:/Media/media.example/Music")
        );
        assert_eq!(
            organized_download_directory(
                Path::new("C:/Media"),
                DownloadMode::Video,
                true,
                false,
                "https://media.example/video",
            ),
            Path::new("C:/Media/Videos")
        );
    }
}

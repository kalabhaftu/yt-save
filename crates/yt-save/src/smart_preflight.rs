//! Local, advisory assessment of analyzed media before queueing.
use std::path::{Path, PathBuf};

use crate::{
    dependencies::{DependencyReadiness, ExecutableStatus},
    disk_space,
    model::{DownloadMode, DownloadPresets, MediaMetadata},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Warning,
    Blocker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DestinationFacts {
    /// None means the destination could not be inspected safely.
    pub directory_accessible: Option<bool>,
    pub available_bytes: Option<u64>,
    pub filename_exists: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Assessment {
    pub item_count: usize,
    pub estimated_bytes: Option<u64>,
    pub findings: Vec<Finding>,
}

impl Assessment {
    pub fn can_queue(&self) -> bool {
        !self.findings.iter().any(|finding| finding.severity == Severity::Blocker)
    }
    fn add(&mut self, severity: Severity, message: impl Into<String>) {
        let finding = Finding { severity, message: message.into() };
        if !self.findings.contains(&finding) {
            self.findings.push(finding);
        }
    }
}

/// Only inspect local fixed drives. Never create files or contact a media service.
pub async fn inspect_destination(directory: PathBuf, filename: Option<String>) -> DestinationFacts {
    tokio::task::spawn_blocking(move || {
        if !is_local_fixed(&directory) {
            return DestinationFacts::default();
        }
        // Windows directory attributes do not establish whether the user can write.
        let accessible = std::fs::metadata(&directory).map(|m| m.is_dir());
        let directory_accessible = match accessible {
            Ok(value) => Some(value),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        };
        let available_bytes = if directory_accessible == Some(true) {
            disk_space::available_bytes(&directory).ok()
        } else {
            None
        };
        let filename_exists = filename.as_deref().and_then(|name| {
            let path = Path::new(name);
            if path.file_name() != Some(path.as_os_str()) || name.is_empty() {
                return None;
            }
            match std::fs::symlink_metadata(directory.join(path)) {
                Ok(_) => Some(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
                Err(_) => None,
            }
        });
        DestinationFacts { directory_accessible, available_bytes, filename_exists }
    })
    .await
    .unwrap_or_default()
}

fn is_local_fixed(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let Some(root) = path.components().next() else {
            return false;
        };
        let std::path::Component::Prefix(prefix) = root else {
            return false;
        };
        let drive = match prefix.kind() {
            std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => drive,
            _ => return false,
        };
        if !path.is_absolute() {
            return false;
        }
        let root = [drive as u16, b':' as u16, b'\\' as u16, 0];
        unsafe { GetDriveTypeW(root.as_ptr()) == 3 }
    }
    #[cfg(not(windows))]
    {
        path.is_absolute()
    }
}

/// Assess a single analyzed source or a collection of analyzed sources. Duplicate
/// information must come from the local archive lookup, using stable media identities.
pub fn assess(
    media: &[MediaMetadata],
    presets: DownloadPresets,
    dependencies: &DependencyReadiness,
    destination: &DestinationFacts,
    known_duplicates: usize,
    selected_format: Option<&str>,
) -> Assessment {
    let mut result = Assessment::default();
    if media.is_empty() {
        result.add(Severity::Blocker, "Analyze at least one media URL first.");
        return result;
    }
    let audiovisual = matches!(
        presets.mode,
        DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
    );
    let mut estimate = Some(0u64);
    for item in media {
        result.item_count = result.item_count.saturating_add(if item.is_playlist {
            item.playlist_count.unwrap_or(item.playlist_entries.len())
        } else {
            1
        });
        estimate = estimate
            .and_then(|sum| item.estimated_size_bytes.and_then(|size| sum.checked_add(size)));
        if let Some(id) = selected_format {
            if !item.is_playlist
                && !item
                    .formats
                    .iter()
                    .any(|format| format.id == id && format.supports_mode(presets.mode))
            {
                result.add(Severity::Blocker, "The selected format is unavailable for this media. Analyze again or choose another format.");
            }
        } else if audiovisual
            && !item.is_playlist
            && !item.formats.is_empty()
            && !item.formats.iter().any(|format| match presets.mode {
                DownloadMode::Video => format.video_codec.is_some(),
                DownloadMode::VideoOnly => {
                    format.video_codec.is_some() && format.audio_codec.is_none()
                }
                DownloadMode::AudioOnly => format.audio_codec.is_some(),
                _ => true,
            })
        {
            result.add(
                Severity::Blocker,
                "A requested media stream is unavailable. Choose another download mode.",
            );
        }
    }
    result.estimated_bytes = if audiovisual { estimate } else { None };
    if !matches!(dependencies.yt_dlp, ExecutableStatus::Ready(_)) {
        result.add(Severity::Blocker, "yt-dlp is unavailable. Repair the bundled dependencies.");
    }
    if audiovisual && !matches!(dependencies.ffmpeg, ExecutableStatus::Ready(_)) {
        result.add(Severity::Blocker, "FFmpeg is unavailable. Repair the bundled dependencies.");
    }
    if audiovisual && !matches!(dependencies.ffprobe, ExecutableStatus::Ready(_)) {
        result.add(
            Severity::Warning,
            "FFprobe is unavailable. Repair dependencies to verify media output.",
        );
    }
    if media.iter().any(|item| {
        url::Url::parse(&item.webpage_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .is_some_and(|host| {
                host == "youtube.com" || host.ends_with(".youtube.com") || host == "youtu.be"
            })
    }) && !matches!(dependencies.deno, ExecutableStatus::Ready(_))
    {
        result.add(
            Severity::Warning,
            "Deno is unavailable. Repair dependencies for full YouTube support.",
        );
    }
    match destination.directory_accessible {
        Some(false) => result.add(
            Severity::Blocker,
            "The destination is missing or is not a folder. Choose an accessible folder.",
        ),
        None => result.add(
            Severity::Warning,
            "The destination could not be inspected. Check its accessibility before starting.",
        ),
        Some(true) => {}
    }
    if let Some(available) = destination.available_bytes {
        if let Err(message) =
            disk_space::check_available_space(available, result.estimated_bytes, audiovisual)
        {
            result.add(Severity::Blocker, message);
        }
    } else {
        result.add(
            Severity::Warning,
            "Free disk space is unknown. Check the destination before starting.",
        );
    }
    if audiovisual && result.estimated_bytes.is_none() {
        result.add(Severity::Warning, "The source did not provide a complete size estimate.");
    }
    if known_duplicates > 0 {
        result.add(Severity::Warning, format!("{known_duplicates} item(s) match the local download archive. Review duplicates before queueing."));
    }
    if destination.filename_exists == Some(true) {
        result.add(
            Severity::Warning,
            "The proposed filename already exists. Review the file collision policy.",
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MediaMetadata;

    fn metadata() -> MediaMetadata {
        serde_json::from_value(serde_json::json!({
            "id": "sample", "title": "Sample", "webpage_url": "https://example.test/video/1",
            "source": "Example", "duration_seconds": 20, "estimated_size_bytes": 10_000_000,
            "thumbnail": null, "format_count": 0, "is_playlist": false, "playlist_count": null,
            "formats": [], "chapters": [], "playlist_entries": [], "subscription_entries": []
        }))
        .unwrap()
    }

    fn ready() -> DependencyReadiness {
        let ready = ExecutableStatus::Ready("test".into());
        DependencyReadiness {
            yt_dlp: ready.clone(),
            deno: ready.clone(),
            ffmpeg: ready.clone(),
            ffprobe: ready,
        }
    }

    #[test]
    fn reports_collisions_and_duplicates_without_blocking() {
        let facts = DestinationFacts {
            directory_accessible: Some(true),
            available_bytes: Some(1_000_000_000),
            filename_exists: Some(true),
        };
        let result = assess(&[metadata()], DownloadPresets::default(), &ready(), &facts, 1, None);
        assert!(result.can_queue());
        assert_eq!(result.item_count, 1);
        assert_eq!(result.estimated_bytes, Some(10_000_000));
        assert_eq!(result.findings.len(), 2);
    }

    #[test]
    fn missing_dependencies_and_space_block_queueing() {
        let mut dependencies = ready();
        dependencies.yt_dlp = ExecutableStatus::Missing;
        let facts = DestinationFacts {
            directory_accessible: Some(true),
            available_bytes: Some(1),
            filename_exists: None,
        };
        let result =
            assess(&[metadata()], DownloadPresets::default(), &dependencies, &facts, 0, None);
        assert!(!result.can_queue());
        assert_eq!(result.findings.iter().filter(|f| f.severity == Severity::Blocker).count(), 2);
    }

    #[test]
    fn unavailable_explicit_format_blocks() {
        let facts = DestinationFacts::default();
        let result =
            assess(&[metadata()], DownloadPresets::default(), &ready(), &facts, 0, Some("999"));
        assert!(!result.can_queue());
        assert!(!assess(&[], DownloadPresets::default(), &ready(), &facts, 0, None).can_queue());
    }
}

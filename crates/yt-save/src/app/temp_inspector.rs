//! Read-only inspection of known download folders for partial files.
use std::{collections::HashSet, fs, path::Path};

use anyhow::{Context, Result, ensure};

use crate::model::DownloadRecord;

const MAX_ENTRIES: usize = 20_000;
const MAX_RESULTS: usize = 250;
const MAX_DEPTH: usize = 3;

pub(super) async fn inspect_async(
    root: std::path::PathBuf,
    records: Vec<DownloadRecord>,
) -> Result<String> {
    use std::sync::{Arc, OnceLock};
    use tokio::sync::Semaphore;
    static SLOT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let slot = SLOT.get_or_init(|| Arc::new(Semaphore::new(1))).clone();
    let permit = slot
        .try_acquire_owned()
        .map_err(|_| anyhow::anyhow!("A folder scan is already running."))?;
    let scan = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        inspect(&root, &records)
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), scan)
        .await
        .context("Folder scan timed out")?
        .context("Join folder scan")?
}

pub(super) fn inspect(root: &Path, records: &[DownloadRecord]) -> Result<String> {
    let root = fs::canonicalize(root).context("Resolve download folder")?;
    ensure!(root.is_dir(), "The download folder is unavailable.");
    let active_ids: HashSet<&str> = records
        .iter()
        .filter(|record| {
            matches!(
                record.status.as_str(),
                "Analyzing"
                    | "Downloading"
                    | "Post-processing"
                    | "Pausing"
                    | "Canceling"
                    | "Queued"
                    | "Paused"
                    | "Waiting for retry"
                    | "Waiting for schedule"
            )
        })
        .filter_map(|record| record.media_id.as_deref().filter(|id| !id.is_empty()))
        .collect();
    let mut stack = vec![(root.clone(), 0usize)];
    let mut visited = 0usize;
    let mut results = Vec::new();
    let mut truncated = false;
    while let Some((directory, depth)) = stack.pop() {
        for entry in
            fs::read_dir(&directory).with_context(|| format!("Read {}", directory.display()))?
        {
            if visited >= MAX_ENTRIES || results.len() >= MAX_RESULTS {
                truncated = true;
                break;
            }
            visited += 1;
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if is_link_or_reparse(&metadata) {
                continue;
            }
            if metadata.is_dir() && depth < MAX_DEPTH {
                stack.push((entry.path(), depth + 1));
            } else if metadata.is_file() {
                let path = entry.path();
                let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
                if !is_partial(name) {
                    continue;
                }
                let related = active_ids.iter().any(|id| name.contains(&format!("[{id}]")));
                let association = if related {
                    "matches a pending or active media ID"
                } else {
                    "association unknown"
                };
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|time| i64::try_from(time.as_secs()).ok())
                    .and_then(|time| chrono::DateTime::from_timestamp(time, 0))
                    .map(|time| {
                        time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()
                    })
                    .unwrap_or_else(|| "unknown date".to_owned());
                let relative = path.strip_prefix(&root).unwrap_or(&path);
                results.push(format!(
                    "{} · {} bytes · {modified} · {association}",
                    relative.display(),
                    metadata.len()
                ));
            }
        }
        if truncated {
            break;
        }
    }
    results.sort();
    let mut lines = vec![
        format!("Folder: {}", root.display()),
        format!("{} partial or processing files found.", results.len()),
    ];
    lines.extend(results);
    if truncated {
        lines.push(
            "Scan stopped at the safety limit. Narrow the download folder to inspect more."
                .to_owned(),
        );
    }
    lines.push("Review only. Association is based on filename IDs and may be unknown. No files were removed.".to_owned());
    Ok(lines.join("\n"))
}

fn is_partial(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".part")
        || name.ends_with(".ytdl")
        || name.ends_with(".temp")
        || name.rsplit_once(".part-frag").is_some_and(|(_, index)| {
            !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_partial_artifacts() {
        for name in ["video.mp4.part", "video.ytdl", "video.part-Frag12", "video.temp"] {
            assert!(is_partial(name));
        }
        for name in ["video.mp4", "video.part-Frag", "notes.txt"] {
            assert!(!is_partial(name));
        }
    }

    #[test]
    fn scans_without_modifying_files() {
        let root = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested").join("test [abc].mp4.part"), b"partial").unwrap();
        let record = DownloadRecord::queued("job".into(), "https://example.test".into(), 1);
        let report = inspect(&root, &[record]).unwrap();
        assert!(report.contains("association unknown"));
        assert!(root.join("nested").join("test [abc].mp4.part").is_file());
        fs::remove_dir_all(root).unwrap();
    }
}

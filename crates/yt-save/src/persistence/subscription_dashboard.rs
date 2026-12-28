use super::*;

/// Statistics for a selected subscription. Local media counts entries whose
/// recorded output still exists, including chapter-split outputs.
#[derive(Debug, Default)]
pub struct SubscriptionDashboard {
    pub last_success_at: Option<i64>,
    pub last_success_title: Option<String>,
    pub new_entries: usize,
    pub failed_entries: usize,
    pub local_media: usize,
    pub local_media_unchecked: usize,
    pub last_destination: Option<String>,
}

fn is_fixed_local_path(path: &str) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
        let bytes = path.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || !matches!(bytes[2], b'\\' | b'/')
        {
            return false;
        }
        let root: Vec<u16> =
            std::ffi::OsStr::new(&path[..3]).encode_wide().chain(Some(0)).collect();
        unsafe { GetDriveTypeW(root.as_ptr()) == 3 }
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(path).is_absolute()
    }
}

impl Store {
    pub async fn subscription_dashboard(&self, id: String) -> Result<SubscriptionDashboard> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let (mut dashboard, outputs) = store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT e.state, coalesce(e.completed_at, a.completed_at), d.status, d.updated_at,
                            coalesce(d.output_path, a.output_path),
                            coalesce(d.chapter_paths, a.chapter_paths, '[]'),
                            d.download_directory, d.download_mode, e.title
                     FROM playlist_subscription_entries e
                     LEFT JOIN downloads d ON d.id = e.download_id
                     LEFT JOIN media_archive a ON a.rowid = (
                         SELECT a2.rowid FROM media_archive a2 WHERE a2.download_id = e.download_id
                         ORDER BY a2.completed_at DESC LIMIT 1)
                     WHERE e.subscription_id = :id
                     ORDER BY coalesce(e.completed_at, a.completed_at, d.updated_at, e.first_seen_at) DESC",
                )?;
                let mut dashboard = SubscriptionDashboard::default();
                let mut outputs = Vec::new();
                let mut queued_destination = None;
                let mut rows = statement.query(named_params! { ":id": id })?;
                while let Some(row) = rows.next()? {
                    let state: String = row.get(0)?;
                    let completed_at: Option<i64> = row.get(1)?;
                    let status: Option<String> = row.get(2)?;
                    let updated_at: Option<i64> = row.get(3)?;
                    let output: Option<String> = row.get(4)?;
                    let chapters: String = row.get(5)?;
                    let directory: Option<String> = row.get(6)?;
                    let mode: Option<String> = row.get(7)?;
                    let title: String = row.get(8)?;
                    if queued_destination.is_none() {
                        queued_destination = directory.as_ref().filter(|value| !value.is_empty()).cloned();
                    }
                    let completed = completed_at.is_some() || status.as_deref() == Some("Completed");
                    if completed {
                        let timestamp = completed_at.or(updated_at);
                        if timestamp.is_some() && timestamp > dashboard.last_success_at {
                            dashboard.last_success_at = timestamp;
                            if !title.trim().is_empty() {
                                dashboard.last_success_title = Some(title);
                            } else {
                                dashboard.last_success_title = None;
                            }
                        }
                        if dashboard.last_destination.is_none() {
                            dashboard.last_destination = directory.filter(|value| !value.is_empty())
                                .or_else(|| output.as_deref().and_then(|path| std::path::Path::new(path).parent())
                                    .map(|path| path.to_string_lossy().into_owned()));
                        }
                        if mode.as_deref().is_none_or(|value| matches!(value, "video" | "video_only" | "audio")) {
                            outputs.push((output, chapters));
                        }
                    } else if status.as_deref() == Some("Failed") {
                        dashboard.failed_entries += 1;
                    } else if state == "new" {
                        dashboard.new_entries += 1;
                    }
                }
                if dashboard.last_destination.is_none() {
                    dashboard.last_destination = queued_destination;
                }
                Ok((dashboard, outputs))
            })?;
            // File checks run on the blocking worker, after releasing the database connection.
            let mut probe_budget = 128usize;
            for (output, chapters) in outputs {
                let chapters = serde_json::from_str::<Vec<String>>(&chapters).unwrap_or_default();
                let paths: Vec<&str> = if chapters.is_empty() {
                    output.iter().map(String::as_str).collect()
                } else {
                    chapters.iter().map(String::as_str).collect()
                };
                if paths.len() > probe_budget || paths.iter().any(|path| !is_fixed_local_path(path)) {
                    dashboard.local_media_unchecked += 1;
                } else {
                    probe_budget -= paths.len();
                    if paths.iter().any(|path| std::path::Path::new(path).is_file()) {
                        dashboard.local_media += 1;
                    }
                }
            }
            Ok(dashboard)
        })
        .await
        .context("join subscription dashboard read")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::PlaylistSubscriptionEntryInput;

    #[tokio::test]
    async fn dashboard_counts_pending_failed_and_existing_media() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-dashboard-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        store
            .create_playlist_subscription(
                "sub".into(),
                "https://example.test/list".into(),
                "List".into(),
                "Example".into(),
                1,
            )
            .await
            .unwrap();
        let entries = ["new", "failed", "done"]
            .into_iter()
            .map(|key| PlaylistSubscriptionEntryInput {
                media_key: key.into(),
                media_id: Some(key.into()),
                media_url: format!("https://example.test/{key}"),
                title: key.into(),
                playlist_index: None,
                available: true,
            })
            .collect();
        store
            .record_playlist_subscription_check(
                "sub".into(),
                "List".into(),
                "Example".into(),
                2,
                entries,
            )
            .await
            .unwrap();
        let dashboard = store.subscription_dashboard("sub".into()).await.unwrap();
        assert_eq!(dashboard.new_entries, 3);
        assert_eq!(dashboard.failed_entries, 0);
        assert_eq!(dashboard.local_media, 0);
        assert_eq!(dashboard.last_success_at, None);
        assert_eq!(dashboard.last_success_title, None);
        let output = directory.join("done.mp4");
        std::fs::write(&output, b"media").unwrap();
        store.with_connection(|connection| {
            for (key, status) in [("failed", "Failed"), ("done", "Completed")] {
                connection.execute(
                    "INSERT INTO downloads (id, url, title, status, created_at, updated_at, output_path)
                     VALUES (?1, 'https://example.test/media', ?1, ?2, 3, 4, ?3)",
                    rusqlite::params![key, status, output.to_string_lossy().as_ref()],
                )?;
                connection.execute(
                    "UPDATE playlist_subscription_entries SET state = 'queued', download_id = ?1
                     WHERE subscription_id = 'sub' AND media_key = ?1",
                    [key],
                )?;
            }
            Ok(())
        }).unwrap();
        let dashboard = store.subscription_dashboard("sub".into()).await.unwrap();
        assert_eq!(dashboard.new_entries, 1);
        assert_eq!(dashboard.failed_entries, 1);
        assert_eq!(dashboard.last_success_at, Some(4));
        assert_eq!(dashboard.last_success_title.as_deref(), Some("done"));
        #[cfg(not(windows))]
        assert_eq!(dashboard.local_media, 1);
        #[cfg(windows)]
        if is_fixed_local_path(&output.to_string_lossy()) {
            assert_eq!(dashboard.local_media, 1);
        }
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

use super::*;
use serde::{Deserialize, Serialize};

/// Defaults captured for new jobs in a named session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DownloadSessionSettings {
    pub presets: DownloadPresets,
    pub download_directory: String,
    pub filename_template: String,
    pub subtitle_languages: String,
    pub subtitle_format: SubtitleFormat,
    pub include_auto_subtitles: bool,
    pub organize_media_folders: bool,
    pub group_downloads_by_site: bool,
}

impl DownloadSessionSettings {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.download_directory.trim().is_empty() && self.download_directory.len() <= 32768,
            "session destination is required"
        );
        normalize_filename_template(&self.filename_template).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            self.presets.download_speed_limit_bytes_per_second
                == normalize_download_speed_limit(
                    self.presets.download_speed_limit_bytes_per_second
                ),
            "invalid session speed"
        );
        anyhow::ensure!(
            crate::model::normalize_subtitle_languages(&self.subtitle_languages).is_some(),
            "invalid session subtitle languages"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadSessionStats {
    pub total: u64,
    pub queued: u64,
    pub active: u64,
    pub completed: u64,
    pub failed: u64,
    pub other: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DownloadSession {
    pub id: String,
    pub name: String,
    pub settings: DownloadSessionSettings,
    pub created_at: i64,
    pub updated_at: i64,
    pub stats: DownloadSessionStats,
}

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS download_sessions (
            id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL, settings TEXT NOT NULL,
            created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS download_session_items (
            session_id TEXT NOT NULL REFERENCES download_sessions(id) ON DELETE CASCADE,
            download_id TEXT PRIMARY KEY NOT NULL REFERENCES downloads(id) ON DELETE CASCADE
         );
         CREATE INDEX IF NOT EXISTS idx_download_session_items_session ON download_session_items(session_id);",
    )?;
    Ok(())
}

fn normalize_name(name: &str) -> Result<String> {
    let name = name.trim();
    anyhow::ensure!(
        !name.is_empty() && name.chars().count() <= 80 && !name.chars().any(char::is_control),
        "session name must contain 1–80 visible characters"
    );
    Ok(name.to_owned())
}

impl Store {
    /// Associate only currently queued, unassigned jobs. Existing memberships are preserved.
    pub async fn assign_unassigned_queued_to_session(&self, session_id: String) -> Result<usize> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM download_sessions WHERE id = ?1)",
                    [&session_id],
                    |row| row.get(0),
                )?;
                anyhow::ensure!(exists, "download session not found");
                let count = tx.execute(
                    "INSERT INTO download_session_items (session_id, download_id)
                 SELECT ?1, d.id FROM downloads d
                 WHERE d.status = 'Queued' AND NOT EXISTS
                   (SELECT 1 FROM download_session_items i WHERE i.download_id = d.id)",
                    [&session_id],
                )?;
                tx.commit()?;
                Ok(count)
            })
        })
        .await
        .context("join session assignment")?
    }
    pub async fn create_download_session(
        &self,
        name: String,
        settings: DownloadSessionSettings,
        now: i64,
    ) -> Result<DownloadSession> {
        let name = normalize_name(&name)?;
        settings.validate()?;
        let id = uuid::Uuid::new_v4().to_string();
        let json = serde_json::to_string(&settings)?;
        let store = self.clone();
        let insert_id = id.clone();
        let insert_name = name.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            connection.execute(
                "INSERT INTO download_sessions (id, name, settings, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
                rusqlite::params![insert_id, insert_name, json, now],
            )?;
            Ok(())
        })).await.context("join session creation")??;
        Ok(DownloadSession {
            id,
            name,
            settings,
            created_at: now,
            updated_at: now,
            stats: DownloadSessionStats::default(),
        })
    }

    pub async fn list_download_sessions(&self) -> Result<Vec<DownloadSession>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT s.id, s.name, s.settings, s.created_at, s.updated_at,
                    count(d.id),
                    coalesce(sum(d.status = 'Queued'), 0),
                    coalesce(sum(d.status IN ('Analyzing', 'Downloading', 'Post-processing', 'Pausing', 'Canceling')), 0),
                    coalesce(sum(d.status = 'Completed'), 0),
                    coalesce(sum(d.status = 'Failed'), 0)
                 FROM download_sessions s
                 LEFT JOIN download_session_items i ON i.session_id = s.id
                 LEFT JOIN downloads d ON d.id = i.download_id
                 GROUP BY s.id ORDER BY s.updated_at DESC, s.name ASC",
            )?;
            let rows = statement.query_map([], |row| {
                let json: String = row.get(2)?;
                let settings: DownloadSessionSettings = serde_json::from_str(&json)
                    .map_err(|error| rusqlite::Error::FromSqlConversionFailure(2, Type::Text, Box::new(error)))?;
                let total = row.get::<_, i64>(5)?.max(0) as u64;
                let queued = row.get::<_, i64>(6)?.max(0) as u64;
                let active = row.get::<_, i64>(7)?.max(0) as u64;
                let completed = row.get::<_, i64>(8)?.max(0) as u64;
                let failed = row.get::<_, i64>(9)?.max(0) as u64;
                Ok(DownloadSession {
                    id: row.get(0)?, name: row.get(1)?, settings,
                    created_at: row.get(3)?, updated_at: row.get(4)?,
                    stats: DownloadSessionStats { total, queued, active, completed, failed,
                        other: total.saturating_sub(queued + active + completed + failed) },
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })).await.context("join session list")?
    }

    pub async fn list_session_download_ids(&self, session_id: String) -> Result<Vec<String>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                "SELECT d.id FROM downloads d JOIN download_session_items i ON i.download_id = d.id
                 WHERE i.session_id = ?1 ORDER BY d.queue_rank, d.rowid",
            )?;
                let rows = statement.query_map([session_id], |row| row.get(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
        })
        .await
        .context("join session queue read")?
    }

    /// Remove the session and associations, preserving all queue records and files.
    pub async fn delete_download_session(&self, id: String) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(connection.execute("DELETE FROM download_sessions WHERE id = ?1", [id])? == 1)
            })
        })
        .await
        .context("join session removal")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_tracks_queue_and_deletion_preserves_downloads() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-session-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        let settings = DownloadSessionSettings {
            presets: DownloadPresets::default(),
            download_directory: directory.to_string_lossy().into_owned(),
            filename_template: DEFAULT_FILENAME_TEMPLATE.to_owned(),
            subtitle_languages: "en".to_owned(),
            subtitle_format: SubtitleFormat::Vtt,
            include_auto_subtitles: false,
            organize_media_folders: true,
            group_downloads_by_site: false,
        };
        let session = store.create_download_session(" Course ".into(), settings, 1).await.unwrap();
        let job = DownloadRecord::queued("job".into(), "https://example.test/video/1".into(), 2);
        store.save_download(job).await.unwrap();
        store.assign_unassigned_queued_to_session(session.id.clone()).await.unwrap();
        let sessions = store.list_download_sessions().await.unwrap();
        assert_eq!(sessions[0].name, "Course");
        assert_eq!(sessions[0].stats.queued, 1);
        assert_eq!(store.list_session_download_ids(session.id.clone()).await.unwrap(), vec!["job"]);
        assert!(store.delete_download_session(session.id).await.unwrap());
        assert_eq!(store.list_downloads().await.unwrap().len(), 1);
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

use super::*;
use serde::{Deserialize, Serialize};

const MAX_ENTRIES: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardHistoryEntry {
    pub url: String,
    pub last_seen_at: i64,
}

// Conservative local recognition. Extraction remains the authority on whether a URL works.
fn media_link(value: &str) -> Option<String> {
    if value.len() > 8192 || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let mut url = url::Url::parse(value).ok()?;
    let authority = value.split_once("://")?.1.split(['/', '?', '#']).next()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || authority.contains('@')
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    if url.query_pairs().any(|(key, _)| {
        matches!(
            key.to_ascii_lowercase().as_str(),
            "token"
                | "access_token"
                | "auth"
                | "authorization"
                | "password"
                | "signature"
                | "sig"
                | "key"
                | "api_key"
        )
    }) {
        return None;
    }
    let segments: Vec<_> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let extension = segments.last()?.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase());
    let direct_media = extension.as_deref().is_some_and(|ext| {
        matches!(
            ext,
            "mp4"
                | "webm"
                | "mkv"
                | "mov"
                | "mp3"
                | "m4a"
                | "wav"
                | "flac"
                | "opus"
                | "ogg"
                | "m3u8"
                | "mpd"
        )
    });
    let media_path = segments.iter().enumerate().any(|(index, segment)| {
        matches!(
            segment.to_ascii_lowercase().as_str(),
            "watch"
                | "video"
                | "videos"
                | "shorts"
                | "playlist"
                | "playlists"
                | "audio"
                | "track"
                | "tracks"
        ) && (index + 1 < segments.len()
            || url.query_pairs().any(|(key, val)| {
                matches!(key.as_ref(), "v" | "id" | "list" | "video" | "track") && !val.is_empty()
            }))
    });
    let short_link =
        matches!(url.host_str(), Some("youtu.be" | "www.youtu.be")) && segments.len() == 1;
    if !(direct_media || media_path || short_link) {
        return None;
    }
    url.set_fragment(None);
    Some(url.to_string())
}

// Separate database keeps clipboard URLs out of normal application backups and exports.
fn open_history(store: &Store) -> Result<Connection> {
    let path = store.path.with_extension("clipboard-history.sqlite3");
    let connection = Connection::open(path).context("open local clipboard history")?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    connection.execute_batch(
        "PRAGMA secure_delete=ON;
         CREATE TABLE IF NOT EXISTS clipboard_history (
            url TEXT PRIMARY KEY NOT NULL, last_seen_at INTEGER NOT NULL
         );",
    )?;
    Ok(connection)
}

impl Store {
    pub async fn load_clipboard_history_enabled(&self) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(setting_value(connection, "clipboard_history_enabled")?.as_deref()
                    == Some("true"))
            })
        })
        .await
        .context("join clipboard history preference read")?
    }

    /// Disabling history clears its local links. The main DB write lock serializes recording.
    pub async fn set_clipboard_history_enabled(
        &self,
        enabled: bool,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection_mut(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let newer: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM app_settings WHERE key = 'clipboard_history_enabled' AND updated_at > ?1)",
                [updated_at], |row| row.get(0),
            )?;
            if !newer {
                tx.execute(
                    "INSERT INTO app_settings (key, value, updated_at) VALUES ('clipboard_history_enabled', ?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    rusqlite::params![if enabled { "true" } else { "false" }, updated_at],
                )?;
                if !enabled { open_history(&store)?.execute("DELETE FROM clipboard_history", [])?; }
            }
            tx.commit()?;
            Ok(())
        })).await.context("join clipboard history preference write")?
    }

    pub async fn list_clipboard_history(&self) -> Result<Vec<ClipboardHistoryEntry>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection_mut(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if setting_value(&tx, "clipboard_history_enabled")?.as_deref() != Some("true") {
                return Ok(Vec::new());
            }
            let history = open_history(&store)?;
            let mut statement = history.prepare(
                "SELECT url, last_seen_at FROM clipboard_history ORDER BY last_seen_at DESC, rowid DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([MAX_ENTRIES as i64], |row| {
                Ok(ClipboardHistoryEntry { url: row.get(0)?, last_seen_at: row.get(1)? })
            })?;
            let entries = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(entries.into_iter().filter_map(|mut entry| {
                entry.url = media_link(&entry.url)?;
                Some(entry)
            }).collect())
        })).await.context("join clipboard history read")?
    }

    pub async fn record_clipboard_media_link(&self, value: String, seen_at: i64) -> Result<bool> {
        let Some(url) = media_link(&value) else {
            return Ok(false);
        };
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection_mut(|connection| {
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if setting_value(&tx, "clipboard_history_enabled")?.as_deref() != Some("true") { return Ok(false); }
            let mut history = open_history(&store)?;
            let history_tx = history.transaction_with_behavior(TransactionBehavior::Immediate)?;
            history_tx.execute(
                "INSERT INTO clipboard_history (url, last_seen_at) VALUES (?1, ?2)
                 ON CONFLICT(url) DO UPDATE SET last_seen_at = max(last_seen_at, excluded.last_seen_at)",
                rusqlite::params![url, seen_at],
            )?;
            history_tx.execute(
                "DELETE FROM clipboard_history WHERE rowid NOT IN
                 (SELECT rowid FROM clipboard_history ORDER BY last_seen_at DESC, rowid DESC LIMIT ?1)",
                [MAX_ENTRIES as i64],
            )?;
            history_tx.commit()?;
            tx.commit()?;
            Ok(true)
        })).await.context("join clipboard history write")?
    }

    pub async fn clear_clipboard_history(&self) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                open_history(&store)?.execute("DELETE FROM clipboard_history", [])?;
                tx.commit()?;
                Ok(())
            })
        })
        .await
        .context("join clipboard history clear")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_recognizes_media_links_without_credentials() {
        assert!(media_link("https://example.test/video/123#section").is_some());
        assert!(media_link("https://cdn.example.test/file.mp4").is_some());
        assert!(media_link("https://youtu.be/abc123").is_some());
        for value in [
            "plain text",
            "https://example.test/",
            "file:///video.mp4",
            "https://user:pass@example.test/video/123",
            "https://example.test/video/123?token=secret",
            "https://example.test/video/123\nother text",
        ] {
            assert!(media_link(value).is_none(), "{value}");
        }
    }

    #[tokio::test]
    async fn history_requires_opt_in_deduplicates_and_clears_on_disable() {
        let directory = std::env::temp_dir()
            .join(format!("yt-save-clipboard-history-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        let url = "https://example.test/video/123".to_owned();
        assert!(!store.record_clipboard_media_link(url.clone(), 1).await.unwrap());
        store.set_clipboard_history_enabled(true, 2).await.unwrap();
        assert!(store.record_clipboard_media_link(url.clone(), 3).await.unwrap());
        assert!(store.record_clipboard_media_link(url, 4).await.unwrap());
        let entries = store.list_clipboard_history().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].last_seen_at, 4);
        store.set_clipboard_history_enabled(false, 5).await.unwrap();
        store.set_clipboard_history_enabled(true, 6).await.unwrap();
        assert!(store.list_clipboard_history().await.unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

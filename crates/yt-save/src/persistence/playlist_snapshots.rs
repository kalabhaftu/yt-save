use super::PlaylistSubscriptionEntryInput;
use super::*;
use serde::{Deserialize, Serialize};

const MAX_ENTRIES: usize = 10_000;
const MAX_VERSIONS: i64 = 20;

/// An ordered entry as observed at a successful playlist check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub media_key: String,
    pub media_id: Option<String>,
    pub media_url: String,
    pub title: String,
    pub playlist_index: Option<i64>,
    pub available: bool,
}

impl From<&PlaylistSubscriptionEntryInput> for SnapshotEntry {
    fn from(entry: &PlaylistSubscriptionEntryInput) -> Self {
        Self {
            media_key: entry.media_key.clone(),
            media_id: entry.media_id.clone(),
            media_url: entry.media_url.clone(),
            title: entry.title.clone(),
            playlist_index: entry.playlist_index,
            available: entry.available,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlaylistSnapshot {
    entries: Vec<SnapshotEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotDifference {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub unavailable: Vec<String>,
    pub restored: Vec<String>,
}

/// Compare by stable media identity so title and position changes preserve identity.
fn compare_playlist_snapshots(
    previous: &PlaylistSnapshot,
    current: &PlaylistSnapshot,
) -> SnapshotDifference {
    let old: HashMap<&str, bool> =
        previous.entries.iter().map(|entry| (entry.media_key.as_str(), entry.available)).collect();
    let new: HashMap<&str, bool> =
        current.entries.iter().map(|entry| (entry.media_key.as_str(), entry.available)).collect();
    let mut diff = SnapshotDifference::default();
    let mut seen = HashSet::new();
    for entry in &current.entries {
        if !seen.insert(entry.media_key.as_str()) {
            continue;
        }
        match old.get(entry.media_key.as_str()) {
            None => diff.added.push(entry.media_key.clone()),
            Some(true) if !entry.available => diff.unavailable.push(entry.media_key.clone()),
            Some(false) if entry.available => diff.restored.push(entry.media_key.clone()),
            _ => {}
        }
    }
    seen.clear();
    for entry in &previous.entries {
        if seen.insert(entry.media_key.as_str()) && !new.contains_key(entry.media_key.as_str()) {
            diff.removed.push(entry.media_key.clone());
        }
    }
    diff
}

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS playlist_snapshots (
            subscription_id TEXT NOT NULL REFERENCES playlist_subscriptions(id) ON DELETE CASCADE,
            version INTEGER NOT NULL, checked_at INTEGER NOT NULL, title TEXT NOT NULL,
            source TEXT NOT NULL, entries_json TEXT NOT NULL,
            PRIMARY KEY (subscription_id, version)
         );",
    )?;
    Ok(())
}

fn decode_snapshot(row: &Row<'_>) -> rusqlite::Result<PlaylistSnapshot> {
    let json: String = row.get(4)?;
    let entries = serde_json::from_str(&json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, Type::Text, Box::new(error))
    })?;
    Ok(PlaylistSnapshot { entries })
}

/// Called in the same transaction as the successful subscription archive update.
pub(super) fn record_in_transaction(
    tx: &Connection,
    subscription_id: &str,
    title: &str,
    source: &str,
    checked_at: i64,
    entries: &[PlaylistSubscriptionEntryInput],
) -> Result<()> {
    // Preserve the subscription check even if it exceeds the snapshot retention limit.
    if entries.len() > MAX_ENTRIES {
        tracing::warn!(count = entries.len(), "Playlist snapshot exceeds the history limit");
        return Ok(());
    }
    let entries: Vec<SnapshotEntry> = entries.iter().map(SnapshotEntry::from).collect();
    let json = serde_json::to_string(&entries)?;
    let latest: Option<(i64, i64)> = tx.query_row(
        "SELECT version, checked_at FROM playlist_snapshots WHERE subscription_id = ?1 ORDER BY version DESC LIMIT 1",
        [subscription_id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if latest.is_some_and(|(_, time)| checked_at < time) {
        return Ok(());
    }
    let version = latest.map_or(1, |(version, _)| version.saturating_add(1));
    tx.execute(
        "INSERT INTO playlist_snapshots (subscription_id, version, checked_at, title, source, entries_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![subscription_id, version, checked_at, title, source, json],
    )?;
    tx.execute(
        "DELETE FROM playlist_snapshots WHERE subscription_id = ?1 AND version <= ?2",
        rusqlite::params![subscription_id, version - MAX_VERSIONS],
    )?;
    Ok(())
}

impl Store {
    pub async fn latest_playlist_snapshot_difference(
        &self,
        subscription_id: String,
    ) -> Result<Option<SnapshotDifference>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                "SELECT version, checked_at, title, source, entries_json FROM playlist_snapshots
                 WHERE subscription_id = ?1 ORDER BY version DESC LIMIT 2",
            )?;
                let rows = statement.query_map([subscription_id], decode_snapshot)?;
                let versions = rows.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(if versions.len() == 2 {
                    Some(compare_playlist_snapshots(&versions[1], &versions[0]))
                } else {
                    None
                })
            })
        })
        .await
        .context("join playlist snapshot comparison")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, title: &str, available: bool) -> PlaylistSubscriptionEntryInput {
        PlaylistSubscriptionEntryInput {
            media_key: key.into(),
            media_id: Some(key.into()),
            media_url: format!("https://example.test/video/{key}"),
            title: title.into(),
            playlist_index: None,
            available,
        }
    }

    #[tokio::test]
    async fn versions_compare_by_identity_and_keep_history() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-snapshots-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        store
            .create_playlist_subscription(
                "sub".into(),
                "https://example.test/playlist/1".into(),
                "List".into(),
                "Example".into(),
                1,
            )
            .await
            .unwrap();
        store
            .record_playlist_subscription_check(
                "sub".into(),
                "List".into(),
                "Example".into(),
                2,
                vec![
                    entry("a", "Original", true),
                    entry("b", "Second", true),
                    entry("c", "Third", false),
                ],
            )
            .await
            .unwrap();
        store
            .record_playlist_subscription_check(
                "sub".into(),
                "Renamed".into(),
                "Example".into(),
                3,
                vec![
                    entry("c", "Third", true),
                    entry("a", "Renamed", false),
                    entry("d", "New", true),
                ],
            )
            .await
            .unwrap();
        let difference =
            store.latest_playlist_snapshot_difference("sub".into()).await.unwrap().unwrap();
        assert_eq!(difference.added, vec!["d"]);
        assert_eq!(difference.removed, vec!["b"]);
        assert_eq!(difference.unavailable, vec!["a"]);
        assert_eq!(difference.restored, vec!["c"]);
        store
            .with_connection(|connection| {
                let count: i64 = connection.query_row(
                    "SELECT count(*) FROM playlist_snapshots WHERE subscription_id = 'sub'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(count, 2);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

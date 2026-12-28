//! Explicit source type for subscriptions. Both types use the same safe
//! snapshot, archive, scheduling, preset and pending-review retention machinery.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubscriptionKind {
    #[default]
    Playlist,
    Channel,
}

impl SubscriptionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Playlist => "Playlist",
            Self::Channel => "Channel",
        }
    }

    pub fn from_label(value: &str) -> Option<Self> {
        match value {
            "Playlist" => Some(Self::Playlist),
            "Channel" => Some(Self::Channel),
            _ => None,
        }
    }
}

pub(super) fn initialize(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS subscription_kinds (
            subscription_id TEXT PRIMARY KEY REFERENCES playlist_subscriptions(id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('Playlist', 'Channel'))
        );",
    )?;
    Ok(())
}

impl Store {
    /// Create the subscription and its source classification in one transaction.
    pub async fn create_typed_subscription(
        &self,
        id: String,
        url: String,
        title: String,
        source: String,
        created_at: i64,
        kind: SubscriptionKind,
    ) -> Result<()> {
        anyhow::ensure!(
            !id.trim().is_empty() && !url.trim().is_empty(),
            "Subscription ID and URL are required."
        );
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(
                    "INSERT INTO playlist_subscriptions (id, url, title, source, created_at, check_interval_seconds, next_check_at, auto_queue_new_entries)
                     VALUES (?1, ?2, ?3, ?4, ?5, 0, NULL, 0)",
                    rusqlite::params![id, url, title, source, created_at],
                )?;
                tx.execute("INSERT INTO subscription_kinds (subscription_id, kind) VALUES (?1, ?2)", rusqlite::params![id, kind.label()])?;
                tx.commit()?;
                Ok(())
            })
        }).await.context("join typed subscription creation")?
    }

    /// Legacy subscriptions are playlists until explicitly classified.
    pub async fn subscription_kinds(&self) -> Result<HashMap<String, SubscriptionKind>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT s.id, coalesce(k.kind, 'Playlist') FROM playlist_subscriptions s
                     LEFT JOIN subscription_kinds k ON k.subscription_id = s.id",
                )?;
                let rows = statement.query_map([], |row| {
                    let id: String = row.get(0)?;
                    let kind: String = row.get(1)?;
                    Ok((id, SubscriptionKind::from_label(&kind).unwrap_or_default()))
                })?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
        })
        .await
        .context("join subscription kind read")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn kinds_default_to_playlist_and_cascade_on_removal() {
        let dir = std::env::temp_dir().join(format!("yt-save-kinds-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.sqlite")).unwrap();
        store.with_connection(initialize).unwrap();
        store
            .create_typed_subscription(
                "channel".into(),
                "https://example.test/channel".into(),
                "Channel".into(),
                "example".into(),
                1,
                SubscriptionKind::Channel,
            )
            .await
            .unwrap();
        store
            .create_playlist_subscription(
                "source".into(),
                "https://example.test/playlist".into(),
                "Channel".into(),
                "example".into(),
                1,
            )
            .await
            .unwrap();
        assert_eq!(store.subscription_kinds().await.unwrap()["source"], SubscriptionKind::Playlist);
        assert_eq!(store.subscription_kinds().await.unwrap()["channel"], SubscriptionKind::Channel);
        store.delete_playlist_subscription("channel".into()).await.unwrap();
        store
            .with_connection(|connection| {
                let count: i64 =
                    connection.query_row("SELECT count(*) FROM subscription_kinds", [], |row| {
                        row.get(0)
                    })?;
                assert_eq!(count, 0);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

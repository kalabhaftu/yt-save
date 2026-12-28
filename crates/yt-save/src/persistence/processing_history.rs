use super::*;
use crate::processing_history::{self, MAX_SAMPLE_SECONDS, SAMPLES_PER_MODE};

fn ensure_table(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS processing_history (
            id INTEGER PRIMARY KEY,
            mode TEXT NOT NULL,
            seconds INTEGER NOT NULL CHECK(seconds > 0)
        );
        CREATE INDEX IF NOT EXISTS idx_processing_history_mode ON processing_history(mode, id);",
    )?;
    Ok(())
}

impl Store {
    /// Record an observed successful post-processing duration. Retain only the
    /// newest bounded set for each mode. No URLs or filenames are stored.
    pub async fn record_processing_duration(&self, mode: DownloadMode, seconds: u64) -> Result<()> {
        if !(1..=MAX_SAMPLE_SECONDS).contains(&seconds) {
            return Ok(());
        }
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                ensure_table(connection)?;
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let key = processing_history::mode_key(mode);
                tx.execute(
                    "INSERT INTO processing_history (mode, seconds) VALUES (?1, ?2)",
                    rusqlite::params![key, seconds as i64],
                )?;
                tx.execute(
                    "DELETE FROM processing_history WHERE mode = ?1 AND id NOT IN (
                SELECT id FROM processing_history WHERE mode = ?1 ORDER BY id DESC LIMIT ?2
            )",
                    rusqlite::params![key, SAMPLES_PER_MODE as i64],
                )?;
                tx.commit()?;
                Ok(())
            })
        })
        .await
        .context("Join processing history write")?
    }

    pub async fn load_processing_estimate(
        &self,
        mode: DownloadMode,
    ) -> Result<Option<processing_history::ProcessingEstimate>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                ensure_table(connection)?;
                let mut statement = connection.prepare(
                "SELECT seconds FROM processing_history WHERE mode = ?1 ORDER BY id DESC LIMIT ?2"
            )?;
                let rows = statement.query_map(
                    rusqlite::params![processing_history::mode_key(mode), SAMPLES_PER_MODE as i64],
                    |row| row.get::<_, i64>(0),
                )?;
                let samples = rows
                    .collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .filter_map(|seconds| u64::try_from(seconds).ok())
                    .collect::<Vec<_>>();
                Ok(processing_history::estimate(&samples))
            })
        })
        .await
        .context("Join processing history read")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn history_is_bounded_and_separated_by_mode() {
        let dir = std::env::temp_dir().join(format!("yt-save-processing-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.sqlite")).unwrap();
        for seconds in 1..=70 {
            store.record_processing_duration(DownloadMode::Video, seconds).await.unwrap();
        }
        let estimate = store.load_processing_estimate(DownloadMode::Video).await.unwrap().unwrap();
        assert_eq!(estimate.samples, SAMPLES_PER_MODE);
        assert!(store.load_processing_estimate(DownloadMode::AudioOnly).await.unwrap().is_none());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

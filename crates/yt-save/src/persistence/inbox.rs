use super::*;

const MAX_INBOX_ITEMS: usize = 500;

fn validate_inbox_url(value: &str) -> Result<String> {
    anyhow::ensure!(value.len() <= 4096, "The URL is too long.");
    let url = url::Url::parse(value.trim()).context("Enter a complete media URL")?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none(),
        "Use an HTTP or HTTPS URL without embedded credentials."
    );
    Ok(url.to_string())
}

impl Store {
    pub async fn list_inbox(&self) -> Result<Vec<String>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT url FROM download_inbox ORDER BY added_at DESC, url LIMIT 500",
                )?;
                let rows = statement.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
        })
        .await
        .context("Join inbox read")?
    }

    pub async fn add_inbox(&self, value: String, added_at: i64) -> Result<()> {
        let url = validate_inbox_url(&value)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection_mut(|connection| {
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let exists: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM download_inbox WHERE url = ?1)", [&url], |row| row.get(0))?;
            let count: i64 = transaction.query_row("SELECT count(*) FROM download_inbox", [], |row| row.get(0))?;
            anyhow::ensure!(exists || count < MAX_INBOX_ITEMS as i64, "The inbox is full. Remove an item first.");
            transaction.execute("INSERT INTO download_inbox (url, added_at) VALUES (?1, ?2) ON CONFLICT(url) DO UPDATE SET added_at = excluded.added_at", rusqlite::params![url, added_at])?;
            transaction.commit()?;
            Ok(())
        })).await.context("Join inbox write")?
    }

    pub async fn remove_inbox(&self, value: String) -> Result<()> {
        let url = validate_inbox_url(&value)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute("DELETE FROM download_inbox WHERE url = ?1", [url])?;
                Ok(())
            })
        })
        .await
        .context("Join inbox removal")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inbox_validates_deduplicates_and_removes_only_saved_links() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-inbox-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert!(store.add_inbox("https://user:pass@example.com".into(), 1).await.is_err());
        assert!(store.add_inbox("file:///tmp/a".into(), 1).await.is_err());
        store.add_inbox("https://example.com/a".into(), 1).await.unwrap();
        store.add_inbox("https://example.com/b".into(), 2).await.unwrap();
        store.add_inbox("https://example.com/a".into(), 3).await.unwrap();
        assert_eq!(
            store.list_inbox().await.unwrap(),
            ["https://example.com/a", "https://example.com/b"]
        );
        store.remove_inbox("https://example.com/a".into()).await.unwrap();
        assert_eq!(store.list_inbox().await.unwrap(), ["https://example.com/b"]);
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

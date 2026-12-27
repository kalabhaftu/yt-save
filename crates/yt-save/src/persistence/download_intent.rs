use super::*;
use crate::model::{
    DownloadIntentRule, default_download_intent_rules, normalize_download_intent_rules,
};

impl Store {
    /// An absent setting uses the initial defaults. An empty list disables all host rules.
    pub async fn load_download_intent_rules(&self) -> Result<Vec<DownloadIntentRule>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let Some(value) = setting_value(connection, "download_intent_rules")? else {
                    return Ok(default_download_intent_rules());
                };
                let rules: Vec<DownloadIntentRule> =
                    serde_json::from_str(&value).context("decode website download rules")?;
                normalize_download_intent_rules(rules).map_err(anyhow::Error::msg)
            })
        })
        .await
        .context("join website download rule read")?
    }

    pub async fn set_download_intent_rules(
        &self,
        rules: Vec<DownloadIntentRule>,
        updated_at: i64,
    ) -> Result<()> {
        let rules = normalize_download_intent_rules(rules).map_err(anyhow::Error::msg)?;
        let value = serde_json::to_string(&rules).context("encode website download rules")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('download_intent_rules', ?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    rusqlite::params![value, updated_at],
                )?;
                Ok(())
            })
        })
        .await
        .context("join website download rule write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DownloadIntent;

    #[tokio::test]
    async fn website_rules_persist_and_can_be_cleared() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-intent-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(
            store.load_download_intent_rules().await.unwrap(),
            default_download_intent_rules()
        );
        let rules = vec![DownloadIntentRule {
            host: "Example.COM".into(),
            include_subdomains: true,
            intent: DownloadIntent::QueueOnly,
        }];
        store.set_download_intent_rules(rules, 2).await.unwrap();
        let saved = store.load_download_intent_rules().await.unwrap();
        assert_eq!(saved[0].host, "example.com");
        store.set_download_intent_rules(Vec::new(), 3).await.unwrap();
        assert!(store.load_download_intent_rules().await.unwrap().is_empty());
        store.set_download_intent_rules(saved, 1).await.unwrap();
        assert!(store.load_download_intent_rules().await.unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

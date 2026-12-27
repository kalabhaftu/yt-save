use super::*;
use crate::queue_rules::{QueueRule, validate_rules};

impl Store {
    pub async fn queue_rules_enabled(&self) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(setting_value(connection, "queue_rules_enabled")?.as_deref() == Some("true"))
            })
        })
        .await
        .context("join queue rules enabled read")?
    }

    pub async fn set_queue_rules_enabled(&self, enabled: bool, updated_at: i64) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            connection.execute(
                "INSERT INTO app_settings (key, value, updated_at) VALUES ('queue_rules_enabled', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                 WHERE app_settings.updated_at <= excluded.updated_at",
                rusqlite::params![enabled.to_string(), updated_at],
            )?;
            Ok(())
        })).await.context("join queue rules enabled write")?
    }
    pub async fn load_queue_rules(&self) -> Result<Vec<QueueRule>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let Some(json) = setting_value(connection, "queue_rules")? else {
                    return Ok(Vec::new());
                };
                let rules: Vec<QueueRule> =
                    serde_json::from_str(&json).context("decode queue rules")?;
                validate_rules(&rules).map_err(anyhow::Error::msg)?;
                Ok(rules)
            })
        })
        .await
        .context("join queue rules read")?
    }

    pub async fn set_queue_rules(&self, rules: Vec<QueueRule>, updated_at: i64) -> Result<()> {
        validate_rules(&rules).map_err(anyhow::Error::msg)?;
        let json = serde_json::to_string(&rules).context("encode queue rules")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            connection.execute(
                "INSERT INTO app_settings (key, value, updated_at) VALUES ('queue_rules', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                 WHERE app_settings.updated_at <= excluded.updated_at",
                rusqlite::params![json, updated_at],
            )?;
            Ok(())
        })).await.context("join queue rules write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queue_rules_persist_and_reject_invalid_or_stale_writes() {
        let dir = std::env::temp_dir().join(format!("yt-save-rules-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.sqlite")).unwrap();
        let rules = vec![QueueRule {
            name: "Site".into(),
            enabled: true,
            host: Some("example.com".into()),
            per_host_limit: Some(1),
            ..Default::default()
        }];
        assert!(store.load_queue_rules().await.unwrap().is_empty());
        store.set_queue_rules(rules.clone(), 20).await.unwrap();
        store.set_queue_rules(Vec::new(), 10).await.unwrap();
        assert_eq!(store.load_queue_rules().await.unwrap(), rules);
        assert!(store.set_queue_rules(vec![QueueRule::default()], 30).await.is_err());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

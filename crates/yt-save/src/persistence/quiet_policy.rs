use super::*;
use crate::quiet_policy::QuietPolicy;

impl Store {
    pub async fn load_quiet_policy(&self) -> Result<QuietPolicy> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "quiet_policy")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<QuietPolicy>(value).ok())
                    .filter(|policy| policy.is_valid())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join quiet policy read")?
    }

    pub async fn set_quiet_policy(&self, policy: QuietPolicy, updated_at: i64) -> Result<()> {
        anyhow::ensure!(policy.is_valid(), "invalid quiet policy");
        let value = serde_json::to_string(&policy).context("serialize quiet policy")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('quiet_policy', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join quiet policy write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quiet_policy_persists_and_ignores_stale_writes() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-quiet-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_quiet_policy().await.unwrap(), QuietPolicy::default());
        let policy = QuietPolicy::from_inputs(true, true, "22:00", "07:00").unwrap();
        store.set_quiet_policy(policy, 20).await.unwrap();
        store.set_quiet_policy(QuietPolicy::default(), 10).await.unwrap();
        drop(store);
        let reopened = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(reopened.load_quiet_policy().await.unwrap(), policy);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

use super::*;
use crate::network_policy::NetworkPolicy;

impl Store {
    pub async fn load_network_policy(&self) -> Result<NetworkPolicy> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "network_policy")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<NetworkPolicy>(value).ok())
                    .filter(|policy| policy.is_valid())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join network policy read")?
    }

    pub async fn set_network_policy(&self, policy: NetworkPolicy, updated_at: i64) -> Result<()> {
        anyhow::ensure!(policy.is_valid(), "invalid network policy");
        let value = serde_json::to_string(&policy).context("serialize network policy")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('network_policy', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join network policy write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn network_policy_persists_and_rejects_stale_writes() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_network_policy().await.unwrap(), NetworkPolicy::default());
        let policy = NetworkPolicy::from_inputs(true, "Home, Office").unwrap();
        store.set_network_policy(policy.clone(), 20).await.unwrap();
        store.set_network_policy(NetworkPolicy::default(), 10).await.unwrap();
        drop(store);
        let reopened = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(reopened.load_network_policy().await.unwrap(), policy);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

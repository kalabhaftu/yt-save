use super::*;
use crate::storage_profiles::{StorageProfile, validate_profiles};

impl Store {
    pub async fn load_storage_profiles(&self) -> Result<Vec<StorageProfile>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let Some(json) = setting_value(connection, "storage_profiles")? else {
                    return Ok(Vec::new());
                };
                let profiles: Vec<StorageProfile> =
                    serde_json::from_str(&json).context("decode storage profiles")?;
                validate_profiles(&profiles).map_err(anyhow::Error::msg)?;
                Ok(profiles)
            })
        })
        .await
        .context("join storage profiles read")?
    }

    pub async fn set_storage_profiles(
        &self,
        profiles: Vec<StorageProfile>,
        updated_at: i64,
    ) -> Result<()> {
        validate_profiles(&profiles).map_err(anyhow::Error::msg)?;
        let json = serde_json::to_string(&profiles).context("encode storage profiles")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            connection.execute(
                "INSERT INTO app_settings (key, value, updated_at) VALUES ('storage_profiles', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                 WHERE app_settings.updated_at <= excluded.updated_at",
                rusqlite::params![json, updated_at],
            )?;
            Ok(())
        })).await.context("join storage profiles write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_profiles::DisconnectedAction;

    #[tokio::test]
    async fn profiles_persist_and_reject_stale_writes() {
        let dir = std::env::temp_dir().join(format!("yt-save-storage-{}", uuid::Uuid::new_v4()));
        let store = Store::open(dir.join("state.sqlite")).unwrap();
        let profiles = vec![StorageProfile {
            name: "External".into(),
            root: dir.clone(),
            min_free_gib: 5,
            disconnected: DisconnectedAction::Hold,
        }];
        assert!(store.load_storage_profiles().await.unwrap().is_empty());
        store.set_storage_profiles(profiles.clone(), 20).await.unwrap();
        store.set_storage_profiles(Vec::new(), 10).await.unwrap();
        assert_eq!(store.load_storage_profiles().await.unwrap(), profiles);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

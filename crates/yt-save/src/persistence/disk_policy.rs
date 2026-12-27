use super::*;
use crate::disk_policy::DiskPolicy;

impl Store {
    pub async fn load_disk_policy(&self) -> Result<DiskPolicy> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "disk_policy")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<DiskPolicy>(value).ok())
                    .filter(|policy| policy.is_valid())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join disk policy read")?
    }

    pub async fn set_disk_policy(&self, policy: DiskPolicy, updated_at: i64) -> Result<()> {
        anyhow::ensure!(policy.is_valid(), "invalid disk policy");
        let value = serde_json::to_string(&policy).context("serialize disk policy")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('disk_policy', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join disk policy write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disk_policy_persists_and_older_writes_do_not_replace_it() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_disk_policy().await.unwrap(), DiskPolicy::default());
        let policy = DiskPolicy::from_gib(4).unwrap();
        store.set_disk_policy(policy, 20).await.unwrap();
        store.set_disk_policy(DiskPolicy::default(), 10).await.unwrap();
        drop(store);
        let reopened = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(reopened.load_disk_policy().await.unwrap(), policy);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

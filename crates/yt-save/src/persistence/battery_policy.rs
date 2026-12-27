use super::*;
use crate::battery_policy::BatteryPolicy;

impl Store {
    pub async fn load_battery_policy(&self) -> Result<BatteryPolicy> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "battery_policy")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<BatteryPolicy>(value).ok())
                    .filter(|policy| policy.is_valid())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join battery policy read")?
    }

    pub async fn set_battery_policy(&self, policy: BatteryPolicy, updated_at: i64) -> Result<()> {
        anyhow::ensure!(policy.is_valid(), "invalid battery policy");
        let value = serde_json::to_string(&policy).context("serialize battery policy")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('battery_policy', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join battery policy write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn battery_policy_persists_and_rejects_stale_writes() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_battery_policy().await.unwrap(), BatteryPolicy::default());
        let policy = BatteryPolicy::from_percent(20).unwrap();
        store.set_battery_policy(policy, 20).await.unwrap();
        store.set_battery_policy(BatteryPolicy::default(), 10).await.unwrap();
        drop(store);
        let reopened = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(reopened.load_battery_policy().await.unwrap(), policy);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

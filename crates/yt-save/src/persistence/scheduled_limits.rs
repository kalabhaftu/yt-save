use super::*;
use crate::scheduled_limits::ScheduledLimits;

impl Store {
    pub async fn load_scheduled_limits(&self) -> Result<ScheduledLimits> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "scheduled_limits")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<ScheduledLimits>(value).ok())
                    .filter(|limits| limits.is_valid())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join scheduled limits read")?
    }

    pub async fn set_scheduled_limits(
        &self,
        limits: ScheduledLimits,
        updated_at: i64,
    ) -> Result<()> {
        anyhow::ensure!(limits.is_valid(), "invalid scheduled limits");
        let value = serde_json::to_string(&limits).context("serialize scheduled limits")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('scheduled_limits', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join scheduled limits write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scheduled_limits_are_validated_and_persisted() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_scheduled_limits().await.unwrap(), ScheduledLimits::default());
        let limits = ScheduledLimits::from_inputs(true, "23:00", "06:30", 2, 1_000_000).unwrap();
        store.set_scheduled_limits(limits, 2).await.unwrap();
        store.set_scheduled_limits(ScheduledLimits::default(), 1).await.unwrap();
        assert_eq!(store.load_scheduled_limits().await.unwrap(), limits);
        let invalid: ScheduledLimits = serde_json::from_str(
            r#"{"window":{"enabled":true,"start_minute":10,"end_minute":20},"concurrency":0,"bytes_per_second":0}"#,
        ).unwrap();
        assert!(store.set_scheduled_limits(invalid, 3).await.is_err());
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

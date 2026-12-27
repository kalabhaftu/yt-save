use super::*;
use crate::bandwidth_profile::BandwidthSettings;

impl Store {
    /// Reconcile with the current speed control, which can also be changed by New Download.
    pub async fn load_bandwidth_settings(&self) -> Result<BandwidthSettings> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let settings = setting_value(connection, "bandwidth_profile")?
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<BandwidthSettings>(value).ok())
                    .filter(|settings| settings.is_valid())
                    .unwrap_or_default();
                let speed = crate::model::download_speed_limit_from_database(
                    setting_value(connection, "new_download_speed_limit_bytes_per_second")?
                        .as_deref(),
                );
                Ok(settings.reconcile_speed(speed))
            })
        })
        .await
        .context("join bandwidth settings read")?
    }

    /// Save the named profile and the queue's existing speed default atomically.
    pub async fn set_bandwidth_settings(
        &self,
        settings: BandwidthSettings,
        updated_at: i64,
    ) -> Result<()> {
        anyhow::ensure!(settings.is_valid(), "invalid custom bandwidth speed");
        let value = serde_json::to_string(&settings).context("serialize bandwidth settings")?;
        let speed = settings.bytes_per_second().to_string();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let newer: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM app_settings WHERE key IN
                     ('bandwidth_profile', 'new_download_speed_limit_bytes_per_second') AND updated_at > ?1)",
                    [updated_at], |row| row.get(0),
                )?;
                if !newer {
                    for (key, value) in [("bandwidth_profile", &value),
                        ("new_download_speed_limit_bytes_per_second", &speed)] {
                        transaction.execute(
                            "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                            rusqlite::params![key, value, updated_at],
                        )?;
                    }
                }
                transaction.commit()?;
                Ok(())
            })
        })
        .await
        .context("join bandwidth settings write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bandwidth_profile::BandwidthProfile;

    #[tokio::test]
    async fn profile_updates_queue_default_and_respects_later_speed_changes() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-bandwidth-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        let settings = BandwidthSettings {
            profile: BandwidthProfile::Background,
            custom_bytes_per_second: 2_000_000,
        };
        store.set_bandwidth_settings(settings, 10).await.unwrap();
        assert_eq!(store.load_bandwidth_settings().await.unwrap(), settings);
        assert_eq!(
            store.load_download_presets().await.unwrap().download_speed_limit_bytes_per_second,
            500_000
        );
        store.set_download_speed_limit(2_000_000, 20).await.unwrap();
        store.set_bandwidth_settings(settings, 15).await.unwrap();
        let recovered = store.load_bandwidth_settings().await.unwrap();
        assert_eq!(recovered.profile, BandwidthProfile::Custom);
        assert_eq!(recovered.bytes_per_second(), 2_000_000);
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

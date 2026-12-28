use super::*;

impl Store {
    pub async fn load_accessibility_preferences(&self) -> Result<(bool, bool)> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let high_contrast = setting_value(connection, "high_contrast")?;
                let reduced_motion = setting_value(connection, "reduced_motion")?;
                Ok((
                    high_contrast.as_deref() == Some("true"),
                    reduced_motion.as_deref() == Some("true"),
                ))
            })
        })
        .await
        .context("join accessibility preference read")?
    }

    pub async fn set_accessibility_preferences(
        &self,
        high_contrast: bool,
        reduced_motion: bool,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                for (key, value) in [("high_contrast", high_contrast), ("reduced_motion", reduced_motion)] {
                    transaction.execute(
                        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                         WHERE app_settings.updated_at <= excluded.updated_at",
                        rusqlite::params![key, if value { "true" } else { "false" }, updated_at],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
        })
        .await
        .context("join accessibility preference write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accessibility_preferences_persist_and_reject_older_writes() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-accessibility-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_accessibility_preferences().await.unwrap(), (false, false));
        store.set_accessibility_preferences(true, true, 20).await.unwrap();
        store.set_accessibility_preferences(false, false, 10).await.unwrap();
        assert_eq!(store.load_accessibility_preferences().await.unwrap(), (true, true));
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

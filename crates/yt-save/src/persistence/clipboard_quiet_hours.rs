use super::*;
use crate::queue_window::QueueWindow;

impl Store {
    pub async fn load_clipboard_quiet_hours(&self) -> Result<QueueWindow> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "clipboard_quiet_hours")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<QueueWindow>(value).ok())
                    .filter(|window| window.is_valid())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join clipboard quiet hours read")?
    }

    pub async fn set_clipboard_quiet_hours(
        &self,
        window: QueueWindow,
        updated_at: i64,
    ) -> Result<()> {
        anyhow::ensure!(window.is_valid(), "invalid clipboard quiet hours");
        let value = serde_json::to_string(&window).context("serialize clipboard quiet hours")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('clipboard_quiet_hours', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join clipboard quiet hours write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quiet_hours_persist_and_reject_stale_writes() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert!(!store.load_clipboard_quiet_hours().await.unwrap().enabled());
        let quiet = QueueWindow::from_inputs(true, "22:00", "07:00").unwrap();
        store.set_clipboard_quiet_hours(quiet, 20).await.unwrap();
        store.set_clipboard_quiet_hours(QueueWindow::default(), 10).await.unwrap();
        drop(store);
        let reopened = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(reopened.load_clipboard_quiet_hours().await.unwrap(), quiet);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

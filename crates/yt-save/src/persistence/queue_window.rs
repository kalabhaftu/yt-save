use super::*;
use crate::queue_window::QueueWindow;

impl Store {
    pub async fn load_queue_window(&self) -> Result<QueueWindow> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "queue_window")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<QueueWindow>(value).ok())
                    .filter(|window| window.is_valid())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join queue window read")?
    }

    pub async fn set_queue_window(&self, window: QueueWindow, updated_at: i64) -> Result<()> {
        anyhow::ensure!(window.is_valid(), "invalid queue window");
        let value = serde_json::to_string(&window).context("serialize queue window")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('queue_window', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join queue window write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queue_window_is_validated_and_persisted() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_queue_window().await.unwrap(), QueueWindow::default());
        let window = QueueWindow::from_inputs(true, "23:00", "06:30").unwrap();
        store.set_queue_window(window, 1).await.unwrap();
        assert_eq!(store.load_queue_window().await.unwrap(), window);
        let invalid: QueueWindow =
            serde_json::from_str(r#"{"enabled":true,"start_minute":1500,"end_minute":10}"#)
                .unwrap();
        assert!(store.set_queue_window(invalid, 2).await.is_err());
        assert_eq!(store.load_queue_window().await.unwrap(), window);
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

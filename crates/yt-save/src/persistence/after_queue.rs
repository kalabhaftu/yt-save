use super::*;
use crate::app::after_queue::AfterQueueActions;

impl Store {
    pub async fn load_after_queue_actions(&self) -> Result<AfterQueueActions> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "after_queue_actions")?;
                Ok(value
                    .as_deref()
                    .and_then(|value| serde_json::from_str(value).ok())
                    .unwrap_or_default())
            })
        })
        .await
        .context("join after-queue actions read")?
    }

    pub async fn set_after_queue_actions(
        &self,
        actions: AfterQueueActions,
        updated_at: i64,
    ) -> Result<()> {
        let value = serde_json::to_string(&actions).context("serialize after-queue actions")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('after_queue_actions', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join after-queue actions write")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::after_queue::CompletionSound;
    use crate::app::power_action::PowerAction;

    #[tokio::test]
    async fn after_queue_actions_persist_and_ignore_stale_writes() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(store.load_after_queue_actions().await.unwrap(), AfterQueueActions::default());
        let actions = AfterQueueActions {
            show_notification: true,
            open_destination: true,
            exit_application: true,
            sound: CompletionSound::SystemInformation,
            power_action: PowerAction::Sleep,
        };
        store.set_after_queue_actions(actions, 20).await.unwrap();
        store.set_after_queue_actions(AfterQueueActions::default(), 10).await.unwrap();
        drop(store);
        let reopened = Store::open(directory.join("state.sqlite")).unwrap();
        assert_eq!(reopened.load_after_queue_actions().await.unwrap(), actions);
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

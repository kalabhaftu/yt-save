use super::*;
use crate::workflow_policy::WorkflowPolicy;

impl Store {
    pub async fn load_workflow_policy(&self) -> Result<WorkflowPolicy> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let Some(value) = setting_value(connection, "workflow_policy")? else {
                    return Ok(WorkflowPolicy::default());
                };
                serde_json::from_str(&value).context("Decode workflow policy")
            })
        })
        .await
        .context("Join workflow policy read")?
    }

    pub async fn set_workflow_policy(&self, policy: WorkflowPolicy, updated_at: i64) -> Result<()> {
        let value = serde_json::to_string(&policy)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            connection.execute(
                "INSERT INTO app_settings (key, value, updated_at) VALUES ('workflow_policy', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                 WHERE app_settings.updated_at <= excluded.updated_at",
                rusqlite::params![value, updated_at],
            )?;
            Ok(())
        })).await.context("Join workflow policy write")?
    }
}

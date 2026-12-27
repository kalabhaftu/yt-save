//! Apply opt-in queue rules to playlist jobs before the queue transaction.
use super::*;

pub(super) async fn apply(
    store: &Store,
    records: &mut [DownloadRecord],
    organize: bool,
    group_by_site: bool,
    explicit_destination: bool,
) -> Result<()> {
    if !store.queue_rules_enabled().await? {
        return Ok(());
    }
    let rules = store.load_queue_rules().await?;
    if rules.is_empty() {
        return Ok(());
    }
    let mut updated = records.to_vec();
    let mut updated = tokio::task::spawn_blocking(move || -> Result<Vec<DownloadRecord>> {
        for record in &mut updated {
            // A selected entry is part of a playlist, but its own byte size is unknown.
            if let Some(root) =
                queue_rules::apply(&rules, record, Some(true), None, explicit_destination)?
            {
                let path = queue_rules::destination(&root, record, organize, group_by_site)?;
                record.download_directory = path.to_string_lossy().into_owned();
            }
        }
        Ok(updated)
    })
    .await
    .context("Join playlist rule destination check")??;
    records.swap_with_slice(&mut updated);
    Ok(())
}

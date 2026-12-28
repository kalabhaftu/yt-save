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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue_rules::QueueRule;

    #[tokio::test]
    async fn subscription_entries_receive_playlist_rules_and_preserve_explicit_schedules() {
        let directory =
            std::env::temp_dir().join(format!("yt-save-playlist-rules-{}", Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        store
            .set_queue_rules(
                vec![QueueRule {
                    name: "Playlist schedule".into(),
                    enabled: true,
                    host: Some("example.test".into()),
                    playlist: Some(true),
                    schedule_at: Some("23:59".into()),
                    per_host_limit: Some(2),
                    ..Default::default()
                }],
                1,
            )
            .await
            .unwrap();

        let mut records = vec![
            DownloadRecord::queued("one".into(), "https://example.test/one".into(), 1),
            DownloadRecord::queued("two".into(), "https://example.test/two".into(), 1),
            DownloadRecord::queued("other".into(), "https://other.test/three".into(), 1),
        ];
        records[1].scheduled_at = Some(123);
        records[1].status = "Waiting for schedule".into();
        apply(&store, &mut records, false, false, false).await.unwrap();
        assert_eq!(records[0].scheduled_at, None);
        store.set_queue_rules_enabled(true, 2).await.unwrap();
        apply(&store, &mut records, false, false, false).await.unwrap();
        assert_eq!(records[0].status, "Waiting for schedule");
        assert!(records[0].scheduled_at.is_some());
        assert_eq!(records[0].queue_rule_host_limit, Some(2));
        assert_eq!(records[1].scheduled_at, Some(123));
        assert_eq!(records[1].queue_rule_host_limit, Some(2));
        assert_eq!(records[2].scheduled_at, None);
        assert_eq!(records[2].queue_rule_host_limit, None);
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

//! Apply queue automation to analyzed jobs before they are persisted.
use super::*;
use crate::queue_rules::{QueueRule, RuleContext, evaluate};

pub(super) fn apply(
    rules: &[QueueRule],
    record: &mut DownloadRecord,
    is_playlist: Option<bool>,
    estimated_bytes: Option<u64>,
    explicit_destination: bool,
) -> Result<Option<PathBuf>> {
    let context = RuleContext {
        url: &record.url,
        mode: record.download_mode,
        is_playlist,
        estimated_bytes,
        explicit_destination,
        explicit_schedule: record.scheduled_at.is_some(),
    };
    let decision = evaluate(rules, &context, chrono::Local::now()).map_err(anyhow::Error::msg)?;
    if let Some(timestamp) = decision.scheduled_at {
        record.scheduled_at = Some(timestamp);
        record.status = "Waiting for schedule".to_owned();
    }
    record.queue_rule_host_limit = decision.per_host_limit;
    Ok(decision.destination)
}

pub(super) fn destination(
    root: &Path,
    record: &DownloadRecord,
    organize: bool,
    group_by_site: bool,
) -> Result<PathBuf> {
    let root = validate_download_directory(root)?;
    let directory = organized_download_directory(
        &root,
        record.download_mode,
        organize,
        group_by_site,
        &record.url,
    );
    ensure_organized_directory_exists(&directory)?;
    validate_download_directory(&directory)
}

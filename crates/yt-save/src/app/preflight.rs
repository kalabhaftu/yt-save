use super::*;
use crate::smart_preflight::{self, Severity};

pub(super) async fn summary(
    metadata: MediaMetadata,
    url: String,
    presets: DownloadPresets,
    directory: PathBuf,
    format: Option<String>,
    store: Store,
    dependencies: crate::dependencies::DependencyPaths,
) -> String {
    // The final filename can depend on post-processing and collision handling.
    let facts = smart_preflight::inspect_destination(directory, None).await;
    let readiness = dependencies.preflight().await;
    let duplicates = if metadata.is_playlist {
        0
    } else {
        let mut record = DownloadRecord::queued(Uuid::new_v4().to_string(), url, now());
        record.media_id = Some(metadata.id.clone());
        record.source = metadata.source.clone();
        record.download_mode = presets.mode;
        record.audio_format = presets.audio_format;
        record.audio_quality = presets.audio_quality;
        record.video_quality = presets.video_quality;
        record.video_codec = presets.video_codec;
        record.video_container = presets.video_container;
        record.video_fallback_policy = presets.video_fallback_policy;
        record.split_chapters = presets.split_chapters;
        record.embed_metadata = presets.embed_metadata;
        record.embed_subtitles = presets.embed_subtitles;
        record.range_start_seconds = presets.range_start_seconds;
        record.range_end_seconds = presets.range_end_seconds;
        record.selected_format_id = format.clone();
        match store.has_recorded_media_match(&record).await {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(error) => {
                warn!(%error, "preflight duplicate lookup");
                0
            }
        }
    };
    let assessment = smart_preflight::assess(
        &[metadata],
        presets,
        &readiness,
        &facts,
        duplicates,
        format.as_deref(),
    );
    let size = assessment
        .estimated_bytes
        .map_or_else(|| "unknown size".to_owned(), |n| format_bytes(Some(n)));
    let state = if assessment.can_queue() { "Ready for review" } else { "Attention needed" };
    let mut lines = vec![format!("{state} · {} item(s) · {size}", assessment.item_count)];
    lines.extend(assessment.findings.into_iter().map(|finding| {
        let label = if finding.severity == Severity::Blocker { "Action" } else { "Note" };
        format!("{label} · {}", finding.message)
    }));
    lines.join("\n")
}

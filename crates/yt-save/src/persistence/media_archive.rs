use super::*;

/// A matching queue item or a previously completed download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaDuplicate {
    pub download_id: String,
    pub status: String,
}

/// Extractor IDs are scoped to their extractor. Generic extractor IDs also
/// require a hostname because different hosts can use the same ID.
pub(super) fn media_identity(record: &DownloadRecord) -> Option<String> {
    let id = record.media_id.as_deref()?.trim();
    let source = record.source.trim().to_ascii_lowercase();
    if id.is_empty()
        || id.len() > 1024
        || id.chars().any(char::is_control)
        || source.is_empty()
        || source.len() > 256
        || source.chars().any(char::is_control)
        || source == "supported site"
    {
        return None;
    }
    let host = if source == "generic" { Some(normalized_host_key(&record.url)?) } else { None };
    serde_json::to_string(&(source, host, id)).ok()
}

fn media_variant(record: &DownloadRecord) -> String {
    if record.split_chapters && record.download_mode != DownloadMode::SubtitlesOnly {
        let mut unsplit = record.clone();
        unsplit.split_chapters = false;
        return serde_json::to_string(&(media_variant(&unsplit), "split_chapters"))
            .expect("serialize chapter variant");
    }
    let audio = (record.download_mode == DownloadMode::AudioOnly).then(|| {
        (record.audio_format.as_database_value(), record.audio_quality.as_database_value())
    });
    let video = matches!(record.download_mode, DownloadMode::Video | DownloadMode::VideoOnly)
        .then(|| record.video_quality.as_database_value());
    let subtitles = (record.download_mode == DownloadMode::SubtitlesOnly).then(|| {
        (
            record.subtitle_languages.as_str(),
            record.subtitle_format.as_database_value(),
            record.include_auto_subtitles,
        )
    });
    // Serialization of this tuple contains only strings, booleans and options.
    let base = (
        record.download_mode.as_database_value(),
        audio,
        video,
        record.selected_format_id.as_deref(),
        subtitles,
    );
    if record.embed_metadata {
        return serde_json::to_string(&(
            base,
            record.video_codec.as_database_value(),
            record.video_container.as_database_value(),
            record.range_start_seconds,
            record.range_end_seconds,
            true,
        ))
        .expect("serialize media variant");
    }
    if record.range_start_seconds.is_some() || record.range_end_seconds.is_some() {
        return serde_json::to_string(&(
            base,
            record.video_codec.as_database_value(),
            record.video_container.as_database_value(),
            record.range_start_seconds,
            record.range_end_seconds,
        ))
        .expect("serialize media variant");
    }
    if video.is_some()
        && (record.video_codec != VideoCodecPreference::Automatic
            || record.video_container != VideoContainer::Automatic)
    {
        serde_json::to_string(&(
            base,
            record.video_codec.as_database_value(),
            record.video_container.as_database_value(),
        ))
        .expect("serialize media variant")
    } else {
        serde_json::to_string(&base).expect("serialize media variant")
    }
}

impl Store {
    /// Check recorded identities without probing output paths, which may be on network drives.
    pub async fn has_recorded_media_match(&self, record: &DownloadRecord) -> Result<bool> {
        let Some(identity) = media_identity(record) else {
            return Ok(false);
        };
        let variant = media_variant(record);
        let record = record.clone();
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT id FROM downloads WHERE media_identity = ?1 AND id != ?2
                 AND status IN ('Queued', 'Waiting for retry', 'Waiting for schedule',
                                'Paused', 'Pausing', 'Analyzing', 'Downloading', 'Post-processing')",
            )?;
            let ids = statement.query_map(rusqlite::params![identity, record.id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for id in ids {
                if let Some(existing) = load_download_by_id(connection, &id)?
                    && media_variant(&existing) == variant
                { return Ok(true); }
            }
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM media_archive WHERE media_identity = ?1 AND variant = ?2)",
                rusqlite::params![identity, variant], |row| row.get(0),
            )?)
        })).await.context("join recorded media match")?
    }
    /// Find a matching active job or completed archive entry. Failed and
    /// canceled jobs do not suppress a new download.
    pub async fn find_duplicate_media(
        &self,
        record: &DownloadRecord,
    ) -> Result<Option<MediaDuplicate>> {
        let Some(identity) = media_identity(record) else { return Ok(None) };
        let variant = media_variant(record);
        let exclude_id = record.id.clone();
        let requires_chapters =
            record.split_chapters && record.download_mode != DownloadMode::SubtitlesOnly;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut statement = connection.prepare(
                    "SELECT id FROM downloads WHERE media_identity = ?1 AND id != ?2
                     AND status IN ('Queued', 'Waiting for retry', 'Waiting for schedule',
                                    'Paused', 'Pausing', 'Analyzing', 'Downloading', 'Post-processing')
                     ORDER BY created_at ASC",
                )?;
                let ids = statement.query_map(rusqlite::params![identity, exclude_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for id in ids {
                    if let Some(existing) = load_download_by_id(connection, &id)?
                        && media_variant(&existing) == variant
                    {
                        return Ok(Some(MediaDuplicate { download_id: id, status: existing.status }));
                    }
                }
                let archived: Option<(String, String, String)> = connection.query_row(
                    "SELECT download_id, output_path, chapter_paths FROM media_archive WHERE media_identity = ?1 AND variant = ?2",
                    rusqlite::params![identity, variant], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ).optional()?;
                Ok(archived.filter(|(id, path, chapters)| {
                    let chapters = serde_json::from_str::<Vec<String>>(chapters).unwrap_or_default();
                    id != &exclude_id && std::path::Path::new(path).is_file()
                        && (!requires_chapters
                            || (!chapters.is_empty() && chapters.iter().all(|path| std::path::Path::new(path).is_file())))
                }).map(|(download_id, _, _)| MediaDuplicate {
                    download_id, status: "Completed".to_owned(),
                }))
            })
        }).await.context("join media duplicate lookup")?
    }
}

pub(super) fn archive_completed_media(
    connection: &Connection,
    record: &DownloadRecord,
) -> Result<()> {
    if let Some(identity) = media_identity(record)
        && let Some(output_path) = record.output_path.as_deref()
        && !output_path.is_empty()
    {
        connection.execute(
            "INSERT INTO media_archive (media_identity, variant, download_id, output_path, completed_at, chapter_paths)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(media_identity, variant) DO UPDATE SET
                download_id = excluded.download_id, output_path = excluded.output_path,
                completed_at = excluded.completed_at, chapter_paths = excluded.chapter_paths",
            rusqlite::params![identity, media_variant(record), record.id, output_path, record.updated_at, serde_json::to_string(&record.chapter_paths)?],
        )?;
    }
    Ok(())
}

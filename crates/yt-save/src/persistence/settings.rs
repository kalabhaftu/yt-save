use super::*;

impl Store {
    /// Separate playlist folders are enabled for legacy settings.
    pub async fn load_separate_playlist_folder(&self) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(setting_value(connection, "separate_playlist_folder")?.as_deref()
                    != Some("false"))
            })
        })
        .await
        .context("join playlist folder preference read")?
    }

    pub async fn set_separate_playlist_folder(&self, enabled: bool, updated_at: i64) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('separate_playlist_folder', ?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    rusqlite::params![if enabled { "true" } else { "false" }, updated_at],
                )?;
                Ok(())
            })
        })
        .await
        .context("join playlist folder preference write")?
    }
    pub async fn load_startup_presentation(&self) -> Result<crate::startup::StartupPresentation> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "startup_presentation")?;
                Ok(value
                    .as_deref()
                    .and_then(crate::startup::StartupPresentation::from_label)
                    .unwrap_or_default())
            })
        })
        .await
        .context("join startup presentation read")?
    }

    pub async fn set_startup_presentation(
        &self,
        mode: crate::startup::StartupPresentation,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('startup_presentation', ?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    rusqlite::params![mode.label(), updated_at],
                )?;
                Ok(())
            })
        }).await.context("join startup presentation write")??;
        Ok(())
    }

    /// Duplicate suppression is opt-in for newly queued downloads.
    pub async fn load_skip_duplicate_media(&self) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(setting_value(connection, "skip_duplicate_media")?.as_deref() == Some("true"))
            })
        })
        .await
        .context("join duplicate preference read")?
    }

    pub async fn set_skip_duplicate_media(&self, enabled: bool, updated_at: i64) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('skip_duplicate_media', ?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    rusqlite::params![if enabled { "true" } else { "false" }, updated_at],
                )?;
                Ok(())
            })
        })
        .await
        .context("join duplicate preference write")?
    }
    /// Loads the validated user filename pattern, falling back to the app default for older or
    /// invalid settings.
    pub async fn load_filename_template(&self) -> Result<String> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let template = setting_value(connection, "filename_template")?;
                Ok(template
                    .as_deref()
                    .and_then(|value| normalize_filename_template(value).ok())
                    .unwrap_or_else(|| DEFAULT_FILENAME_TEMPLATE.to_owned()))
            })
        })
        .await
        .context("join filename template read")?
    }

    /// Saves a validated filename pattern for queue items created later.
    pub async fn set_filename_template(&self, value: String, updated_at: i64) -> Result<()> {
        let template = normalize_filename_template(&value).map_err(anyhow::Error::msg)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('filename_template', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": template, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join filename template write")??;
        Ok(())
    }

    /// Loads the media-type folder rule, enabled by default for new installations.
    pub async fn load_organize_media_folders(&self) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "organize_media_folders")?;
                Ok(!matches!(value.as_deref(), Some("false")))
            })
        })
        .await
        .context("join media organization preference read")?
    }

    /// Persists whether new audio and video jobs use separate `Music` and `Videos` folders.
    pub async fn set_organize_media_folders(&self, enabled: bool, updated_at: i64) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('organize_media_folders', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! {
                        ":value": if enabled { "true" } else { "false" },
                        ":updated": updated_at,
                    },
                )?;
                Ok(())
            })
        })
        .await
        .context("join media organization preference write")??;
        Ok(())
    }

    /// Loads whether new jobs are grouped under their normalized URL hostname.
    pub async fn load_group_downloads_by_site(&self) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "group_downloads_by_site")?;
                Ok(matches!(value.as_deref(), Some("true")))
            })
        })
        .await
        .context("join site folder preference read")?
    }

    /// Persists whether new jobs use their normalized URL hostname as a folder.
    pub async fn set_group_downloads_by_site(&self, enabled: bool, updated_at: i64) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('group_downloads_by_site', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! {
                        ":value": if enabled { "true" } else { "false" },
                        ":updated": updated_at,
                    },
                )?;
                Ok(())
            })
        })
        .await
        .context("join site folder preference write")??;
        Ok(())
    }

    /// Loads the saved destination, creating it from `fallback` for older installations.
    /// Queue rows created before destination snapshots existed are assigned this initial path.
    pub async fn get_or_initialize_download_directory(&self, fallback: String) -> Result<String> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT OR IGNORE INTO app_settings (key, value, updated_at)
                     VALUES ('download_directory', :fallback, :updated)",
                    named_params! { ":fallback": fallback, ":updated": chrono::Utc::now().timestamp() },
                )?;
                let configured: String = connection.query_row(
                    "SELECT value FROM app_settings WHERE key = 'download_directory'",
                    [],
                    |row| row.get(0),
                )?;
                Ok(configured)
            })
        })
        .await
        .context("join settings read")?
    }

    /// Assigns a stable destination to queue rows created before destination snapshots existed.
    pub async fn backfill_legacy_download_directories(&self, directory: String) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "UPDATE downloads SET download_directory = :directory
                     WHERE download_directory = ''",
                    named_params! { ":directory": directory },
                )?;
                Ok(())
            })
        })
        .await
        .context("join legacy queue migration")??;
        Ok(())
    }

    /// Changes only the default for future queue items; saved jobs keep their destination.
    pub async fn set_default_download_directory(
        &self,
        directory: String,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('download_directory', :directory, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! { ":directory": directory, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join settings write")??;
        Ok(())
    }

    /// Loads the New download form defaults, ignoring unknown persisted values independently.
    pub async fn load_download_presets(&self) -> Result<DownloadPresets> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mode = setting_value(connection, "new_download_mode")?;
                let audio_format = setting_value(connection, "new_download_audio_format")?;
                let audio_quality = setting_value(connection, "new_download_audio_quality")?;
                let video_quality = setting_value(connection, "new_download_video_quality")?;
                let speed_limit =
                    setting_value(connection, "new_download_speed_limit_bytes_per_second")?;
                let mut presets = DownloadPresets::from_database_values(
                    mode.as_deref(),
                    audio_format.as_deref(),
                    audio_quality.as_deref(),
                    video_quality.as_deref(),
                    speed_limit.as_deref(),
                );
                presets.priority = i32::from(
                    setting_value(connection, "new_download_priority")?.as_deref() == Some("1"),
                );
                presets.embed_thumbnail =
                    setting_value(connection, "new_download_embed_thumbnail")?.as_deref()
                        == Some("true");
                presets.embed_metadata = setting_value(connection, "new_download_embed_metadata")?
                    .as_deref()
                    == Some("true");
                presets.embed_subtitles =
                    setting_value(connection, "new_download_embed_subtitles")?.as_deref()
                        == Some("true");
                presets.split_chapters = setting_value(connection, "new_download_split_chapters")?
                    .as_deref()
                    == Some("true");
                presets.collision_policy = setting_value(connection, "download_collision_policy")?
                    .as_deref()
                    .and_then(FileCollisionPolicy::from_database_value)
                    .unwrap_or_default();
                presets.video_fallback_policy =
                    setting_value(connection, "new_download_video_fallback_policy")?
                        .as_deref()
                        .and_then(crate::model::VideoFallbackPolicy::from_database_value)
                        .unwrap_or_default();
                presets.video_codec = setting_value(connection, "new_download_video_codec")?
                    .as_deref()
                    .and_then(VideoCodecPreference::from_database_value)
                    .unwrap_or_default();
                presets.video_container =
                    setting_value(connection, "new_download_video_container")?
                        .as_deref()
                        .and_then(VideoContainer::from_database_value)
                        .unwrap_or_default();
                presets.range_start_seconds =
                    setting_value(connection, "new_download_range_start")?
                        .and_then(|value| value.parse::<f64>().ok());
                presets.range_end_seconds = setting_value(connection, "new_download_range_end")?
                    .and_then(|value| value.parse::<f64>().ok());
                if crate::model::validate_time_range(
                    presets.range_start_seconds,
                    presets.range_end_seconds,
                )
                .is_err()
                {
                    presets.range_start_seconds = None;
                    presets.range_end_seconds = None;
                }
                Ok(presets)
            })
        })
        .await
        .context("join preset read")?
    }

    #[cfg(test)]
    pub async fn load_collision_policy(&self) -> Result<FileCollisionPolicy> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(setting_value(connection, "download_collision_policy")?
                    .as_deref()
                    .and_then(FileCollisionPolicy::from_database_value)
                    .unwrap_or_default())
            })
        })
        .await
        .context("join collision policy read")?
    }

    #[cfg(test)]
    pub async fn set_collision_policy(
        &self,
        policy: FileCollisionPolicy,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('download_collision_policy', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": policy.as_database_value(), ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join collision policy write")?
    }

    /// Loads user-named New Download presets from one SQLite setting.
    pub async fn load_saved_download_presets(&self) -> Result<Vec<NamedDownloadPreset>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let value = setting_value(connection, "saved_download_presets")?;
                let Some(value) = value else {
                    return Ok(Vec::new());
                };
                let saved: Vec<NamedDownloadPreset> =
                    serde_json::from_str(&value).context("parse saved download presets")?;
                Ok(normalize_saved_presets(saved))
            })
        })
        .await
        .context("join saved preset read")?
    }

    /// Adds or replaces a named snapshot without touching the user's default form choices.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_named_download_preset(
        &self,
        name: String,
        presets: DownloadPresets,
        subtitle_languages: String,
        subtitle_format: SubtitleFormat,
        include_auto_subtitles: bool,
        download_directory: String,
        filename_template: String,
        organize_media_folders: bool,
        group_downloads_by_site: bool,
        updated_at: i64,
    ) -> Result<Vec<NamedDownloadPreset>> {
        let mut presets = presets;
        presets.priority = i32::from(presets.priority == 1);
        let name = normalize_saved_download_preset_name(&name)
            .ok_or_else(|| anyhow::anyhow!("Preset names must contain 1–40 visible characters."))?;
        let filename_template = normalize_filename_template(&filename_template)
            .map_err(anyhow::Error::msg)
            .context("validate preset output pattern")?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let mut saved = read_saved_presets(connection)?;
                if let Some(existing) =
                    saved.iter_mut().find(|preset| preset.name.eq_ignore_ascii_case(&name))
                {
                    existing.name = name;
                    existing.presets = presets;
                    existing.subtitle_languages = subtitle_languages;
                    existing.subtitle_format = subtitle_format;
                    existing.include_auto_subtitles = include_auto_subtitles;
                    existing.download_directory = download_directory;
                    existing.filename_template = filename_template;
                    existing.organize_media_folders = Some(organize_media_folders);
                    existing.group_downloads_by_site = Some(group_downloads_by_site);
                } else {
                    if saved.len() >= MAX_SAVED_DOWNLOAD_PRESETS {
                        anyhow::bail!("You can save up to {MAX_SAVED_DOWNLOAD_PRESETS} presets.");
                    }
                    saved.push(NamedDownloadPreset {
                        name,
                        presets,
                        subtitle_languages,
                        subtitle_format,
                        include_auto_subtitles,
                        download_directory,
                        filename_template,
                        organize_media_folders: Some(organize_media_folders),
                        group_downloads_by_site: Some(group_downloads_by_site),
                    });
                }
                let value = serde_json::to_string(&saved).context("serialize saved presets")?;
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('saved_download_presets', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                Ok(saved)
            })
        })
        .await
        .context("join saved preset write")?
    }

    /// Removes one user-named preset, leaving the active New Download defaults untouched.
    pub async fn delete_named_download_preset(
        &self,
        name: String,
        updated_at: i64,
    ) -> Result<Vec<NamedDownloadPreset>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let in_use: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM playlist_subscriptions WHERE download_preset_name = :name COLLATE NOCASE)",
                    named_params! { ":name": name },
                    |row| row.get(0),
                )?;
                anyhow::ensure!(!in_use, "This preset is used by a subscription. Change its download preset first.");
                let mut saved = read_saved_presets(&transaction)?;
                saved.retain(|preset| !preset.name.eq_ignore_ascii_case(&name));
                let value = serde_json::to_string(&saved).context("serialize saved presets")?;
                transaction.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('saved_download_presets', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! { ":value": value, ":updated": updated_at },
                )?;
                transaction.commit()?;
                Ok(saved)
            })
        })
        .await
        .context("join saved preset delete")?
    }

    /// Loads the persisted queue concurrency limit; invalid or missing values use one worker.
    pub async fn load_max_concurrent_downloads(&self) -> Result<usize> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let parsed = setting_value(connection, "max_concurrent_downloads")?
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|value| (1..=MAX_CONCURRENT_DOWNLOADS).contains(value));
                Ok(parsed.unwrap_or(DEFAULT_MAX_CONCURRENT_DOWNLOADS))
            })
        })
        .await
        .context("join concurrency setting read")?
    }

    /// Saves the bounded queue concurrency limit for subsequent dispatches.
    pub async fn set_max_concurrent_downloads(&self, limit: usize, updated_at: i64) -> Result<()> {
        let limit = limit.clamp(1, MAX_CONCURRENT_DOWNLOADS).to_string();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('max_concurrent_downloads', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! { ":value": limit, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join concurrency setting write")??;
        Ok(())
    }

    /// Loads the persisted per-host queue concurrency limit; invalid or missing values use one.
    pub async fn load_max_concurrent_per_host(&self) -> Result<usize> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let parsed = setting_value(connection, "max_concurrent_per_host")?
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|value| (1..=MAX_CONCURRENT_PER_HOST).contains(value));
                Ok(parsed.unwrap_or(DEFAULT_MAX_CONCURRENT_PER_HOST))
            })
        })
        .await
        .context("join per-host concurrency setting read")?
    }

    /// Saves the bounded per-host queue concurrency limit for subsequent dispatches.
    pub async fn set_max_concurrent_per_host(&self, limit: usize, updated_at: i64) -> Result<()> {
        let limit = limit.clamp(1, MAX_CONCURRENT_PER_HOST).to_string();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('max_concurrent_per_host', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! { ":value": limit, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join per-host concurrency setting write")??;
        Ok(())
    }

    /// Loads yt-dlp's per-download fragment worker count; invalid or missing values use one.
    pub async fn load_concurrent_fragments(&self) -> Result<usize> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let parsed = setting_value(connection, "concurrent_fragments")?
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|value| (1..=MAX_CONCURRENT_FRAGMENTS).contains(value));
                Ok(parsed.unwrap_or(DEFAULT_CONCURRENT_FRAGMENTS))
            })
        })
        .await
        .context("join fragment concurrency setting read")?
    }

    /// Saves yt-dlp's bounded per-download fragment worker count.
    pub async fn set_concurrent_fragments(&self, count: usize, updated_at: i64) -> Result<()> {
        let count = count.clamp(1, MAX_CONCURRENT_FRAGMENTS).to_string();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('concurrent_fragments', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! { ":value": count, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join fragment concurrency setting write")??;
        Ok(())
    }

    /// Loads the maximum number of automatic retries after the initial attempt.
    pub async fn load_auto_retry_attempts(&self) -> Result<usize> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let parsed = setting_value(connection, "auto_retry_attempts")?
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|value| *value <= MAX_AUTO_RETRY_ATTEMPTS);
                Ok(parsed.unwrap_or(DEFAULT_AUTO_RETRY_ATTEMPTS))
            })
        })
        .await
        .context("join automatic retry setting read")?
    }

    /// Saves a bounded automatic retry count, where zero disables automatic retries.
    pub async fn set_auto_retry_attempts(&self, count: usize, updated_at: i64) -> Result<usize> {
        let count = count.min(MAX_AUTO_RETRY_ATTEMPTS);
        let count_text = count.to_string();
        let store = self.clone();
        let canceled_waits = tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('auto_retry_attempts', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! { ":value": count_text, ":updated": updated_at },
                )?;
                let canceled_waits = transaction.execute(
                    "UPDATE downloads
                     SET status = 'Failed', next_retry_at = NULL,
                         error = CASE
                             WHEN error IS NULL OR trim(error) = '' THEN
                                 'Automatic retry canceled because the retry limit was lowered.'
                             ELSE error || ' Automatic retry canceled because the retry limit was lowered.'
                         END,
                         updated_at = :updated
                     WHERE status = 'Waiting for retry'
                       AND retry_attempts > :max_attempts",
                    named_params! {
                        ":updated": updated_at,
                        ":max_attempts": i64::try_from(count).unwrap_or(i64::MAX),
                    },
                )?;
                transaction.commit()?;
                Ok(canceled_waits)
            })
        })
        .await
        .context("join automatic retry setting write")??;
        Ok(canceled_waits)
    }

    /// Promotes retry waits whose persisted deadlines have elapsed.
    pub async fn promote_due_retries(&self, timestamp: i64) -> Result<usize> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let changed = connection.execute(
                    "UPDATE downloads
                     SET status = 'Queued', next_retry_at = NULL, updated_at = :now
                     WHERE status = 'Waiting for retry'
                       AND (next_retry_at IS NULL OR next_retry_at <= :now)",
                    named_params! { ":now": timestamp },
                )?;
                Ok(changed)
            })
        })
        .await
        .context("join due retry update")?
    }

    /// Returns the earliest retry deadline for dispatcher timer scheduling.
    pub async fn next_retry_at(&self) -> Result<Option<i64>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection
                    .query_row(
                        "SELECT min(next_retry_at) FROM downloads
                         WHERE status = 'Waiting for retry' AND next_retry_at IS NOT NULL",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(Into::into)
            })
        })
        .await
        .context("join next retry deadline read")?
    }

    /// Promotes scheduled jobs whose one-time run time has arrived.
    /// Paused jobs are left alone so their schedule remains available on resume.
    pub async fn promote_due_scheduled_downloads(&self, timestamp: i64) -> Result<usize> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let promoted = connection.execute(
                    "UPDATE downloads
                     SET status = 'Queued', scheduled_at = NULL, updated_at = :now
                     WHERE status = 'Waiting for schedule'
                       AND scheduled_at IS NOT NULL
                       AND scheduled_at <= :now",
                    named_params! { ":now": timestamp },
                )?;
                Ok(promoted)
            })
        })
        .await
        .context("join due scheduled download update")?
    }

    /// Returns the next active scheduled-job deadline for dispatcher timer scheduling.
    pub async fn next_scheduled_at(&self) -> Result<Option<i64>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection
                    .query_row(
                        "SELECT min(scheduled_at) FROM downloads
                         WHERE status = 'Waiting for schedule' AND scheduled_at IS NOT NULL",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(Into::into)
            })
        })
        .await
        .context("join next scheduled download read")?
    }

    /// Saves a retryable failure only while its worker still owns an active queue item.
    pub async fn schedule_automatic_retry(
        &self,
        record: DownloadRecord,
        retry_at: i64,
    ) -> Result<Option<usize>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let configured_attempts = setting_value(&transaction, "auto_retry_attempts")?
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|value| *value <= MAX_AUTO_RETRY_ATTEMPTS)
                    .unwrap_or(DEFAULT_AUTO_RETRY_ATTEMPTS);
                let affected = transaction.execute(
                    "UPDATE downloads
                     SET title = :title, source = :source, status = 'Waiting for retry',
                         progress = :progress, downloaded_bytes = :downloaded,
                         total_bytes = :total, speed_bytes_per_second = NULL,
                         eta_seconds = NULL, output_path = :output, error = :error,
                         retry_attempts = retry_attempts + 1,
                         next_retry_at = :retry_at,
                         queue_rank = coalesce((
                             SELECT max(queue_rank) FROM downloads AS existing
                             WHERE existing.priority = downloads.priority
                               AND existing.id <> downloads.id
                         ), 0) + 1024,
                         updated_at = :updated
                     WHERE id = :id
                       AND status IN ('Analyzing', 'Downloading', 'Post-processing')
                       AND retry_attempts < :max_attempts",
                    named_params! {
                        ":id": record.id,
                        ":title": record.title,
                        ":source": record.source,
                        ":progress": record.progress,
                        ":downloaded": sqlite_integer(record.downloaded_bytes, "downloaded_bytes")?,
                        ":total": sqlite_integer(record.total_bytes, "total_bytes")?,
                        ":output": record.output_path,
                        ":error": record.error,
                        ":retry_at": retry_at,
                        ":updated": record.updated_at,
                        ":max_attempts": i64::try_from(configured_attempts).unwrap_or(i64::MAX),
                    },
                )?;
                transaction.commit()?;
                Ok((affected == 1).then_some(configured_attempts))
            })
        })
        .await
        .context("join automatic retry write")?
    }

    /// Clipboard monitoring is off unless the user previously enabled it explicitly.
    pub async fn load_clipboard_monitoring_enabled(&self) -> Result<bool> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(setting_value(connection, "clipboard_monitoring_enabled")?.as_deref()
                    == Some("true"))
            })
        })
        .await
        .context("join clipboard preference read")?
    }

    pub async fn set_clipboard_monitoring_enabled(
        &self,
        enabled: bool,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('clipboard_monitoring_enabled', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! {
                        ":value": if enabled { "true" } else { "false" },
                        ":updated": updated_at,
                    },
                )?;
                Ok(())
            })
        })
        .await
        .context("join clipboard preference write")??;
        Ok(())
    }

    /// Tray behavior is opt-in; an unset or invalid preference keeps normal window behavior.
    pub async fn load_app_update_channel(&self) -> Result<AppUpdateChannel> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(AppUpdateChannel::from_database_value(
                    setting_value(connection, "app_update_channel")?.as_deref(),
                ))
            })
        })
        .await
        .context("join application update channel read")?
    }

    pub async fn set_app_update_channel(
        &self,
        channel: AppUpdateChannel,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('app_update_channel', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! {
                        ":value": channel.database_value(),
                        ":updated": updated_at,
                    },
                )?;
                Ok(())
            })
        })
        .await
        .context("join application update channel write")??;
        Ok(())
    }

    /// Tray behavior is opt-in; an unset or invalid preference keeps normal window behavior.
    pub async fn load_tray_preferences(&self) -> Result<TrayPreferences> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                Ok(TrayPreferences {
                    close_to_tray: setting_value(connection, "close_to_tray_enabled")?.as_deref()
                        == Some("true"),
                    minimize_to_tray: setting_value(connection, "minimize_to_tray_enabled")?
                        .as_deref()
                        == Some("true"),
                })
            })
        })
        .await
        .context("join tray preference read")?
    }

    pub async fn set_tray_preferences(
        &self,
        preferences: TrayPreferences,
        updated_at: i64,
    ) -> Result<()> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES
                        ('close_to_tray_enabled', :close, :updated),
                        ('minimize_to_tray_enabled', :minimize, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at",
                    named_params! {
                        ":close": if preferences.close_to_tray { "true" } else { "false" },
                        ":minimize": if preferences.minimize_to_tray { "true" } else { "false" },
                        ":updated": updated_at,
                    },
                )?;
                Ok(())
            })
        })
        .await
        .context("join tray preference write")??;
        Ok(())
    }

    /// Updates defaults without letting an older form snapshot replace a newer speed cap.
    pub async fn set_download_presets(
        &self,
        presets: DownloadPresets,
        updated_at: i64,
    ) -> Result<()> {
        crate::model::validate_time_range(presets.range_start_seconds, presets.range_end_seconds)
            .map_err(anyhow::Error::msg)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                let [
                    (_, mode),
                    (_, audio_format),
                    (_, audio_quality),
                    (_, video_quality),
                    (_, speed_limit),
                ] = presets.database_values();
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES
                        ('new_download_mode', :mode, :updated),
                        ('new_download_audio_format', :audio_format, :updated),
                        ('new_download_audio_quality', :audio_quality, :updated),
                        ('new_download_video_quality', :video_quality, :updated),
                        ('new_download_speed_limit_bytes_per_second', :speed_limit, :updated),
                        ('download_collision_policy', :collision_policy, :updated),
                        ('new_download_video_codec', :video_codec, :updated),
                        ('new_download_video_fallback_policy', :video_fallback_policy, :updated),
                        ('new_download_video_container', :video_container, :updated),
                        ('new_download_range_start', :range_start, :updated),
                        ('new_download_range_end', :range_end, :updated),
                        ('new_download_embed_subtitles', :embed_subtitles, :updated),
                        ('new_download_embed_metadata', :embed_metadata, :updated),
                        ('new_download_embed_thumbnail', :embed_thumbnail, :updated),
                        ('new_download_priority', :priority, :updated),
                        ('new_download_split_chapters', :split_chapters, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! {
                        ":mode": mode,
                        ":audio_format": audio_format,
                        ":audio_quality": audio_quality,
                        ":video_quality": video_quality,
                        ":speed_limit": speed_limit,
                        ":collision_policy": presets.collision_policy.as_database_value(),
                        ":video_codec": presets.video_codec.as_database_value(),
                        ":video_fallback_policy": presets.video_fallback_policy.as_database_value(),
                        ":video_container": presets.video_container.as_database_value(),
                        ":range_start": presets.range_start_seconds.map(|value| value.to_string()).unwrap_or_default(),
                        ":range_end": presets.range_end_seconds.map(|value| value.to_string()).unwrap_or_default(),
                        ":embed_metadata": presets.embed_metadata.to_string(),
                        ":embed_thumbnail": presets.embed_thumbnail.to_string(),
                        ":priority": i32::from(presets.priority == 1).to_string(),
                        ":embed_subtitles": presets.embed_subtitles.to_string(),
                        ":split_chapters": presets.split_chapters.to_string(),
                        ":updated": updated_at,
                    },
                )?;
                Ok(())
            })
        })
        .await
        .context("join preset write")??;
        Ok(())
    }

    /// Saves the selected download-rate cap for future queue items.
    #[cfg(test)]
    pub async fn set_download_speed_limit(
        &self,
        bytes_per_second: u64,
        updated_at: i64,
    ) -> Result<()> {
        let bytes_per_second = normalize_download_speed_limit(bytes_per_second).to_string();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection(|connection| {
                connection.execute(
                    "INSERT INTO app_settings (key, value, updated_at)
                     VALUES ('new_download_speed_limit_bytes_per_second', :value, :updated)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value, updated_at = excluded.updated_at
                     WHERE app_settings.updated_at <= excluded.updated_at",
                    named_params! { ":value": bytes_per_second, ":updated": updated_at },
                )?;
                Ok(())
            })
        })
        .await
        .context("join download speed-limit setting write")??;
        Ok(())
    }
}

pub(super) fn read_saved_presets(
    connection: &rusqlite::Connection,
) -> Result<Vec<NamedDownloadPreset>> {
    let value = setting_value(connection, "saved_download_presets")?;
    match value {
        Some(value) => {
            let saved: Vec<NamedDownloadPreset> =
                serde_json::from_str(&value).context("parse saved download presets")?;
            Ok(normalize_saved_presets(saved))
        }
        None => Ok(Vec::new()),
    }
}

fn normalize_saved_presets(saved: Vec<NamedDownloadPreset>) -> Vec<NamedDownloadPreset> {
    let mut normalized = Vec::new();
    let mut names = HashSet::new();
    for mut preset in saved {
        let Some(name) = normalize_saved_download_preset_name(&preset.name) else {
            continue;
        };
        if !names.insert(name.to_lowercase()) {
            continue;
        }
        preset.name = name;
        preset.presets.priority = i32::from(preset.presets.priority == 1);
        preset.filename_template = normalize_filename_template(&preset.filename_template)
            .unwrap_or_else(|_| DEFAULT_FILENAME_TEMPLATE.to_owned());
        preset.presets.download_speed_limit_bytes_per_second =
            normalize_download_speed_limit(preset.presets.download_speed_limit_bytes_per_second);
        normalized.push(preset);
        if normalized.len() == MAX_SAVED_DOWNLOAD_PRESETS {
            break;
        }
    }
    normalized
}

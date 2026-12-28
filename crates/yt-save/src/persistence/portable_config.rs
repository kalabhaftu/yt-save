use super::*;
use serde::{Deserialize, Serialize};

const FORMAT_VERSION: u32 = 1;
const MAX_CONFIG_BYTES: usize = 64 * 1024;

/// A portable subset of preferences. No filesystem paths, credentials or Windows
/// network profile names are included. Network policies stay on the local machine.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortableConfiguration {
    version: u32,
    downloads: DownloadPresets,
    #[serde(default)]
    workflow_policy: crate::workflow_policy::WorkflowPolicy,
    #[serde(default = "crate::model::default_download_intent_rules")]
    download_intent_rules: Vec<crate::model::DownloadIntentRule>,
    organize_media_folders: bool,
    group_downloads_by_site: bool,
    skip_duplicate_media: bool,
    max_concurrent_downloads: usize,
    #[serde(default)]
    queue_window: crate::queue_window::QueueWindow,
    #[serde(default)]
    scheduled_limits: crate::scheduled_limits::ScheduledLimits,
    #[serde(default)]
    disk_policy: crate::disk_policy::DiskPolicy,
    #[serde(default = "default_subtitle_languages")]
    subtitle_languages: String,
    #[serde(default)]
    subtitle_format: SubtitleFormat,
    #[serde(default)]
    include_auto_subtitles: bool,
    max_concurrent_per_host: usize,
    concurrent_fragments: usize,
    auto_retry_attempts: usize,
    close_to_tray: bool,
    minimize_to_tray: bool,
    preview_updates: bool,
}

fn default_subtitle_languages() -> String {
    "en".to_owned()
}

impl PortableConfiguration {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.version == FORMAT_VERSION,
            "unsupported portable configuration version"
        );
        anyhow::ensure!(
            (1..=MAX_CONCURRENT_DOWNLOADS).contains(&self.max_concurrent_downloads),
            "invalid download concurrency"
        );
        crate::model::normalize_download_intent_rules(self.download_intent_rules.clone())
            .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(self.queue_window.is_valid(), "invalid queue window");
        anyhow::ensure!(self.scheduled_limits.is_valid(), "invalid scheduled limits");
        anyhow::ensure!(self.disk_policy.is_valid(), "invalid disk policy");
        anyhow::ensure!(
            crate::model::normalize_subtitle_languages(&self.subtitle_languages).is_some(),
            "invalid subtitle languages"
        );
        anyhow::ensure!(
            (1..=MAX_CONCURRENT_PER_HOST).contains(&self.max_concurrent_per_host),
            "invalid host concurrency"
        );
        anyhow::ensure!(
            (1..=MAX_CONCURRENT_FRAGMENTS).contains(&self.concurrent_fragments),
            "invalid fragment concurrency"
        );
        anyhow::ensure!(self.auto_retry_attempts <= MAX_AUTO_RETRY_ATTEMPTS, "invalid retry count");
        crate::model::validate_time_range(
            self.downloads.range_start_seconds,
            self.downloads.range_end_seconds,
        )
        .map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            self.downloads.download_speed_limit_bytes_per_second
                == normalize_download_speed_limit(
                    self.downloads.download_speed_limit_bytes_per_second
                ),
            "invalid download speed limit"
        );
        Ok(())
    }
}

impl Store {
    /// Validate a portable configuration without changing any local settings.
    pub fn validate_portable_configuration(json: &str) -> Result<()> {
        Self::parse_portable_configuration(json).map(|_| ())
    }

    fn parse_portable_configuration(json: &str) -> Result<PortableConfiguration> {
        anyhow::ensure!(json.len() <= MAX_CONFIG_BYTES, "portable configuration is too large");
        let config: PortableConfiguration =
            serde_json::from_str(json).context("parse portable configuration")?;
        config.validate()?;
        Ok(config)
    }

    /// Serialize portable settings only. Named presets, destinations, clipboard
    /// consent, subscriptions, history, authentication and network policies stay on this machine.
    pub async fn export_portable_configuration(&self) -> Result<String> {
        let tray = self.load_tray_preferences().await?;
        let (subtitle_languages, subtitle_format, include_auto_subtitles) =
            self.load_subtitle_preferences().await?;
        let config = PortableConfiguration {
            version: FORMAT_VERSION,
            downloads: self.load_download_presets().await?,
            workflow_policy: self.load_workflow_policy().await?,
            download_intent_rules: self.load_download_intent_rules().await?,
            organize_media_folders: self.load_organize_media_folders().await?,
            group_downloads_by_site: self.load_group_downloads_by_site().await?,
            skip_duplicate_media: self.load_skip_duplicate_media().await?,
            max_concurrent_downloads: self.load_max_concurrent_downloads().await?,
            queue_window: self.load_queue_window().await?,
            scheduled_limits: self.load_scheduled_limits().await?,
            disk_policy: self.load_disk_policy().await?,
            subtitle_languages,
            subtitle_format,
            include_auto_subtitles,
            max_concurrent_per_host: self.load_max_concurrent_per_host().await?,
            concurrent_fragments: self.load_concurrent_fragments().await?,
            auto_retry_attempts: self.load_auto_retry_attempts().await?,
            close_to_tray: tray.close_to_tray,
            minimize_to_tray: tray.minimize_to_tray,
            preview_updates: self.load_app_update_channel().await? == AppUpdateChannel::Preview,
        };
        config.validate()?;
        serde_json::to_string_pretty(&config).context("serialize portable configuration")
    }

    /// Validate before writing and replace the portable settings in one transaction.
    /// Existing jobs and machine-specific preferences are left unchanged.
    pub async fn import_portable_configuration(&self, json: &str, updated_at: i64) -> Result<()> {
        let config = Self::parse_portable_configuration(json)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            store.with_connection_mut(|connection| {
                let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let downloads = config.downloads;
                let queue_window = serde_json::to_string(&config.queue_window)
                    .context("serialize imported queue window")?;
                let scheduled_limits = serde_json::to_string(&config.scheduled_limits)
                    .context("serialize imported scheduled limits")?;
                let disk_policy = serde_json::to_string(&config.disk_policy)
                    .context("serialize imported disk policy")?;
                let mut values = downloads.database_values().into_iter().collect::<Vec<_>>();
                values.push(("workflow_policy", serde_json::to_string(&config.workflow_policy)?));
                let rules = crate::model::normalize_download_intent_rules(config.download_intent_rules)
                    .map_err(anyhow::Error::msg)?;
                values.push(("download_intent_rules", serde_json::to_string(&rules)?));
                values.extend([
                    ("download_collision_policy", downloads.collision_policy.as_database_value().to_owned()),
                    ("new_download_video_codec", downloads.video_codec.as_database_value().to_owned()),
                    ("new_download_video_container", downloads.video_container.as_database_value().to_owned()),
                    ("new_download_video_fallback_policy", downloads.video_fallback_policy.as_database_value().to_owned()),
                    ("new_download_range_start", downloads.range_start_seconds.map(|v| v.to_string()).unwrap_or_default()),
                    ("new_download_range_end", downloads.range_end_seconds.map(|v| v.to_string()).unwrap_or_default()),
                    ("new_download_embed_metadata", downloads.embed_metadata.to_string()),
                    ("new_download_embed_thumbnail", downloads.embed_thumbnail.to_string()),
                    ("new_download_embed_subtitles", downloads.embed_subtitles.to_string()),
                    ("new_download_split_chapters", downloads.split_chapters.to_string()),
                    ("organize_media_folders", config.organize_media_folders.to_string()),
                    ("group_downloads_by_site", config.group_downloads_by_site.to_string()),
                    ("skip_duplicate_media", config.skip_duplicate_media.to_string()),
                    ("max_concurrent_downloads", config.max_concurrent_downloads.to_string()),
                    ("queue_window", queue_window),
                    ("scheduled_limits", scheduled_limits),
                    ("disk_policy", disk_policy),
                    ("new_download_subtitle_languages", config.subtitle_languages),
                    ("new_download_subtitle_format", config.subtitle_format.as_database_value().to_owned()),
                    ("new_download_auto_subtitles", config.include_auto_subtitles.to_string()),
                    ("max_concurrent_per_host", config.max_concurrent_per_host.to_string()),
                    ("concurrent_fragments", config.concurrent_fragments.to_string()),
                    ("auto_retry_attempts", config.auto_retry_attempts.to_string()),
                    ("close_to_tray_enabled", config.close_to_tray.to_string()),
                    ("minimize_to_tray_enabled", config.minimize_to_tray.to_string()),
                    ("app_update_channel", if config.preview_updates { "preview" } else { "stable" }.to_owned()),
                ]);
                for (key, value) in values {
                    transaction.execute(
                        "INSERT INTO app_settings (key, value, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                        rusqlite::params![key, value, updated_at],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
        }).await.context("join portable configuration import")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn portable_configuration_transfers_preferences_without_machine_data() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let source = Store::open(directory.join("source.sqlite")).unwrap();
        let target = Store::open(directory.join("target.sqlite")).unwrap();
        source.set_max_concurrent_downloads(5, 1).await.unwrap();
        source.set_group_downloads_by_site(true, 1).await.unwrap();
        source
            .set_disk_policy(crate::disk_policy::DiskPolicy::from_gib(5).unwrap(), 1)
            .await
            .unwrap();
        source.set_default_download_directory("C:/Private/source".into(), 1).await.unwrap();
        target.set_default_download_directory("C:/Private/target".into(), 1).await.unwrap();
        source.set_clipboard_monitoring_enabled(true, 1).await.unwrap();
        let workflow = crate::workflow_policy::WorkflowPolicy {
            probe_media: false,
            local_sha256: true,
            notify: false,
        };
        source.set_workflow_policy(workflow, 1).await.unwrap();
        let json = source.export_portable_configuration().await.unwrap();
        assert!(!json.contains("Private"));
        assert!(!json.contains("clipboard"));
        target.import_portable_configuration(&json, 2).await.unwrap();
        assert_eq!(target.load_max_concurrent_downloads().await.unwrap(), 5);
        assert!(target.load_group_downloads_by_site().await.unwrap());
        assert_eq!(target.load_disk_policy().await.unwrap().min_free_gib(), 5);
        assert_eq!(target.load_workflow_policy().await.unwrap(), workflow);
        assert!(!target.load_clipboard_monitoring_enabled().await.unwrap());
        assert_eq!(
            target.get_or_initialize_download_directory("fallback".into()).await.unwrap(),
            "C:/Private/target"
        );
        drop(source);
        drop(target);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn invalid_portable_configuration_does_not_change_settings() {
        let directory = std::env::temp_dir().join(format!("yt-save-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(directory.join("state.sqlite")).unwrap();
        store.set_max_concurrent_downloads(3, 1).await.unwrap();
        let mut config: serde_json::Value =
            serde_json::from_str(&store.export_portable_configuration().await.unwrap()).unwrap();
        config["disk_policy"]["min_free_gib"] = 10241.into();
        assert!(store.import_portable_configuration(&config.to_string(), 2).await.is_err());
        assert_eq!(store.load_disk_policy().await.unwrap().min_free_gib(), 0);
        config["disk_policy"]["min_free_gib"] = 0.into();
        config["max_concurrent_downloads"] = 100.into();
        assert!(store.import_portable_configuration(&config.to_string(), 2).await.is_err());
        assert_eq!(store.load_max_concurrent_downloads().await.unwrap(), 3);
        config["max_concurrent_downloads"] = 4.into();
        config["workflow_policy"]["probe_media"] = "invalid".into();
        assert!(store.import_portable_configuration(&config.to_string(), 2).await.is_err());
        assert_eq!(
            store.load_workflow_policy().await.unwrap(),
            crate::workflow_policy::WorkflowPolicy::default()
        );
        config.as_object_mut().unwrap().remove("workflow_policy");
        // Older exports without a workflow policy use the standard behavior.
        assert!(Store::validate_portable_configuration(&config.to_string()).is_ok());
        config["unexpected"] = true.into();
        assert!(store.import_portable_configuration(&config.to_string(), 2).await.is_err());
        assert_eq!(store.load_max_concurrent_downloads().await.unwrap(), 3);
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

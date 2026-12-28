use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{ExitStatus, Output, Stdio},
    sync::{
        Arc, Mutex, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
    sync::{Mutex as AsyncMutex, OwnedMutexGuard, RwLock as AsyncRwLock, watch},
};
use tracing::{debug, warn};

use crate::{
    cookie_auth::{CookieLease, CookieStore},
    dependencies::DependencyPaths,
    model::{
        AudioFormat, AudioQuality, DEFAULT_FILENAME_TEMPLATE, DownloadMode, FileCollisionPolicy,
        MediaMetadata, SubtitleFormat, VideoCodecPreference, VideoContainer, VideoQuality,
        VideoQualityPlan, download_speed_limit_argument, is_safe_format_id,
        normalize_download_speed_limit, normalize_subtitle_languages, time_range_seconds,
        validate_time_range, yt_dlp_output_template, yt_dlp_output_template_with_number,
    },
    smart_retry::{self, FailureKind},
};

const PROGRESS_PREFIX: &str = "__YT_SAVE_PROGRESS__";
const OUTPUT_PREFIX: &str = "__YT_SAVE_OUTPUT__";
const FORMAT_PREFIX: &str = "__YT_SAVE_FORMAT__";
const SUBTITLE_OUTPUT_PREFIX: &str = "__YT_SAVE_SUBTITLE_OUTPUT__";
const METADATA_OUTPUT_PREFIX: &str = "__YT_SAVE_METADATA_OUTPUT__";
const THUMBNAIL_OUTPUT_PREFIX: &str = "__YT_SAVE_THUMBNAIL_OUTPUT__";
const CHAPTER_OUTPUT_PREFIX: &str = "__YT_SAVE_CHAPTER_OUTPUT__";
#[cfg(test)]
const OUTPUT_TEMPLATE: &str = "%(playlist_title|.)s/%(title)s [%(id)s].%(ext)s";
const MAX_METADATA_SIDECAR_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const PLAYLIST_PAGE_SIZE: usize = 50;

#[derive(Debug)]
struct EngineFailure {
    kind: FailureKind,
    retry_after: Option<u64>,
    message: String,
}

impl std::fmt::Display for EngineFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for EngineFailure {}

pub(crate) fn engine_failure_kind(error: &anyhow::Error) -> FailureKind {
    for cause in error.chain() {
        if let Some(failure) = cause.downcast_ref::<EngineFailure>() {
            return failure.kind;
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::StorageFull
        {
            return FailureKind::DiskFull;
        }
    }
    // Some failures originate in filesystem or dependency checks outside yt-dlp.
    smart_retry::classify(&error.to_string())
}

pub(crate) fn engine_retry_after(error: &anyhow::Error) -> Option<u64> {
    error.chain().find_map(|cause| {
        cause.downcast_ref::<EngineFailure>().and_then(|failure| failure.retry_after)
    })
}

#[cfg(test)]
pub(crate) fn is_retryable_engine_error(error: &anyhow::Error) -> bool {
    matches!(
        engine_failure_kind(error),
        FailureKind::Network | FailureKind::RateLimited | FailureKind::ExpiredMediaUrl
    )
}

#[derive(Clone, Debug)]
pub(crate) struct DownloadOptions {
    split_chapters: bool,
    chapter_attempt_id: uuid::Uuid,
    embed_metadata: bool,
    embed_thumbnail: bool,
    embed_subtitles: bool,
    range_start_seconds: Option<f64>,
    range_end_seconds: Option<f64>,
    mode: DownloadMode,
    audio_format: AudioFormat,
    audio_quality: AudioQuality,
    video_quality: VideoQuality,
    video_quality_plan: Option<VideoQualityPlan>,
    subtitle_languages: String,
    subtitle_format: SubtitleFormat,
    include_auto_subtitles: bool,
    concurrent_fragments: usize,
    download_speed_limit_bytes_per_second: u64,
    output_directory: Option<PathBuf>,
    selected_format_id: Option<String>,
    filename_template: String,
    separate_playlist_folder: bool,
    output_playlist_index: Option<u32>,
    collision_policy: FileCollisionPolicy,
    collision_job_id: String,
    video_codec: VideoCodecPreference,
    video_container: VideoContainer,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            split_chapters: false,
            chapter_attempt_id: uuid::Uuid::new_v4(),
            embed_metadata: false,
            embed_thumbnail: false,
            embed_subtitles: false,
            range_start_seconds: None,
            range_end_seconds: None,
            mode: DownloadMode::default(),
            audio_format: AudioFormat::default(),
            audio_quality: AudioQuality::default(),
            video_quality: VideoQuality::default(),
            video_quality_plan: None,
            subtitle_languages: String::new(),
            subtitle_format: SubtitleFormat::default(),
            include_auto_subtitles: false,
            concurrent_fragments: 0,
            download_speed_limit_bytes_per_second: 0,
            output_directory: None,
            selected_format_id: None,
            filename_template: DEFAULT_FILENAME_TEMPLATE.to_owned(),
            separate_playlist_folder: true,
            output_playlist_index: None,
            collision_policy: FileCollisionPolicy::default(),
            collision_job_id: String::new(),
            video_codec: VideoCodecPreference::default(),
            video_container: VideoContainer::default(),
        }
    }
}

impl DownloadOptions {
    pub(crate) fn new(
        mode: DownloadMode,
        audio_format: AudioFormat,
        audio_quality: AudioQuality,
    ) -> Self {
        Self {
            split_chapters: false,
            chapter_attempt_id: uuid::Uuid::new_v4(),
            embed_metadata: false,
            embed_thumbnail: false,
            embed_subtitles: false,
            range_start_seconds: None,
            range_end_seconds: None,
            mode,
            audio_format,
            audio_quality,
            video_quality: VideoQuality::Best,
            video_quality_plan: None,
            subtitle_languages: "en".to_owned(),
            subtitle_format: SubtitleFormat::Vtt,
            include_auto_subtitles: false,
            concurrent_fragments: 1,
            download_speed_limit_bytes_per_second: 0,
            output_directory: None,
            selected_format_id: None,
            filename_template: DEFAULT_FILENAME_TEMPLATE.to_owned(),
            separate_playlist_folder: true,
            output_playlist_index: None,
            collision_policy: FileCollisionPolicy::default(),
            collision_job_id: String::new(),
            video_codec: VideoCodecPreference::default(),
            video_container: VideoContainer::default(),
        }
    }

    pub(crate) fn with_filename_template(mut self, filename_template: String) -> Self {
        self.filename_template = filename_template;
        self
    }

    pub(crate) fn with_separate_playlist_folder(mut self, enabled: bool) -> Self {
        self.separate_playlist_folder = enabled;
        self
    }

    pub(crate) fn with_output_playlist_index(mut self, index: Option<u32>) -> Self {
        self.output_playlist_index = index;
        self
    }

    pub(crate) fn with_time_range(mut self, start: Option<f64>, end: Option<f64>) -> Self {
        self.range_start_seconds = start;
        self.range_end_seconds = end;
        self
    }

    pub(crate) fn with_embed_metadata(mut self, enabled: bool) -> Self {
        self.embed_metadata = enabled;
        self
    }

    pub(crate) fn with_embed_thumbnail(mut self, enabled: bool) -> Self {
        self.embed_thumbnail = enabled;
        self
    }

    pub(crate) fn with_embed_subtitles(mut self, enabled: bool) -> Self {
        self.embed_subtitles = enabled;
        self
    }

    pub(crate) fn with_split_chapters(mut self, enabled: bool) -> Self {
        self.split_chapters = enabled;
        self
    }

    pub(crate) fn with_collision_policy(
        mut self,
        policy: FileCollisionPolicy,
        job_id: &str,
    ) -> Self {
        self.collision_policy = policy;
        self.collision_job_id = job_id.to_owned();
        self
    }

    pub(crate) fn with_video_quality(mut self, video_quality: VideoQuality) -> Self {
        self.video_quality = video_quality;
        self
    }

    pub(crate) fn with_video_quality_plan(mut self, plan: Option<VideoQualityPlan>) -> Self {
        self.video_quality_plan = plan;
        self
    }

    pub(crate) fn with_video_output_preferences(
        mut self,
        codec: VideoCodecPreference,
        container: VideoContainer,
    ) -> Self {
        self.video_codec = codec;
        self.video_container = container;
        self
    }

    pub(crate) fn with_output_directory(mut self, output_directory: PathBuf) -> Self {
        self.output_directory = Some(output_directory);
        self
    }

    pub(crate) fn with_selected_format_id(mut self, selected_format_id: Option<String>) -> Self {
        self.selected_format_id = selected_format_id;
        self
    }

    pub(crate) fn with_concurrent_fragments(mut self, concurrent_fragments: usize) -> Self {
        self.concurrent_fragments = concurrent_fragments.clamp(1, 8);
        self
    }

    pub(crate) fn with_download_speed_limit(mut self, bytes_per_second: u64) -> Self {
        self.download_speed_limit_bytes_per_second =
            normalize_download_speed_limit(bytes_per_second);
        self
    }

    pub(crate) fn with_subtitle_options(
        mut self,
        languages: String,
        format: SubtitleFormat,
        include_auto_subtitles: bool,
    ) -> Self {
        self.subtitle_languages = languages;
        self.subtitle_format = format;
        self.include_auto_subtitles = include_auto_subtitles;
        self
    }
}

#[derive(Clone)]
pub struct DownloadEngine {
    dependencies: DependencyPaths,
    yt_dlp_path: Arc<RwLock<PathBuf>>,
    process_gate: Arc<AsyncRwLock<()>>,
    yt_dlp_processes_enabled: Arc<AtomicBool>,
    output_directory: PathBuf,
    cookie_store: CookieStore,
    cookie_host_gates: Arc<Mutex<HashMap<String, Weak<AsyncMutex<()>>>>>,
}

struct CookieProcessAuth {
    lease: CookieLease,
    _host_guard: OwnedMutexGuard<()>,
}

impl CookieProcessAuth {
    fn finish(self) -> Result<()> {
        self.lease.finish()
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ProgressUpdate {
    pub status: Option<String>,
    pub downloaded_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub estimated_total_bytes: Option<u64>,
    pub speed_bytes_per_second: Option<f64>,
    pub eta_seconds: Option<u64>,
}

impl ProgressUpdate {
    pub fn percent(&self) -> Option<f32> {
        let total = self.total_bytes.or(self.estimated_total_bytes)?;
        if total == 0 {
            return None;
        }
        let downloaded = self.downloaded_bytes.unwrap_or_default();
        Some(((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32)
    }
}

#[derive(Clone, Debug)]
pub struct DownloadResult {
    pub output_path: Option<String>,
    pub chapter_paths: Vec<String>,
    /// Actual format reported by yt-dlp, without URLs or other request details.
    pub selected_format: Option<String>,
    pub artwork_warning: Option<String>,
}

#[derive(Debug)]
pub enum EngineOutcome<T> {
    Completed(T),
    Paused,
    Canceled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum JobSignal {
    #[default]
    Continue,
    Pause,
    Cancel,
}

impl DownloadEngine {
    pub(crate) fn ffprobe_path(&self) -> &Path {
        &self.dependencies.ffprobe
    }
    pub fn new(dependencies: DependencyPaths, output_directory: PathBuf) -> Self {
        let yt_dlp_path = Arc::new(RwLock::new(dependencies.yt_dlp.clone()));
        Self {
            dependencies,
            yt_dlp_path,
            process_gate: Arc::new(AsyncRwLock::new(())),
            yt_dlp_processes_enabled: Arc::new(AtomicBool::new(true)),
            output_directory,
            cookie_store: CookieStore::disabled(),
            cookie_host_gates: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) fn default_output_directory(&self) -> &Path {
        &self.output_directory
    }

    pub fn with_cookie_store(mut self, cookie_store: CookieStore) -> Self {
        self.cookie_store = cookie_store;
        self
    }

    async fn attach_cookie_lease(
        &self,
        url: &str,
        command: &mut Command,
    ) -> Result<Option<CookieProcessAuth>> {
        if url::Url::parse(url).is_ok_and(|parsed| parsed.scheme() != "https") {
            return Ok(None);
        }

        let store = self.cookie_store.clone();
        let url = url.to_owned();
        let has_saved = tokio::task::spawn_blocking({
            let store = store.clone();
            let url = url.clone();
            move || store.has_saved_for_url(&url)
        })
        .await
        .context("check saved sign-in for yt-dlp")??;
        if !has_saved {
            return Ok(None);
        }

        let host = crate::cookie_auth::validated_url_host(&url)?;
        let host_gate = {
            let mut gates =
                self.cookie_host_gates.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            gates.retain(|_, gate| gate.strong_count() > 0);
            gates.get(&host).and_then(Weak::upgrade).unwrap_or_else(|| {
                let gate = Arc::new(AsyncMutex::new(()));
                gates.insert(host.clone(), Arc::downgrade(&gate));
                gate
            })
        };
        let host_guard = host_gate.lock_owned().await;
        let lease = tokio::task::spawn_blocking(move || store.lease_for_url(&url))
            .await
            .context("prepare saved sign-in for yt-dlp")??;
        if let Some(lease) = lease.as_ref() {
            command.arg("--cookies").arg(lease.path());
        }
        Ok(lease.map(|lease| CookieProcessAuth { lease, _host_guard: host_guard }))
    }

    async fn refresh_cookie_lease(auth: Option<CookieProcessAuth>) {
        if let Some(auth) = auth
            && !matches!(tokio::task::spawn_blocking(move || auth.finish()).await, Ok(Ok(())))
        {
            warn!("yt-dlp exited but the encrypted sign-in could not be refreshed");
        }
    }

    pub fn current_yt_dlp_path(&self) -> PathBuf {
        self.yt_dlp_path.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub fn use_yt_dlp_path(&self, path: PathBuf) {
        *self.yt_dlp_path.write().unwrap_or_else(std::sync::PoisonError::into_inner) = path;
    }

    pub async fn lock_for_yt_dlp_update(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.process_gate.write().await
    }

    pub async fn lock_for_yt_dlp_process(&self) -> Result<tokio::sync::RwLockReadGuard<'_, ()>> {
        let guard = self.process_gate.read().await;
        self.ensure_yt_dlp_processes_enabled()?;
        Ok(guard)
    }

    pub fn stop_accepting_yt_dlp_processes(&self) {
        self.yt_dlp_processes_enabled.store(false, Ordering::Release);
    }

    pub fn resume_accepting_yt_dlp_processes(&self) {
        self.yt_dlp_processes_enabled.store(true, Ordering::Release);
    }

    fn ensure_yt_dlp_processes_enabled(&self) -> Result<()> {
        if !self.yt_dlp_processes_enabled.load(Ordering::Acquire) {
            bail!(
                "Yt Save is preparing an application update and has stopped starting yt-dlp processes."
            );
        }
        Ok(())
    }

    pub async fn inspect(&self, url: &str) -> Result<MediaMetadata> {
        self.inspect_with_playlist_index(url, None).await
    }

    pub(crate) async fn inspect_with_playlist_index(
        &self,
        url: &str,
        playlist_index: Option<i64>,
    ) -> Result<MediaMetadata> {
        let (_signal_sender, mut signal) = watch::channel(JobSignal::Continue);
        match self.inspect_with_playlist_index_cancellable(url, playlist_index, &mut signal).await?
        {
            EngineOutcome::Completed(metadata) => Ok(metadata),
            EngineOutcome::Paused => bail!("metadata inspection was paused"),
            EngineOutcome::Canceled => bail!("metadata inspection was canceled"),
        }
    }

    pub(crate) async fn inspect_with_playlist_index_cancellable(
        &self,
        url: &str,
        playlist_index: Option<i64>,
        signal: &mut watch::Receiver<JobSignal>,
    ) -> Result<EngineOutcome<MediaMetadata>> {
        self.inspect_with_playlist_limit_cancellable(url, playlist_index, None, Some(50), signal)
            .await
    }

    pub(crate) async fn inspect_playlist_page(
        &self,
        url: &str,
        start_index: usize,
        end_index: usize,
    ) -> Result<MediaMetadata> {
        validate_playlist_page_range(start_index, end_index)?;
        let (_signal_sender, mut signal) = watch::channel(JobSignal::Continue);
        match self
            .inspect_with_playlist_limit_cancellable(
                url,
                None,
                Some(start_index),
                Some(end_index),
                &mut signal,
            )
            .await?
        {
            EngineOutcome::Completed(metadata) => Ok(metadata),
            EngineOutcome::Paused => bail!("playlist inspection was paused"),
            EngineOutcome::Canceled => bail!("playlist inspection was canceled"),
        }
    }

    pub(crate) async fn inspect_playlist_for_subscription(
        &self,
        url: &str,
    ) -> Result<MediaMetadata> {
        let (_signal_sender, mut signal) = watch::channel(JobSignal::Continue);
        match self
            .inspect_with_playlist_limit_cancellable(url, None, None, None, &mut signal)
            .await?
        {
            EngineOutcome::Completed(metadata) => Ok(metadata),
            EngineOutcome::Paused => bail!("playlist inspection was paused"),
            EngineOutcome::Canceled => bail!("playlist inspection was canceled"),
        }
    }

    async fn inspect_with_playlist_limit_cancellable(
        &self,
        url: &str,
        playlist_index: Option<i64>,
        playlist_start: Option<usize>,
        playlist_end: Option<usize>,
        signal: &mut watch::Receiver<JobSignal>,
    ) -> Result<EngineOutcome<MediaMetadata>> {
        let _process_guard = self.process_gate.read().await;
        self.ensure_yt_dlp_processes_enabled()?;
        if signal_requested(signal) != JobSignal::Continue {
            return Ok(outcome_for_signal(signal_requested(signal)));
        }
        self.require_yt_dlp()?;
        let mut command =
            self.inspect_command(url, playlist_index, playlist_start, playlist_end)?;
        let cookie_lease = self.attach_cookie_lease(url, &mut command).await?;
        debug!(host = url_host(url), "requesting yt-dlp metadata");
        let mut child = command.spawn().context("start yt-dlp metadata extraction")?;
        let stdout = child.stdout.take().context("open yt-dlp metadata stdout")?;
        let stderr = child.stderr.take().context("open yt-dlp metadata stderr")?;
        let stdout_task = tokio::spawn(read_all(stdout));
        let stderr_task = tokio::spawn(read_all(stderr));
        let (status_result, stop_signal) = tokio::select! {
            biased;
            status = child.wait() => (status.context("wait for yt-dlp metadata"), JobSignal::Continue),
            stop_signal = wait_for_signal(signal) => (terminate_process_tree(&mut child).await, stop_signal),
        };
        let status = match status_result {
            Ok(status) => status,
            Err(error) => {
                stdout_task.abort();
                stderr_task.abort();
                let _ = stdout_task.await;
                let _ = stderr_task.await;
                if force_kill_direct_child(&mut child).await.is_ok() {
                    Self::refresh_cookie_lease(cookie_lease).await;
                }
                return Err(error);
            }
        };
        Self::refresh_cookie_lease(cookie_lease).await;
        let output = Output {
            status,
            stdout: stdout_task.await.context("join yt-dlp metadata stdout reader")??,
            stderr: stderr_task.await.context("join yt-dlp metadata stderr reader")??,
        };
        if stop_signal != JobSignal::Continue && !output.status.success() {
            return Ok(outcome_for_signal(stop_signal));
        }
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(self.yt_dlp_error(&message));
        }
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("parse yt-dlp's JSON metadata response")?;
        let metadata =
            MediaMetadata::from_yt_dlp_json_for_playlist_item(&json, url, playlist_index);
        if let Some(selected_index) = playlist_index {
            let selected_entry_found =
                json.get("playlist_index").and_then(serde_json::Value::as_i64)
                    == Some(selected_index)
                    || metadata
                        .playlist_entries
                        .iter()
                        .any(|entry| entry.playlist_index == Some(selected_index));
            if json.get("entries").and_then(serde_json::Value::as_array).is_some()
                && !selected_entry_found
            {
                bail!(
                    "yt-dlp did not return playlist item {selected_index}; it may have been removed."
                );
            }
        }
        Ok(EngineOutcome::Completed(metadata))
    }

    pub(crate) async fn download_with_playlist_index_cancellable<F>(
        &self,
        url: &str,
        playlist_index: Option<i64>,
        options: DownloadOptions,
        signal: &mut watch::Receiver<JobSignal>,
        mut on_progress: F,
    ) -> Result<EngineOutcome<DownloadResult>>
    where
        F: FnMut(ProgressUpdate) + Send,
    {
        let _process_guard = self.process_gate.read().await;
        self.ensure_yt_dlp_processes_enabled()?;
        if signal_requested(signal) != JobSignal::Continue {
            return Ok(outcome_for_signal(signal_requested(signal)));
        }
        let sidecar_output_directory =
            options.output_directory.clone().unwrap_or_else(|| self.output_directory.clone());
        let download_mode = options.mode;
        let embed_subtitles = options.embed_subtitles;
        let embed_thumbnail = options.embed_thumbnail;
        let chapter_directory = if options.split_chapters {
            Some(chapter_output_directory(&sidecar_output_directory, &options)?)
        } else {
            None
        };
        self.require_yt_dlp()?;
        let mut command = self.download_command(url, playlist_index, options)?;
        let mut cookie_lease = self.attach_cookie_lease(url, &mut command).await?;
        debug!(host = url_host(url), "starting yt-dlp download");
        let mut child = command.spawn().context("start yt-dlp download")?;
        let stdout = child.stdout.take().context("open yt-dlp stdout")?;
        let stderr = child.stderr.take().context("open yt-dlp stderr")?;
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut bytes = Vec::new();
            let _ = reader.read_to_end(&mut bytes).await;
            String::from_utf8_lossy(&bytes).into_owned()
        });

        let mut output_path = None;
        let mut chapter_report = None;
        let mut selected_format = None;
        let mut lines = BufReader::new(stdout).lines();
        let mut stop_signal = JobSignal::Continue;
        loop {
            tokio::select! {
                biased;
                requested = wait_for_signal(signal) => {
                    stop_signal = requested;
                    if let Err(error) = terminate_process_tree(&mut child).await {
                        let stopped = force_kill_direct_child(&mut child).await.is_ok();
                        if stopped {
                            Self::refresh_cookie_lease(cookie_lease.take()).await;
                        } else {
                            warn!("could not confirm yt-dlp stopped; temporary sign-in cleanup is pending");
                        }
                        stderr_task.abort();
                        let _ = stderr_task.await;
                        return Err(error);
                    }
                    break;
                }
                line = lines.next_line() => {
                    match line {
                        Ok(Some(line)) => {
                            if let Some(report) = line.strip_prefix(FORMAT_PREFIX) {
                                selected_format = parse_selected_format(report);
                            }
                            if let Some(report) = line.strip_prefix(CHAPTER_OUTPUT_PREFIX) {
                                chapter_report = Some(report.to_owned());
                            }
                            process_download_line(&line, &mut output_path, &mut on_progress);
                        }
                        Ok(None) => break,
                        Err(error) => {
                            let read_error = anyhow::Error::from(error).context("read yt-dlp output");
                            let stopped = match terminate_process_tree(&mut child).await {
                                Ok(_) => true,
                                Err(_) => force_kill_direct_child(&mut child).await.is_ok(),
                            };
                            if stopped {
                                Self::refresh_cookie_lease(cookie_lease.take()).await;
                            } else {
                                warn!("could not confirm yt-dlp stopped; temporary sign-in cleanup is pending");
                            }
                            stderr_task.abort();
                            let _ = stderr_task.await;
                            return Err(read_error);
                        }
                    }
                }
            }
        }
        let status_result = if stop_signal != JobSignal::Continue {
            child.wait().await.context("wait for yt-dlp")
        } else {
            tokio::select! {
                biased;
                requested = wait_for_signal(signal) => {
                    stop_signal = requested;
                    terminate_process_tree(&mut child).await
                }
                status = child.wait() => status.context("wait for yt-dlp"),
            }
        };
        let status = match status_result {
            Ok(status) => status,
            Err(error) => {
                let stopped = force_kill_direct_child(&mut child).await.is_ok();
                if stopped {
                    Self::refresh_cookie_lease(cookie_lease.take()).await;
                } else {
                    warn!("could not confirm yt-dlp stopped; temporary sign-in cleanup is pending");
                }
                stderr_task.abort();
                let _ = stderr_task.await;
                return Err(error);
            }
        };
        Self::refresh_cookie_lease(cookie_lease.take()).await;
        if stop_signal != JobSignal::Continue {
            while let Some(line) = lines.next_line().await.context("read yt-dlp output")? {
                if let Some(report) = line.strip_prefix(FORMAT_PREFIX) {
                    selected_format = parse_selected_format(report);
                }
                if let Some(report) = line.strip_prefix(CHAPTER_OUTPUT_PREFIX) {
                    chapter_report = Some(report.to_owned());
                }
                process_download_line(&line, &mut output_path, &mut on_progress);
            }
        }
        let stderr = stderr_task.await.unwrap_or_default();
        if stop_signal != JobSignal::Continue && !status.success() {
            return Ok(outcome_for_signal(stop_signal));
        }
        if !status.success() {
            warn!(code = ?status.code(), "yt-dlp download failed");
            return Err(self.yt_dlp_error(stderr.trim()));
        }
        if let Some(directory) = chapter_directory {
            let chapter_paths = self
                .verify_chapter_outputs(
                    download_mode,
                    &directory,
                    &sidecar_output_directory,
                    chapter_report,
                )
                .await?;
            if embed_subtitles {
                for path in &chapter_paths {
                    self.verify_embedded_subtitles(Path::new(path)).await?;
                }
            }
            let mut artwork_warning = None;
            if embed_thumbnail {
                for path in &chapter_paths {
                    if !self.has_embedded_artwork(Path::new(path)).await.unwrap_or(false) {
                        artwork_warning = Some("Artwork could not be verified in every chapter output. The audio files were kept.".to_owned());
                        break;
                    }
                }
            }
            return Ok(EngineOutcome::Completed(DownloadResult {
                output_path: chapter_paths.first().cloned(),
                chapter_paths,
                selected_format,
                artwork_warning,
            }));
        }
        let output_path = self
            .verify_download_output(download_mode, output_path, &sidecar_output_directory)
            .await?;
        if embed_subtitles {
            self.verify_embedded_subtitles(Path::new(&output_path)).await?;
        }
        let artwork_warning = if embed_thumbnail
            && !self.has_embedded_artwork(Path::new(&output_path)).await.unwrap_or(false)
        {
            Some("Artwork was requested but could not be verified. The audio file was kept; the source may not provide a compatible thumbnail.".to_owned())
        } else {
            None
        };
        Ok(EngineOutcome::Completed(DownloadResult {
            output_path: Some(output_path),
            chapter_paths: Vec::new(),
            selected_format,
            artwork_warning,
        }))
    }

    async fn verify_chapter_outputs(
        &self,
        mode: DownloadMode,
        directory: &Path,
        destination: &Path,
        report: Option<String>,
    ) -> Result<Vec<String>> {
        let report = report.filter(|report| !matches!(report.trim(), "" | "NA" | "null")).context(
            "yt-dlp reported no chapters. This media may not contain chapter information.",
        )?;
        let chapters: Vec<serde_json::Value> =
            serde_json::from_str(&report).context("parse yt-dlp chapter output")?;
        if chapters.is_empty() || chapters.len() > 1000 {
            bail!(
                "No chapters were produced, or the chapter count exceeds the supported limit of 1000."
            );
        }
        let root =
            tokio::fs::canonicalize(destination).await.context("resolve download destination")?;
        let directory =
            tokio::fs::canonicalize(directory).await.context("locate chapter output folder")?;
        if !directory.starts_with(&root) {
            bail!("The chapter output folder resolves outside the download destination.");
        }
        let mut paths = Vec::with_capacity(chapters.len());
        let mut seen = std::collections::HashSet::new();
        for chapter in chapters {
            let path = chapter.get("filepath").and_then(serde_json::Value::as_str)
                .filter(|path| !path.trim().is_empty())
                .context("yt-dlp did not report a file for every chapter; the full media may remain in the destination.")?;
            let path = PathBuf::from(path);
            let path = if path.is_absolute() { path } else { destination.join(path) };
            let resolved =
                tokio::fs::canonicalize(&path).await.context("locate a reported chapter file")?;
            if resolved.parent() != Some(directory.as_path()) || !seen.insert(resolved) {
                bail!("A chapter path is duplicated or outside its assigned output folder.");
            }
            let reported = path.to_string_lossy().into_owned();
            self.verify_download_output(mode, Some(reported), &directory).await?;
            paths.push(path.to_string_lossy().into_owned());
        }
        Ok(paths)
    }

    async fn verify_download_output(
        &self,
        mode: DownloadMode,
        reported_path: Option<String>,
        output_directory: &Path,
    ) -> Result<String> {
        let missing_output_message = match mode {
            DownloadMode::SubtitlesOnly => {
                "yt-dlp exited successfully but wrote no matching subtitle sidecar. Check the selected language and caption type."
            }
            DownloadMode::MetadataOnly => {
                "yt-dlp finished without reporting an info JSON file. This extractor may not provide metadata output."
            }
            DownloadMode::ThumbnailOnly => {
                "yt-dlp finished without reporting a thumbnail file. This extractor may not provide a downloadable thumbnail."
            }
            _ => "yt-dlp exited successfully but did not report an output file.",
        };
        let reported_path = reported_path.ok_or_else(|| anyhow::anyhow!(missing_output_message))?;
        let path = PathBuf::from(reported_path);
        let path = if path.is_absolute() { path } else { output_directory.join(path) };
        let metadata =
            tokio::fs::metadata(&path).await.context("inspect the output reported by yt-dlp")?;
        if !metadata.is_file() {
            bail!("yt-dlp's reported output is not a regular file.");
        }
        if metadata.len() == 0 {
            bail!("yt-dlp produced an empty output file; the download may be incomplete.");
        }

        match mode {
            DownloadMode::MetadataOnly => {
                if metadata.len() > MAX_METADATA_SIDECAR_BYTES {
                    bail!("The metadata sidecar is too large to validate safely (limit: 64 MiB).");
                }
                let bytes =
                    tokio::fs::read(&path).await.context("read the yt-dlp metadata sidecar")?;
                let value: serde_json::Value =
                    serde_json::from_slice(&bytes).context("parse the yt-dlp metadata sidecar")?;
                if !value.is_object() {
                    bail!("The metadata sidecar is not a valid yt-dlp JSON object.");
                }
            }
            DownloadMode::ThumbnailOnly => verify_thumbnail_header(&path).await?,
            DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly => {
                self.verify_media_streams(&path, mode).await?;
            }
            DownloadMode::SubtitlesOnly => {}
        }

        Ok(path.to_string_lossy().into_owned())
    }

    async fn has_embedded_artwork(&self, path: &Path) -> Result<bool> {
        let mut command = Command::new(&self.dependencies.ffprobe);
        command
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type:stream_disposition=attached_pic:stream_tags=mimetype,filename",
                "-of",
                "json",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let output = tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
            .await
            .map_err(|_| anyhow::anyhow!("FFprobe artwork validation timed out."))?
            .context("start FFprobe artwork validation")?;
        if !output.status.success() {
            bail!("FFprobe could not validate embedded artwork.");
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("parse FFprobe artwork validation output")?;
        Ok(has_artwork_stream(&value))
    }

    async fn verify_embedded_subtitles(&self, path: &Path) -> Result<()> {
        let mut command = Command::new(&self.dependencies.ffprobe);
        command
            .args([
                "-v",
                "error",
                "-select_streams",
                "s",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "json",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let output = tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
            .await
            .map_err(|_| {
                anyhow::anyhow!("FFprobe subtitle validation timed out after 30 seconds.")
            })?
            .context("start FFprobe subtitle validation")?;
        if !output.status.success() {
            bail!("FFprobe could not validate the embedded subtitles.");
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("parse FFprobe subtitle validation output")?;
        let has_subtitle =
            value.get("streams").and_then(serde_json::Value::as_array).is_some_and(|streams| {
                streams.iter().any(|stream| {
                    stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("subtitle")
                })
            });
        if !has_subtitle {
            bail!(
                "No subtitle stream was embedded. The selected captions may be unavailable or incompatible with the output container. The downloaded media was kept."
            );
        }
        Ok(())
    }

    async fn verify_media_streams(&self, path: &Path, mode: DownloadMode) -> Result<()> {
        if !self.dependencies.ffprobe.is_file() {
            return Ok(());
        }
        let mut command = Command::new(&self.dependencies.ffprobe);
        command
            .args(["-v", "error", "-show_entries", "stream=codec_type", "-of", "json"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let output = tokio::time::timeout(std::time::Duration::from_secs(30), command.output())
            .await
            .map_err(|_| anyhow::anyhow!("FFprobe media validation timed out after 30 seconds."))?
            .context("start FFprobe media validation")?;
        if !output.status.success() {
            bail!(
                "FFprobe could not read the completed media file; it may be incomplete or corrupt."
            );
        }
        let value: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("parse FFprobe media validation output")?;
        let streams = value
            .get("streams")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("FFprobe did not report any media streams."))?;
        let has_video = streams.iter().any(|stream| {
            stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("video")
        });
        let has_audio = streams.iter().any(|stream| {
            stream.get("codec_type").and_then(serde_json::Value::as_str) == Some("audio")
        });
        let expected_stream_found = media_streams_match_mode(mode, has_video, has_audio);
        if !expected_stream_found {
            bail!("The completed file does not contain the requested audio or video stream.");
        }
        Ok(())
    }

    fn base_command(&self) -> Command {
        let mut command = Command::new(self.current_yt_dlp_path());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if self.dependencies.deno.is_file() {
            command.arg("--js-runtimes").arg(format!("deno:{}", self.dependencies.deno.display()));
        }
        if self.dependencies.ffmpeg.is_file() {
            command.arg("--ffmpeg-location").arg(&self.dependencies.directory);
        }
        // Bound stalled network reads so the queue can enter its retry policy.
        command.arg("--socket-timeout").arg("30");
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        command
    }

    fn require_yt_dlp(&self) -> Result<()> {
        let path = self.current_yt_dlp_path();
        if !path.is_file() {
            bail!("The bundled yt-dlp executable is missing.");
        }
        Ok(())
    }

    fn yt_dlp_error(&self, value: &str) -> anyhow::Error {
        let message = readable_engine_error(value, self.dependencies.deno.is_file());
        anyhow::Error::new(EngineFailure {
            kind: smart_retry::classify(value),
            retry_after: smart_retry::retry_after_seconds(value),
            message,
        })
    }

    fn download_command(
        &self,
        url: &str,
        playlist_index: Option<i64>,
        options: DownloadOptions,
    ) -> Result<Command> {
        let output_directory =
            options.output_directory.as_deref().unwrap_or(&self.output_directory);
        validate_output_directory(output_directory)?;
        validate_time_range(options.range_start_seconds, options.range_end_seconds)
            .map_err(anyhow::Error::msg)?;
        if options.embed_subtitles {
            if !matches!(options.mode, DownloadMode::Video | DownloadMode::VideoOnly) {
                bail!("Embedding subtitles is available for video downloads only.");
            }
            if !self.dependencies.ffmpeg.is_file() || !self.dependencies.ffprobe.is_file() {
                bail!("Embedding subtitles requires the bundled FFmpeg and FFprobe tools.");
            }
            if normalize_subtitle_languages(&options.subtitle_languages).is_none() {
                bail!("Enter one or more subtitle language codes, such as en or en,fr.");
            }
        }
        if options.embed_thumbnail {
            if options.mode != DownloadMode::AudioOnly {
                bail!("Embedding artwork is available for audio downloads only.");
            }
            if matches!(options.audio_format, AudioFormat::Aac | AudioFormat::Wav) {
                bail!(
                    "The selected audio format does not support embedded artwork. Choose MP3, M4A, ALAC, Opus, Vorbis or FLAC."
                );
            }
            if !self.dependencies.ffmpeg.is_file() || !self.dependencies.ffprobe.is_file() {
                bail!(
                    "Embedding and verifying artwork requires the bundled FFmpeg and FFprobe tools."
                );
            }
        }
        if options.embed_metadata {
            if !matches!(
                options.mode,
                DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
            ) {
                bail!("Embedding metadata is available for video and audio downloads only.");
            }
            if !self.dependencies.ffmpeg.is_file() {
                bail!("Embedding metadata requires the bundled FFmpeg executable.");
            }
        }
        let has_range =
            options.range_start_seconds.is_some() || options.range_end_seconds.is_some();
        if options.split_chapters {
            if !matches!(
                options.mode,
                DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
            ) {
                bail!("Chapter splitting is available for video and audio downloads only.");
            }
            if has_range {
                bail!("Chapter splitting cannot be combined with a time range.");
            }
            if !self.dependencies.ffmpeg.is_file() || !self.dependencies.ffprobe.is_file() {
                bail!("Chapter splitting requires the bundled FFmpeg and FFprobe tools.");
            }
            chapter_output_directory(output_directory, &options)?;
        }
        if has_range {
            if !matches!(
                options.mode,
                DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
            ) {
                bail!("Time ranges are available for video and audio downloads only.");
            }
            if playlist_index.is_some() {
                bail!("Time ranges require a single media URL.");
            }
            if !self.dependencies.ffmpeg.is_file() {
                bail!("Downloading a time range requires the bundled FFmpeg executable.");
            }
        }
        if let Some(format_id) = options.selected_format_id.as_deref() {
            if !is_safe_format_id(format_id) {
                bail!(
                    "The selected format ID is invalid. Analyze the link again and choose another format."
                );
            }
            if matches!(
                options.mode,
                DownloadMode::SubtitlesOnly
                    | DownloadMode::MetadataOnly
                    | DownloadMode::ThumbnailOnly
            ) {
                bail!("Exact media formats cannot be selected for sidecar-only downloads.");
            }
        }
        let mut output_template =
            if options.separate_playlist_folder && options.output_playlist_index.is_none() {
                yt_dlp_output_template(&options.filename_template)
            } else {
                yt_dlp_output_template_with_number(
                    &options.filename_template,
                    options.separate_playlist_folder,
                    options.output_playlist_index,
                )
            }
            .map_err(anyhow::Error::msg)?;
        if has_range {
            let start = time_range_seconds(options.range_start_seconds.unwrap_or(0.0));
            let end = options
                .range_end_seconds
                .map(time_range_seconds)
                .unwrap_or_else(|| "end".to_owned());
            let stem = output_template
                .strip_suffix(".%(ext)s")
                .context("output template is missing its extension")?;
            output_template = format!("{stem} [range {start}-{end}].%(ext)s");
        }
        if options.collision_policy == FileCollisionPolicy::SeparateCopy {
            let id = uuid::Uuid::parse_str(&options.collision_job_id)
                .context("separate-copy downloads require a valid job UUID")?;
            let extension = ".%(ext)s";
            let stem = output_template
                .strip_suffix(extension)
                .context("output template is missing its extension")?;
            output_template = format!("{stem} [{id}]{extension}");
        }
        let mut command = self.base_command();
        if options.embed_subtitles {
            let languages = normalize_subtitle_languages(&options.subtitle_languages)
                .context("Invalid subtitle language selection.")?;
            let format = options.subtitle_format.as_database_value();
            command.arg("--write-subs");
            if options.include_auto_subtitles {
                command.arg("--write-auto-subs");
            }
            command
                .arg("--sub-langs")
                .arg(languages)
                .arg("--sub-format")
                .arg(format!("{format}/best"))
                .arg("--convert-subs")
                .arg(format)
                .arg("--embed-subs");
        }
        if options.embed_metadata {
            command.arg("--embed-metadata").arg("--no-embed-info-json");
        }
        if options.split_chapters {
            let job_id = uuid::Uuid::parse_str(&options.collision_job_id)
                .context("chapter splitting requires a valid job UUID")?;
            command
                .arg("--split-chapters")
                .arg("--output")
                .arg(format!(
                    "chapter:Chapters/{job_id}/{}/%(section_number)03d - %(section_title)s.%(ext)s",
                    options.chapter_attempt_id
                ))
                .arg("--print")
                .arg(format!("after_move:{CHAPTER_OUTPUT_PREFIX}%(chapters)j"));
        }
        if has_range {
            let start = time_range_seconds(options.range_start_seconds.unwrap_or(0.0));
            let end = options
                .range_end_seconds
                .map(time_range_seconds)
                .unwrap_or_else(|| "inf".to_owned());
            command.arg("--download-sections").arg(format!("*{start}-{end}"));
        }
        command
            .arg("--no-warnings")
            .arg("--newline")
            .arg("--concurrent-fragments")
            .arg(options.concurrent_fragments.to_string())
            .arg("--no-color")
            .arg("--progress")
            .arg("--progress-template")
            .arg(format!(
                "download:{PROGRESS_PREFIX}%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s"
            ))
            .arg("--progress-template")
            .arg(format!(
                "postprocess:{}%(progress.postprocessor)s|%(progress.status)s",
                crate::postprocess::PROGRESS_PREFIX
            ))
            .arg("--paths")
            .arg(format!("home:{}", output_directory.display()))
            .arg("--output")
            .arg(output_template);
        match options.collision_policy {
            FileCollisionPolicy::Preserve | FileCollisionPolicy::SeparateCopy => {
                command.arg("--continue").arg("--no-overwrites");
            }
            FileCollisionPolicy::Replace => {
                command.arg("--force-overwrites").arg("--no-continue");
            }
        }
        if let Some(rate) =
            download_speed_limit_argument(options.download_speed_limit_bytes_per_second)
        {
            command.arg("--limit-rate").arg(rate);
        }
        if matches!(options.mode, DownloadMode::Video | DownloadMode::VideoOnly) {
            if options.selected_format_id.is_none() {
                let codec = match options.video_codec {
                    VideoCodecPreference::Automatic => None,
                    VideoCodecPreference::H264 => Some("vcodec:h264"),
                    VideoCodecPreference::H265 => Some("vcodec:h265"),
                    VideoCodecPreference::Vp9 => Some("vcodec:vp9"),
                    VideoCodecPreference::Av1 => Some("vcodec:av01"),
                };
                if let Some(codec) = codec {
                    command.arg("--format-sort").arg(codec);
                }
            }
            let container = match options.video_container {
                VideoContainer::Automatic => None,
                VideoContainer::Mp4 => Some("mp4"),
                VideoContainer::Mkv => Some("mkv"),
                VideoContainer::Webm => Some("webm"),
            };
            if let Some(container) = container {
                if !self.dependencies.ffmpeg.is_file() {
                    bail!("Remuxing video requires the bundled FFmpeg executable.");
                }
                command.arg("--remux-video").arg(container);
            }
        }
        if matches!(options.mode, DownloadMode::Video | DownloadMode::VideoOnly) {
            command.arg("--no-simulate");
            command
                .arg("--print")
                .arg(format!("before_dl:{FORMAT_PREFIX}%(format_id)j|%(height)j"));
        }
        let planned_selector =
            options.video_quality_plan.as_ref().map(|plan| plan.selector.as_str());
        match options.mode {
            DownloadMode::Video => {
                command
                    .arg("--format")
                    .arg(
                        options
                            .selected_format_id
                            .as_deref()
                            .or(planned_selector)
                            .unwrap_or_else(|| options.video_quality.yt_dlp_format()),
                    )
                    .arg("--print")
                    .arg(format!("after_move:{OUTPUT_PREFIX}%(filepath)s"));
            }
            DownloadMode::VideoOnly => {
                command
                    .arg("--format")
                    .arg(
                        options
                            .selected_format_id
                            .as_deref()
                            .or(planned_selector)
                            .unwrap_or_else(|| options.video_quality.yt_dlp_video_only_format()),
                    )
                    .arg("--print")
                    .arg(format!("after_move:{OUTPUT_PREFIX}%(filepath)s"));
            }
            DownloadMode::AudioOnly => {
                if options.embed_thumbnail {
                    command.arg("--embed-thumbnail");
                }
                command
                    .arg("--format")
                    .arg(options.selected_format_id.as_deref().unwrap_or("bestaudio"));
                if let Some(format) = options.audio_format.yt_dlp_name() {
                    let missing = match (
                        self.dependencies.ffmpeg.is_file(),
                        self.dependencies.ffprobe.is_file(),
                    ) {
                        (false, false) => Some("FFmpeg and FFprobe are missing"),
                        (false, true) => Some("FFmpeg is missing"),
                        (true, false) => Some("FFprobe is missing"),
                        (true, true) => None,
                    };
                    if let Some(missing) = missing {
                        bail!(
                            "Converting audio to {} requires the bundled FFmpeg and FFprobe tools; {missing}.",
                            options.audio_format.label()
                        );
                    }
                    command.arg("--extract-audio").arg("--audio-format").arg(format);
                    if options.audio_format.supports_quality_setting() {
                        command.arg("--audio-quality").arg(options.audio_quality.yt_dlp_argument());
                    }
                }
                command.arg("--print").arg(format!("after_move:{OUTPUT_PREFIX}%(filepath)s"));
            }
            DownloadMode::SubtitlesOnly => {
                if playlist_index.is_some() {
                    bail!(
                        "Subtitle-only playlist downloads are not supported yet; add one media URL at a time."
                    );
                }
                if !self.dependencies.ffmpeg.is_file() {
                    bail!(
                        "Converting subtitles to SRT or VTT requires the bundled FFmpeg executable, which is unavailable."
                    );
                }
                let languages = normalize_subtitle_languages(&options.subtitle_languages)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Enter one or more subtitle language codes, such as en or en,fr."
                        )
                    })?;
                command.arg("--skip-download").arg("--write-subs");
                if options.include_auto_subtitles {
                    command.arg("--write-auto-subs");
                }
                let format = options.subtitle_format.as_database_value();
                command
                    .arg("--sub-langs")
                    .arg(languages)
                    .arg("--sub-format")
                    .arg(format!("{format}/best"))
                    .arg("--convert-subs")
                    .arg(format)
                    .arg("--print")
                    .arg(format!("after_move:{SUBTITLE_OUTPUT_PREFIX}%(requested_subtitles)j"));
            }
            DownloadMode::MetadataOnly => {
                command
                    .arg("--skip-download")
                    .arg("--write-info-json")
                    .arg("--print")
                    .arg(format!("after_move:{METADATA_OUTPUT_PREFIX}%(infojson_filename)s"))
                    .arg("--no-simulate");
            }
            DownloadMode::ThumbnailOnly => {
                command
                    .arg("--skip-download")
                    .arg("--write-thumbnail")
                    .arg("--print")
                    .arg(format!("after_move:{THUMBNAIL_OUTPUT_PREFIX}%(thumbnails.-1.filepath)s"))
                    .arg("--no-simulate");
            }
        }
        add_playlist_item_argument(&mut command, playlist_index)?;
        command.arg(url);
        Ok(command)
    }

    fn inspect_command(
        &self,
        url: &str,
        playlist_index: Option<i64>,
        playlist_start: Option<usize>,
        playlist_end: Option<usize>,
    ) -> Result<Command> {
        match (playlist_start, playlist_end) {
            (Some(start), Some(end)) => validate_playlist_page_range(start, end)?,
            (Some(_), None) => bail!("a playlist page requires both start and end indexes"),
            (None, _) => {}
        }
        let mut command = self.base_command();
        command.arg("--no-warnings").arg("--skip-download").arg("--flat-playlist");
        if let Some(playlist_start) = playlist_start {
            command.arg("--playlist-start").arg(playlist_start.to_string());
        }
        if let Some(playlist_end) = playlist_end {
            command.arg("--playlist-end").arg(playlist_end.to_string());
        }
        add_playlist_item_argument(&mut command, playlist_index)?;
        command.arg("--dump-single-json").arg(url);
        Ok(command)
    }
}

fn chapter_output_directory(destination: &Path, options: &DownloadOptions) -> Result<PathBuf> {
    let job_id = uuid::Uuid::parse_str(&options.collision_job_id)
        .context("chapter splitting requires a valid job UUID")?;
    Ok(destination
        .join("Chapters")
        .join(job_id.to_string())
        .join(options.chapter_attempt_id.to_string()))
}

fn validate_output_directory(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("download destination must be an absolute path: {}", path.display());
    }
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("download destination is unavailable: {}", path.display()))?;
    if !metadata.is_dir() {
        bail!("download destination is not a folder: {}", path.display());
    }
    Ok(())
}

fn validate_playlist_page_range(start_index: usize, end_index: usize) -> Result<()> {
    if start_index == 0 {
        bail!("playlist indexes start at 1");
    }
    let page_size = end_index
        .checked_sub(start_index)
        .and_then(|width| width.checked_add(1))
        .ok_or_else(|| anyhow::anyhow!("playlist end index must be at or after its start index"))?;
    if page_size > PLAYLIST_PAGE_SIZE {
        bail!("playlist pages cannot contain more than {PLAYLIST_PAGE_SIZE} entries");
    }
    Ok(())
}

fn process_download_line<F>(line: &str, output_path: &mut Option<String>, on_progress: &mut F)
where
    F: FnMut(ProgressUpdate),
{
    if let Some(encoded) = line.strip_prefix(PROGRESS_PREFIX) {
        if let Some(progress) = parse_progress_line(encoded) {
            on_progress(progress);
        }
    } else if let Some(event) = crate::postprocess::parse_line(line) {
        on_progress(ProgressUpdate {
            status: Some(format!(
                "{}:{}",
                match event.phase {
                    crate::postprocess::Phase::Started => "postprocess-start",
                    crate::postprocess::Phase::Finished => "postprocess-finish",
                },
                event.stage.label()
            )),
            ..ProgressUpdate::default()
        });
    } else if let Some(path) = line.strip_prefix(OUTPUT_PREFIX) {
        *output_path = Some(path.to_owned());
    } else if let Some(subtitles) = line.strip_prefix(SUBTITLE_OUTPUT_PREFIX) {
        if let Some(path) = parse_requested_subtitle_path(subtitles) {
            *output_path = Some(path);
        }
    } else if let Some(path) = line.strip_prefix(METADATA_OUTPUT_PREFIX) {
        if !path.trim().is_empty() {
            *output_path = Some(path.to_owned());
        }
    } else if let Some(path) = line.strip_prefix(THUMBNAIL_OUTPUT_PREFIX) {
        if !path.trim().is_empty() && path.trim() != "NA" {
            *output_path = Some(path.to_owned());
        }
    } else if !line.trim().is_empty() {
        debug!("yt-dlp emitted status output");
    }
}

fn has_artwork_stream(value: &serde_json::Value) -> bool {
    value.get("streams").and_then(serde_json::Value::as_array).is_some_and(|streams| {
        streams.iter().any(|stream| {
            let attached_picture = stream
                .get("disposition")
                .and_then(|disposition| disposition.get("attached_pic"))
                .and_then(serde_json::Value::as_i64)
                == Some(1);
            let attachment = stream.get("codec_type").and_then(serde_json::Value::as_str)
                == Some("attachment")
                && stream
                    .get("tags")
                    .and_then(|tags| tags.get("mimetype"))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"));
            attached_picture || attachment
        })
    })
}

fn parse_selected_format(value: &str) -> Option<String> {
    let (id, height) = value.split_once('|')?;
    let id: String = serde_json::from_str(id).ok()?;
    if !id.split('+').all(is_safe_format_id) || id.len() > 256 {
        return None;
    }
    let height: Option<u32> = serde_json::from_str(height).ok().flatten();
    Some(match height {
        Some(height) if height > 0 => format!("{height}p ({id})"),
        _ => id,
    })
}

fn parse_requested_subtitle_path(value: &str) -> Option<String> {
    let requested: serde_json::Value = serde_json::from_str(value).ok()?;
    requested.as_object()?.values().find_map(|subtitle| {
        subtitle
            .get("filepath")
            .or_else(|| subtitle.get("filename"))
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .map(str::to_owned)
    })
}

async fn read_all<R>(mut reader: R) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await?;
    Ok(bytes)
}

fn signal_requested(signal: &watch::Receiver<JobSignal>) -> JobSignal {
    *signal.borrow()
}

fn outcome_for_signal<T>(signal: JobSignal) -> EngineOutcome<T> {
    match signal {
        JobSignal::Pause => EngineOutcome::Paused,
        JobSignal::Cancel => EngineOutcome::Canceled,
        JobSignal::Continue => unreachable!("continue is not a stop request"),
    }
}

async fn wait_for_signal(signal: &mut watch::Receiver<JobSignal>) -> JobSignal {
    loop {
        let requested = signal_requested(signal);
        if requested != JobSignal::Continue {
            return requested;
        }
        if signal.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn terminate_process_tree(child: &mut tokio::process::Child) -> Result<ExitStatus> {
    #[cfg(windows)]
    {
        if let Some(pid) = child.id() {
            let mut taskkill = Command::new(taskkill_executable());
            taskkill
                .args(taskkill_arguments(pid))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .creation_flags(0x0800_0000);
            match tokio::time::timeout(std::time::Duration::from_secs(10), taskkill.status()).await
            {
                Ok(Ok(status)) if status.success() => {
                    return child.wait().await.context("reap terminated yt-dlp process tree");
                }
                Ok(Ok(status)) => {
                    if let Some(child_status) =
                        child.try_wait().context("check yt-dlp after taskkill failure")?
                        && child_status.success()
                    {
                        return Ok(child_status);
                    }
                    let reason = format!("taskkill exited with status {:?}", status.code());
                    force_kill_direct_child(child).await?;
                    bail!("{reason}; yt-dlp stopped, but its process tree could not be confirmed")
                }
                Ok(Err(error)) => {
                    if child
                        .try_wait()
                        .context("check yt-dlp after taskkill launch error")?
                        .is_some_and(|status| status.success())
                    {
                        return child.wait().await.context("reap completed yt-dlp process");
                    }
                    force_kill_direct_child(child).await?;
                    bail!("could not launch taskkill to stop yt-dlp's process tree: {error}")
                }
                Err(_) => {
                    force_kill_direct_child(child).await?;
                    bail!(
                        "taskkill timed out; yt-dlp stopped, but its process tree could not be confirmed"
                    )
                }
            }
        }
    }

    force_kill_direct_child(child).await
}

async fn force_kill_direct_child(child: &mut tokio::process::Child) -> Result<ExitStatus> {
    if child.try_wait().context("check yt-dlp before termination")?.is_none() {
        child.start_kill().context("send termination to yt-dlp")?;
    }
    child.wait().await.context("reap terminated yt-dlp process")
}

#[cfg(windows)]
fn taskkill_executable() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("taskkill.exe"))
        .unwrap_or_else(|| PathBuf::from("taskkill.exe"))
}

#[cfg(any(windows, test))]
fn taskkill_arguments(pid: u32) -> [String; 4] {
    ["/PID".to_owned(), pid.to_string(), "/T".to_owned(), "/F".to_owned()]
}

fn add_playlist_item_argument(command: &mut Command, playlist_index: Option<i64>) -> Result<()> {
    if let Some(index) = playlist_index {
        if index <= 0 {
            bail!("playlist item index must be a positive integer");
        }
        command.arg("--playlist-items").arg(index.to_string());
    }
    Ok(())
}

fn parse_progress_line(value: &str) -> Option<ProgressUpdate> {
    let mut fields = value.split('|');
    Some(ProgressUpdate {
        status: parse_text(fields.next()?),
        downloaded_bytes: parse_number(fields.next()?),
        total_bytes: parse_number(fields.next()?),
        estimated_total_bytes: parse_number(fields.next()?),
        speed_bytes_per_second: parse_number(fields.next()?),
        eta_seconds: parse_number(fields.next()?),
    })
}

fn parse_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty() && value != "NA").then(|| value.to_owned())
}

fn parse_number<T: std::str::FromStr>(value: &str) -> Option<T> {
    value.trim().parse().ok()
}

#[cfg(test)]
fn yt_dlp_error(value: &str) -> anyhow::Error {
    let message = readable_error(value);
    anyhow::Error::new(EngineFailure {
        kind: smart_retry::classify(value),
        retry_after: smart_retry::retry_after_seconds(value),
        message,
    })
}

fn is_transient_yt_dlp_error(value: &str) -> bool {
    matches!(smart_retry::classify(value), FailureKind::Network | FailureKind::RateLimited)
}

fn readable_error(value: &str) -> String {
    let kind = smart_retry::classify(value);
    if matches!(kind, FailureKind::DiskFull | FailureKind::ExpiredMediaUrl) {
        return kind.guidance().to_owned();
    }
    let message = value.to_ascii_lowercase();
    if is_transient_yt_dlp_error(value) {
        "A temporary network, server, or rate limit error interrupted this media request."
            .to_owned()
    } else if message.contains("unsupported url") || message.contains("no suitable extractor") {
        "yt-dlp does not currently support this URL.".to_owned()
    } else if message.contains("ffmpeg not found")
        || message.contains("ffprobe not found")
        || message.contains("ffmpeg-location")
    {
        "Media processing needs the bundled FFmpeg and FFprobe tools, but yt-dlp could not locate them. Restore the bundled media tools and try again.".to_owned()
    } else if message.contains("http error 404") || message.contains("not found") {
        "The media was not found. Check the URL and try again.".to_owned()
    } else if message.contains("http error 403") || message.contains("forbidden") {
        "The site denied access to this media. It may require an account or be unavailable in your region.".to_owned()
    } else if message.contains("private")
        || message.contains("sign in")
        || message.contains("login required")
    {
        "This media may require an account or may be private.".to_owned()
    } else if message.contains("requested format is not available")
        || message.contains("requested formats are not available")
    {
        "No available media format matches the selected download mode and quality. Choose a lower quality or another mode.".to_owned()
    } else if message.trim().is_empty() {
        "yt-dlp exited without an error message.".to_owned()
    } else {
        "yt-dlp could not process this media. Check that it is publicly accessible and try again."
            .to_owned()
    }
}

fn media_streams_match_mode(mode: DownloadMode, has_video: bool, has_audio: bool) -> bool {
    match mode {
        DownloadMode::Video => has_video && has_audio,
        DownloadMode::VideoOnly => has_video,
        DownloadMode::AudioOnly => has_audio,
        _ => true,
    }
}

fn readable_engine_error(value: &str, deno_available: bool) -> String {
    let message = value.to_ascii_lowercase();
    if message.contains("yt-dlp-ejs")
        || (deno_available && message.contains("challenge solver scripts"))
    {
        "This yt-dlp installation is missing its JavaScript challenge components. Restore or update the verified yt-dlp dependency, then try again.".to_owned()
    } else if !deno_available
        && (message.contains("no supported javascript runtime")
            || message.contains("javascript runtime could not be found")
            || message.contains("javascript challenge")
            || message.contains("challenge solver scripts")
            || message.contains("signature extraction failed")
            || message.contains("nsig extraction failed"))
    {
        "This media site needs JavaScript challenge solving, but the bundled Deno runtime is missing. Restore or reinstall the Deno dependency and try again.".to_owned()
    } else {
        readable_error(value)
    }
}

async fn verify_thumbnail_header(path: &Path) -> Result<()> {
    let mut file = tokio::fs::File::open(path).await.context("open downloaded thumbnail")?;
    let mut header = [0_u8; 4096];
    let count = file.read(&mut header).await.context("read downloaded thumbnail header")?;
    if !is_recognized_image_header(&header[..count]) {
        bail!("yt-dlp's thumbnail output is not a recognized image file.");
    }
    Ok(())
}

fn is_recognized_image_header(header: &[u8]) -> bool {
    header.starts_with(b"\x89PNG\r\n\x1a\n")
        || header.starts_with(b"\xff\xd8\xff")
        || header.starts_with(b"GIF87a")
        || header.starts_with(b"GIF89a")
        || header.starts_with(b"BM")
        || header.starts_with(b"II*\0")
        || header.starts_with(b"MM\0*")
        || header.starts_with(b"II+\0")
        || header.starts_with(b"MM\0+")
        || (header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP")
        || (header.len() >= 12
            && &header[4..8] == b"ftyp"
            && ["avif", "avis", "heic", "heix"]
                .iter()
                .any(|brand| &header[8..12] == brand.as_bytes()))
        || header.windows(4).any(|window| window == b"<svg")
}

fn url_host(value: &str) -> String {
    // Parse the URL instead of slicing its authority. A valid URL may put a query
    // or fragment directly after the host without a slash; string slicing could
    // then leak signed URL parameters into debug logs.
    url::Url::parse(value)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependencies::DependencyPaths;

    #[test]
    fn chapter_splitting_uses_an_isolated_template_and_rejects_incompatible_options() {
        let root = std::env::temp_dir().join(format!("yt-save-chapters-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ffmpeg = root.join("ffmpeg.exe");
        let ffprobe = root.join("ffprobe.exe");
        std::fs::write(&ffmpeg, b"fixture").unwrap();
        std::fs::write(&ffprobe, b"fixture").unwrap();
        let engine = DownloadEngine::new(
            DependencyPaths {
                directory: root.clone(),
                yt_dlp: root.join("yt-dlp.exe"),
                deno: root.join("deno.exe"),
                ffmpeg,
                ffprobe,
            },
            root.clone(),
        );
        let job_id = uuid::Uuid::new_v4().to_string();
        let options = DownloadOptions::default()
            .with_collision_policy(FileCollisionPolicy::Preserve, &job_id)
            .with_split_chapters(true);
        let command =
            engine.download_command("https://example.test/video", None, options.clone()).unwrap();
        let args: Vec<_> =
            command.as_std().get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert!(args.iter().any(|arg| arg == "--split-chapters"));
        assert!(args.iter().any(|arg| arg.starts_with(&format!("chapter:Chapters/{job_id}/"))));
        assert!(
            args.iter()
                .any(|arg| arg == &format!("after_move:{CHAPTER_OUTPUT_PREFIX}%(chapters)j"))
        );
        assert!(
            engine
                .download_command(
                    "https://example.test/video",
                    None,
                    options.with_time_range(Some(1.0), None)
                )
                .is_err()
        );
        assert!(
            engine
                .download_command(
                    "https://example.test/video",
                    None,
                    DownloadOptions::default().with_split_chapters(true)
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn video_output_preferences_sort_and_remux_only_video_jobs() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ffmpeg = root.join("ffmpeg.exe");
        std::fs::write(&ffmpeg, b"fixture").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp: root.join("yt-dlp.exe"),
            deno: root.join("deno.exe"),
            ffmpeg: ffmpeg.clone(),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, root.clone());
        let arguments = |mode, codec, container| {
            engine
                .download_command(
                    "https://example.test/video",
                    None,
                    DownloadOptions::new(mode, AudioFormat::Original, AudioQuality::Best)
                        .with_video_output_preferences(codec, container),
                )
                .unwrap()
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        for (codec, expected) in [
            (VideoCodecPreference::H264, "vcodec:h264"),
            (VideoCodecPreference::H265, "vcodec:h265"),
            (VideoCodecPreference::Vp9, "vcodec:vp9"),
            (VideoCodecPreference::Av1, "vcodec:av01"),
        ] {
            let args = arguments(DownloadMode::Video, codec, VideoContainer::Mkv);
            let sort = args.iter().position(|arg| arg == "--format-sort").unwrap();
            assert_eq!(args[sort + 1], expected);
            let remux = args.iter().position(|arg| arg == "--remux-video").unwrap();
            assert_eq!(args[remux + 1], "mkv");
        }
        let audio =
            arguments(DownloadMode::AudioOnly, VideoCodecPreference::H264, VideoContainer::Mp4);
        assert!(!audio.iter().any(|arg| arg == "--format-sort" || arg == "--remux-video"));
        std::fs::remove_file(ffmpeg).unwrap();
        assert!(
            engine
                .download_command(
                    "https://example.test/video",
                    None,
                    DownloadOptions::default().with_video_output_preferences(
                        VideoCodecPreference::Automatic,
                        VideoContainer::Mp4
                    ),
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn logged_url_host_excludes_credentials_ports_queries_and_fragments() {
        assert_eq!(
            url_host("https://user:password@media.example.test:8443?token=secret#fragment"),
            "media.example.test"
        );
        assert_eq!(url_host("not a URL with secret=private"), "unknown");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn yt_dlp_receives_a_temporary_cookie_path_without_cookie_values_in_arguments() {
        use crate::cookie_auth::CookieRecord;

        let root =
            std::env::temp_dir().join(format!("yt-save-engine-cookie-{}", uuid::Uuid::new_v4()));
        let cookie_store = CookieStore::new(root.clone());
        cookie_store
            .save_for_url(
                "https://media.example.test/watch",
                &[CookieRecord {
                    domain: "media.example.test".to_owned(),
                    path: "/".to_owned(),
                    name: "session".to_owned(),
                    value: "sensitive-session-value".to_owned(),
                    secure: true,
                    http_only: true,
                    expires: 1_800_000_000,
                }],
            )
            .expect("protect cookie jar");
        let engine = DownloadEngine::new(
            DependencyPaths {
                directory: PathBuf::new(),
                yt_dlp: PathBuf::new(),
                deno: PathBuf::new(),
                ffmpeg: PathBuf::new(),
                ffprobe: PathBuf::new(),
            },
            PathBuf::new(),
        )
        .with_cookie_store(cookie_store);
        let mut command = engine.base_command();
        let lease = engine
            .attach_cookie_lease("https://media.example.test/watch", &mut command)
            .await
            .expect("prepare cookie lease")
            .expect("saved cookie lease");
        let expected_path = lease.lease.path().to_string_lossy().into_owned();
        let arguments = command
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let cookies_index = arguments.iter().position(|argument| argument == "--cookies").unwrap();
        assert_eq!(arguments.get(cookies_index + 1), Some(&expected_path));
        assert!(!arguments.iter().any(|argument| argument.contains("sensitive-session-value")));

        let second_engine = engine.clone();
        let mut second_lease = tokio::spawn(async move {
            let mut second_command = second_engine.base_command();
            second_engine
                .attach_cookie_lease("https://media.example.test/another", &mut second_command)
                .await
                .expect("prepare second cookie lease")
                .expect("second saved cookie lease")
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut second_lease)
                .await
                .is_err()
        );
        lease.finish().expect("refresh protected cookie jar");
        second_lease
            .await
            .expect("second cookie lease task")
            .finish()
            .expect("refresh second protected cookie jar");
        std::fs::remove_dir_all(root).expect("remove test cookie files");
    }

    #[tokio::test]
    async fn update_shutdown_rejects_late_process_starts_and_can_recover() {
        let engine = DownloadEngine::new(
            DependencyPaths {
                directory: PathBuf::new(),
                yt_dlp: PathBuf::new(),
                deno: PathBuf::new(),
                ffmpeg: PathBuf::new(),
                ffprobe: PathBuf::new(),
            },
            PathBuf::new(),
        );

        assert!(engine.ensure_yt_dlp_processes_enabled().is_ok());
        engine.stop_accepting_yt_dlp_processes();
        assert!(engine.ensure_yt_dlp_processes_enabled().is_err());
        assert!(engine.lock_for_yt_dlp_process().await.is_err());
        engine.resume_accepting_yt_dlp_processes();
        assert!(engine.ensure_yt_dlp_processes_enabled().is_ok());
        assert!(engine.lock_for_yt_dlp_process().await.is_ok());
    }

    #[test]
    fn parses_machine_readable_progress_without_fabricating_totals() {
        let update = parse_progress_line("downloading|500|1000|NA|250|2").unwrap();
        assert_eq!(update.downloaded_bytes, Some(500));
        assert_eq!(update.total_bytes, Some(1000));
        assert_eq!(update.percent(), Some(50.0));

        let unknown = parse_progress_line("downloading|500|NA|NA|NA|NA").unwrap();
        assert_eq!(unknown.percent(), None);
        assert_eq!(unknown.speed_bytes_per_second, None);
    }

    #[test]
    fn output_validation_recognizes_common_image_formats_and_rejects_other_files() {
        for header in [
            &b"\x89PNG\r\n\x1a\nimage"[..],
            &b"\xff\xd8\xff\xe0jpeg"[..],
            &b"GIF89a"[..],
            &b"RIFF0000WEBP"[..],
            &b"<svg xmlns=\"http://www.w3.org/2000/svg\">"[..],
        ] {
            assert!(is_recognized_image_header(header));
        }
        assert!(!is_recognized_image_header(b"not an image"));
    }

    #[tokio::test]
    async fn output_validation_rejects_empty_or_invalid_metadata_and_accepts_json_objects() {
        let root = std::env::temp_dir().join(format!("yt-save-output-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let engine = DownloadEngine::new(
            DependencyPaths {
                directory: root.clone(),
                yt_dlp: root.join("yt-dlp.exe"),
                deno: root.join("deno.exe"),
                ffmpeg: root.join("ffmpeg.exe"),
                ffprobe: root.join("ffprobe.exe"),
            },
            root.clone(),
        );

        let empty = root.join("empty.info.json");
        std::fs::write(&empty, []).unwrap();
        assert!(
            engine
                .verify_download_output(
                    DownloadMode::MetadataOnly,
                    Some(empty.to_string_lossy().into_owned()),
                    &root,
                )
                .await
                .is_err()
        );

        let invalid = root.join("invalid.info.json");
        std::fs::write(&invalid, b"not json").unwrap();
        assert!(
            engine
                .verify_download_output(
                    DownloadMode::MetadataOnly,
                    Some(invalid.to_string_lossy().into_owned()),
                    &root,
                )
                .await
                .is_err()
        );

        let valid = root.join("valid.info.json");
        std::fs::write(&valid, br#"{"id":"fixture","title":"Fixture"}"#).unwrap();
        let verified = engine
            .verify_download_output(
                DownloadMode::MetadataOnly,
                Some(valid.to_string_lossy().into_owned()),
                &root,
            )
            .await
            .unwrap();
        assert_eq!(PathBuf::from(verified), valid);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_process_tree_termination_uses_pid_argument_without_shell_interpolation() {
        assert_eq!(
            taskkill_arguments(4242),
            ["/PID".to_owned(), "4242".to_owned(), "/T".to_owned(), "/F".to_owned(),]
        );
    }

    #[test]
    fn stop_signals_produce_distinct_paused_and_canceled_outcomes() {
        assert!(matches!(outcome_for_signal::<()>(JobSignal::Pause), EngineOutcome::Paused));
        assert!(matches!(outcome_for_signal::<()>(JobSignal::Cancel), EngineOutcome::Canceled));
    }

    #[test]
    fn missing_deno_does_not_block_non_youtube_extractors() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, root.clone());
        let arguments = engine
            .base_command()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!arguments.iter().any(|argument| argument == "--js-runtimes"));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn playlist_page_inspection_uses_global_ranges_and_rejects_unsafe_ranges() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, root.clone());
        let args = |start, end| {
            engine
                .inspect_command("https://example.test/playlist", None, Some(start), Some(end))
                .unwrap()
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        for (start, end) in [(51, 100), (101, 150)] {
            let arguments = args(start, end);
            let start_flag =
                arguments.iter().position(|argument| argument == "--playlist-start").unwrap();
            let end_flag =
                arguments.iter().position(|argument| argument == "--playlist-end").unwrap();
            assert_eq!(
                arguments.get(start_flag + 1).map(String::as_str),
                Some(start.to_string().as_str())
            );
            assert_eq!(
                arguments.get(end_flag + 1).map(String::as_str),
                Some(end.to_string().as_str())
            );
        }

        assert!(
            engine.inspect_command("https://example.test/list", None, Some(0), Some(50)).is_err()
        );
        assert!(
            engine.inspect_command("https://example.test/list", None, Some(51), Some(50)).is_err()
        );
        assert!(
            engine.inspect_command("https://example.test/list", None, Some(1), Some(51)).is_err()
        );
        assert!(engine.inspect_command("https://example.test/list", None, Some(1), None).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bundled_deno_is_passed_to_yt_dlp_for_full_javascript_support() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        let deno = root.join("deno.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        std::fs::write(&deno, b"test runtime placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: deno.clone(),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, root.clone());
        let arguments = engine
            .base_command()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(arguments.first().map(String::as_str), Some("--js-runtimes"));
        let expected_runtime = format!("deno:{}", deno.display());
        assert_eq!(arguments.get(1).map(String::as_str), Some(expected_runtime.as_str()));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn download_command_uses_playlist_folder_fallback_and_configured_output_path() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let output_directory = root.join("downloads");
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, output_directory.clone());
        std::fs::create_dir_all(&output_directory).unwrap();
        let arguments = engine
            .download_command(
                "https://example.test/watch/123",
                None,
                DownloadOptions::default().with_concurrent_fragments(4),
            )
            .unwrap()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(!arguments.iter().any(|argument| argument == "--playlist-items"));
        assert!(arguments.iter().any(|argument| argument == "--continue"));
        assert!(!arguments.iter().any(|argument| argument == "--limit-rate"));
        let fragment_flag =
            arguments.iter().position(|argument| argument == "--concurrent-fragments").unwrap();
        assert_eq!(arguments.get(fragment_flag + 1).map(String::as_str), Some("4"));

        let limited_arguments = engine
            .download_command(
                "https://example.test/watch/123",
                None,
                DownloadOptions::default().with_download_speed_limit(2_000_000),
            )
            .unwrap()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let rate_flag =
            limited_arguments.iter().position(|argument| argument == "--limit-rate").unwrap();
        assert_eq!(limited_arguments.get(rate_flag + 1).map(String::as_str), Some("2000000"));

        let output_flag = arguments.iter().position(|argument| argument == "--output").unwrap();
        assert_eq!(arguments.get(output_flag + 1).map(String::as_str), Some(OUTPUT_TEMPLATE));

        let custom_arguments = engine
            .download_command(
                "https://example.test/watch/123",
                None,
                DownloadOptions::default()
                    .with_filename_template("{creator} - {title} [{id}]".to_owned()),
            )
            .unwrap()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let custom_output_flag =
            custom_arguments.iter().position(|argument| argument == "--output").unwrap();
        assert_eq!(
            custom_arguments.get(custom_output_flag + 1).map(String::as_str),
            Some("%(playlist_title|.)s/%(uploader)s - %(title)s [%(id)s].%(ext)s")
        );

        let job_id = "e47d5fb0-1521-4ed7-ae9c-14abdf93db11";
        for policy in [
            FileCollisionPolicy::Preserve,
            FileCollisionPolicy::Replace,
            FileCollisionPolicy::SeparateCopy,
        ] {
            let args = engine
                .download_command(
                    "https://example.test/watch/123",
                    None,
                    DownloadOptions::default().with_collision_policy(policy, job_id),
                )
                .unwrap()
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let output = &args[args.iter().position(|arg| arg == "--output").unwrap() + 1];
            if policy == FileCollisionPolicy::Replace {
                assert!(args.iter().any(|arg| arg == "--force-overwrites"));
                assert!(args.iter().any(|arg| arg == "--no-continue"));
            } else {
                assert!(args.iter().any(|arg| arg == "--no-overwrites"));
                assert!(args.iter().any(|arg| arg == "--continue"));
            }
            assert_eq!(output.contains(job_id), policy == FileCollisionPolicy::SeparateCopy);
        }
        assert!(
            engine
                .download_command(
                    "https://example.test/watch/123",
                    None,
                    DownloadOptions::default()
                        .with_collision_policy(FileCollisionPolicy::SeparateCopy, "invalid"),
                )
                .is_err()
        );

        let invalid_template = engine.download_command(
            "https://example.test/watch/123",
            None,
            DownloadOptions::default().with_filename_template("../{title}".to_owned()),
        );
        assert!(invalid_template.is_err());
        let paths_flag = arguments.iter().position(|argument| argument == "--paths").unwrap();
        assert_eq!(
            arguments.get(paths_flag + 1).map(String::as_str),
            Some(format!("home:{}", output_directory.display()).as_str())
        );
        assert_eq!(arguments.last().map(String::as_str), Some("https://example.test/watch/123"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ffprobe_validation_requires_streams_for_the_selected_mode() {
        assert!(media_streams_match_mode(DownloadMode::Video, true, true));
        assert!(!media_streams_match_mode(DownloadMode::Video, true, false));
        assert!(!media_streams_match_mode(DownloadMode::Video, false, true));
        assert!(media_streams_match_mode(DownloadMode::VideoOnly, true, false));
        assert!(!media_streams_match_mode(DownloadMode::VideoOnly, false, true));
        assert!(media_streams_match_mode(DownloadMode::AudioOnly, false, true));
        assert!(!media_streams_match_mode(DownloadMode::AudioOnly, true, false));
    }

    #[test]
    fn subtitle_command_selects_language_type_and_converts_to_requested_sidecar_format() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        std::fs::write(root.join("ffmpeg.exe"), b"test ffmpeg placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, root.clone());
        let arguments = engine
            .download_command(
                "https://example.test/watch/123",
                None,
                DownloadOptions::new(
                    DownloadMode::SubtitlesOnly,
                    AudioFormat::Original,
                    AudioQuality::Best,
                )
                .with_subtitle_options(
                    "en,fr".to_owned(),
                    SubtitleFormat::Srt,
                    true,
                ),
            )
            .unwrap()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        for flag in ["--skip-download", "--write-subs", "--write-auto-subs"] {
            assert!(arguments.iter().any(|argument| argument == flag));
        }
        assert!(!arguments.iter().any(|argument| argument == "--format"));
        let language_flag =
            arguments.iter().position(|argument| argument == "--sub-langs").unwrap();
        assert_eq!(arguments.get(language_flag + 1).map(String::as_str), Some("en,fr"));
        let format_flag =
            arguments.iter().position(|argument| argument == "--convert-subs").unwrap();
        assert_eq!(arguments.get(format_flag + 1).map(String::as_str), Some("srt"));
        assert!(arguments.iter().any(|argument| argument.contains("requested_subtitles")));
        assert!(
            engine
                .download_command(
                    "https://example.test/playlist",
                    Some(2),
                    DownloadOptions::new(
                        DownloadMode::SubtitlesOnly,
                        AudioFormat::Original,
                        AudioQuality::Best
                    ),
                )
                .is_err()
        );
        assert!(
            engine
                .download_command(
                    "https://example.test/watch/123",
                    None,
                    DownloadOptions::new(
                        DownloadMode::SubtitlesOnly,
                        AudioFormat::Original,
                        AudioQuality::Best
                    )
                    .with_subtitle_options(
                        "en;--exec".to_owned(),
                        SubtitleFormat::Vtt,
                        false
                    ),
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn requested_subtitle_output_marker_extracts_a_sidecar_path() {
        let value = r#"{"en":{"ext":"srt","filepath":"C:/Media/clip.en.srt"}}"#;
        let mut output_path = None;
        process_download_line(
            &format!("{SUBTITLE_OUTPUT_PREFIX}{value}"),
            &mut output_path,
            &mut |_| {},
        );
        assert_eq!(output_path.as_deref(), Some("C:/Media/clip.en.srt"));
        assert_eq!(parse_requested_subtitle_path("not json"), None);
    }

    #[test]
    fn download_command_uses_per_job_destination_and_rejects_missing_folders() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let default_directory = root.join("default");
        let selected_directory = root.join("selected");
        std::fs::create_dir_all(&default_directory).unwrap();
        std::fs::create_dir_all(&selected_directory).unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, default_directory.clone());
        let args = engine
            .download_command(
                "https://example.test/watch/123",
                None,
                DownloadOptions::default().with_output_directory(selected_directory.clone()),
            )
            .unwrap()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let paths_flag = args.iter().position(|argument| argument == "--paths").unwrap();
        assert_eq!(
            args.get(paths_flag + 1).map(String::as_str),
            Some(format!("home:{}", selected_directory.display()).as_str())
        );

        let missing_directory = root.join("missing");
        assert!(
            engine
                .download_command(
                    "https://example.test/watch/123",
                    None,
                    DownloadOptions::default().with_output_directory(missing_directory),
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn time_range_uses_a_decimal_section_and_distinct_output_name() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ffmpeg = root.join("ffmpeg.exe");
        std::fs::write(&ffmpeg, b"fixture").unwrap();
        let engine = DownloadEngine::new(
            DependencyPaths {
                directory: root.clone(),
                yt_dlp: root.join("yt-dlp.exe"),
                deno: root.join("deno.exe"),
                ffmpeg,
                ffprobe: root.join("ffprobe.exe"),
            },
            root.clone(),
        );
        let args = engine
            .download_command(
                "https://example.test/watch",
                None,
                DownloadOptions::default().with_time_range(Some(0.001), Some(12.25)),
            )
            .unwrap()
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let section = args.iter().position(|arg| arg == "--download-sections").unwrap();
        assert_eq!(args[section + 1], "*0.001-12.25");
        assert!(args.iter().any(|arg| arg.contains("[range 0.001-12.25]")));
        assert!(
            engine
                .download_command(
                    "https://example.test/watch",
                    None,
                    DownloadOptions::default().with_time_range(Some(10.0), Some(2.0))
                )
                .is_err()
        );
        assert!(
            engine
                .download_command(
                    "https://example.test/list",
                    Some(1),
                    DownloadOptions::default().with_time_range(Some(1.0), None)
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embedding_subtitles_requires_tools_and_selects_requested_captions() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp: root.join("yt-dlp.exe"),
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies.clone(), root.clone());
        let options = DownloadOptions::default().with_embed_subtitles(true).with_subtitle_options(
            "en,fr".to_owned(),
            SubtitleFormat::Srt,
            true,
        );
        assert!(
            engine.download_command("https://example.test/watch", None, options.clone()).is_err()
        );
        std::fs::write(&dependencies.ffmpeg, b"fixture").unwrap();
        std::fs::write(&dependencies.ffprobe, b"fixture").unwrap();
        let args = engine
            .download_command("https://example.test/watch", None, options)
            .unwrap()
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        for flag in ["--write-subs", "--write-auto-subs", "--embed-subs", "--convert-subs"] {
            assert!(args.iter().any(|arg| arg == flag));
        }
        let index = args.iter().position(|arg| arg == "--sub-langs").unwrap();
        assert_eq!(args[index + 1], "en,fr");
        assert!(
            engine
                .download_command(
                    "https://example.test/watch",
                    None,
                    DownloadOptions::new(
                        DownloadMode::AudioOnly,
                        AudioFormat::Original,
                        AudioQuality::Best
                    )
                    .with_embed_subtitles(true)
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn embedding_metadata_requires_ffmpeg_and_a_media_mode() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ffmpeg = root.join("ffmpeg.exe");
        let engine = DownloadEngine::new(
            DependencyPaths {
                directory: root.clone(),
                yt_dlp: root.join("yt-dlp.exe"),
                deno: root.join("deno.exe"),
                ffmpeg: ffmpeg.clone(),
                ffprobe: root.join("ffprobe.exe"),
            },
            root.clone(),
        );
        let options = DownloadOptions::default().with_embed_metadata(true);
        assert!(
            engine.download_command("https://example.test/watch", None, options.clone()).is_err()
        );
        std::fs::write(ffmpeg, b"fixture").unwrap();
        let args = engine
            .download_command("https://example.test/watch", None, options)
            .unwrap()
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(args.iter().any(|arg| arg == "--embed-metadata"));
        assert!(
            engine
                .download_command(
                    "https://example.test/watch",
                    None,
                    DownloadOptions::new(
                        DownloadMode::MetadataOnly,
                        AudioFormat::Original,
                        AudioQuality::Best
                    )
                    .with_embed_metadata(true)
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn selected_playlist_item_index_is_passed_to_inspection_and_download_only_for_selected_jobs() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, root.clone());
        let args = |command: Command| {
            command
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        let ordinary_inspection = args(
            engine.inspect_command("https://example.test/playlist", None, None, Some(50)).unwrap(),
        );
        assert!(!ordinary_inspection.iter().any(|arg| arg == "--playlist-items"));

        let selected_inspection = args(
            engine
                .inspect_command("https://example.test/playlist", Some(7), None, Some(50))
                .unwrap(),
        );
        let inspection_end =
            selected_inspection.iter().position(|arg| arg == "--playlist-end").unwrap();
        assert_eq!(selected_inspection.get(inspection_end + 1).map(String::as_str), Some("50"));
        let subscription_inspection = args(
            engine.inspect_command("https://example.test/playlist", None, None, None).unwrap(),
        );
        assert!(!subscription_inspection.iter().any(|arg| arg == "--playlist-end"));
        let selected_download = args(
            engine
                .download_command(
                    "https://example.test/playlist",
                    Some(7),
                    DownloadOptions::default(),
                )
                .unwrap(),
        );
        for arguments in [&selected_inspection, &selected_download] {
            let option = arguments.iter().position(|arg| arg == "--playlist-items").unwrap();
            assert_eq!(arguments.get(option + 1).map(String::as_str), Some("7"));
        }

        assert!(
            engine.inspect_command("https://example.test/list", Some(0), None, Some(50)).is_err()
        );
        assert!(
            engine
                .download_command(
                    "https://example.test/list",
                    Some(-2),
                    DownloadOptions::default(),
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn audio_command_selects_original_source_or_structured_ffmpeg_conversion() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        std::fs::write(&dependencies.ffmpeg, b"test executable placeholder").unwrap();
        std::fs::write(&dependencies.ffprobe, b"test executable placeholder").unwrap();
        let engine = DownloadEngine::new(dependencies, root.clone());
        let args = |mode, format, quality| {
            engine
                .download_command(
                    "https://example.test/audio",
                    None,
                    DownloadOptions::new(mode, format, quality),
                )
                .unwrap()
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        let original = args(DownloadMode::AudioOnly, AudioFormat::Original, AudioQuality::K192);
        let original_format = original.iter().position(|arg| arg == "--format").unwrap();
        assert_eq!(original.get(original_format + 1).map(String::as_str), Some("bestaudio"));
        assert!(!original.iter().any(|arg| arg == "--extract-audio"));
        assert!(!original.iter().any(|arg| arg == "--audio-format"));
        assert!(!original.iter().any(|arg| arg == "--audio-quality"));

        for (format, yt_dlp_format) in [
            (AudioFormat::Mp3, "mp3"),
            (AudioFormat::M4a, "m4a"),
            (AudioFormat::Opus, "opus"),
            (AudioFormat::Aac, "aac"),
            (AudioFormat::Alac, "alac"),
            (AudioFormat::Flac, "flac"),
            (AudioFormat::Vorbis, "vorbis"),
            (AudioFormat::Wav, "wav"),
        ] {
            let converted = args(DownloadMode::AudioOnly, format, AudioQuality::K192);
            assert!(converted.iter().any(|arg| arg == "--extract-audio"));
            let format_flag = converted.iter().position(|arg| arg == "--audio-format").unwrap();
            assert_eq!(converted.get(format_flag + 1).map(String::as_str), Some(yt_dlp_format));
            if format.supports_quality_setting() {
                let quality_flag =
                    converted.iter().position(|arg| arg == "--audio-quality").unwrap();
                assert_eq!(converted.get(quality_flag + 1).map(String::as_str), Some("192K"));
            } else {
                assert!(!converted.iter().any(|arg| arg == "--audio-quality"));
            }
        }

        let video = args(DownloadMode::Video, AudioFormat::Mp3, AudioQuality::K192);
        let video_format = video.iter().position(|arg| arg == "--format").unwrap();
        assert_eq!(video.get(video_format + 1).map(String::as_str), Some("bv*+ba/b"));
        assert!(!video.iter().any(|arg| arg == "--extract-audio"));
        assert!(!video.iter().any(|arg| arg == "--audio-quality"));

        let audio_ignores_video_quality = engine
            .download_command(
                "https://example.test/audio",
                None,
                DownloadOptions::new(
                    DownloadMode::AudioOnly,
                    AudioFormat::Original,
                    AudioQuality::Best,
                )
                .with_video_quality(VideoQuality::P2160),
            )
            .unwrap()
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let audio_format_flag =
            audio_ignores_video_quality.iter().position(|arg| arg == "--format").unwrap();
        assert_eq!(
            audio_ignores_video_quality.get(audio_format_flag + 1).map(String::as_str),
            Some("bestaudio")
        );

        for quality in [
            VideoQuality::Best,
            VideoQuality::P2160,
            VideoQuality::P1440,
            VideoQuality::P1080,
            VideoQuality::P720,
            VideoQuality::P480,
            VideoQuality::P360,
            VideoQuality::Lowest,
        ] {
            let arguments = engine
                .download_command(
                    "https://example.test/video",
                    None,
                    DownloadOptions::new(
                        DownloadMode::Video,
                        AudioFormat::Original,
                        AudioQuality::Best,
                    )
                    .with_video_quality(quality),
                )
                .unwrap()
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let format_flag = arguments.iter().position(|arg| arg == "--format").unwrap();
            assert_eq!(
                arguments.get(format_flag + 1).map(String::as_str),
                Some(quality.yt_dlp_format())
            );
        }
        for quality in [
            VideoQuality::Best,
            VideoQuality::P2160,
            VideoQuality::P1440,
            VideoQuality::P1080,
            VideoQuality::P720,
            VideoQuality::P480,
            VideoQuality::P360,
            VideoQuality::Lowest,
        ] {
            let arguments = engine
                .download_command(
                    "https://example.test/video-only",
                    None,
                    DownloadOptions::new(
                        DownloadMode::VideoOnly,
                        AudioFormat::Original,
                        AudioQuality::Best,
                    )
                    .with_video_quality(quality),
                )
                .unwrap()
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let format_flag = arguments.iter().position(|arg| arg == "--format").unwrap();
            let selector = arguments.get(format_flag + 1).map(String::as_str).unwrap();
            assert_eq!(selector, quality.yt_dlp_video_only_format());
            assert!(!selector.contains("audio"));
            assert!(!selector.contains('/'));
            assert!(!arguments.iter().any(|arg| {
                matches!(arg.as_str(), "--extract-audio" | "--audio-format" | "--audio-quality")
            }));
        }
        for (mode, format_id) in [
            (DownloadMode::Video, "combined-1"),
            (DownloadMode::VideoOnly, "video-137"),
            (DownloadMode::AudioOnly, "audio-140"),
        ] {
            let arguments = engine
                .download_command(
                    "https://example.test/media",
                    None,
                    DownloadOptions::new(mode, AudioFormat::Original, AudioQuality::Best)
                        .with_selected_format_id(Some(format_id.to_owned())),
                )
                .unwrap()
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let format_flag = arguments.iter().position(|arg| arg == "--format").unwrap();
            assert_eq!(arguments.get(format_flag + 1).map(String::as_str), Some(format_id));
        }
        assert!(
            engine
                .download_command(
                    "https://example.test/media",
                    None,
                    DownloadOptions::new(
                        DownloadMode::Video,
                        AudioFormat::Original,
                        AudioQuality::Best,
                    )
                    .with_selected_format_id(Some("137/140".to_owned())),
                )
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn converted_lossy_audio_passes_best_and_bitrate_qualities_as_separate_arguments() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        std::fs::write(&dependencies.ffmpeg, b"test executable placeholder").unwrap();
        std::fs::write(&dependencies.ffprobe, b"test executable placeholder").unwrap();
        let engine = DownloadEngine::new(dependencies, root.clone());
        for (quality, expected) in [
            (AudioQuality::Best, "0"),
            (AudioQuality::K320, "320K"),
            (AudioQuality::K192, "192K"),
            (AudioQuality::K128, "128K"),
        ] {
            let arguments = engine
                .download_command(
                    "https://example.test/audio",
                    None,
                    DownloadOptions::new(DownloadMode::AudioOnly, AudioFormat::Mp3, quality),
                )
                .unwrap()
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let quality_flag = arguments.iter().position(|arg| arg == "--audio-quality").unwrap();
            assert_eq!(arguments.get(quality_flag + 1).map(String::as_str), Some(expected));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn audio_conversion_reports_missing_ffmpeg_and_ffprobe_before_spawn() {
        let root = std::env::temp_dir().join(format!("yt-save-engine-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let yt_dlp = root.join("yt-dlp.exe");
        std::fs::write(&yt_dlp, b"test executable placeholder").unwrap();
        let dependencies = DependencyPaths {
            directory: root.clone(),
            yt_dlp,
            deno: root.join("deno.exe"),
            ffmpeg: root.join("ffmpeg.exe"),
            ffprobe: root.join("ffprobe.exe"),
        };
        let engine = DownloadEngine::new(dependencies, root.clone());
        assert!(
            engine
                .download_command(
                    "https://example.test/audio",
                    None,
                    DownloadOptions::new(
                        DownloadMode::AudioOnly,
                        AudioFormat::Original,
                        AudioQuality::Best,
                    ),
                )
                .is_ok()
        );
        let error = match engine.download_command(
            "https://example.test/audio",
            None,
            DownloadOptions::new(DownloadMode::AudioOnly, AudioFormat::Mp3, AudioQuality::Best),
        ) {
            Ok(_) => panic!("conversion should reject missing bundled FFmpeg tools"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("requires the bundled FFmpeg and FFprobe"));
        assert!(error.to_string().contains("FFmpeg and FFprobe are missing"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn yt_dlp_errors_do_not_echo_private_media_urls() {
        let error =
            readable_error("ERROR: failed at https://media.example/watch?token=private-value");
        assert!(!error.contains("media.example"));
        assert!(!error.contains("private-value"));
        assert_eq!(
            readable_error("ERROR: Unsupported URL: https://example.test/x"),
            "yt-dlp does not currently support this URL."
        );
    }

    #[test]
    fn unavailable_format_error_explains_that_the_selected_mode_or_quality_must_change() {
        assert_eq!(
            readable_error("ERROR: [site] Requested format is not available. Use --list-formats"),
            "No available media format matches the selected download mode and quality. Choose a lower quality or another mode."
        );
    }

    #[test]
    fn only_transient_network_server_and_rate_limit_errors_are_retryable() {
        for message in [
            "ERROR: HTTP Error 503: Service Unavailable",
            "ERROR: HTTP Error 429: Too Many Requests",
            "ERROR: connection reset by peer",
            "ERROR: [WinError 10054] An existing connection was forcibly closed by the remote host",
            "ERROR: [WinError 10060] A connection attempt failed",
            "ERROR: [WinError 10051] Network is unreachable",
            "ERROR: Temporary failure in name resolution",
            "ERROR: [Errno 11001] getaddrinfo failed",
            "ERROR: [Errno -2] Name or service not known",
        ] {
            let error = yt_dlp_error(message);
            assert!(is_retryable_engine_error(&error), "{message}");
            assert!(!error.to_string().contains("example.test"));
        }

        for message in [
            "ERROR: Unsupported URL: https://example.test/watch",
            "ERROR: HTTP Error 404: Not Found",
            "ERROR: Sign in to confirm your age",
            "ERROR: ffmpeg not found",
        ] {
            let error = yt_dlp_error(message);
            assert!(!is_retryable_engine_error(&error), "{message}");
        }
    }

    #[test]
    fn unavailable_ffmpeg_errors_are_not_reported_as_missing_media() {
        let error = readable_error(
            "ERROR: Postprocessing: ffmpeg not found. Please install or provide the path using --ffmpeg-location",
        );
        assert!(error.contains("Media processing needs the bundled FFmpeg and FFprobe"));
        assert!(!error.contains("media was not found"));
    }
}

#[cfg(test)]
mod artwork_validation_tests {
    use super::has_artwork_stream;
    use serde_json::json;

    #[test]
    fn artwork_requires_an_attached_picture_or_image_attachment() {
        assert!(has_artwork_stream(&json!({"streams": [
            {"codec_type":"video", "disposition":{"attached_pic":1}}
        ]})));
        assert!(has_artwork_stream(&json!({"streams": [
            {"codec_type":"attachment", "tags":{"mimetype":"image/jpeg"}}
        ]})));
        assert!(!has_artwork_stream(&json!({"streams": [
            {"codec_type":"video", "disposition":{"attached_pic":0}},
            {"codec_type":"attachment", "tags":{"mimetype":"application/octet-stream"}}
        ]})));
    }
}

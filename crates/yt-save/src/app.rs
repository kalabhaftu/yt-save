use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use directories::{ProjectDirs, UserDirs};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc, watch},
    task::JoinSet,
};
use tracing::{error, info, warn};
use uuid::Uuid;

const AUTOMATIC_FORMAT_CHOICE: &str = "Automatic (quality preset)";

pub(crate) mod after_queue;
mod backup;
mod batch_preview;
mod clipboard_popup;
#[cfg(windows)]
mod cookie_login;
mod diagnostics;
mod library;
mod local_convert;
mod local_metadata;
mod local_trim;
mod media_tools;
mod metadata_copy;
mod operation_gate;
mod organization;
mod playlist_queue_rules;
pub(crate) mod power_action;
mod power_controller;
mod preflight;
mod queue_rules;
mod sessions;
mod temp_inspector;
mod transcript;
mod tray;
use library::{
    LibraryCacheEntry, LibraryCacheSignature, library_cache_signature_for, request_library_scan,
};
#[cfg(test)]
use library::{library_row_views_from_cache, scan_library_entries};
use organization::{ensure_organized_directory_exists, organized_download_directory};
use tray::{ShutdownState, cancel_staged_update_helper};

#[cfg(test)]
use crate::LibraryRowData;
use crate::{
    AppTray, ClipboardPopup, DownloadRowData, MainWindow, PlaylistEntryRowData,
    PlaylistSubscriptionEntryRowData, PlaylistSubscriptionRowData,
    app_update::{AppRelease, AppUpdateChannel, CheckOutcome, InstallerKind},
    clipboard_monitor::{ClipboardCandidate, ClipboardMonitor, WorkArea},
    cookie_auth::CookieStore,
    dependencies::DependencyPaths,
    engine::{
        DownloadEngine, DownloadOptions, EngineOutcome, JobSignal, PLAYLIST_PAGE_SIZE,
        ProgressUpdate, engine_failure_kind, engine_retry_after,
    },
    history::download_history_csv,
    model::{
        DownloadMode, DownloadPresets, DownloadRecord, FileCollisionPolicy, MediaFormatOption,
        MediaMetadata, NamedDownloadPreset, PlaylistEntry, PlaylistMediaEntry, SubtitleFormat,
        VideoCodecPreference, VideoContainer, download_speed_limit_label, format_bytes,
        format_duration, format_is_available, is_safe_format_id,
        is_supported_schedule_repeat_interval, normalize_filename_template,
        normalize_subtitle_languages, normalized_host_key, schedule_repeat_interval_from_label,
        schedule_repeat_interval_label, subtitle_languages_available, validate_time_range,
    },
    persistence::{
        DEFAULT_AUTO_RETRY_ATTEMPTS, DEFAULT_CONCURRENT_FRAGMENTS, DEFAULT_MAX_CONCURRENT_PER_HOST,
        MAX_AUTO_RETRY_ATTEMPTS, MAX_CONCURRENT_PER_HOST, PLAYLIST_CHECK_INTERVAL_1_HOUR,
        PLAYLIST_CHECK_INTERVAL_6_HOURS, PLAYLIST_CHECK_INTERVAL_7_DAYS,
        PLAYLIST_CHECK_INTERVAL_12_HOURS, PLAYLIST_CHECK_INTERVAL_24_HOURS,
        PLAYLIST_CHECK_INTERVAL_MANUAL, PlaylistSubscription, PlaylistSubscriptionEntry,
        PlaylistSubscriptionEntryInput, PlaylistSubscriptionQueueItem, QueueMove, Store,
        TrayPreferences,
    },
};

#[cfg(windows)]
use crate::CookieLoginWindow;

enum UiEvent {
    Refresh,
    FilterHistory(String),
    FilterLibrary(String),
    LibraryFilter(String),
    LibrarySort(String),
    LibraryOrganization(LibraryOrganizationAction),
    LibraryView(bool),
    RefreshLibrary,
    LibraryScanComplete {
        generation: u64,
        signature: LibraryCacheSignature,
        result: std::result::Result<Vec<LibraryCacheEntry>, String>,
    },
    Status(String),
    PowerPrompt(power_action::PowerAction),
    Power(power_controller::PowerEvent),
    CookieAuthState {
        generation: u64,
        url: String,
        has_saved: Option<bool>,
        message: Option<String>,
        close_login: bool,
        login_session: Option<u64>,
        refresh_current_url: bool,
    },
    ClipboardCandidate {
        generation: u64,
        candidate: ClipboardCandidate,
    },
    DependencyStatus(String),
    DependencyUpdateState(bool),
    AppUpdateView(AppUpdateUiState),
    ClearPreview {
        request_id: u64,
    },
    Metadata {
        request_id: u64,
        source_url: String,
        display_url: String,
        selection_mode: DownloadMode,
        metadata: Box<MediaMetadata>,
    },
    PlaylistPage {
        request_id: u64,
        start_index: usize,
        end_index: usize,
        select_range: Option<(i64, i64)>,
        result: std::result::Result<Box<MediaMetadata>, String>,
    },
}

#[derive(Default)]
struct PowerUiState {
    pending: Option<power_action::PowerAction>,
    cancel: Option<watch::Sender<bool>>,
    shutdown_ack: Option<watch::Sender<bool>>,
    shutdown_requested: bool,
}

enum LibraryOrganizationAction {
    Filter(String),
    Open(String),
    Favorite(String, bool),
    Create(String),
    Delete(String),
    Member(String, String, bool),
    Annotate(String, String, String),
    Search(String),
    Refresh,
}

#[derive(Clone)]
struct AppUpdateUiState {
    channel: AppUpdateChannel,
    status: String,
    release_notes: String,
    release_url: String,
    available: bool,
    checking: bool,
    downloading: bool,
    install_ready: bool,
    installing: bool,
}

impl AppUpdateUiState {
    fn idle(channel: AppUpdateChannel, status: impl Into<String>) -> Self {
        Self {
            channel,
            status: status.into(),
            release_notes: String::new(),
            release_url: String::new(),
            available: false,
            checking: false,
            downloading: false,
            install_ready: false,
            installing: false,
        }
    }
}

#[derive(Clone)]
struct StagedAppInstaller {
    path: PathBuf,
    kind: InstallerKind,
}

type ActiveJobs = Arc<Mutex<std::collections::HashMap<String, Arc<watch::Sender<JobSignal>>>>>;

fn admit_operation(
    gate: &operation_gate::OperationGate,
    events: &mpsc::UnboundedSender<UiEvent>,
) -> Option<operation_gate::OperationGuard> {
    match gate.try_admit() {
        Ok(guard) => Some(guard),
        Err(reason) => {
            let _ =
                events.send(UiEvent::Status(format!("Work cannot start right now: {reason:?}.")));
            None
        }
    }
}
type ActiveHostCounts = Arc<Mutex<HashMap<String, usize>>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct QueueActionState {
    can_pause_all: bool,
    can_resume_all: bool,
    can_cancel_all: bool,
    can_retry_failed: bool,
}

struct ActiveJobRegistration {
    id: String,
    jobs: ActiveJobs,
    sender: Arc<watch::Sender<JobSignal>>,
}

struct ActiveHostRegistration {
    host_key: String,
    counts: ActiveHostCounts,
}

impl ActiveHostRegistration {
    fn register(host_key: String, counts: ActiveHostCounts) -> Self {
        let mut active = counts.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *active.entry(host_key.clone()).or_default() += 1;
        drop(active);
        Self { host_key, counts }
    }
}

impl Drop for ActiveHostRegistration {
    fn drop(&mut self) {
        let mut active = self.counts.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = active.get_mut(&self.host_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                active.remove(&self.host_key);
            }
        }
    }
}

fn active_host_counts_snapshot(counts: &ActiveHostCounts) -> HashMap<String, usize> {
    counts.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

impl Drop for ActiveJobRegistration {
    fn drop(&mut self) {
        if let Ok(mut jobs) = self.jobs.lock()
            && jobs.get(&self.id).is_some_and(|sender| Arc::ptr_eq(sender, &self.sender))
        {
            jobs.remove(&self.id);
        }
    }
}

#[derive(Clone)]
struct PlaylistSelectionState {
    request_id: u64,
    source_url: String,
    source: String,
    title: String,
    entries: Vec<PlaylistEntry>,
    selected: Vec<bool>,
    next_page_start: usize,
    has_more_entries: bool,
    loading_page: bool,
}

#[derive(Clone)]
struct PlaylistPageLoader {
    operation_gate: operation_gate::OperationGate,
    selection_state: Arc<Mutex<Option<PlaylistSelectionState>>>,
    engine: DownloadEngine,
    handle: tokio::runtime::Handle,
    events: mpsc::UnboundedSender<UiEvent>,
    weak_window: slint::Weak<MainWindow>,
}

#[derive(Clone, Default)]
struct PlaylistSubscriptionReviewState {
    subscription_id: String,
    subscription: Option<PlaylistSubscription>,
    entries: Vec<PlaylistSubscriptionEntry>,
    selected_media_keys: HashSet<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PlaylistSubscriptionCheckResult {
    new_entries: usize,
    auto_queued_entries: usize,
    auto_queue_skipped_for_individual_options: bool,
}

struct PlaylistSubscriptionSchedulerState {
    operation_gate: operation_gate::OperationGate,
    queue_wake: Arc<Notify>,
    dispatch_gate: Arc<AsyncMutex<()>>,
    current_download_presets: Arc<Mutex<DownloadPresets>>,
    review_state: Arc<Mutex<PlaylistSubscriptionReviewState>>,
    check_active: Arc<AtomicBool>,
    weak_window: slint::Weak<MainWindow>,
    events: mpsc::UnboundedSender<UiEvent>,
    shutdown_started: Arc<AtomicBool>,
}

struct PlaylistSubscriptionCheckGuard {
    active: Arc<AtomicBool>,
    window: slint::Weak<MainWindow>,
}

struct BatchEnqueueGuard {
    active: Arc<AtomicBool>,
    window: slint::Weak<MainWindow>,
}

impl PlaylistSubscriptionCheckGuard {
    fn start(active: &Arc<AtomicBool>, window: slint::Weak<MainWindow>) -> Option<Self> {
        active.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).ok()?;
        let weak = window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.set_subscription_checking(true);
            }
        });
        Some(Self { active: active.clone(), window })
    }
}

impl Drop for PlaylistSubscriptionCheckGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        let weak = self.window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.set_subscription_checking(false);
            }
        });
    }
}

impl BatchEnqueueGuard {
    fn start(active: &Arc<AtomicBool>, window: slint::Weak<MainWindow>) -> Option<Self> {
        active.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).ok()?;
        let weak = window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.set_batch_enqueue_in_progress(true);
            }
        });
        Some(Self { active: active.clone(), window })
    }
}

impl Drop for BatchEnqueueGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        let weak = self.window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.set_batch_enqueue_in_progress(false);
            }
        });
    }
}

impl PlaylistSelectionState {
    fn selected_count(&self) -> usize {
        self.selected.iter().filter(|selected| **selected).count()
    }

    fn selectable_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.playlist_index.is_some()).count()
    }
}

fn set_playlist_selection(selection: &mut PlaylistSelectionState, selected: bool) {
    for (entry, selected_entry) in selection.entries.iter().zip(selection.selected.iter_mut()) {
        *selected_entry = selected && entry.playlist_index.is_some();
    }
}

fn select_playlist_range(
    selection: &mut PlaylistSelectionState,
    first_index: i64,
    last_index: i64,
) -> bool {
    if first_index < 1 || last_index < first_index {
        return false;
    }
    let mut matched = false;
    for (entry, selected_entry) in selection.entries.iter().zip(selection.selected.iter_mut()) {
        if entry.playlist_index.is_some_and(|index| (first_index..=last_index).contains(&index)) {
            *selected_entry = true;
            matched = true;
        }
    }
    matched
}

fn playlist_entry_rows(selection: &PlaylistSelectionState) -> Vec<PlaylistEntryRowData> {
    selection
        .entries
        .iter()
        .zip(selection.selected.iter())
        .enumerate()
        .map(|(row_index, (entry, selected))| PlaylistEntryRowData {
            row_index: i32::try_from(row_index).unwrap_or(i32::MAX),
            ordinal: SharedString::from(
                entry.playlist_index.map_or_else(|| "—".to_owned(), |index| index.to_string()),
            ),
            title: SharedString::from(entry.title.as_str()),
            selectable: entry.playlist_index.is_some(),
            selected: *selected,
        })
        .collect()
}

fn playlist_selection_summary(selection: &PlaylistSelectionState) -> SharedString {
    if selection.selectable_count() == 0 {
        SharedString::from("No entries with valid indexes have been loaded.")
    } else {
        SharedString::from(format!(
            "Selected {} of {} loaded entries.",
            selection.selected_count(),
            selection.selectable_count()
        ))
    }
}

fn merge_playlist_page(selection: &mut PlaylistSelectionState, entries: Vec<PlaylistEntry>) {
    for entry in entries {
        let duplicate = entry.playlist_index.is_some_and(|index| {
            selection.entries.iter().any(|loaded| loaded.playlist_index == Some(index))
        });
        if !duplicate {
            selection.entries.push(entry);
            selection.selected.push(false);
        }
    }

    let mut combined = selection
        .entries
        .drain(..)
        .zip(selection.selected.drain(..))
        .enumerate()
        .collect::<Vec<_>>();
    combined.sort_by_key(|(order, (entry, _))| match entry.playlist_index {
        Some(index) => (0_u8, index, *order),
        None => (1_u8, i64::MAX, *order),
    });
    for (_, (entry, selected)) in combined {
        selection.entries.push(entry);
        selection.selected.push(selected);
    }
}

fn playlist_subscription_entry_inputs(
    source: &str,
    entries: &[PlaylistMediaEntry],
) -> Vec<PlaylistSubscriptionEntryInput> {
    let source_key = source.trim().to_ascii_lowercase();
    entries
        .iter()
        .filter_map(|entry| {
            let media_id = entry.media_id.as_deref().map(str::trim).filter(|id| !id.is_empty());
            let media_url = entry.media_url.trim();
            let media_key = media_id.map_or_else(
                || (!media_url.is_empty()).then(|| format!("url:{media_url}")),
                |id| Some(format!("{source_key}:{id}")),
            )?;
            Some(PlaylistSubscriptionEntryInput {
                media_key,
                media_id: media_id.map(str::to_owned),
                media_url: media_url.to_owned(),
                title: entry.title.clone(),
                playlist_index: entry.playlist_index,
                available: entry.available
                    && !media_url.is_empty()
                    && validate_url(media_url).is_ok(),
            })
        })
        .collect()
}

fn playlist_subscription_auto_queue_items(
    source: &str,
    playlist_title: &str,
    entries: &[PlaylistSubscriptionEntryInput],
    presets: DownloadPresets,
    filename_template: &str,
    download_directory: &str,
    created_at: i64,
) -> Vec<PlaylistSubscriptionQueueItem> {
    let group_id = Uuid::new_v4().to_string();
    entries
        .iter()
        .filter(|entry| entry.available && !entry.media_url.trim().is_empty())
        .map(|entry| {
            let mut record = DownloadRecord::queued(
                Uuid::new_v4().to_string(),
                entry.media_url.clone(),
                created_at,
            );
            record.title = entry.title.clone();
            record.media_id = entry.media_id.clone();
            record.source = source.to_owned();
            record.playlist_group_id = Some(group_id.clone());
            record.playlist_group_title = Some(playlist_title.to_owned());
            record.collision_policy = presets.collision_policy;
            record.priority = presets.priority;
            record.video_codec = presets.video_codec;
            record.video_container = presets.video_container;
            record.split_chapters = presets.split_chapters
                && matches!(
                    presets.mode,
                    DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
                );
            record.embed_thumbnail =
                presets.embed_thumbnail && presets.mode == DownloadMode::AudioOnly;
            record.embed_metadata = presets.embed_metadata
                && matches!(
                    presets.mode,
                    DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
                );
            record.embed_subtitles = presets.embed_subtitles
                && matches!(presets.mode, DownloadMode::Video | DownloadMode::VideoOnly);
            record.range_start_seconds = presets.range_start_seconds;
            record.range_end_seconds = presets.range_end_seconds;
            record.download_mode = presets.mode;
            record.audio_format = presets.audio_format;
            record.audio_quality = presets.audio_quality;
            record.video_quality = presets.video_quality;
            record.video_fallback_policy = presets.video_fallback_policy;
            record.download_speed_limit_bytes_per_second =
                presets.download_speed_limit_bytes_per_second;
            record.filename_template = filename_template.to_owned();
            if filename_template.contains("{playlist_index}") {
                record.output_playlist_index = entry.playlist_index.and_then(|index| u32::try_from(index).ok()).filter(|index| (1..=999_999).contains(index));
            }
            record.separate_playlist_folder = false;
            record.download_directory = download_directory.to_owned();
            PlaylistSubscriptionQueueItem { media_key: entry.media_key.clone(), record }
        })
        .collect()
}

const CURRENT_SUBSCRIPTION_PRESET: &str = "Current defaults";
const SUBSCRIPTION_PRESET_PREFIX: &str = "Preset · ";

fn subscription_preset_label(name: Option<&str>) -> String {
    name.map_or_else(
        || CURRENT_SUBSCRIPTION_PRESET.to_owned(),
        |name| format!("{SUBSCRIPTION_PRESET_PREFIX}{name}"),
    )
}

fn subscription_preset_choices(presets: &[NamedDownloadPreset]) -> ModelRc<SharedString> {
    let mut choices = vec![SharedString::from(CURRENT_SUBSCRIPTION_PRESET)];
    choices.extend(
        presets
            .iter()
            .map(|preset| SharedString::from(subscription_preset_label(Some(&preset.name)))),
    );
    ModelRc::new(VecModel::from(choices))
}

async fn subscription_named_preset(
    store: &Store,
    subscription: &PlaylistSubscription,
) -> Result<Option<NamedDownloadPreset>> {
    let Some(name) = subscription.download_preset_name.as_deref() else {
        return Ok(None);
    };
    let presets = store.load_saved_download_presets().await?;
    presets.into_iter().find(|preset| preset.name == name).map(Some).with_context(|| {
        format!("The subscription preset ‘{name}’ is unavailable. Choose another preset.")
    })
}

fn playlist_subscription_check_status(result: PlaylistSubscriptionCheckResult) -> String {
    if result.new_entries == 0 {
        return if result.auto_queue_skipped_for_individual_options {
            "Playlist checked. No new entries were found. Auto-queue was skipped because the current options require individual media URLs.".to_owned()
        } else {
            "Playlist checked. No new entries were found.".to_owned()
        };
    }
    if result.auto_queue_skipped_for_individual_options {
        return format!(
            "Found {} new playlist {}. They remain in review because the current options require individual media URLs. Clear the time range or change the download mode to auto-queue future entries.",
            result.new_entries,
            plural_word(result.new_entries, "entry", "entries")
        );
    }
    if result.auto_queued_entries == 0 {
        return format!(
            "Found {} new playlist {}. Review them before queueing.",
            result.new_entries,
            plural_word(result.new_entries, "entry", "entries")
        );
    }
    format!(
        "Found {} new playlist {}; auto-queued {} available {} using your current New Download choices and save folder. Unavailable entries remain for review.",
        result.new_entries,
        plural_word(result.new_entries, "entry", "entries"),
        result.auto_queued_entries,
        plural_word(result.auto_queued_entries, "entry", "entries")
    )
}

fn playlist_subscription_rows(
    subscriptions: &[PlaylistSubscription],
    selected_id: &str,
    kinds: &HashMap<String, crate::persistence::SubscriptionKind>,
) -> Vec<PlaylistSubscriptionRowData> {
    subscriptions
        .iter()
        .map(|subscription| {
            let summary = if subscription.last_check_error.is_some() {
                "check failed".to_owned()
            } else if subscription.last_checked_at.is_none() {
                "not checked".to_owned()
            } else if subscription.pending_count == 0 {
                "up to date".to_owned()
            } else {
                format!("{} new", subscription.pending_count)
            };
            PlaylistSubscriptionRowData {
                id: SharedString::from(subscription.id.as_str()),
                title: SharedString::from(subscription.title.as_str()),
                source: format!(
                    "{} · {}",
                    kinds.get(&subscription.id).copied().unwrap_or_default().label(),
                    subscription.source
                )
                .into(),
                url: SharedString::from(subscription.url.as_str()),
                summary: SharedString::from(summary),
                check_frequency: SharedString::from(subscription_check_frequency_label(
                    subscription.check_interval_seconds,
                )),
                auto_queue_new_entries: subscription.auto_queue_new_entries,
                selected: subscription.id == selected_id,
            }
        })
        .collect()
}

fn playlist_subscription_entry_rows(
    entries: &[PlaylistSubscriptionEntry],
    selected_media_keys: &HashSet<String>,
) -> Vec<PlaylistSubscriptionEntryRowData> {
    entries
        .iter()
        .map(|entry| {
            let state = match entry.state.as_str() {
                "new" if entry.available => "New",
                "new" => "Unavailable",
                "queued" => "Queued",
                "downloaded" => "Downloaded",
                "ignored" => "Dismissed",
                _ => "Archived",
            };
            let detail = if !entry.available {
                "yt-dlp did not provide a directly queueable media URL".to_owned()
            } else if let Some(index) = entry.playlist_index {
                format!("Playlist index {index}")
            } else {
                "Playlist item".to_owned()
            };
            PlaylistSubscriptionEntryRowData {
                media_key: SharedString::from(entry.media_key.as_str()),
                title: SharedString::from(entry.title.as_str()),
                detail: SharedString::from(detail),
                state: SharedString::from(state),
                selectable: entry.state == "new" && entry.available,
                selected: selected_media_keys.contains(&entry.media_key),
            }
        })
        .collect()
}

fn subscription_last_checked(subscription: Option<&PlaylistSubscription>) -> String {
    let Some(subscription) = subscription else {
        return "Choose a saved playlist to review its archive.".to_owned();
    };
    let last_check = if let Some(error) = &subscription.last_check_error {
        format!("Last check failed: {error}")
    } else if let Some(timestamp) = subscription.last_checked_at {
        let checked = local_timestamp_label(timestamp);
        format!("Last checked {checked} · {} new", subscription.pending_count)
    } else {
        "Not checked yet.".to_owned()
    };
    let frequency = subscription_check_frequency_label(subscription.check_interval_seconds);
    let next_check = subscription
        .next_check_at
        .map(|timestamp| format!("Next check {}", local_timestamp_label(timestamp)))
        .unwrap_or_else(|| "No scheduled check".to_owned());
    format!("{last_check} · {frequency} · {next_check}")
}

fn local_timestamp_label(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|value| value.with_timezone(&chrono::Local).format("%b %d, %Y %H:%M").to_string())
        .unwrap_or_else(|| "unknown time".to_owned())
}

fn subscription_check_frequency_label(interval_seconds: i64) -> &'static str {
    match interval_seconds {
        PLAYLIST_CHECK_INTERVAL_1_HOUR => "Every hour",
        PLAYLIST_CHECK_INTERVAL_6_HOURS => "Every 6 hours",
        PLAYLIST_CHECK_INTERVAL_12_HOURS => "Every 12 hours",
        PLAYLIST_CHECK_INTERVAL_24_HOURS => "Daily",
        PLAYLIST_CHECK_INTERVAL_7_DAYS => "Weekly",
        _ => "Manual",
    }
}

fn request_playlist_page(
    loader: &PlaylistPageLoader,
    request_id: u64,
    start_index: usize,
    end_index: usize,
    select_range: Option<(i64, i64)>,
) -> std::result::Result<(), String> {
    let requested_count = end_index.saturating_sub(start_index).saturating_add(1);
    if start_index == 0 || end_index < start_index || requested_count > PLAYLIST_PAGE_SIZE {
        return Err(format!(
            "Load no more than {PLAYLIST_PAGE_SIZE} playlist entries per request."
        ));
    }
    let operation = loader
        .operation_gate
        .try_admit()
        .map_err(|_| "Playlist loading is unavailable during a system power action.".to_owned())?;
    let source_url = {
        let mut state = loader
            .selection_state
            .lock()
            .map_err(|_| "Playlist selection state is unavailable.".to_owned())?;
        let selection = state
            .as_mut()
            .filter(|selection| selection.request_id == request_id)
            .ok_or_else(|| "Analyze a playlist before loading more entries.".to_owned())?;
        if selection.loading_page {
            return Err("A playlist page is already loading.".to_owned());
        }
        selection.loading_page = true;
        selection.source_url.clone()
    };

    if let Some(window) = loader.weak_window.upgrade() {
        window.set_playlist_page_loading(true);
    }
    let _ = loader
        .events
        .send(UiEvent::Status(format!("Loading playlist indexes {start_index}–{end_index}…")));
    let engine = loader.engine.clone();
    let events = loader.events.clone();
    loader.handle.spawn(async move {
        let _operation = operation;
        let result = engine
            .inspect_playlist_page(&source_url, start_index, end_index)
            .await
            .map(Box::new)
            .map_err(|error| error.to_string());
        let _ = events.send(UiEvent::PlaylistPage {
            request_id,
            start_index,
            end_index,
            select_range,
            result,
        });
    });
    Ok(())
}

fn subscription_check_frequency_seconds(label: &str) -> Option<i64> {
    match label {
        "Manual" => Some(PLAYLIST_CHECK_INTERVAL_MANUAL),
        "Every hour" => Some(PLAYLIST_CHECK_INTERVAL_1_HOUR),
        "Every 6 hours" => Some(PLAYLIST_CHECK_INTERVAL_6_HOURS),
        "Every 12 hours" => Some(PLAYLIST_CHECK_INTERVAL_12_HOURS),
        "Daily" => Some(PLAYLIST_CHECK_INTERVAL_24_HOURS),
        "Weekly" => Some(PLAYLIST_CHECK_INTERVAL_7_DAYS),
        _ => None,
    }
}

async fn refresh_playlist_subscription_view(
    store: &Store,
    review_state: &Arc<Mutex<PlaylistSubscriptionReviewState>>,
    weak_window: slint::Weak<MainWindow>,
    requested_id: Option<String>,
) -> Result<()> {
    let subscriptions = store.list_playlist_subscriptions().await?;
    let saved_presets = store.load_saved_download_presets().await?;
    let current_id =
        review_state.lock().map(|review| review.subscription_id.clone()).unwrap_or_default();
    let selected_id = requested_id
        .filter(|requested| subscriptions.iter().any(|subscription| &subscription.id == requested))
        .or_else(|| {
            subscriptions
                .iter()
                .any(|subscription| subscription.id == current_id)
                .then_some(current_id)
        })
        .or_else(|| subscriptions.first().map(|subscription| subscription.id.clone()))
        .unwrap_or_default();
    let selected_subscription =
        subscriptions.iter().find(|subscription| subscription.id == selected_id).cloned();
    let entries = if selected_id.is_empty() {
        Vec::new()
    } else {
        store.list_playlist_subscription_entries(selected_id.clone()).await?
    };
    let review_snapshot = {
        let mut review = review_state
            .lock()
            .map_err(|_| anyhow::anyhow!("playlist subscription review state is unavailable"))?;
        if review.subscription_id != selected_id {
            review.selected_media_keys.clear();
        }
        review.subscription_id = selected_id.clone();
        review.subscription = selected_subscription.clone();
        review.entries = entries.clone();
        review.selected_media_keys.retain(|media_key| {
            entries.iter().any(|entry| {
                entry.media_key == *media_key && entry.state == "new" && entry.available
            })
        });
        review.clone()
    };
    let kinds = store.subscription_kinds().await?;
    let selected_kind = kinds.get(&selected_id).copied().unwrap_or_default();
    let subscription_rows = playlist_subscription_rows(&subscriptions, &selected_id, &kinds);
    let entry_rows = playlist_subscription_entry_rows(
        &review_snapshot.entries,
        &review_snapshot.selected_media_keys,
    );
    let summary = if review_snapshot.selected_media_keys.is_empty() {
        "Select new entries to queue or dismiss them.".to_owned()
    } else {
        format!(
            "{} new {} selected",
            review_snapshot.selected_media_keys.len(),
            plural_word(review_snapshot.selected_media_keys.len(), "entry", "entries")
        )
    };
    let title = review_snapshot
        .subscription
        .as_ref()
        .map_or_else(String::new, |subscription| subscription.title.clone());
    let details = subscription_last_checked(review_snapshot.subscription.as_ref());
    let dashboard = if selected_id.is_empty() {
        None
    } else {
        match store.subscription_dashboard(selected_id.clone()).await {
            Ok(stats) => Some(stats),
            Err(error) => {
                tracing::warn!(%error, "Could not load subscription dashboard");
                None
            }
        }
    };
    let dashboard_summary = dashboard.as_ref().map_or_else(String::new, |stats| {
        let last_success =
            stats.last_success_at.map_or_else(|| "None yet".to_owned(), local_timestamp_label);
        let title = stats
            .last_success_title
            .as_deref()
            .map_or_else(String::new, |title| format!(" · {title}"));
        format!(
            "Last download: {last_success}{title} · New: {} · Failed: {} · Local media: {}{}",
            stats.new_entries,
            stats.failed_entries,
            stats.local_media,
            if stats.local_media_unchecked > 0 {
                format!(" ({} unchecked)", stats.local_media_unchecked)
            } else {
                String::new()
            }
        )
    });
    let dashboard_destination = dashboard.and_then(|stats| stats.last_destination).map_or_else(
        || "Destination: set when the first download is queued".to_owned(),
        |path| format!("Destination: {path}"),
    );
    let snapshot_summary = if selected_id.is_empty() {
        String::new()
    } else {
        match store.latest_playlist_snapshot_difference(selected_id.clone()).await {
            Ok(Some(diff)) => format!(
                "Since previous check · Added {} · Removed {} · Unavailable {} · Restored {}",
                diff.added.len(),
                diff.removed.len(),
                diff.unavailable.len(),
                diff.restored.len()
            ),
            Ok(None) => "Snapshot history begins with the first saved check.".to_owned(),
            Err(error) => {
                warn!(%error, "Could not compare playlist snapshots");
                "Snapshot comparison unavailable.".to_owned()
            }
        }
    };
    let selected_count =
        i32::try_from(review_snapshot.selected_media_keys.len()).unwrap_or(i32::MAX);
    slint::invoke_from_event_loop(move || {
        if let Some(window) = weak_window.upgrade() {
            window.set_playlist_subscriptions(ModelRc::new(VecModel::from(subscription_rows)));
            window.set_playlist_subscription_entries(ModelRc::new(VecModel::from(entry_rows)));
            window.set_selected_subscription_id(selected_id.into());
            window.set_selected_subscription_kind(selected_kind.label().into());
            window.set_subscription_check_frequency(
                selected_subscription
                    .as_ref()
                    .map_or("Manual", |subscription| {
                        subscription_check_frequency_label(subscription.check_interval_seconds)
                    })
                    .into(),
            );
            window.set_subscription_auto_queue_new_entries(
                selected_subscription
                    .as_ref()
                    .is_some_and(|subscription| subscription.auto_queue_new_entries),
            );
            window.set_subscription_download_preset_choices(subscription_preset_choices(
                &saved_presets,
            ));
            window.set_subscription_download_preset(
                subscription_preset_label(
                    selected_subscription
                        .as_ref()
                        .and_then(|subscription| subscription.download_preset_name.as_deref()),
                )
                .into(),
            );
            window.set_subscription_pending_retention(
                match selected_subscription
                    .as_ref()
                    .and_then(|subscription| subscription.pending_retention_limit)
                {
                    Some(50) => "Latest 50",
                    Some(100) => "Latest 100",
                    Some(500) => "Latest 500",
                    _ => "Keep all",
                }
                .into(),
            );
            window.set_selected_subscription_title(title.into());
            window.set_selected_subscription_details(details.into());
            window.set_subscription_dashboard_summary(dashboard_summary.into());
            window.set_subscription_dashboard_destination(dashboard_destination.into());
            window.set_subscription_snapshot_summary(snapshot_summary.into());
            window.set_subscription_selection_summary(summary.into());
            window.set_playlist_subscription_selected_count(selected_count);
        }
    })?;
    Ok(())
}

fn plural_word<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

async fn perform_playlist_subscription_check(
    store: &Store,
    engine: &DownloadEngine,
    subscription_id: &str,
    current_download_presets: &Mutex<DownloadPresets>,
    dispatch_gate: &AsyncMutex<()>,
    shutdown_started: &AtomicBool,
) -> Result<PlaylistSubscriptionCheckResult> {
    let subscription = store
        .list_playlist_subscriptions()
        .await?
        .into_iter()
        .find(|subscription| subscription.id == subscription_id)
        .context("playlist subscription no longer exists")?;
    let metadata = engine.inspect_playlist_for_subscription(&subscription.url).await?;
    if !metadata.is_playlist {
        anyhow::bail!("yt-dlp no longer identifies this URL as a playlist.");
    }
    let entries =
        playlist_subscription_entry_inputs(&metadata.source, &metadata.subscription_entries);
    let check_time = now();
    let mut auto_queue_skipped_for_individual_options = false;
    let queue_items = if subscription.auto_queue_new_entries {
        let named_preset = subscription_named_preset(store, &subscription).await?;
        let presets = if let Some(named) = named_preset.as_ref() {
            named.presets
        } else {
            *current_download_presets
                .lock()
                .map_err(|_| anyhow::anyhow!("current New Download choices are unavailable"))?
        };
        if presets.mode == DownloadMode::SubtitlesOnly
            || presets.range_start_seconds.is_some()
            || presets.range_end_seconds.is_some()
        {
            auto_queue_skipped_for_individual_options = true;
            Vec::new()
        } else {
            let fallback_directory =
                engine.default_output_directory().to_string_lossy().into_owned();
            let configured_directory = if let Some(named) = named_preset.as_ref() {
                named.download_directory.clone()
            } else {
                store.get_or_initialize_download_directory(fallback_directory).await?
            };
            let organize_media_folders =
                match named_preset.as_ref().and_then(|p| p.organize_media_folders) {
                    Some(value) => value,
                    None => store.load_organize_media_folders().await?,
                };
            let group_downloads_by_site =
                match named_preset.as_ref().and_then(|p| p.group_downloads_by_site) {
                    Some(value) => value,
                    None => store.load_group_downloads_by_site().await?,
                };
            let configured_directory = organized_download_directory(
                Path::new(&configured_directory),
                presets.mode,
                organize_media_folders,
                group_downloads_by_site,
                &subscription.url,
            )
            .to_string_lossy()
            .into_owned();
            let directory_title = metadata.title.clone();
            let directory_subscription_id = subscription.id.clone();
            let separate_folder = store.load_separate_playlist_folder().await?;
            let directory = tokio::task::spawn_blocking(move || {
                if separate_folder {
                    create_playlist_subscription_directory(
                        Path::new(&configured_directory),
                        &directory_title,
                        &directory_subscription_id,
                    )
                } else {
                    ensure_organized_directory_exists(Path::new(&configured_directory))?;
                    validate_download_directory(Path::new(&configured_directory))
                }
            })
            .await
            .context("join playlist subscription destination creation")??;
            let filename_template = match named_preset.as_ref() {
                Some(named) => named.filename_template.clone(),
                None => store.load_filename_template().await?,
            };
            let mut items = playlist_subscription_auto_queue_items(
                &metadata.source,
                &metadata.title,
                &entries,
                presets,
                &filename_template,
                &directory.to_string_lossy(),
                check_time,
            );
            let subtitle_settings = if let Some(named) = named_preset.as_ref() {
                (
                    named.subtitle_languages.clone(),
                    named.subtitle_format,
                    named.include_auto_subtitles,
                )
            } else {
                store.load_subtitle_preferences().await?
            };
            for item in &mut items {
                item.record.subtitle_languages.clone_from(&subtitle_settings.0);
                item.record.subtitle_format = subtitle_settings.1;
                item.record.include_auto_subtitles = subtitle_settings.2;
            }
            let mut records: Vec<_> = items.iter().map(|item| item.record.clone()).collect();
            playlist_queue_rules::apply(
                store,
                &mut records,
                organize_media_folders,
                group_downloads_by_site,
                named_preset.is_some(),
            )
            .await?;
            for (item, record) in items.iter_mut().zip(records) {
                item.record = record;
            }
            items
        }
    } else {
        Vec::new()
    };
    let _dispatch_guard = dispatch_gate.lock().await;
    anyhow::ensure!(
        !shutdown_started.load(Ordering::Acquire),
        "Playlist check stopped because Yt Save is preparing to close or update."
    );
    let (new_entries, auto_queued_entries) = if auto_queue_skipped_for_individual_options {
        let new_entries = store
            .record_playlist_subscription_check(
                subscription_id.to_owned(),
                metadata.title,
                metadata.source,
                check_time,
                entries,
            )
            .await?;
        (new_entries, 0)
    } else {
        store
            .record_playlist_subscription_check_with_queue_items(
                subscription_id.to_owned(),
                metadata.title,
                metadata.source,
                check_time,
                entries,
                queue_items,
            )
            .await?
    };
    Ok(PlaylistSubscriptionCheckResult {
        new_entries,
        auto_queued_entries,
        auto_queue_skipped_for_individual_options,
    })
}

async fn run_playlist_subscription_scheduler(
    store: Store,
    engine: DownloadEngine,
    state: PlaylistSubscriptionSchedulerState,
) {
    let PlaylistSubscriptionSchedulerState {
        operation_gate,
        queue_wake,
        dispatch_gate,
        current_download_presets,
        review_state,
        check_active,
        weak_window,
        events,
        shutdown_started,
    } = state;
    let mut timer = tokio::time::interval(Duration::from_secs(30));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if shutdown_started.load(Ordering::Acquire) {
            break;
        }
        let due_subscriptions = match store.list_due_playlist_subscriptions(now(), 8).await {
            Ok(subscriptions) => subscriptions,
            Err(error) => {
                error!(%error, "load scheduled playlist checks");
                continue;
            }
        };
        if due_subscriptions.is_empty() {
            continue;
        }
        if check_active.load(Ordering::Acquire) {
            continue;
        }
        let Ok(_operation) = operation_gate.try_admit() else {
            continue;
        };
        let Some(check_guard) =
            PlaylistSubscriptionCheckGuard::start(&check_active, weak_window.clone())
        else {
            continue;
        };

        let mut checked = 0usize;
        let mut failed = 0usize;
        let mut new_entries = 0usize;
        let mut auto_queued_entries = 0usize;
        let mut auto_queue_skipped_count = 0usize;
        for subscription in due_subscriptions {
            if shutdown_started.load(Ordering::Acquire) {
                break;
            }
            match perform_playlist_subscription_check(
                &store,
                &engine,
                &subscription.id,
                &current_download_presets,
                &dispatch_gate,
                &shutdown_started,
            )
            .await
            {
                Ok(result) => {
                    checked += 1;
                    new_entries = new_entries.saturating_add(result.new_entries);
                    auto_queued_entries =
                        auto_queued_entries.saturating_add(result.auto_queued_entries);
                    auto_queue_skipped_count +=
                        usize::from(result.auto_queue_skipped_for_individual_options);
                }
                Err(error) => {
                    if shutdown_started.load(Ordering::Acquire) {
                        break;
                    }
                    failed += 1;
                    if let Err(save_error) = store
                        .record_playlist_subscription_error(
                            subscription.id.clone(),
                            error.to_string(),
                            now(),
                        )
                        .await
                    {
                        error!(%save_error, subscription_id = %subscription.id, "save scheduled playlist check failure");
                    }
                    error!(%error, subscription_id = %subscription.id, "scheduled playlist check failed");
                }
            }
        }
        drop(check_guard);

        if auto_queued_entries > 0 {
            queue_wake.notify_one();
        }

        if checked > 0 || failed > 0 {
            let mut message = format!(
                "Scheduled playlist checks: {checked} completed, {failed} failed, {new_entries} new {}.",
                plural_word(new_entries, "entry", "entries")
            );
            if auto_queued_entries > 0 {
                message.push_str(&format!(
                    " Auto-queued {auto_queued_entries} available {} using saved New Download choices and folders. Unavailable entries remain for review.",
                    plural_word(auto_queued_entries, "entry", "entries")
                ));
            }
            if auto_queue_skipped_count > 0 {
                message.push_str(&format!(
                    " Auto-queue was skipped for {auto_queue_skipped_count} playlist {} because the current options require individual media URLs; new entries remain in review.",
                    plural_word(auto_queue_skipped_count, "subscription", "subscriptions")
                ));
            } else if auto_queued_entries == 0 {
                message.push_str(" New entries wait for your review.");
            }
            let _ = events.send(UiEvent::Status(message));
            let selected_id = review_state.lock().ok().map(|review| review.subscription_id.clone());
            if let Err(error) = refresh_playlist_subscription_view(
                &store,
                &review_state,
                weak_window.clone(),
                selected_id,
            )
            .await
            {
                error!(%error, "refresh scheduled playlist checks");
            }
        }
    }
}

#[cfg(windows)]
async fn run_cookie_lease_sweeper(cookie_store: CookieStore) {
    let mut timer = tokio::time::interval(Duration::from_secs(60));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    timer.tick().await;
    loop {
        timer.tick().await;
        let store = cookie_store.clone();
        match tokio::task::spawn_blocking(move || store.cleanup_stale_leases()).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => warn!("could not remove stale generated cookie staging files"),
            Err(_) => warn!("could not inspect stale generated cookie staging files"),
        }
    }
}

pub fn run() -> Result<()> {
    #[cfg(windows)]
    let instance_guard = match crate::single_instance::SingleInstanceGuard::acquire()? {
        Some(guard) => guard,
        None => return Ok(()),
    };

    let paths = AppPaths::discover()?;
    let cookie_store = CookieStore::new(paths.data_local.join("cookies"));
    #[cfg(windows)]
    if cookie_store.cleanup_stale_leases().is_err() {
        error!("could not remove stale generated cookie staging files");
    }
    std::fs::create_dir_all(&paths.downloads)
        .with_context(|| format!("create download directory {}", paths.downloads.display()))?;
    let (store, mut startup_restore_notice) =
        Store::open_with_pending_restore(paths.database.clone(), paths.data_local.join("restore"))?;
    if let Some(project_dirs) =
        ProjectDirs::from("com", env!("YT_SAVE_PUBLISHER"), env!("YT_SAVE_PRODUCT_NAME"))
    {
        match crate::update_receipt::take_notices(
            &project_dirs.cache_dir().join("app-updates"),
            env!("CARGO_PKG_VERSION"),
        ) {
            Ok(notices) if !notices.is_empty() => {
                let notice = notices.join(" ");
                startup_restore_notice = Some(match startup_restore_notice.take() {
                    Some(existing) => format!("{existing} {notice}"),
                    None => notice,
                });
            }
            Ok(_) => {}
            Err(error) => warn!(%error, "read update receipt"),
        }
    }
    if let Some(notice) = startup_restore_notice.as_deref() {
        info!(notice = %notice, "database restore startup status");
    }
    let mut dependencies = DependencyPaths::discover()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("yt-save-worker")
        .build()
        .context("create background runtime")?;
    let operation_gate = operation_gate::OperationGate::default();
    if let Err(error) = backup::apply_staged_configuration(&store, &paths.data_local, &runtime) {
        error!(%error, "apply staged portable configuration");
        let notice = "The pending portable configuration could not be applied. It remains in the application data folder as pending-configuration.json.";
        startup_restore_notice = Some(match startup_restore_notice.take() {
            Some(existing) => format!("{existing} {notice}"),
            None => notice.to_owned(),
        });
    }
    #[cfg(windows)]
    runtime.spawn(run_cookie_lease_sweeper(cookie_store.clone()));
    let user_engine_directory = DependencyPaths::user_yt_dlp_directory()?;
    let packaged_yt_dlp = dependencies.directory.join("yt-dlp.exe");
    dependencies.yt_dlp = runtime.block_on(crate::yt_dlp_update::recover_startup_engine(
        &user_engine_directory,
        &packaged_yt_dlp,
    ));
    let user_deno_directory = paths.data_local.join("deno");
    let packaged_deno = dependencies.directory.join("deno.exe");
    dependencies.deno =
        runtime.block_on(crate::deno_update::recover(&user_deno_directory, &packaged_deno));
    let fallback_directory = validate_download_directory(&paths.downloads)?;
    let configured_directory =
        runtime.block_on(store.get_or_initialize_download_directory(
            fallback_directory.to_string_lossy().into_owned(),
        ))?;
    let download_directory = match validate_download_directory(Path::new(&configured_directory)) {
        Ok(directory) => directory,
        Err(error) => {
            error!(%error, "saved download destination is unavailable; using fallback folder for this session");
            let folder_notice = format!(
                "The saved download directory is unavailable ({error}); Yt Save will use {} for this session and keep the saved path unchanged.",
                fallback_directory.display()
            );
            startup_restore_notice = Some(match startup_restore_notice.take() {
                Some(restore_notice) => format!("{restore_notice} {folder_notice}"),
                None => folder_notice,
            });
            fallback_directory
        }
    };
    let download_directory_text = download_directory.to_string_lossy().into_owned();
    runtime
        .block_on(store.backfill_legacy_download_directories(download_directory_text.clone()))?;
    let download_presets = runtime.block_on(store.load_download_presets())?;
    let filename_template = runtime.block_on(store.load_filename_template())?;
    let organize_media_folders = runtime.block_on(store.load_organize_media_folders())?;
    let group_downloads_by_site = runtime.block_on(store.load_group_downloads_by_site())?;
    let separate_playlist_folder =
        Arc::new(AtomicBool::new(runtime.block_on(store.load_separate_playlist_folder())?));
    let current_download_presets = Arc::new(Mutex::new(download_presets));
    let current_filename_template = Arc::new(Mutex::new(filename_template.clone()));
    let saved_download_presets =
        runtime.block_on(store.load_saved_download_presets()).unwrap_or_else(|error| {
            error!(%error, "load saved download presets; continuing with no saved presets");
            Vec::new()
        });
    let saved_download_presets_state = Arc::new(Mutex::new(saved_download_presets.clone()));
    let applying_named_download_preset = Arc::new(AtomicBool::new(false));
    let max_concurrent_downloads = runtime.block_on(store.load_max_concurrent_downloads())?;
    let queue_window = runtime.block_on(store.load_queue_window())?;
    let bandwidth = runtime.block_on(store.load_bandwidth_settings())?;
    let battery_policy = runtime.block_on(store.load_battery_policy())?;
    let quiet_policy = runtime.block_on(store.load_quiet_policy())?;
    let quiet_policy_state = Arc::new(Mutex::new(quiet_policy));
    let after_queue_actions = runtime.block_on(store.load_after_queue_actions())?;
    let network_policy = runtime.block_on(store.load_network_policy())?;
    let scheduled_limits = runtime.block_on(store.load_scheduled_limits())?;
    let disk_policy = runtime.block_on(store.load_disk_policy())?;
    let (subtitle_languages, subtitle_format, include_auto_subtitles) =
        runtime.block_on(store.load_subtitle_preferences())?;
    let max_concurrent_per_host = runtime.block_on(store.load_max_concurrent_per_host())?;
    let concurrent_fragments = runtime.block_on(store.load_concurrent_fragments())?;
    let auto_retry_attempts = runtime.block_on(store.load_auto_retry_attempts())?;
    let clipboard_monitoring_enabled =
        runtime.block_on(store.load_clipboard_monitoring_enabled())?;
    let clipboard_quiet_hours = runtime.block_on(store.load_clipboard_quiet_hours())?;
    let clipboard_quiet_hours_state = Arc::new(Mutex::new(clipboard_quiet_hours));
    let app_update_channel = runtime.block_on(store.load_app_update_channel())?;
    let app_update_channel_state = Arc::new(Mutex::new(app_update_channel));
    let tray_preferences = runtime.block_on(store.load_tray_preferences())?;
    let tray_preferences_state = Arc::new(Mutex::new(tray_preferences));
    let startup_presentation = runtime.block_on(store.load_startup_presentation())?;
    let startup_enabled = crate::startup::enabled().unwrap_or_else(|error| {
        warn!(%error, "read Windows startup registration");
        startup_restore_notice = Some(match startup_restore_notice.take() {
            Some(notice) => format!("{notice} Windows startup: {error}"),
            None => format!("Windows startup: {error}"),
        });
        false
    });
    let engine = DownloadEngine::new(dependencies.clone(), download_directory.clone())
        .with_cookie_store(cookie_store.clone());
    let handle = runtime.handle().clone();
    let window = MainWindow::new().context("create main window")?;
    let (high_contrast, reduced_motion) =
        runtime.block_on(store.load_accessibility_preferences())?;
    let theme = window.global::<crate::AccessibilityTheme>();
    theme.set_high_contrast(high_contrast);
    theme.set_reduced_motion(reduced_motion);
    let (color_mode, accent_color) = runtime.block_on(store.load_theme_preferences())?;
    theme.set_color_mode(color_mode.label().into());
    theme.set_accent_color(accent_color.label().into());
    let palette_shortcut =
        runtime.block_on(store.load_palette_shortcut()).unwrap_or_else(|error| {
            error!(%error, "load palette shortcut; using default");
            Default::default()
        });
    let palette_shortcut_state = Arc::new(Mutex::new(palette_shortcut.clone()));
    set_palette_shortcut_fields(&window, &palette_shortcut);
    let palette_match_state = palette_shortcut_state.clone();
    window.on_palette_shortcut_matches(move |text, control, alt, shift| {
        palette_match_state
            .lock()
            .is_ok_and(|shortcut| shortcut.matches(&text, control, alt, shift))
    });
    let palette_store = store.clone();
    let palette_handle = handle.clone();
    let palette_weak = window.as_weak();
    window.on_palette_shortcut_save_requested(move |control, alt, shift, key| {
        let shortcut =
            match crate::command_palette::PaletteShortcut::from_settings(control, alt, shift, &key)
            {
                Ok(shortcut) => shortcut,
                Err(message) => {
                    if let Some(window) = palette_weak.upgrade() {
                        window.set_status_message(message.into());
                    }
                    return;
                }
            };
        let store = palette_store.clone();
        let state = palette_shortcut_state.clone();
        let weak = palette_weak.clone();
        palette_handle.spawn(async move {
            let result = store.set_palette_shortcut(shortcut.clone(), now()).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    match result {
                        Ok(()) => {
                            if let Ok(mut state) = state.lock() {
                                *state = shortcut.clone();
                            }
                            set_palette_shortcut_fields(&window, &shortcut);
                            window.set_status_message("Command palette shortcut saved.".into());
                        }
                        Err(error) => {
                            error!(%error, "save palette shortcut");
                            window.set_status_message(
                                format!("Could not save shortcut: {error}").into(),
                            );
                        }
                    }
                }
            });
        });
    });
    window.set_palette_commands(palette_command_rows(""));
    let palette_window = window.as_weak();
    window.on_palette_query_changed(move |query| {
        if let Some(window) = palette_window.upgrade() {
            window.set_palette_commands(palette_command_rows(&query));
        }
    });
    #[cfg(windows)]
    let (cookie_support_enabled, cookie_support_status) =
        cookie_login::cookie_webview_runtime_status();
    #[cfg(not(windows))]
    let (cookie_support_enabled, cookie_support_status) =
        (false, "Site sign-in is available in the Windows version.".to_owned());
    #[cfg(windows)]
    let cookie_login_window = CookieLoginWindow::new().context("create sign-in window")?;
    let tray = AppTray::new().context("create system tray icon")?;
    #[cfg(windows)]
    let popup = crate::window_activation::create_non_activating_window(ClipboardPopup::new)
        .context("create clipboard popup")?;
    #[cfg(not(windows))]
    let popup = ClipboardPopup::new().context("create clipboard popup")?;
    window.set_product_name(env!("YT_SAVE_PRODUCT_NAME").into());
    window.set_database_restore_pending(
        paths.data_local.join("restore").join("pending.sqlite3").is_file(),
    );
    if let Some(notice) = startup_restore_notice {
        window.set_status_message(notice.into());
    }
    window.set_cookie_support_enabled(cookie_support_enabled);
    window.set_cookie_support_status(cookie_support_status.into());
    window.set_app_version(env!("YT_SAVE_PRODUCT_VERSION").into());
    window.set_download_directory(download_directory_text.into());
    window.set_filename_template(filename_template.into());
    window.set_collision_policy(collision_policy_label(download_presets.collision_policy).into());
    window.set_high_priority(download_presets.priority == 1);
    window.set_video_codec(video_codec_label(download_presets.video_codec).into());
    window.set_video_container(video_container_label(download_presets.video_container).into());
    window.set_range_start(time_range_label(download_presets.range_start_seconds).into());
    window.set_range_end(time_range_label(download_presets.range_end_seconds).into());
    window.set_embed_metadata(download_presets.embed_metadata);
    window.set_embed_thumbnail(download_presets.embed_thumbnail);
    window.set_embed_subtitles(download_presets.embed_subtitles);
    window.set_split_chapters(download_presets.split_chapters);
    window.set_skip_duplicate_media(runtime.block_on(store.load_skip_duplicate_media())?);
    window.set_organize_media_folders(organize_media_folders);
    window.set_group_downloads_by_site(group_downloads_by_site);
    window.set_separate_playlist_folder(separate_playlist_folder.load(Ordering::Acquire));
    window.set_audio_only(download_presets.mode == DownloadMode::AudioOnly);
    window.set_video_only(download_presets.mode == DownloadMode::VideoOnly);
    window.set_subtitle_only(download_presets.mode == DownloadMode::SubtitlesOnly);
    window.set_metadata_only(download_presets.mode == DownloadMode::MetadataOnly);
    window.set_thumbnail_only(download_presets.mode == DownloadMode::ThumbnailOnly);
    window.set_audio_format(download_presets.audio_format.as_database_value().into());
    window.set_audio_quality(download_presets.audio_quality.as_database_value().into());
    window.set_video_quality(download_presets.video_quality.label().into());
    window.set_video_fallback_policy(
        video_fallback_label(download_presets.video_fallback_policy).into(),
    );
    window.set_max_concurrent_downloads(max_concurrent_downloads.to_string().into());
    window.set_queue_window_enabled(queue_window.enabled());
    window.set_queue_window_pause_active(queue_window.pause_active());
    let workflow_policy = runtime.block_on(store.load_workflow_policy())?;
    window.set_workflow_probe_media(workflow_policy.probe_media);
    window.set_workflow_local_sha256(workflow_policy.local_sha256);
    window.set_workflow_notify(workflow_policy.notify);
    window.set_network_avoid_metered(network_policy.avoid_metered());
    window.set_network_preferred_profiles(network_policy.preferred_profiles().into());
    window.set_queue_window_start(queue_window.start().into());
    window.set_bandwidth_profile(bandwidth.profile.label().into());
    window.set_bandwidth_custom_speed(
        download_speed_limit_label(bandwidth.custom_bytes_per_second).into(),
    );
    window.set_battery_min_percent(battery_policy.min_percent().to_string().into());
    window.set_quiet_enabled(quiet_policy.enabled());
    window.set_quiet_window_enabled(quiet_policy.window_enabled());
    window.set_quiet_start(quiet_policy.start().into());
    window.set_quiet_end(quiet_policy.end().into());
    window.set_queue_window_end(queue_window.end().into());
    window.set_after_queue_notification(after_queue_actions.show_notification);
    window.set_after_queue_open_destination(after_queue_actions.open_destination);
    window.set_after_queue_exit(after_queue_actions.exit_application);
    window.set_after_queue_power(after_queue_actions.power_action.label().into());
    window.set_after_queue_sound(after_queue_actions.sound.label().into());
    window.set_scheduled_limits_enabled(scheduled_limits.enabled());
    window.set_scheduled_limits_start(scheduled_limits.start().into());
    window.set_scheduled_limits_end(scheduled_limits.end().into());
    window.set_scheduled_limits_concurrency(scheduled_limits.concurrency().to_string().into());
    window.set_scheduled_limits_speed(
        download_speed_limit_label(scheduled_limits.bytes_per_second()).into(),
    );
    window.set_disk_min_free_gib(disk_policy.min_free_gib().to_string().into());
    let storage_profiles = runtime.block_on(store.load_storage_profiles())?;
    window.set_storage_profiles_json(serde_json::to_string_pretty(&storage_profiles)?.into());
    window.set_subtitle_languages(subtitle_languages.into());
    window.set_subtitle_format(subtitle_format.as_database_value().into());
    window.set_include_auto_subtitles(include_auto_subtitles);
    window.set_max_concurrent_per_host(max_concurrent_per_host.to_string().into());
    window.set_concurrent_fragments(concurrent_fragments.to_string().into());
    window.set_download_speed_limit(
        download_speed_limit_label(download_presets.download_speed_limit_bytes_per_second).into(),
    );
    window.set_saved_download_preset_names(saved_download_preset_model(&saved_download_presets));
    window.set_auto_retry_attempts(
        if auto_retry_attempts == 0 { "Off".to_owned() } else { auto_retry_attempts.to_string() }
            .into(),
    );
    window.set_clipboard_monitoring_enabled(false);
    window.set_clipboard_quiet_enabled(clipboard_quiet_hours.enabled());
    window.set_clipboard_quiet_start(clipboard_quiet_hours.start().into());
    window.set_clipboard_quiet_end(clipboard_quiet_hours.end().into());
    window.set_app_update_channel(app_update_channel.label().into());
    window.set_windows_startup_enabled(startup_enabled);
    window.set_startup_presentation(startup_presentation.label().into());
    window.set_windows_startup_supported(cfg!(windows));
    window.set_close_to_tray_enabled(tray_preferences.close_to_tray);
    window.set_minimize_to_tray_enabled(tray_preferences.minimize_to_tray);
    let saved_downloads = runtime.block_on(store.list_downloads())?;
    let initial_processing_estimates = runtime.block_on(load_processing_estimates(&store));
    window.set_queue_summary(
        queue_summary_with_processing(&saved_downloads, &initial_processing_estimates).into(),
    );
    let saved_active_count =
        saved_downloads.iter().filter(|record| is_active_status(&record.status)).count();
    let saved_paused_count =
        saved_downloads.iter().filter(|record| record.status == "Paused").count();
    tray.set_active_count(saved_active_count as i32);
    tray.set_paused_count(saved_paused_count as i32);
    tray.set_tray_tooltip(tray_tooltip(saved_active_count, saved_paused_count).into());
    let saved_rows = row_views(&saved_downloads);
    let saved_queue_actions = queue_action_state(&saved_downloads);
    window.set_can_pause_all(saved_queue_actions.can_pause_all);
    window.set_can_resume_all(saved_queue_actions.can_resume_all);
    window.set_can_cancel_all(saved_queue_actions.can_cancel_all);
    window.set_can_retry_failed(saved_queue_actions.can_retry_failed);
    window.set_downloads(ModelRc::new(VecModel::from(saved_rows)));
    let event_initial_records = saved_downloads;

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<UiEvent>();
    let shutdown_started = Arc::new(AtomicBool::new(false));
    let power_ui = Arc::new(Mutex::new(PowerUiState::default()));
    let event_power_ui = power_ui.clone();
    let power_cancel_ui = power_ui.clone();
    let power_cancel_weak = window.as_weak();
    window.on_power_countdown_cancel_requested(move || {
        let Ok(mut state) = power_cancel_ui.lock() else {
            return;
        };
        if state.shutdown_requested {
            if let Some(ack) = state.shutdown_ack.take() {
                ack.send_replace(true);
            }
            state.shutdown_requested = false;
            state.cancel = None;
            if let Some(window) = power_cancel_weak.upgrade() {
                window.set_power_countdown_visible(false);
                window.set_power_shutdown_requested(false);
                window.set_status_message(
                    "Shutdown cancellation acknowledged. Work can resume.".into(),
                );
            }
        } else if let Some(cancel) = state.cancel.as_ref() {
            cancel.send_replace(true);
        } else {
            state.pending = None;
            if let Some(window) = power_cancel_weak.upgrade() {
                window.set_power_countdown_visible(false);
                window.set_power_confirmation_required(false);
            }
        }
    });
    let power_confirm_ui = power_ui.clone();
    let power_confirm_store = store.clone();
    let power_confirm_gate = operation_gate.clone();
    let power_confirm_shutdown = shutdown_started.clone();
    let power_confirm_events = events_tx.clone();
    let power_confirm_handle = handle.clone();
    window.on_power_countdown_confirm_requested(move || {
        let Ok(mut state) = power_confirm_ui.lock() else { return; };
        let Some(action) = state.pending.take() else { return; };
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (ack_tx, ack_rx) = watch::channel(false);
        state.cancel = Some(cancel_tx);
        state.shutdown_ack = Some(ack_tx);
        drop(state);
        let store = power_confirm_store.clone();
        let gate = power_confirm_gate.clone();
        let shutdown = power_confirm_shutdown.clone();
        let events = power_confirm_events.clone();
        power_confirm_handle.spawn(async move {
            let (power_tx, mut power_rx) = mpsc::unbounded_channel();
            let forward = tokio::spawn(async move {
                while let Some(event) = power_rx.recv().await {
                    let _ = events.send(UiEvent::Power(event));
                }
            });
            let policy_store = store.clone();
            power_controller::run(action, true, store, gate, shutdown, cancel_rx, ack_rx, power_tx, move |action| {
                let store = policy_store.clone();
                async move { Ok(store.load_after_queue_actions().await?.power_action == action) }
            }).await;
            let _ = forward.await;
        });
    });
    let theme_store = store.clone();
    let theme_events = events_tx.clone();
    let theme_handle = handle.clone();
    window.on_theme_save_requested(move |mode, accent| {
        let (Some(mode), Some(accent)) = (
            crate::persistence::ColorMode::from_label(&mode),
            crate::persistence::AccentColor::from_label(&accent),
        ) else {
            let _ = theme_events.send(UiEvent::Status("Invalid appearance settings.".to_owned()));
            return;
        };
        let store = theme_store.clone();
        let events = theme_events.clone();
        theme_handle.spawn(async move {
            match store.set_theme_preferences(mode, accent, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status("Appearance settings saved.".to_owned()));
                }
                Err(error) => {
                    error!(%error, "save appearance preferences");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save appearance settings: {error}"
                    )));
                }
            }
        });
    });
    let accessibility_store = store.clone();
    let accessibility_events = events_tx.clone();
    let accessibility_handle = handle.clone();
    window.on_accessibility_save_requested(move |contrast, motion| {
        let store = accessibility_store.clone();
        let events = accessibility_events.clone();
        accessibility_handle.spawn(async move {
            if let Err(error) = store.set_accessibility_preferences(contrast, motion, now()).await {
                error!(%error, "save accessibility preferences");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not save accessibility preferences: {error}"
                )));
            }
        });
    });
    sessions::install(
        &window,
        store.clone(),
        handle.clone(),
        events_tx.clone(),
        current_download_presets.clone(),
        current_filename_template.clone(),
    );
    let cookie_vault_generation = Arc::new(AtomicU64::new(0));
    #[cfg(windows)]
    let cookie_login_session = Arc::new(AtomicU64::new(0));
    let clipboard_monitor_slot = Arc::new(Mutex::new(None::<ClipboardMonitor>));
    let clipboard_monitor_generation = Arc::new(AtomicU64::new(0));
    let clipboard_popup_generation = Arc::new(AtomicU64::new(0));
    let clipboard_popup_work_area = Arc::new(Mutex::new(None::<WorkArea>));
    #[cfg(windows)]
    clipboard_popup::configure_clipboard_popup_window(&popup, clipboard_popup_work_area.clone());
    // Sample queue health independently of progress events. Probe tools less often.
    let health_store = store.clone();
    let health_window = window.as_weak();
    let health_shutdown = shutdown_started.clone();
    let mut health_paths = dependencies.clone();
    let health_engine = engine.clone();
    handle.spawn(async move {
        use crate::download_health::{HealthLevel, HealthMonitor, NetworkHealth};
        let mut monitor = HealthMonitor::default();
        let mut readiness = None;
        let mut ticks = 0u64;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(15));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if health_shutdown.load(Ordering::Acquire) {
                break;
            }
            if readiness.is_none() || ticks.is_multiple_of(4) {
                health_paths.yt_dlp = health_engine.current_yt_dlp_path();
                readiness = Some(health_paths.preflight().await);
            }
            ticks = ticks.wrapping_add(1);
            let network = crate::network_policy::network_snapshot().await;
            let records = match health_store.list_downloads().await {
                Ok(records) => records,
                Err(error) => {
                    error!(%error, "sample download health");
                    continue;
                }
            };
            let health = monitor.sample(&records, readiness.as_ref().unwrap(), &network, now());
            let level = match health.level {
                HealthLevel::Idle => "Idle",
                HealthLevel::Normal => "Normal",
                HealthLevel::Attention => "Attention needed",
            };
            let network = match health.network {
                NetworkHealth::Unknown => "network unknown",
                NetworkHealth::Offline => "offline",
                NetworkHealth::Connected => "connected",
            };
            let mut details = vec![level.to_owned(), network.to_owned()];
            if let Some(speed) = health.bytes_per_second {
                details.push(format!("{}/s", format_bytes(Some(speed as u64))));
            }
            if health.stalled > 0 {
                details.push(format!("{} stalled", health.stalled));
            }
            if health.waiting_for_retry > 0 {
                details.push(format!("{} retrying", health.waiting_for_retry));
            }
            if health.processing > 0 {
                details.push(format!("{} processing", health.processing));
            }
            if health.failed > 0 {
                details.push(format!("{} failed", health.failed));
            }
            if !health.unavailable_dependencies.is_empty() {
                details
                    .push(format!("Unavailable: {}", health.unavailable_dependencies.join(", ")));
            }
            let label = details.join(" · ");
            let _ = slint::invoke_from_event_loop({
                let window = health_window.clone();
                move || {
                    if let Some(window) = window.upgrade() {
                        window.set_download_health(label.into());
                    }
                }
            });
        }
    });
    let shutdown_committed = Arc::new(AtomicBool::new(false));
    let playlist_selection = Arc::new(Mutex::new(None::<PlaylistSelectionState>));
    let playlist_subscription_review =
        Arc::new(Mutex::new(PlaylistSubscriptionReviewState::default()));
    let playlist_subscription_check_active = Arc::new(AtomicBool::new(false));
    let weak_window = window.as_weak();
    let weak_tray = tray.as_weak();
    let event_store = store.clone();
    let event_playlist_selection = playlist_selection.clone();
    let preflight_media = Arc::new(Mutex::new(None::<(u64, String, MediaMetadata)>));
    let event_preflight_media = preflight_media.clone();
    let event_clipboard_generation = clipboard_monitor_generation.clone();
    let event_clipboard_quiet_hours = clipboard_quiet_hours_state.clone();
    let event_quiet_policy = quiet_policy_state.clone();
    let clipboard_history_selection = Arc::new(Mutex::new(HashSet::<String>::new()));
    let event_history_selection = clipboard_history_selection.clone();
    let clipboard_history_enabled = runtime.block_on(store.load_clipboard_history_enabled())?;
    window.set_clipboard_history_enabled(clipboard_history_enabled);
    let intent_rules = runtime.block_on(store.load_download_intent_rules())?;
    window.set_intent_rules_json(serde_json::to_string_pretty(&intent_rules)?.into());
    let queue_rules = runtime.block_on(store.load_queue_rules())?;
    window.set_queue_rules_json(serde_json::to_string_pretty(&queue_rules)?.into());
    window.set_apply_queue_rules(runtime.block_on(store.queue_rules_enabled())?);
    let event_popup = popup.as_weak();
    let event_popup_generation = clipboard_popup_generation.clone();
    let event_popup_work_area = clipboard_popup_work_area.clone();
    let event_library_events = events_tx.clone();
    let event_cookie_vault_generation = cookie_vault_generation.clone();
    #[cfg(windows)]
    let event_cookie_login_window = cookie_login_window.as_weak();
    #[cfg(windows)]
    let event_cookie_login_session = cookie_login_session.clone();
    runtime.spawn(async move {
        let mut latest_analysis_id = 0;
        let mut history_search = String::new();
        let mut library_search = String::new();
        let mut library_filter = "All files".to_owned();
        let mut library_collection_filter = "All collections".to_owned();
        let mut library_collection_search = String::new();
        let mut selected_collection_id = None::<String>;
        let mut library_favorites = HashSet::<String>::new();
        let mut library_collections = Vec::<crate::persistence::LibraryCollection>::new();
        let mut library_members: Option<HashSet<String>> = None;
        let mut library_organize_id: Option<String> = None;
        let mut library_sort = "Newest first".to_owned();
        let mut cached_downloads = event_initial_records;
        let mut library_visible = false;
        let mut library_cache: Vec<LibraryCacheEntry> = Vec::new();
        let mut library_cache_signature: LibraryCacheSignature = Vec::new();
        let mut pending_library_signature = None;
        let mut library_scan_generation = 0;
        let mut processing_estimates = initial_processing_estimates;
        let mut last_processing_refresh = tokio::time::Instant::now();
        let library_events = event_library_events;
        while let Some(event) = events_rx.recv().await {
            match event {
                UiEvent::Refresh => match event_store.list_downloads().await {
                    Ok(records) => {
                        let records_signature = library_cache_signature_for(&records);
                        cached_downloads = records;
                        let active_count = cached_downloads
                            .iter()
                            .filter(|record| is_active_status(&record.status))
                            .count();
                        let paused_count = cached_downloads
                            .iter()
                            .filter(|record| record.status == "Paused")
                            .count();
                        let queue_actions = queue_action_state(&cached_downloads);
                        let rows = row_views_filtered(&cached_downloads, &history_search);
                        if library_visible
                            && records_signature != library_cache_signature
                            && pending_library_signature.as_ref() != Some(&records_signature)
                        {
                            request_library_scan(
                                library_events.clone(),
                                &mut library_scan_generation,
                                &mut pending_library_signature,
                                cached_downloads.clone(),
                                records_signature,
                            );
                        }
                        if last_processing_refresh.elapsed() >= Duration::from_secs(60) {
                            processing_estimates = load_processing_estimates(&event_store).await;
                            last_processing_refresh = tokio::time::Instant::now();
                        }
                        let summary = queue_summary_with_processing(&cached_downloads, &processing_estimates);
                        let weak = weak_window.clone();
                        let weak_tray = weak_tray.clone();
                        let tooltip = tray_tooltip(active_count, paused_count);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak.upgrade() {
                                window.set_downloads(ModelRc::new(VecModel::from(rows)));
                                window.set_queue_summary(summary.into());
                                window.set_can_pause_all(queue_actions.can_pause_all);
                                window.set_can_resume_all(queue_actions.can_resume_all);
                                window.set_can_cancel_all(queue_actions.can_cancel_all);
                                window.set_can_retry_failed(queue_actions.can_retry_failed);
                            }
                            if let Some(tray) = weak_tray.upgrade() {
                                tray.set_active_count(active_count as i32);
                                tray.set_paused_count(paused_count as i32);
                                tray.set_tray_tooltip(tooltip.into());
                            }
                        });
                    }
                    Err(error) => error!(%error, "refresh download list"),
                },
                UiEvent::FilterHistory(query) => {
                    history_search = query;
                    let rows = row_views_filtered(&cached_downloads, &history_search);
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_downloads(ModelRc::new(VecModel::from(rows)));
                        }
                    });
                }
                UiEvent::FilterLibrary(query) => {
                    library_search = query;
                    let rows = library::organized_library_rows(
                        &library_cache,
                        &library_search,
                        &library_filter,
                        &library_sort,
                        &library_favorites, library_members.as_ref(),
                    );
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_library_entries(ModelRc::new(VecModel::from(rows)));
                        }
                    });
                }
                UiEvent::LibraryOrganization(action) => {
                    use LibraryOrganizationAction as Action;
                    let result: Result<()> = async {
                        let mut reload_annotations = false;
                        match action {
                            Action::Filter(name) => { library_collection_filter = name; }
                            Action::Search(query) => { library_collection_search = query; }
                            Action::Annotate(id, notes, tags) => {
                                anyhow::ensure!(event_store.set_library_collection_annotations(id, notes, tags, now()).await?,
                                    "Collection was removed or changed before saving");
                                reload_annotations = true;
                            }
                            Action::Open(id) => { library_organize_id = Some(id); }
                            Action::Favorite(id, favorite) => event_store.set_library_favorite(id, favorite).await?,
                            Action::Create(name) => {
                                event_store.create_library_collection(name).await?;
                                let weak = weak_window.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(window) = weak.upgrade() { window.set_library_collection_name(SharedString::default()); }
                                });
                            }
                            Action::Delete(name) => {
                                let collection = library_collections.iter().find(|c| c.name == name)
                                    .context("Collection no longer exists")?;
                                event_store.delete_library_collection(collection.id.clone()).await?;
                                library_collection_filter = "All collections".to_owned();
                            }
                            Action::Member(download, collection, member) => {
                                event_store.set_library_collection_member(collection, download, member).await?;
                            }
                            Action::Refresh => {}
                        }
                        library_favorites = event_store.library_favorite_ids().await?;
                        library_collections = event_store.library_collections().await?;
                        if let Some(collection) = library_collections.iter().find(|c| c.name == library_collection_filter) {
                            library_members = Some(event_store.library_collection_members(collection.id.clone()).await?);
                        } else {
                            library_collection_filter = "All collections".to_owned();
                            library_members = None;
                        }
                        let memberships = if let Some(id) = library_organize_id.as_ref() {
                            event_store.library_memberships_for(id.clone()).await?
                        } else { HashSet::new() };
                        let query = library_collection_search.trim().to_lowercase();
                        let names = std::iter::once(SharedString::from("All collections"))
                            .chain(library_collections.iter().filter(|c| query.is_empty() ||
                                format!("{} {} {}", c.name, c.notes, c.tags).to_lowercase().contains(&query))
                                .map(|c| SharedString::from(c.name.as_str())))
                            .collect::<Vec<_>>();
                        let selected_collection = library_collections.iter().find(|c| c.name == library_collection_filter);
                        let current_id = selected_collection.map(|c| c.id.clone());
                        let annotation = if reload_annotations || current_id != selected_collection_id {
                            selected_collection.map(|c| (c.notes.clone(), c.tags.clone())).or(Some((String::new(), String::new())))
                        } else { None };
                        selected_collection_id = current_id.clone();
                        let collections = library_collections.iter().map(|c| crate::LibraryCollectionRow {
                            id: c.id.as_str().into(), name: format!("{} ({})", c.name, c.member_count).into(),
                            member: memberships.contains(&c.id),
                        }).collect::<Vec<_>>();
                        let rows = library::organized_library_rows(&library_cache, &library_search,
                            &library_filter, &library_sort, &library_favorites, library_members.as_ref());
                        let selected = library_collection_filter.clone();
                        let weak = weak_window.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak.upgrade() {
                                window.set_library_collection_names(ModelRc::new(VecModel::from(names)));
                                window.set_library_collection_filter(selected.into());
                                window.set_library_collection_rows(ModelRc::new(VecModel::from(collections)));
                                window.set_library_selected_collection_id(current_id.unwrap_or_default().into());
                                if let Some((notes, tags)) = annotation {
                                    window.set_library_collection_notes(notes.into());
                                    window.set_library_collection_tags(tags.into());
                                }
                                window.set_library_entries(ModelRc::new(VecModel::from(rows)));
                            }
                        });
                        Ok(())
                    }.await;
                    if let Err(error) = result {
                        error!(%error, "update library organization");
                        let _ = library_events.send(UiEvent::Status(format!("Could not update library organization: {error}")));
                    }
                }
                UiEvent::LibraryFilter(filter) => {
                    library_filter = filter;
                    let rows = library::organized_library_rows(
                        &library_cache,
                        &library_search,
                        &library_filter,
                        &library_sort,
                        &library_favorites, library_members.as_ref(),
                    );
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_library_entries(ModelRc::new(VecModel::from(rows)));
                        }
                    });
                }
                UiEvent::LibrarySort(sort) => {
                    library_sort = sort;
                    let rows = library::organized_library_rows(
                        &library_cache,
                        &library_search,
                        &library_filter,
                        &library_sort,
                        &library_favorites, library_members.as_ref(),
                    );
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_library_entries(ModelRc::new(VecModel::from(rows)));
                        }
                    });
                }
                UiEvent::LibraryView(visible) => {
                    library_visible = visible;
                    if visible {
                        let _ = library_events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Refresh));
                        let signature = library_cache_signature_for(&cached_downloads);
                        request_library_scan(
                            library_events.clone(),
                            &mut library_scan_generation,
                            &mut pending_library_signature,
                            cached_downloads.clone(),
                            signature,
                        );
                    }
                }
                UiEvent::RefreshLibrary => {
                    if library_visible {
                        let signature = library_cache_signature_for(&cached_downloads);
                        request_library_scan(
                            library_events.clone(),
                            &mut library_scan_generation,
                            &mut pending_library_signature,
                            cached_downloads.clone(),
                            signature,
                        );
                    }
                }
                UiEvent::LibraryScanComplete { generation, signature, result } => {
                    if generation != library_scan_generation {
                        continue;
                    }
                    pending_library_signature = None;
                    if !library_visible {
                        continue;
                    }
                    match result {
                        Ok(entries) => {
                            library_cache_signature = signature;
                            library_cache = entries;
                            let rows = library::organized_library_rows(
                                &library_cache,
                                &library_search,
                                &library_filter,
                                &library_sort,
                                &library_favorites, library_members.as_ref(),
                            );
                            let weak = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(window) = weak.upgrade() {
                                    window.set_library_entries(ModelRc::new(VecModel::from(rows)));
                                }
                            });
                        }
                        Err(message) => error!(%message, "scan completed media for library view"),
                    }
                }
                UiEvent::PowerPrompt(action) => {
                    if let Ok(mut state) = event_power_ui.lock()
                        && state.pending.is_none() && state.cancel.is_none() && !state.shutdown_requested
                    {
                            state.pending = Some(action);
                            let weak = weak_window.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(window) = weak.upgrade() {
                                    window.window().set_minimized(false);
                                    if let Err(error) = window.show() {
                                        error!(%error, "show power confirmation window");
                                    }
                                    window.set_power_countdown_message(format!("Confirm {} after this queue. A 30-second cancellable countdown will follow.", action.label()).into());
                                    window.set_power_confirmation_required(true);
                                    window.set_power_countdown_visible(true);
                                }
                            });
                    }
                }
                UiEvent::Power(event) => {
                    use power_controller::PowerEvent;
                    let (message, visible, shutdown_requested) = match event {
                        PowerEvent::Countdown { action, seconds } => (format!("{} in {seconds} seconds. New work cancels this action.", action.label()), true, false),
                        PowerEvent::Requesting(action) => (format!("Requesting {} from Windows…", action.label()), true, false),
                        PowerEvent::ShutdownRequested => ("Windows accepted the shutdown request. If you canceled shutdown in Windows, confirm here to resume work.".to_owned(), true, true),
                        PowerEvent::SleepReturned => ("Windows sleep request finished.".to_owned(), false, false),
                        PowerEvent::Canceled(message) | PowerEvent::Failed(message) => (message, false, false),
                    };
                    if let Ok(mut state) = event_power_ui.lock() {
                        state.shutdown_requested = shutdown_requested;
                        if !visible { state.cancel = None; state.shutdown_ack = None; state.pending = None; }
                    }
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_power_countdown_message(message.clone().into());
                            window.set_power_confirmation_required(false);
                            window.set_power_shutdown_requested(shutdown_requested);
                            window.set_power_countdown_visible(visible);
                            window.set_status_message(message.into());
                        }
                    });
                }
                UiEvent::Status(message) => {
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_status_message(message.into());
                        }
                    });
                }
                UiEvent::CookieAuthState {
                    generation,
                    url,
                    has_saved,
                    message,
                    close_login,
                    login_session,
                    refresh_current_url,
                } => {
                    let weak = weak_window.clone();
                    let active_generation = event_cookie_vault_generation.clone();
                    #[cfg(windows)]
                    let weak_login = event_cookie_login_window.clone();
                    #[cfg(windows)]
                    let active_login_session = event_cookie_login_session.clone();
                    #[cfg(not(windows))]
                    let _ = login_session;
                    let _ = slint::invoke_from_event_loop(move || {
                        #[cfg(windows)]
                        if close_login
                            && login_session.is_some_and(|session| {
                                active_login_session.load(Ordering::Acquire) == session
                            })
                            && let Some(login) = weak_login.upgrade()
                        {
                            login.set_saving(false);
                            if let Err(error) = login.hide() {
                                error!(%error, "close embedded sign-in window");
                            }
                        }

                        if active_generation.load(Ordering::Acquire) != generation {
                            return;
                        }
                        if let Some(window) = weak.upgrade()
                            && window.get_url_input().as_str() == url
                        {
                            if let Some(has_saved) = has_saved {
                                window.set_has_saved_cookies(has_saved);
                            }
                            if let Some(message) = message {
                                window.set_status_message(message.into());
                            }
                            if refresh_current_url {
                                let current_url = window.get_url_input();
                                window.invoke_cookie_vault_state_requested(current_url);
                            }
                        }
                    });
                }
                UiEvent::ClipboardCandidate { generation, candidate } => {
                    if event_clipboard_generation.load(Ordering::Relaxed) != generation {
                        continue;
                    }
                    let history_store = event_store.clone();
                    let history_url = candidate.url.clone();
                    let history_window = weak_window.clone();
                    let history_selection = event_history_selection.clone();
                    tokio::spawn(async move {
                        match history_store.record_clipboard_media_link(history_url, now()).await {
                            Ok(true) => {
                                if let Err(error) = refresh_clipboard_history(&history_store, history_window, history_selection).await {
                                    error!(%error, "refresh clipboard history");
                                }
                            }
                            Ok(false) => {}
                            Err(error) => error!(%error, "record opted-in clipboard media link"),
                        }
                    });
                    let weak = weak_window.clone();
                    let popup = event_popup.clone();
                    let popup_generation = event_popup_generation.clone();
                    let popup_work_area = event_popup_work_area.clone();
                    let active_generation = event_clipboard_generation.clone();
                    let quiet_hours_state = event_clipboard_quiet_hours.clone();
                    let quiet_policy_state = event_quiet_policy.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if active_generation.load(Ordering::Relaxed) == generation
                            && let Some(window) = weak.upgrade()
                            && window.get_clipboard_monitoring_enabled()
                        {
                            window.set_clipboard_candidate(candidate.url.clone().into());
                            window.set_status_message(
                                "A copied web link is ready for review. Nothing starts until you choose an action."
                                    .into(),
                            );
                            #[cfg(windows)]
                            let main_window_is_focused = clipboard_popup::main_window_has_focus(&window);
                            #[cfg(not(windows))]
                            let main_window_is_focused = false;
                            let popup_id = popup_generation.fetch_add(1, Ordering::Relaxed) + 1;
                            let quiet_hours = quiet_hours_state
                                .lock()
                                .map(|window| window.enabled() && window.allows_now())
                                .unwrap_or(true);
                            let quiet_mode = quiet_policy_state.lock()
                                .map(|policy| !policy.allows_nonessential_notifications())
                                .unwrap_or(true);
                            if candidate.notifications_allowed
                                && !main_window_is_focused
                                && !quiet_hours
                                && !quiet_mode
                                && let Some(area) = candidate.work_area
                                && let Ok(mut saved_area) = popup_work_area.lock()
                            {
                                *saved_area = Some(area);
                                if let Some(popup) = popup.upgrade() {
                                    popup.set_candidate_url(candidate.url.clone().into());
                                    popup.set_source_host(clipboard_popup::clipboard_source_host(&candidate.url).into());
                                    popup.window().set_size(slint::LogicalSize::new(440.0, 214.0));
                                    let scale = popup.window().scale_factor();
                                    let (x, y) = clipboard_popup::initial_popup_position(area, scale, 440, 214);
                                    popup.window().set_position(slint::PhysicalPosition::new(x, y));
                                    if let Err(error) = popup.show() {
                                        error!(%error, "show clipboard review popup");
                                    } else {
                                        let weak_popup = popup.as_weak();
                                        let expiry_generation = popup_generation.clone();
                                        slint::Timer::single_shot(Duration::from_secs(12), move || {
                                            if expiry_generation.load(Ordering::Relaxed) == popup_id
                                                && let Some(popup) = weak_popup.upgrade()
                                                && let Err(error) = popup.hide()
                                            {
                                                error!(%error, "hide expired clipboard review popup");
                                            }
                                        });
                                    }
                                }
                            } else if let Some(popup) = popup.upgrade() {
                                let _ = popup.hide();
                            }
                        }
                    });
                }
                UiEvent::DependencyStatus(message) => {
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_dependency_status(message.into());
                        }
                    });
                }
                UiEvent::DependencyUpdateState(in_progress) => {
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_yt_dlp_update_in_progress(in_progress);
                        }
                    });
                }
                UiEvent::AppUpdateView(state) => {
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_app_update_channel(state.channel.label().into());
                            window.set_app_update_status(state.status.into());
                            window.set_app_update_release_notes(state.release_notes.into());
                            window.set_app_update_release_url(state.release_url.into());
                            window.set_app_update_available(state.available);
                            window.set_app_update_checking(state.checking);
                            window.set_app_update_downloading(state.downloading);
                            window.set_app_update_install_ready(state.install_ready);
                            window.set_app_update_installing(state.installing);
                        }
                    });
                }
                UiEvent::ClearPreview { request_id } => {
                    latest_analysis_id = request_id;
                    if let Ok(mut media) = event_preflight_media.lock() {
                        *media = None;
                    }
                    if let Ok(mut state) = event_playlist_selection.lock() {
                        *state = None;
                    }
                    let weak = weak_window.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_analyzed_title(SharedString::default());
                            window.set_preflight_summary(SharedString::default());
                            window.set_analyzed_copy_text(SharedString::default());
                            window.set_analyzed_details(SharedString::default());
                            window.set_analyzed_description(SharedString::default());
                            window.set_analyzed_chapters(SharedString::default());
                            window.set_analyzed_is_playlist(false);
                            window.set_format_choices(ModelRc::new(VecModel::from(vec![
                                SharedString::from(AUTOMATIC_FORMAT_CHOICE),
                            ])));
                            window.set_selected_format(SharedString::from(AUTOMATIC_FORMAT_CHOICE));
                            window.set_format_choice_mode(SharedString::default());
                            window.set_format_choice_source_url(SharedString::default());
                            window.set_format_choice_display_url(SharedString::default());
                            window.set_format_choice_list_truncated(false);
                            window.set_playlist_entries(ModelRc::new(VecModel::from(Vec::new())));
                            window.set_selected_playlist_count(0);
                            window.set_selectable_playlist_count(0);
                            window.set_playlist_selection_summary(SharedString::default());
                            window.set_show_playlist_range_controls(false);
                            window.set_playlist_page_loading(false);
                            window.set_playlist_has_more_entries(false);
                        }
                    });
                }
                UiEvent::Metadata {
                    request_id,
                    source_url,
                    display_url,
                    selection_mode,
                    metadata,
                } => {
                    if request_id != latest_analysis_id {
                        continue;
                    }
                    let metadata = *metadata;
                    if let Ok(mut media) = event_preflight_media.lock() {
                        *media = Some((request_id, source_url.clone(), metadata.clone()));
                    }
                    let copy_text = metadata_copy::format_media_information(&metadata);
                    let format_choices = media_format_choice_labels(&metadata.formats, selection_mode);
                    let format_choice_mode = selection_mode.as_database_value().to_owned();
                    let format_choice_source_url = source_url.clone();
                    let format_choice_display_url = display_url.clone();
                    let format_choice_list_truncated = metadata.format_count > 100;
                    let format_summary = if metadata.is_playlist {
                        String::new()
                    } else {
                        format!(" · {} formats", metadata.format_count)
                    };
                    let playlist_summary = metadata.playlist_count.map_or(String::new(), |count| {
                        format!(" · {count} entries loaded")
                    });
                    let subtitle_summary = if metadata.is_playlist {
                        String::new()
                    } else {
                        let manual = if metadata.manual_subtitle_languages.is_empty() {
                            "none".to_owned()
                        } else {
                            metadata.manual_subtitle_languages.join(", ")
                        };
                        let automatic = if metadata.automatic_subtitle_languages.is_empty() {
                            "none".to_owned()
                        } else {
                            metadata.automatic_subtitle_languages.join(", ")
                        };
                        format!(" · captions: manual {manual}; auto {automatic}")
                    };
                    let creator_summary = metadata
                        .creator
                        .as_ref()
                        .map(|creator| format!(" · {creator}"))
                        .unwrap_or_default();
                    let upload_date_summary = metadata
                        .upload_date
                        .as_ref()
                        .map(|date| format!(" · Uploaded {date}"))
                        .unwrap_or_default();
                    let details = format!(
                        "{}{} · {}{}{}{}{}",
                        metadata.source,
                        creator_summary,
                        format_duration(metadata.duration_seconds),
                        upload_date_summary,
                        format_summary,
                        playlist_summary,
                        subtitle_summary,
                    );
                    let description = metadata
                        .description
                        .as_ref()
                        .map(|description| format!("Description · {description}"))
                        .unwrap_or_default();
                    let mut chapter_summaries = metadata
                        .chapters
                        .iter()
                        .take(6)
                        .map(|chapter| {
                            format!(
                                "{} · {}",
                                format_duration(Some(chapter.start_time)),
                                chapter.title
                            )
                        })
                        .collect::<Vec<_>>();
                    if metadata.chapters.len() > chapter_summaries.len() {
                        chapter_summaries.push(format!(
                            "{} more chapters",
                            metadata.chapters.len() - chapter_summaries.len()
                        ));
                    }
                    let chapters = if chapter_summaries.is_empty() {
                        String::new()
                    } else {
                        format!("Chapters · {}", chapter_summaries.join("  •  "))
                    };
                    let weak = weak_window.clone();
                    let title = metadata.title;
                    let is_playlist = metadata.is_playlist;
                    let preview_state = if is_playlist {
                        let entries = metadata.playlist_entries;
                        let loaded_count = metadata.playlist_count.unwrap_or(entries.len());
                        Some(PlaylistSelectionState {
                            request_id,
                            source_url,
                            source: metadata.source,
                            title: title.clone(),
                            selected: vec![false; entries.len()],
                            entries,
                            next_page_start: PLAYLIST_PAGE_SIZE.saturating_add(1),
                            has_more_entries: loaded_count >= PLAYLIST_PAGE_SIZE,
                            loading_page: false,
                        })
                    } else {
                        None
                    };
                    let preview_rows =
                        preview_state.as_ref().map(playlist_entry_rows).unwrap_or_default();
                    let selectable_count =
                        preview_state.as_ref().map_or(0, PlaylistSelectionState::selectable_count);
                    let preview_summary =
                        preview_state.as_ref().map(playlist_selection_summary).unwrap_or_default();
                    let has_more_entries =
                        preview_state.as_ref().is_some_and(|state| state.has_more_entries);
                    if let Ok(mut state) = event_playlist_selection.lock() {
                        *state = preview_state;
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_analyzed_title(title.into());
                            window.set_analyzed_copy_text(copy_text.into());
                            window.set_analyzed_details(details.into());
                            window.set_analyzed_description(description.into());
                            window.set_analyzed_chapters(chapters.into());
                            window.set_analyzed_is_playlist(is_playlist);
                            window.set_format_choices(ModelRc::new(VecModel::from(format_choices)));
                            window.set_selected_format(SharedString::from(AUTOMATIC_FORMAT_CHOICE));
                            window.set_format_choice_mode(format_choice_mode.into());
                            window.set_format_choice_source_url(format_choice_source_url.into());
                            window.set_format_choice_display_url(format_choice_display_url.into());
                            window.set_format_choice_list_truncated(format_choice_list_truncated);
                            window.set_playlist_entries(ModelRc::new(VecModel::from(preview_rows)));
                            window.set_selected_playlist_count(0);
                            window.set_selectable_playlist_count(selectable_count as i32);
                            window.set_show_playlist_range_controls(false);
                            window.set_playlist_selection_summary(preview_summary);
                            window.set_playlist_page_loading(false);
                            window.set_playlist_has_more_entries(has_more_entries);
                        }
                    });
                }
                UiEvent::PlaylistPage {
                    request_id,
                    start_index,
                    end_index,
                    select_range,
                    result,
                } => {
                    if request_id != latest_analysis_id {
                        continue;
                    }
                    let Ok(mut state) = event_playlist_selection.lock() else { continue };
                    let Some(selection) = state.as_mut() else { continue };
                    if selection.request_id != request_id {
                        continue;
                    }
                    selection.loading_page = false;
                    let status = match result {
                        Ok(metadata) => {
                            let metadata = *metadata;
                            let entry_count =
                                metadata.playlist_count.unwrap_or(metadata.playlist_entries.len());
                            merge_playlist_page(selection, metadata.playlist_entries);
                            if let Some((first, last)) = select_range {
                                let _ = select_playlist_range(selection, first, last);
                                let selected_in_range = selection
                                    .entries
                                    .iter()
                                    .zip(selection.selected.iter())
                                    .filter(|(entry, selected)| {
                                        **selected
                                            && entry.playlist_index.is_some_and(|index| {
                                                (first..=last).contains(&index)
                                            })
                                    })
                                    .count();
                                if start_index == selection.next_page_start {
                                    selection.next_page_start = end_index.saturating_add(1);
                                    selection.has_more_entries = entry_count
                                        >= end_index.saturating_sub(start_index).saturating_add(1);
                                }
                                if selected_in_range == 0 {
                                    format!(
                                        "No selectable playlist entries were returned for indexes {start_index}–{end_index}."
                                    )
                                } else {
                                    format!(
                                        "Selected {selected_in_range} playlist entries from indexes {start_index}–{end_index}."
                                    )
                                }
                            } else {
                                if start_index == selection.next_page_start {
                                    selection.next_page_start = end_index.saturating_add(1);
                                    selection.has_more_entries = entry_count
                                        >= end_index.saturating_sub(start_index).saturating_add(1);
                                }
                                format!(
                                    "Loaded playlist indexes {start_index}–{end_index}; {} selectable entries are loaded.",
                                    selection.selectable_count()
                                )
                            }
                        }
                        Err(error) => {
                            error!(start_index, end_index, %error, "load playlist entries");
                            format!("Could not load playlist entries: {error}")
                        }
                    };
                    let rows = playlist_entry_rows(selection);
                    let selected_count = selection.selected_count();
                    let selectable_count = selection.selectable_count();
                    let summary = playlist_selection_summary(selection);
                    let has_more = selection.has_more_entries;
                    drop(state);
                    if let Some(window) = weak_window.upgrade() {
                        window.set_playlist_entries(ModelRc::new(VecModel::from(rows)));
                        window.set_selected_playlist_count(selected_count as i32);
                        window.set_selectable_playlist_count(selectable_count as i32);
                        window.set_playlist_selection_summary(summary);
                        window.set_playlist_page_loading(false);
                        window.set_playlist_has_more_entries(has_more);
                        window.set_status_message(status.into());
                    }
                }
            }
        }
    });

    if clipboard_monitoring_enabled {
        match clipboard_popup::start_clipboard_monitor(
            &clipboard_monitor_slot,
            &clipboard_monitor_generation,
            events_tx.clone(),
        ) {
            Ok(()) => window.set_clipboard_monitoring_enabled(true),
            Err(error) => {
                error!(%error, "start saved clipboard monitoring preference");
                window.set_status_message(
                    format!("Clipboard monitoring could not start: {error}").into(),
                );
                let store = store.clone();
                handle.spawn(async move {
                    if let Err(save_error) =
                        store.set_clipboard_monitoring_enabled(false, now()).await
                    {
                        error!(%save_error, "disable unavailable clipboard monitoring preference");
                    }
                });
            }
        }
    }

    let quiet_store = store.clone();
    let quiet_state = clipboard_quiet_hours_state.clone();
    let quiet_events = events_tx.clone();
    let quiet_handle = handle.clone();
    let quiet_window = window.as_weak();
    let quiet_popup = popup.as_weak();
    let quiet_popup_generation = clipboard_popup_generation.clone();
    window.on_clipboard_quiet_hours_requested(move |enabled, start, end| {
        let policy = match crate::queue_window::QueueWindow::from_inputs(enabled, &start, &end) {
            Ok(policy) => policy,
            Err(message) => {
                let _ = quiet_events.send(UiEvent::Status(message));
                return;
            }
        };
        if let Ok(mut current) = quiet_state.lock() {
            *current = policy;
        } else {
            let _ = quiet_events
                .send(UiEvent::Status("Clipboard quiet hours are unavailable.".to_owned()));
            return;
        }
        quiet_popup_generation.fetch_add(1, Ordering::Relaxed);
        if let Some(popup) = quiet_popup.upgrade() {
            let _ = popup.hide();
        }
        if let Some(window) = quiet_window.upgrade() {
            window.set_clipboard_quiet_start(policy.start().into());
            window.set_clipboard_quiet_end(policy.end().into());
        }
        let store = quiet_store.clone();
        let events = quiet_events.clone();
        quiet_handle.spawn(async move {
            match store.set_clipboard_quiet_hours(policy, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status("Clipboard quiet hours saved.".to_owned()));
                }
                Err(error) => {
                    error!(%error, "save clipboard quiet hours");
                    let _ = events.send(UiEvent::Status(format!(
                        "Quiet hours are active for this session but could not be saved: {error}"
                    )));
                }
            }
        });
    });

    let clipboard_request_slot = clipboard_monitor_slot.clone();
    let clipboard_request_generation = clipboard_monitor_generation.clone();
    let clipboard_request_store = store.clone();
    let clipboard_request_handle = handle.clone();
    let clipboard_request_events = events_tx.clone();
    let clipboard_request_window = window.as_weak();
    let clipboard_request_popup = popup.as_weak();
    let clipboard_request_popup_generation = clipboard_popup_generation.clone();
    window.on_clipboard_monitoring_requested(move |enabled| {
        let weak = clipboard_request_window.clone();
        let events = clipboard_request_events.clone();
        if enabled {
            match clipboard_popup::start_clipboard_monitor(
                &clipboard_request_slot,
                &clipboard_request_generation,
                events.clone(),
            ) {
                Ok(()) => {
                    if let Some(window) = weak.upgrade() {
                        window.set_clipboard_monitoring_enabled(true);
                        window.set_status_message(
                            "Clipboard URL checks are on. Links stay local until you choose Analyze or Add to queue."
                                .into(),
                        );
                    }
                    let store = clipboard_request_store.clone();
                    clipboard_request_handle.spawn(async move {
                        if let Err(error) = store.set_clipboard_monitoring_enabled(true, now()).await
                        {
                            error!(%error, "save clipboard monitoring preference");
                            let _ = events.send(UiEvent::Status(format!(
                                "Clipboard checks are on for this session, but the setting could not be saved: {error}"
                            )));
                        }
                    });
                }
                Err(error) => {
                    if let Some(window) = weak.upgrade() {
                        window.set_clipboard_monitoring_enabled(false);
                        window.set_status_message(
                            format!("Clipboard monitoring could not start: {error}").into(),
                        );
                    }
                }
            }
        } else {
            clipboard_request_popup_generation.fetch_add(1, Ordering::Relaxed);
            if let Some(popup) = clipboard_request_popup.upgrade()
                && let Err(error) = popup.hide()
            {
                error!(%error, "hide clipboard popup after monitoring was disabled");
            }
            match clipboard_popup::stop_clipboard_monitor(&clipboard_request_slot, &clipboard_request_generation) {
                Ok(()) => {
                    if let Some(window) = weak.upgrade() {
                        window.set_clipboard_monitoring_enabled(false);
                        window.set_clipboard_candidate(SharedString::default());
                        window.set_status_message("Clipboard URL checks are off.".into());
                    }
                    let store = clipboard_request_store.clone();
                    clipboard_request_handle.spawn(async move {
                        if let Err(error) = store.set_clipboard_monitoring_enabled(false, now()).await
                        {
                            error!(%error, "save clipboard monitoring preference");
                            let _ = events.send(UiEvent::Status(format!(
                                "Clipboard checks are off for this session, but the setting could not be saved: {error}"
                            )));
                        }
                    });
                }
                Err(error) => {
                    if let Some(window) = weak.upgrade() {
                        window.set_status_message(
                            format!("Could not stop clipboard monitoring: {error}").into(),
                        );
                    }
                }
            }
        }
    });

    let copy_information_window = window.as_weak();
    window.on_copy_media_information_requested(move || {
        if let Some(window) = copy_information_window.upgrade() {
            let text = window.get_analyzed_copy_text();
            if text.is_empty() {
                return;
            }
            match metadata_copy::copy_text_to_clipboard(text.as_str()) {
                Ok(()) => {
                    window.set_status_message("Media information copied to the clipboard.".into())
                }
                Err(error) => {
                    error!(%error, "copy media information to clipboard");
                    window.set_status_message(
                        format!("Could not copy media information: {error}").into(),
                    );
                }
            }
        }
    });

    let clipboard_dismiss_window = window.as_weak();
    window.on_clipboard_candidate_dismissed(move || {
        if let Some(window) = clipboard_dismiss_window.upgrade() {
            window.set_clipboard_candidate(SharedString::default());
            window.set_status_message("Copied link dismissed.".into());
        }
    });

    #[cfg(windows)]
    cookie_login::configure_cookie_auth(CookieAuthContext {
        operation_gate: operation_gate.clone(),
        main_window: &window,
        login_window: &cookie_login_window,
        cookie_store: cookie_store.clone(),
        handle: handle.clone(),
        events: events_tx.clone(),
        generation: cookie_vault_generation.clone(),
        login_session: cookie_login_session.clone(),
        shutdown_started: shutdown_started.clone(),
    });

    let dependency_events = events_tx.clone();
    let mut dependency_paths = dependencies.clone();
    let dependency_engine = engine.clone();
    handle.spawn(async move {
        let _process_guard = match dependency_engine.lock_for_yt_dlp_process().await {
            Ok(guard) => guard,
            Err(error) => {
                error!(%error, "skip startup dependency probe while application update is starting");
                return;
            }
        };
        dependency_paths.yt_dlp = dependency_engine.current_yt_dlp_path();
        let readiness = dependency_paths.preflight().await;
        let summary = readiness.summary();
        let status = if readiness.yt_dlp_ready() {
            summary
        } else {
            format!("yt-dlp failed its startup check; download jobs may fail. {summary}")
        };
        let _ = dependency_events.send(UiEvent::DependencyStatus(status));
    });

    let analyze_events = events_tx.clone();
    let analyze_engine = engine.clone();
    let analyze_store = store.clone();
    let analyze_handle = handle.clone();
    let analysis_generation = Arc::new(AtomicU64::new(0));
    let analyze_generation = analysis_generation.clone();
    let analyze_shutdown_started = shutdown_started.clone();
    let analyze_window = window.as_weak();
    let preflight_window = window.as_weak();
    let preflight_store = store.clone();
    let preflight_presets = current_download_presets.clone();
    let preflight_paths = dependencies.clone();
    let preflight_engine = engine.clone();
    let preflight_handle = handle.clone();
    let preflight_state = preflight_media.clone();
    let preflight_operation_gate = operation_gate.clone();
    window.on_preflight_requested(move || {
        let Some(window) = preflight_window.upgrade() else {
            return;
        };
        let snapshot = preflight_state.lock().ok().and_then(|state| state.clone());
        let Some((request_id, url, metadata)) = snapshot else {
            return;
        };
        if validate_url(window.get_url_input().as_str()).ok().as_deref() != Some(url.as_str()) {
            window.set_preflight_summary("Analyze the current URL before checking it.".into());
            return;
        }
        let Some(mut presets) = preflight_presets.lock().ok().map(|value| *value) else {
            return;
        };
        presets.mode = if window.get_subtitle_only() {
            DownloadMode::SubtitlesOnly
        } else if window.get_metadata_only() {
            DownloadMode::MetadataOnly
        } else if window.get_thumbnail_only() {
            DownloadMode::ThumbnailOnly
        } else if window.get_video_only() {
            DownloadMode::VideoOnly
        } else if window.get_audio_only() {
            DownloadMode::AudioOnly
        } else {
            DownloadMode::Video
        };
        let format = match selected_format_id_from_ui(
            window.get_selected_format().as_str(),
            window.get_format_choice_source_url().as_str(),
            window.get_format_choice_mode().as_str(),
            &url,
            presets.mode,
        ) {
            Ok(format) => format,
            Err(message) => {
                window.set_preflight_summary(message.into());
                return;
            }
        };
        let Ok(operation) = preflight_operation_gate.try_admit() else {
            window.set_preflight_summary(
                "A power action is pending or operation state is unavailable.".into(),
            );
            return;
        };
        let directory = PathBuf::from(window.get_download_directory().as_str());
        window.set_preflight_summary("Checking local settings and dependencies...".into());
        let weak = preflight_window.clone();
        let state = preflight_state.clone();
        let store = preflight_store.clone();
        let paths = preflight_paths.clone();
        let mut paths = paths;
        paths.yt_dlp = preflight_engine.current_yt_dlp_path();
        preflight_handle.spawn(async move {
            let _operation = operation;
            let summary =
                preflight::summary(metadata, url, presets, directory, format, store, paths).await;
            let _ = slint::invoke_from_event_loop(move || {
                if state.lock().ok().and_then(|state| state.as_ref().map(|entry| entry.0))
                    != Some(request_id)
                {
                    return;
                }
                if let Some(window) = weak.upgrade() {
                    window.set_preflight_summary(summary.into());
                }
            });
        });
    });
    let analyze_operation_gate = operation_gate.clone();
    window.on_analyze_requested(move |submitted_url| {
        if analyze_shutdown_started.load(Ordering::Acquire) {
            let _ = analyze_events
                .send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let Ok(operation) = analyze_operation_gate.try_admit() else {
            let _ = analyze_events.send(UiEvent::Status(
                "A power action is pending or operation state is unavailable.".to_owned(),
            ));
            return;
        };
        let request_id = analyze_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = analyze_events.send(UiEvent::ClearPreview { request_id });
        let display_url = submitted_url.to_string();
        let url = match validate_url(&submitted_url) {
            Ok(url) => url,
            Err(message) => {
                let _ = analyze_events.send(UiEvent::Status(message));
                return;
            }
        };
        let mut selection_mode = analyze_window
            .upgrade()
            .map(|window| {
                if window.get_subtitle_only() {
                    DownloadMode::SubtitlesOnly
                } else if window.get_metadata_only() {
                    DownloadMode::MetadataOnly
                } else if window.get_thumbnail_only() {
                    DownloadMode::ThumbnailOnly
                } else if window.get_video_only() {
                    DownloadMode::VideoOnly
                } else if window.get_audio_only() {
                    DownloadMode::AudioOnly
                } else {
                    DownloadMode::Video
                }
            })
            .unwrap_or_default();
        let _ = analyze_events.send(UiEvent::Status("Reading media details…".to_owned()));
        let engine = analyze_engine.clone();
        let store = analyze_store.clone();
        let weak = analyze_window.clone();
        let events = analyze_events.clone();
        analyze_handle.spawn(async move {
            let _operation = operation;
            let rules = match store.load_download_intent_rules().await {
                Ok(rules) => rules,
                Err(error) => {
                    error!(%error, "load website download intent");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not load website rules: {error}")));
                    return;
                }
            };
            let intent = crate::model::resolve_download_intent(&url, &rules, None);
            if intent == crate::model::DownloadIntent::QueueOnly {
                match store.add_inbox(url, now()).await {
                    Ok(()) => {
                        let _ = events.send(UiEvent::Status(
                            "Website rule saved this link to the inbox.".to_owned(),
                        ));
                    }
                    Err(error) => {
                        error!(%error, "save website rule link to inbox");
                        let _ = events.send(UiEvent::Status(format!(
                            "Could not save link to inbox: {error}"
                        )));
                    }
                }
                return;
            }
            if selection_mode == DownloadMode::Video
                && intent == crate::model::DownloadIntent::Audio
            {
                selection_mode = DownloadMode::AudioOnly;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak.upgrade() {
                        window.set_audio_only(true);
                        window.set_video_only(false);
                    }
                });
            }
            match engine.inspect(&url).await {
                Ok(metadata) => {
                    let _ = events.send(UiEvent::Status("Media details loaded.".to_owned()));
                    let _ = events.send(UiEvent::Metadata {
                        request_id,
                        source_url: url,
                        display_url,
                        selection_mode,
                        metadata: Box::new(metadata),
                    });
                }
                Err(error) => {
                    error!(%error, "analyze media link");
                    let _ = events.send(UiEvent::Status(error.to_string()));
                }
            }
        });
    });

    let queue_store = store.clone();
    let queue_engine = engine.clone();
    let queue_events = events_tx.clone();
    let enqueue_window = window.as_weak();
    let active_jobs: ActiveJobs = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let queue_wake = Arc::new(Notify::new());
    let queue_handle = handle.clone();
    let enqueue_shutdown_started = shutdown_started.clone();
    let enqueue_analysis_generation = analysis_generation.clone();
    let enqueue_queue_wake = queue_wake.clone();
    let update_dispatch_gate = Arc::new(AsyncMutex::new(()));
    let enqueue_dispatch_gate = update_dispatch_gate.clone();
    let batch_dispatch_gate = enqueue_dispatch_gate.clone();
    let batch_shutdown = enqueue_shutdown_started.clone();
    let _ = runtime.block_on(recover_pending(&store))?;
    let dispatcher_shutdown_started = shutdown_started.clone();
    let dispatcher_shutdown_committed = shutdown_committed.clone();
    handle.spawn(run_queue_dispatcher(
        store.clone(),
        engine.clone(),
        events_tx.clone(),
        queue_wake.clone(),
        active_jobs.clone(),
        update_dispatch_gate.clone(),
        DispatcherLifecycle {
            operation_gate: operation_gate.clone(),
            handle: handle.clone(),
            window: window.as_weak(),
            subscription_check_active: playlist_subscription_check_active.clone(),
            shutdown: ShutdownState {
                started: dispatcher_shutdown_started,
                committed: dispatcher_shutdown_committed,
            },
        },
    ));

    let updater_running = Arc::new(AtomicBool::new(false));
    let update_events = events_tx.clone();
    let update_handle = handle.clone();
    let update_engine = engine.clone();
    let update_active_jobs = active_jobs.clone();
    let update_gate = update_dispatch_gate.clone();
    let update_shutdown_started = shutdown_started.clone();
    let update_dependencies = dependencies.clone();
    let update_running = updater_running.clone();
    let yt_dlp_operation_gate = operation_gate.clone();
    window.on_yt_dlp_update_requested(move || {
        if update_shutdown_started.load(Ordering::Acquire) {
            let _ = update_events.send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let Ok(operation) = yt_dlp_operation_gate.try_admit() else {
            let _ = update_events.send(UiEvent::Status("A power action is pending or operation state is unavailable.".to_owned()));
            return;
        };
        if update_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = update_events.send(UiEvent::Status("Checking the official yt-dlp stable release…".to_owned()));
        let events = update_events.clone();
        let engine = update_engine.clone();
        let active_jobs = update_active_jobs.clone();
        let dispatch_gate = update_gate.clone();
        let dependencies = update_dependencies.clone();
        let running = update_running.clone();
        let shutdown = update_shutdown_started.clone();
        update_handle.spawn(async move {
            let _operation = operation;
            let _ = events.send(UiEvent::DependencyUpdateState(true));
            let result = async {
                let _dispatch_guard = dispatch_gate.lock().await;
                if shutdown.load(Ordering::Acquire) {
                    anyhow::bail!("The application is shutting down before the yt-dlp update can start.");
                }
                let active_count = active_jobs
                    .lock()
                    .map_err(|_| anyhow::anyhow!("active download state is unavailable"))?
                    .len();
                if active_count != 0 {
                    anyhow::bail!("Wait for active downloads to finish before updating yt-dlp.");
                }
                let _process_guard = engine.lock_for_yt_dlp_update().await;
                let current_executable = engine.current_yt_dlp_path();
                let user_directory = DependencyPaths::user_yt_dlp_directory()?;
                let outcome = crate::yt_dlp_update::check_and_install(
                    &current_executable,
                    &user_directory,
                )
                .await?;
                if let crate::yt_dlp_update::UpdateOutcome::Updated { installed_version, .. } =
                    &outcome
                {
                    let installed_path = user_directory
                        .join("versions")
                        .join(installed_version)
                        .join("yt-dlp.exe");
                    engine.use_yt_dlp_path(installed_path.clone());
                    let mut updated_dependencies = dependencies;
                    updated_dependencies.yt_dlp = installed_path;
                    let readiness = updated_dependencies.preflight().await;
                    let _ = events.send(UiEvent::DependencyStatus(readiness.summary()));
                }
                Ok::<_, anyhow::Error>(outcome)
            }
            .await;
            match result {
                Ok(crate::yt_dlp_update::UpdateOutcome::AlreadyCurrent {
                    installed_version,
                    latest_version,
                }) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "yt-dlp {installed_version} is current (latest stable: {latest_version})."
                    )));
                }
                Ok(crate::yt_dlp_update::UpdateOutcome::Updated {
                    previous_version,
                    installed_version,
                }) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Updated yt-dlp from {previous_version} to {installed_version}. The previous per-user engine is retained for rollback."
                    )));
                    let _ = events.send(UiEvent::Refresh);
                }
                Err(error) => {
                    error!(%error, "check or install yt-dlp update");
                    let _ = events.send(UiEvent::Status(format!("yt-dlp update was not installed: {error}")));
                }
            }
            running.store(false, Ordering::Release);
            let _ = events.send(UiEvent::DependencyUpdateState(false));
        });
    });

    let deno_events = events_tx.clone();
    let deno_handle = handle.clone();
    let deno_engine = engine.clone();
    let deno_active = active_jobs.clone();
    let deno_gate = update_dispatch_gate.clone();
    let deno_shutdown = shutdown_started.clone();
    let deno_running = updater_running.clone();
    let deno_path = dependencies.deno.clone();
    let deno_operation_gate = operation_gate.clone();
    window.on_deno_update_requested(move || {
        if deno_shutdown.load(Ordering::Acquire) {
            let _ = deno_events.send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let Ok(operation) = deno_operation_gate.try_admit() else {
            let _ = deno_events.send(UiEvent::Status("A power action is pending or operation state is unavailable.".to_owned()));
            return;
        };
        if deno_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let events = deno_events.clone();
        let engine = deno_engine.clone();
        let active = deno_active.clone();
        let gate = deno_gate.clone();
        let shutdown = deno_shutdown.clone();
        let running = deno_running.clone();
        let current = deno_path.clone();
        let directory = user_deno_directory.clone();
        let _ = events.send(UiEvent::Status("Checking the official Deno stable release…".to_owned()));
        deno_handle.spawn(async move {
            let _operation = operation;
            let _ = events.send(UiEvent::DependencyUpdateState(true));
            let result = async {
                let _dispatch_guard = gate.lock().await;
                anyhow::ensure!(!shutdown.load(Ordering::Acquire), "The application is shutting down.");
                let active_count = active.lock()
                    .map_err(|_| anyhow::anyhow!("active download state is unavailable"))?.len();
                anyhow::ensure!(active_count == 0, "Wait for active downloads to finish before updating Deno.");
                let _process_guard = engine.lock_for_yt_dlp_update().await;
                // A prior update may already be staged for the next launch.
                let installed = crate::deno_update::recover(&directory, &current).await;
                crate::deno_update::check_and_install(&installed, &directory).await
            }.await;
            match result {
                Ok(crate::deno_update::UpdateOutcome::AlreadyCurrent { installed, latest }) => {
                    let _ = events.send(UiEvent::Status(format!("Deno {installed} is current (latest stable: {latest}).")));
                }
                Ok(crate::deno_update::UpdateOutcome::Updated { previous, installed }) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Deno updated from {previous} to {installed}. Restart Yt Save to use the new runtime."
                    )));
                }
                Err(error) => {
                    error!(%error, "check or install Deno update");
                    let _ = events.send(UiEvent::Status(format!("Deno update was not installed: {error:#}")));
                }
            }
            running.store(false, Ordering::Release);
            let _ = events.send(UiEvent::DependencyUpdateState(false));
        });
    });

    let app_update_release = Arc::new(Mutex::new(None::<AppRelease>));
    let app_update_installer = Arc::new(Mutex::new(None::<StagedAppInstaller>));
    let app_update_busy = Arc::new(AtomicBool::new(false));
    let app_update_helper = Arc::new(Mutex::new(None::<crate::app_update::UpdateHelper>));

    let channel_state = app_update_channel_state.clone();
    let channel_release = app_update_release.clone();
    let channel_installer = app_update_installer.clone();
    let channel_store = store.clone();
    let channel_events = events_tx.clone();
    let channel_handle = handle.clone();
    let channel_busy = app_update_busy.clone();
    window.on_app_update_channel_requested(move |selected| {
        if channel_busy.load(Ordering::Acquire) {
            return;
        }
        let next = AppUpdateChannel::from_database_value(Some(if selected.as_str() == "Preview" {
            "preview"
        } else {
            "stable"
        }));
        let previous = match channel_state.lock() {
            Ok(mut state) => {
                let previous = *state;
                *state = next;
                previous
            }
            Err(_) => {
                let _ = channel_events.send(UiEvent::Status(
                    "Application update settings are unavailable.".to_owned(),
                ));
                return;
            }
        };
        if previous == next {
            return;
        }
        if let Ok(mut release) = channel_release.lock() {
            *release = None;
        }
        if let Ok(mut installer) = channel_installer.lock() {
            *installer = None;
        }
        let mut view = AppUpdateUiState::idle(
            next,
            format!(
                "{} channel selected. Check for updates to see available releases.",
                next.label()
            ),
        );
        view.available = false;
        let _ = channel_events.send(UiEvent::AppUpdateView(view));
        let store = channel_store.clone();
        let events = channel_events.clone();
        channel_handle.spawn(async move {
            if let Err(error) = store.set_app_update_channel(next, now()).await {
                error!(%error, "save application update channel");
                let mut view = AppUpdateUiState::idle(
                    next,
                    format!("Channel selected for this session but could not be saved: {error}"),
                );
                view.available = false;
                let _ = events.send(UiEvent::AppUpdateView(view));
            }
        });
    });

    let check_channel_state = app_update_channel_state.clone();
    let check_release_state = app_update_release.clone();
    let check_installer_state = app_update_installer.clone();
    let check_busy = app_update_busy.clone();
    let check_handle = handle.clone();
    let check_events = events_tx.clone();
    let check_operation_gate = operation_gate.clone();
    window.on_app_update_check_requested(move || {
        let Ok(operation) = check_operation_gate.try_admit() else {
            let _ = check_events.send(UiEvent::Status("A power action is pending or operation state is unavailable.".to_owned()));
            return;
        };
        if check_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let channel = match check_channel_state.lock() {
            Ok(channel) => *channel,
            Err(_) => {
                check_busy.store(false, Ordering::Release);
                let _ = check_events.send(UiEvent::Status(
                    "Application update settings are unavailable.".to_owned(),
                ));
                return;
            }
        };
        if let Ok(mut release) = check_release_state.lock() {
            *release = None;
        }
        if let Ok(mut installer) = check_installer_state.lock() {
            *installer = None;
        }
        let mut view = AppUpdateUiState::idle(channel, "Checking the official Yt Save releases…");
        view.checking = true;
        let _ = check_events.send(UiEvent::AppUpdateView(view));
        let events = check_events.clone();
        let release_state = check_release_state.clone();
        let running = check_busy.clone();
        check_handle.spawn(async move {
            let _operation = operation;
            let result = crate::app_update::check_latest(
                channel,
                env!("YT_SAVE_PRODUCT_VERSION"),
            )
            .await;
            let view = match result {
                Ok(CheckOutcome::UpToDate { current_version, release }) => {
                    let version = release.version.to_string();
                    let mut view = AppUpdateUiState::idle(
                        channel,
                        format!("Yt Save {current_version} is current on the {} channel.", channel.label()),
                    );
                    view.release_notes = app_update_notes_preview(&release.body);
                    view.release_url = release.html_url.to_string();
                    view.available = false;
                    if version != current_version.to_string() {
                        view.status = format!("Latest {} release is {version}; this app is {current_version}.", channel.label());
                    }
                    if let Ok(mut state) = release_state.lock() {
                        *state = Some(release);
                    }
                    view
                }
                Ok(CheckOutcome::UpdateAvailable { current_version, release }) => {
                    let mut view = AppUpdateUiState::idle(
                        channel,
                        format!("Yt Save {} is available (installed: {current_version}). Review the notes, then download the matching installer.", release.version),
                    );
                    view.release_notes = app_update_notes_preview(&release.body);
                    view.release_url = release.html_url.to_string();
                    view.available = true;
                    if let Ok(mut state) = release_state.lock() {
                        *state = Some(release);
                    }
                    view
                }
                Err(error) => {
                    error!(%error, "check application update");
                    AppUpdateUiState::idle(channel, format!("Could not check for application updates: {error}"))
                }
            };
            running.store(false, Ordering::Release);
            let _ = events.send(UiEvent::AppUpdateView(view));
        });
    });

    let download_release_state = app_update_release.clone();
    let download_installer_state = app_update_installer.clone();
    let download_channel_state = app_update_channel_state.clone();
    let download_busy = app_update_busy.clone();
    let download_handle = handle.clone();
    let download_events = events_tx.clone();
    let download_operation_gate = operation_gate.clone();
    window.on_app_update_download_requested(move || {
        let Ok(operation) = download_operation_gate.try_admit() else {
            let _ = download_events.send(UiEvent::Status("A power action is pending or operation state is unavailable.".to_owned()));
            return;
        };
        if download_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let channel = download_channel_state
            .lock()
            .map(|channel| *channel)
            .unwrap_or(AppUpdateChannel::Stable);
        let release = download_release_state.lock().ok().and_then(|state| state.clone());
        let Some(release) = release else {
            download_busy.store(false, Ordering::Release);
            let _ = download_events.send(UiEvent::AppUpdateView(AppUpdateUiState::idle(
                channel,
                "Check for updates again before downloading an installer.",
            )));
            return;
        };
        let mut view = AppUpdateUiState::idle(
            channel,
            format!("Preparing and downloading the matching {} installer…", release.version),
        );
        view.available = true;
        view.release_notes = app_update_notes_preview(&release.body);
        view.release_url = release.html_url.to_string();
        view.downloading = true;
        let _ = download_events.send(UiEvent::AppUpdateView(view));
        let events = download_events.clone();
        let running = download_busy.clone();
        let staged_state = download_installer_state.clone();
        download_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let kind = tokio::task::spawn_blocking(crate::app_update::detect_installed_installer)
                    .await
                    .context("join installed-package detection")??;
                let cache_dir = app_update_cache_directory()?;
                let path = crate::app_update::download_verified_installer(&release, kind, &cache_dir).await?;
                crate::app_update::verify_cached_installer(&release, kind, &path)?;
                Ok::<_, anyhow::Error>((kind, path))
            }
            .await;
            let view = match result {
                Ok((kind, path)) => {
                    let label = installer_kind_label(kind);
                    if let Ok(mut staged) = staged_state.lock() {
                        *staged = Some(StagedAppInstaller { path, kind });
                    }
                    let mut view = AppUpdateUiState::idle(
                        channel,
                        format!("Verified the {} {} installer. Click Install verified update when ready; downloads will be checked again before handoff.", release.version, label),
                    );
                    view.available = true;
                    view.install_ready = true;
                    view.release_notes = app_update_notes_preview(&release.body);
                    view.release_url = release.html_url.to_string();
                    view
                }
                Err(error) => {
                    error!(%error, "stage verified application installer");
                    let mut view = AppUpdateUiState::idle(
                        channel,
                        format!("The installer was not staged: {error}"),
                    );
                    view.available = true;
                    view.release_notes = app_update_notes_preview(&release.body);
                    view.release_url = release.html_url.to_string();
                    view
                }
            };
            running.store(false, Ordering::Release);
            let _ = events.send(UiEvent::AppUpdateView(view));
        });
    });

    let install_release_state = app_update_release.clone();
    let install_installer_state = app_update_installer.clone();
    let install_channel_state = app_update_channel_state.clone();
    let install_busy = app_update_busy.clone();
    let install_handle = handle.clone();
    let install_events = events_tx.clone();
    let install_gate = update_dispatch_gate.clone();
    let install_helper_state = app_update_helper.clone();
    let install_active_jobs = active_jobs.clone();
    let install_shutdown = shutdown_started.clone();
    let install_shutdown_committed = shutdown_committed.clone();
    let install_queue_wake = queue_wake.clone();
    let install_store = store.clone();
    let install_engine = engine.clone();
    let install_window = window.as_weak();
    let install_operation_gate = operation_gate.clone();
    window.on_app_update_install_requested(move || {
        let Ok(operation) = install_operation_gate.try_admit() else {
            let _ = install_events.send(UiEvent::Status("A power action is pending or operation state is unavailable.".to_owned()));
            return;
        };
        if install_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let channel = install_channel_state
            .lock()
            .map(|channel| *channel)
            .unwrap_or(AppUpdateChannel::Stable);
        if install_shutdown.load(Ordering::Acquire) {
            let has_helper = install_helper_state
                .lock()
                .is_ok_and(|state| state.is_some());
            if !has_helper {
                install_busy.store(false, Ordering::Release);
                let _ = install_events.send(UiEvent::AppUpdateView(AppUpdateUiState::idle(
                    channel,
                    "Yt Save is already shutting down and cannot start another update.",
                )));
                return;
            }
            let helper_state = install_helper_state.clone();
            let shutdown = install_shutdown.clone();
            let shutdown_committed = install_shutdown_committed.clone();
            let queue_wake = install_queue_wake.clone();
            let engine = install_engine.clone();
            let running = install_busy.clone();
            let events = install_events.clone();
            install_handle.spawn(async move {
                let _operation = operation;
                let result = tokio::task::spawn_blocking(move || {
                    cancel_staged_update_helper(&helper_state)
                })
                .await
                .context("join updater helper cancellation retry")
                .and_then(|result| result);
                match result {
                    Ok(()) => {
                        shutdown_committed.store(false, Ordering::Release);
                        shutdown.store(false, Ordering::Release);
                        queue_wake.notify_one();
                        engine.resume_accepting_yt_dlp_processes();
                        running.store(false, Ordering::Release);
                        let mut view = AppUpdateUiState::idle(
                            channel,
                            "The updater helper is confirmed stopped. Downloads can resume; retry the installation when ready.",
                        );
                        view.available = true;
                        view.install_ready = true;
                        let _ = events.send(UiEvent::AppUpdateView(view));
                    }
                    Err(error) => {
                        error!(%error, "retry updater helper cancellation");
                        running.store(false, Ordering::Release);
                        let mut view = AppUpdateUiState::idle(
                            channel,
                            format!("Safe shutdown mode remains active because the updater helper could not be confirmed stopped: {error}. Keep Yt Save open and retry this action."),
                        );
                        view.available = true;
                        view.install_ready = true;
                        let _ = events.send(UiEvent::AppUpdateView(view));
                    }
                }
            });
            return;
        }
        let release = install_release_state.lock().ok().and_then(|state| state.clone());
        let staged = install_installer_state.lock().ok().and_then(|state| state.clone());
        let (Some(release), Some(staged)) = (release, staged) else {
            install_busy.store(false, Ordering::Release);
            let _ = install_events.send(UiEvent::AppUpdateView(AppUpdateUiState::idle(
                channel,
                "Download and verify the update before installing it.",
            )));
            return;
        };
        if install_shutdown.swap(true, Ordering::AcqRel) {
            install_busy.store(false, Ordering::Release);
            let _ = install_events.send(UiEvent::AppUpdateView(AppUpdateUiState::idle(
                channel,
                "Yt Save is already shutting down and cannot start another update.",
            )));
            return;
        }
        let mut view = AppUpdateUiState::idle(channel, "Preparing a safe application update handoff…");
        view.available = true;
        view.install_ready = true;
        view.installing = true;
        view.release_notes = app_update_notes_preview(&release.body);
        view.release_url = release.html_url.to_string();
        let _ = install_events.send(UiEvent::AppUpdateView(view));
        let events = install_events.clone();
        let running = install_busy.clone();
        let gate = install_gate.clone();
        let active_jobs = install_active_jobs.clone();
        let shutdown = install_shutdown.clone();
        let shutdown_committed = install_shutdown_committed.clone();
        let queue_wake = install_queue_wake.clone();
        let helper_state = install_helper_state.clone();
        let helper_stop_failed = Arc::new(AtomicBool::new(false));
        let prepare_helper_stop_failed = helper_stop_failed.clone();
        let store = install_store.clone();
        let engine = install_engine.clone();
        let weak_window = install_window.clone();
        let event_handle = install_handle.clone();
        install_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let _dispatch_guard = gate.lock().await;
                let active_count = active_jobs
                    .lock()
                    .map_err(|_| anyhow::anyhow!("active download state is unavailable"))?
                    .len();
                if active_count != 0 {
                    anyhow::bail!("Finish or safely pause all active downloads before installing an application update.");
                }
                let saved_records = store.list_downloads().await?;
                if saved_records.iter().any(|record| is_active_status(&record.status)) {
                    anyhow::bail!("The saved queue still contains an active download; wait for it to finish before updating.");
                }
                engine.stop_accepting_yt_dlp_processes();
                let _process_guard = tokio::time::timeout(
                    Duration::from_secs(120),
                    engine.lock_for_yt_dlp_update(),
                )
                .await
                .context("yt-dlp operations did not finish within two minutes; the update was canceled")?;
                let verify_release = release.clone();
                let verify_path = staged.path.clone();
                tokio::task::spawn_blocking(move || {
                    crate::app_update::verify_cached_installer(
                        &verify_release,
                        staged.kind,
                        &verify_path,
                    )
                })
                .await
                .context("join cached application installer verification")??;
                let app_path = std::env::current_exe().context("locate the installed application")?;
                let cache_dir = app_update_cache_directory()?;
                let installer = staged.path.clone();
                let helper = tokio::task::spawn_blocking(move || {
                    crate::app_update::launch_update_helper(
                        &installer,
                        staged.kind,
                        &app_path,
                        &cache_dir,
                    )
                })
                .await
                .context("join application updater helper startup")??;
                let helper_ready = helper.is_ready();
                *helper_state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("updater helper state is unavailable"))? =
                    Some(helper);
                if !helper_ready {
                    prepare_helper_stop_failed.store(true, Ordering::Release);
                    queue_wake.notify_one();
                    anyhow::bail!("the updater helper did not become ready and could not be confirmed stopped; retry cancellation while keeping Yt Save open");
                }
                queue_wake.notify_one();
                if let Err(error) = pause_all_downloads(&store, &active_jobs, false).await {
                    let cancel_state = helper_state.clone();
                    let helper_stop_error =
                        tokio::task::spawn_blocking(move || cancel_staged_update_helper(&cancel_state))
                            .await
                            .context("join updater helper cancellation")?
                            .err();
                    if let Some(helper_stop_error) = helper_stop_error {
                        prepare_helper_stop_failed.store(true, Ordering::Release);
                        return Err(error).context(format!(
                            "preserve the queue before application update; updater helper stop failed: {helper_stop_error:#}"
                        ));
                    }
                    shutdown.store(false, Ordering::Release);
                    shutdown_committed.store(false, Ordering::Release);
                    return Err(error).context("preserve the queue before application update");
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            match result {
                Ok(()) => {
                    let event_helper_state = helper_state.clone();
                    let event_shutdown = shutdown.clone();
                    let event_shutdown_committed = shutdown_committed.clone();
                    let event_running = running.clone();
                    let event_events = events.clone();
                    let event_engine = engine.clone();
                    let event_queue_wake = queue_wake.clone();
                    let event_handle = event_handle.clone();
                    let invoke_result = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak_window.upgrade()
                            && let Err(error) = window.hide()
                        {
                            error!(%error, "hide window for application update");
                        }
                        if let Err(error) = slint::quit_event_loop() {
                            error!(%error, "hand off application update");
                            let helper_state = event_helper_state.clone();
                            let shutdown = event_shutdown.clone();
                            let shutdown_committed = event_shutdown_committed.clone();
                            let queue_wake = event_queue_wake.clone();
                            let engine = event_engine.clone();
                            let running = event_running.clone();
                            let events = event_events.clone();
                            let window = weak_window.clone();
                            event_handle.spawn(async move {
                                let stop_result = tokio::task::spawn_blocking(move || {
                                    cancel_staged_update_helper(&helper_state)
                                })
                                .await
                                .context("join updater helper cancellation after failed handoff")
                                .and_then(|result| result);
                                if stop_result.is_err() {
                                } else {
                                    shutdown.store(false, Ordering::Release);
                                    shutdown_committed.store(false, Ordering::Release);
                                    queue_wake.notify_one();
                                    engine.resume_accepting_yt_dlp_processes();
                                }
                                running.store(false, Ordering::Release);
                                let message = match stop_result {
                                    Ok(()) => format!("The update could not be started: {error}. The installed application is still available."),
                                    Err(stop_error) => format!("Safe shutdown mode remains active because the update handoff failed ({error}) and the updater helper could not be confirmed stopped: {stop_error}. Keep Yt Save open and retry this action."),
                                };
                                let mut view = AppUpdateUiState::idle(channel, message);
                                view.available = true;
                                view.install_ready = true;
                                let _ = events.send(UiEvent::AppUpdateView(view));
                                if let Err(show_error) = slint::invoke_from_event_loop(move || {
                                    if let Some(window) = window.upgrade()
                                        && let Err(show_error) = window.show()
                                    {
                                        error!(%show_error, "restore window after update handoff failure");
                                    }
                                }) {
                                    error!(%show_error, "schedule window restore after update handoff failure");
                                }
                            });
                            return;
                        }
                        event_shutdown_committed.store(true, Ordering::Release);
                        event_queue_wake.notify_one();
                    });
                    if let Err(error) = invoke_result {
                        let cancel_state = helper_state.clone();
                        let helper_stop_error = tokio::task::spawn_blocking(move || {
                            cancel_staged_update_helper(&cancel_state)
                        })
                        .await
                        .context("join updater helper cancellation after event-loop dispatch failure")
                        .and_then(|result| result)
                        .err();
                        if let Some(stop_error) = &helper_stop_error
                        {
                            error!(%stop_error, "stop updater helper after failed event-loop handoff");
                        }
                        if helper_stop_error.is_none() {
                            shutdown.store(false, Ordering::Release);
                            shutdown_committed.store(false, Ordering::Release);
                            queue_wake.notify_one();
                            engine.resume_accepting_yt_dlp_processes();
                        }
                        running.store(false, Ordering::Release);
                        let status = helper_stop_error.map_or_else(
                            || format!("Could not hand off to the installer: {error}"),
                            |stop_error| format!("Safe shutdown mode remains active because the installer handoff failed ({error}) and the updater helper could not be confirmed stopped: {stop_error}. Keep Yt Save open and retry this action."),
                        );
                        let _ = events.send(UiEvent::AppUpdateView(AppUpdateUiState::idle(
                            channel,
                            status,
                        )));
                    }
                }
                Err(error) => {
                    error!(%error, "prepare application update handoff");
                    let helper_stop_failed = prepare_helper_stop_failed.load(Ordering::Acquire);
                    if !helper_stop_failed {
                        shutdown.store(false, Ordering::Release);
                        shutdown_committed.store(false, Ordering::Release);
                        queue_wake.notify_one();
                        engine.resume_accepting_yt_dlp_processes();
                    }
                    running.store(false, Ordering::Release);
                    let mut view = AppUpdateUiState::idle(
                        channel,
                        if helper_stop_failed {
                            format!("Safe shutdown mode remains active because the update was not started ({error}) and the updater helper could not be confirmed stopped. Keep Yt Save open and retry this action.")
                        } else {
                            format!("The update was not started: {error}")
                        },
                    );
                    view.available = true;
                    view.install_ready = true;
                    view.release_notes = app_update_notes_preview(&release.body);
                    view.release_url = release.html_url.to_string();
                    let _ = events.send(UiEvent::AppUpdateView(view));
                }
            }
        });
    });

    let notes_release_state = app_update_release.clone();
    let notes_events = events_tx.clone();
    window.on_app_update_notes_requested(move || {
        let url = notes_release_state
            .lock()
            .ok()
            .and_then(|state| state.as_ref().map(|release| release.html_url.to_string()));
        if let Some(url) = url
            && let Err(error) = open_release_page(&url)
        {
            error!(%error, "open application release notes");
            let _ = notes_events
                .send(UiEvent::Status(format!("Could not open the release page: {error}")));
        }
    });

    let _ = events_tx.send(UiEvent::Refresh);

    let history_search_events = events_tx.clone();
    window.on_history_search_requested(move |query| {
        let _ = history_search_events.send(UiEvent::FilterHistory(query.to_string()));
    });

    let library_search_events = events_tx.clone();
    window.on_library_search_requested(move |query| {
        let _ = library_search_events.send(UiEvent::FilterLibrary(query.to_string()));
    });

    let library_filter_events = events_tx.clone();
    let organization_events = events_tx.clone();
    window.on_library_collection_filter_requested({
        let events = organization_events.clone();
        move |name| {
            let _ = events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Filter(
                name.to_string(),
            )));
        }
    });
    window.on_library_favorite_requested({
        let events = organization_events.clone();
        move |id, favorite| {
            let _ = events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Favorite(
                id.to_string(),
                favorite,
            )));
        }
    });
    window.on_library_collection_create_requested({
        let events = organization_events.clone();
        move |name| {
            let _ = events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Create(
                name.to_string(),
            )));
        }
    });
    window.on_library_collection_delete_requested({
        let events = organization_events.clone();
        move |name| {
            let _ = events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Delete(
                name.to_string(),
            )));
        }
    });
    window.on_library_collection_annotations_requested({
        let events = organization_events.clone();
        move |id, notes, tags| {
            let _ = events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Annotate(
                id.to_string(),
                notes.to_string(),
                tags.to_string(),
            )));
        }
    });
    window.on_library_collection_search_requested({
        let events = organization_events.clone();
        move |query| {
            let _ = events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Search(
                query.to_string(),
            )));
        }
    });
    window.on_library_collection_open_requested({
        let events = organization_events.clone();
        move |id| {
            let _ = events.send(UiEvent::LibraryOrganization(LibraryOrganizationAction::Open(
                id.to_string(),
            )));
        }
    });
    window.on_library_collection_member_requested(move |download, collection, member| {
        let _ = organization_events.send(UiEvent::LibraryOrganization(
            LibraryOrganizationAction::Member(download.to_string(), collection.to_string(), member),
        ));
    });
    window.on_library_filter_requested(move |filter| {
        let _ = library_filter_events.send(UiEvent::LibraryFilter(filter.to_string()));
    });

    let library_sort_events = events_tx.clone();
    window.on_library_sort_requested(move |sort| {
        let _ = library_sort_events.send(UiEvent::LibrarySort(sort.to_string()));
    });

    let library_view_events = events_tx.clone();
    window.on_library_view_requested(move |visible| {
        let _ = library_view_events.send(UiEvent::LibraryView(visible));
    });

    let subscription_view_store = store.clone();
    let subscription_view_review = playlist_subscription_review.clone();
    let subscription_view_window = window.as_weak();
    let subscription_view_handle = handle.clone();
    let subscription_view_events = events_tx.clone();
    window.on_subscriptions_view_requested(move |visible| {
        if !visible {
            return;
        }
        let store = subscription_view_store.clone();
        let review = subscription_view_review.clone();
        let weak_window = subscription_view_window.clone();
        let events = subscription_view_events.clone();
        let current_id =
            weak_window.upgrade().map(|window| window.get_selected_subscription_id().to_string());
        subscription_view_handle.spawn(async move {
            if let Err(error) =
                refresh_playlist_subscription_view(&store, &review, weak_window, current_id).await
            {
                error!(%error, "refresh playlist subscriptions");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not load playlist subscriptions: {error}"
                )));
            }
        });
    });

    let refresh_library_events = events_tx.clone();
    window.on_library_refresh_requested(move || {
        let _ = refresh_library_events.send(UiEvent::RefreshLibrary);
    });

    let save_subscription_selection = playlist_selection.clone();
    let save_subscription_store = store.clone();
    let save_subscription_engine = engine.clone();
    let save_subscription_review = playlist_subscription_review.clone();
    let save_subscription_window = window.as_weak();
    let save_subscription_events = events_tx.clone();
    let save_subscription_wake = queue_wake.clone();
    let save_subscription_handle = handle.clone();
    let save_subscription_shutdown = shutdown_started.clone();
    let save_subscription_dispatch_gate = update_dispatch_gate.clone();
    let save_subscription_presets = current_download_presets.clone();
    let save_subscription_check_active = playlist_subscription_check_active.clone();
    let save_subscription_operation_gate = operation_gate.clone();
    window.on_subscribe_playlist_requested(move |kind| {
        let Some(kind) = crate::persistence::SubscriptionKind::from_label(&kind) else {
            let _ = save_subscription_events.send(UiEvent::Status("Invalid subscription type.".to_owned()));
            return;
        };
        if save_subscription_shutdown.load(Ordering::Acquire) {
            let _ = save_subscription_events
                .send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let selection = save_subscription_selection.lock().ok().and_then(|state| state.clone());
        let Some(selection) = selection else {
            let _ = save_subscription_events
                .send(UiEvent::Status("Analyze a playlist before saving a subscription.".to_owned()));
            return;
        };
        let Ok(operation) = save_subscription_operation_gate.try_admit() else {
            let _ = save_subscription_events.send(UiEvent::Status(
                "Cannot save the subscription while power actions are being prepared.".to_owned(),
            ));
            return;
        };
        let Some(check_guard) = PlaylistSubscriptionCheckGuard::start(
            &save_subscription_check_active,
            save_subscription_window.clone(),
        ) else {
            let _ = save_subscription_events.send(UiEvent::Status(
                "A playlist check is already running. Wait for it to finish before saving another.".to_owned(),
            ));
            return;
        };
        let store = save_subscription_store.clone();
        let engine = save_subscription_engine.clone();
        let review = save_subscription_review.clone();
        let weak_window = save_subscription_window.clone();
        let events = save_subscription_events.clone();
        let queue_wake = save_subscription_wake.clone();
        let shutdown_started = save_subscription_shutdown.clone();
        let dispatch_gate = save_subscription_dispatch_gate.clone();
        let current_download_presets = save_subscription_presets.clone();
        save_subscription_handle.spawn(async move {
            let _operation = operation;
            let _check_guard = check_guard;
            match store.list_playlist_subscriptions().await {
                Ok(subscriptions) => {
                    if let Some(existing) = subscriptions
                        .iter()
                        .find(|subscription| subscription.url == selection.source_url)
                    {
                        let _ = events.send(UiEvent::Status(
                            "This playlist is already saved as a subscription.".to_owned(),
                        ));
                        if let Err(error) = refresh_playlist_subscription_view(
                            &store,
                            &review,
                            weak_window.clone(),
                            Some(existing.id.clone()),
                        )
                        .await
                        {
                            error!(%error, "refresh existing playlist subscription");
                        }
                        return;
                    }
                }
                Err(error) => {
                    error!(%error, "check existing playlist subscriptions");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not check saved playlists: {error}"
                    )));
                    return;
                }
            }
            let subscription_id = Uuid::new_v4().to_string();
            let created = if kind == crate::persistence::SubscriptionKind::Playlist {
                store.create_playlist_subscription(subscription_id.clone(), selection.source_url, selection.title, selection.source, now()).await
            } else {
                store.create_typed_subscription(subscription_id.clone(), selection.source_url, selection.title, selection.source, now(), kind).await
            };
            if let Err(error) = created {
                error!(%error, "save playlist subscription");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not save this playlist subscription: {error}"
                )));
                return;
            }
            let weak = weak_window.clone();
            let selected_subscription_id = subscription_id.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.set_show_inbox(false);
                    window.set_show_library(false);
                    window.set_selected_subscription_id(selected_subscription_id.into());
                    window.set_show_subscriptions(true);
                }
            });
            let _ = events.send(UiEvent::Status(
                "Saved the playlist. Checking its entries for your review…".to_owned(),
            ));
            match perform_playlist_subscription_check(
                &store,
                &engine,
                &subscription_id,
                &current_download_presets,
                &dispatch_gate,
                &shutdown_started,
            )
            .await
            {
                Ok(result) => {
                    let _ = events.send(UiEvent::Status(playlist_subscription_check_status(result)));
                    if result.auto_queued_entries > 0 {
                        queue_wake.notify_one();
                    }
                }
                Err(error) => {
                    if shutdown_started.load(Ordering::Acquire) {
                        return;
                    }
                    let _ = store
                        .record_playlist_subscription_error(subscription_id.clone(), error.to_string(), now())
                        .await;
                    error!(%error, subscription_id = %subscription_id, "check new playlist subscription");
                    let _ = events.send(UiEvent::Status(format!(
                        "Playlist saved, but its first check failed: {error}"
                    )));
                }
            }
            if let Err(error) = refresh_playlist_subscription_view(
                &store,
                &review,
                weak_window,
                Some(subscription_id),
            )
            .await
            {
                error!(%error, "refresh newly saved playlist subscription");
            }
        });
    });

    let selected_subscription_store = store.clone();
    let selected_subscription_review = playlist_subscription_review.clone();
    let selected_subscription_window = window.as_weak();
    let selected_subscription_events = events_tx.clone();
    let selected_subscription_handle = handle.clone();
    window.on_playlist_subscription_selected_requested(move |id| {
        let store = selected_subscription_store.clone();
        let review = selected_subscription_review.clone();
        let weak_window = selected_subscription_window.clone();
        let events = selected_subscription_events.clone();
        let id = id.to_string();
        selected_subscription_handle.spawn(async move {
            if let Err(error) =
                refresh_playlist_subscription_view(&store, &review, weak_window, Some(id)).await
            {
                error!(%error, "select playlist subscription");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not load this playlist's archive: {error}"
                )));
            }
        });
    });

    let check_subscription_store = store.clone();
    let check_subscription_engine = engine.clone();
    let check_subscription_review = playlist_subscription_review.clone();
    let check_subscription_window = window.as_weak();
    let check_subscription_events = events_tx.clone();
    let check_subscription_wake = queue_wake.clone();
    let check_subscription_handle = handle.clone();
    let check_subscription_active = playlist_subscription_check_active.clone();
    let check_subscription_dispatch_gate = update_dispatch_gate.clone();
    let check_subscription_shutdown = shutdown_started.clone();
    let check_subscription_presets = current_download_presets.clone();
    let check_subscription_operation_gate = operation_gate.clone();
    window.on_playlist_subscription_check_requested(move |id| {
        if check_subscription_shutdown.load(Ordering::Acquire) {
            let _ = check_subscription_events
                .send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let id = id.to_string();
        let store = check_subscription_store.clone();
        let engine = check_subscription_engine.clone();
        let review = check_subscription_review.clone();
        let weak_window = check_subscription_window.clone();
        let events = check_subscription_events.clone();
        let queue_wake = check_subscription_wake.clone();
        let dispatch_gate = check_subscription_dispatch_gate.clone();
        let shutdown_started = check_subscription_shutdown.clone();
        let current_download_presets = check_subscription_presets.clone();
        let Ok(operation) = check_subscription_operation_gate.try_admit() else {
            let _ = events.send(UiEvent::Status(
                "Cannot check the subscription while power actions are being prepared.".to_owned(),
            ));
            return;
        };
        let Some(check_guard) = PlaylistSubscriptionCheckGuard::start(
            &check_subscription_active,
            check_subscription_window.clone(),
        ) else {
            let _ = events.send(UiEvent::Status(
                "A playlist check is already running. Wait for it to finish before checking again."
                    .to_owned(),
            ));
            return;
        };
        check_subscription_handle.spawn(async move {
            let _operation = operation;
            let _check_guard = check_guard;
            let _ =
                events.send(UiEvent::Status("Checking the playlist for new entries…".to_owned()));
            match perform_playlist_subscription_check(
                &store,
                &engine,
                &id,
                &current_download_presets,
                &dispatch_gate,
                &shutdown_started,
            )
            .await
            {
                Ok(result) => {
                    let _ =
                        events.send(UiEvent::Status(playlist_subscription_check_status(result)));
                    if result.auto_queued_entries > 0 {
                        queue_wake.notify_one();
                    }
                }
                Err(error) => {
                    if shutdown_started.load(Ordering::Acquire) {
                        return;
                    }
                    let _ = store
                        .record_playlist_subscription_error(id.clone(), error.to_string(), now())
                        .await;
                    error!(%error, subscription_id = %id, "check playlist subscription");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not check this playlist: {error}")));
                }
            }
            if let Err(error) =
                refresh_playlist_subscription_view(&store, &review, weak_window, Some(id)).await
            {
                error!(%error, "refresh checked playlist subscription");
            }
        });
    });

    let frequency_subscription_store = store.clone();
    let frequency_subscription_review = playlist_subscription_review.clone();
    let frequency_subscription_window = window.as_weak();
    let frequency_subscription_events = events_tx.clone();
    let frequency_subscription_handle = handle.clone();
    let on_playlist_subscription_frequency_requested_gate = operation_gate.clone();
    window.on_playlist_subscription_frequency_requested(move |id, label| {
        let Some(operation) = admit_operation(
            &on_playlist_subscription_frequency_requested_gate,
            &frequency_subscription_events,
        ) else {
            return;
        };
        let id = id.to_string();
        if id.is_empty() {
            return;
        }
        let label = label.to_string();
        let Some(interval_seconds) = subscription_check_frequency_seconds(&label) else {
            let _ = frequency_subscription_events
                .send(UiEvent::Status("Choose a supported playlist check frequency.".to_owned()));
            return;
        };
        let store = frequency_subscription_store.clone();
        let review = frequency_subscription_review.clone();
        let weak_window = frequency_subscription_window.clone();
        let events = frequency_subscription_events.clone();
        frequency_subscription_handle.spawn(async move {
            let _operation = operation;
            match store
                .set_playlist_subscription_check_interval(id.clone(), interval_seconds, now())
                .await
            {
                Ok(()) => {
                    let message = if interval_seconds == 0 {
                        "Automatic checks are off for this playlist.".to_owned()
                    } else {
                        format!(
                            "This playlist will be checked {} while Yt Save is running.",
                            label.to_lowercase()
                        )
                    };
                    let _ = events.send(UiEvent::Status(message));
                }
                Err(error) => {
                    error!(%error, subscription_id = %id, "update playlist check frequency");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not update the playlist check frequency: {error}"
                    )));
                }
            }
            if let Err(error) =
                refresh_playlist_subscription_view(&store, &review, weak_window, Some(id)).await
            {
                error!(%error, "refresh playlist after changing its check frequency");
            }
        });
    });

    let preset_subscription_store = store.clone();
    let preset_subscription_review = playlist_subscription_review.clone();
    let preset_subscription_window = window.as_weak();
    let preset_subscription_events = events_tx.clone();
    let preset_subscription_handle = handle.clone();
    let on_playlist_subscription_preset_requested_gate = operation_gate.clone();
    window.on_playlist_subscription_preset_requested(move |id, label| {
        let Some(operation) = admit_operation(
            &on_playlist_subscription_preset_requested_gate,
            &preset_subscription_events,
        ) else {
            return;
        };
        let id = id.to_string();
        if id.is_empty() {
            return;
        }
        let name = if label.as_str() == CURRENT_SUBSCRIPTION_PRESET {
            None
        } else if let Some(name) = label.strip_prefix(SUBSCRIPTION_PRESET_PREFIX) {
            Some(name.to_owned())
        } else {
            return;
        };
        let store = preset_subscription_store.clone();
        let review = preset_subscription_review.clone();
        let weak_window = preset_subscription_window.clone();
        let events = preset_subscription_events.clone();
        preset_subscription_handle.spawn(async move {
            let _operation = operation;
            match store.set_playlist_subscription_download_preset(id.clone(), name).await {
                Ok(()) => {
                    let _ = events
                        .send(UiEvent::Status("Subscription download preset saved.".to_owned()));
                }
                Err(error) => {
                    error!(%error, subscription_id = %id, "save subscription download preset");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save the subscription preset: {error}"
                    )));
                }
            }
            if let Err(error) =
                refresh_playlist_subscription_view(&store, &review, weak_window, Some(id)).await
            {
                error!(%error, "refresh subscription preset");
            }
        });
    });

    let retention_store = store.clone();
    let retention_review = playlist_subscription_review.clone();
    let retention_window = window.as_weak();
    let retention_events = events_tx.clone();
    let retention_handle = handle.clone();
    let on_playlist_subscription_retention_requested_gate = operation_gate.clone();
    window.on_playlist_subscription_retention_requested(move |id, label| {
        let Some(operation) =
            admit_operation(&on_playlist_subscription_retention_requested_gate, &retention_events)
        else {
            return;
        };
        let limit = match label.as_str() {
            "Keep all" => None,
            "Latest 50" => Some(50),
            "Latest 100" => Some(100),
            "Latest 500" => Some(500),
            _ => return,
        };
        let id = id.to_string();
        if id.is_empty() {
            return;
        }
        let store = retention_store.clone();
        let review = retention_review.clone();
        let weak_window = retention_window.clone();
        let events = retention_events.clone();
        retention_handle.spawn(async move {
            let _operation = operation;
            match store.set_playlist_subscription_pending_retention(id.clone(), limit, now()).await
            {
                Ok(count) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Retention saved. {count} older pending entries marked ignored."
                    )));
                }
                Err(error) => {
                    error!(%error, subscription_id = %id, "save subscription retention");
                    let _ =
                        events.send(UiEvent::Status(format!("Could not save retention: {error}")));
                }
            }
            if let Err(error) =
                refresh_playlist_subscription_view(&store, &review, weak_window, Some(id)).await
            {
                error!(%error, "refresh subscription retention");
            }
        });
    });

    let auto_queue_subscription_store = store.clone();
    let auto_queue_subscription_review = playlist_subscription_review.clone();
    let auto_queue_subscription_window = window.as_weak();
    let auto_queue_subscription_events = events_tx.clone();
    let auto_queue_subscription_handle = handle.clone();
    let on_playlist_subscription_auto_queue_requested_gate = operation_gate.clone();
    window.on_playlist_subscription_auto_queue_requested(move |id, enabled| {
        let Some(operation) = admit_operation(&on_playlist_subscription_auto_queue_requested_gate, &auto_queue_subscription_events) else { return; };
        let id = id.to_string();
        if id.is_empty() {
            return;
        }
        let store = auto_queue_subscription_store.clone();
        let review = auto_queue_subscription_review.clone();
        let weak_window = auto_queue_subscription_window.clone();
        let events = auto_queue_subscription_events.clone();
        auto_queue_subscription_handle.spawn(async move {
            let _operation = operation;
            match store
                .set_playlist_subscription_auto_queue_new_entries(id.clone(), enabled)
                .await
            {
                Ok(()) => {
                    let message = if enabled {
                        "New available entries for this playlist will be auto-queued using the current New Download choices and save folder."
                    } else {
                        "New entries for this playlist will wait for your review."
                    };
                    let _ = events.send(UiEvent::Status(message.to_owned()));
                }
                Err(error) => {
                    error!(%error, subscription_id = %id, "update playlist auto-queue preference");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not update the playlist auto-queue setting: {error}"
                    )));
                }
            }
            if let Err(error) =
                refresh_playlist_subscription_view(&store, &review, weak_window, Some(id)).await
            {
                error!(%error, "refresh playlist after changing auto-queue setting");
            }
        });
    });

    let delete_subscription_store = store.clone();
    let delete_subscription_review = playlist_subscription_review.clone();
    let delete_subscription_window = window.as_weak();
    let delete_subscription_events = events_tx.clone();
    let delete_subscription_handle = handle.clone();
    let on_playlist_subscription_delete_requested_gate = operation_gate.clone();
    window.on_playlist_subscription_delete_requested(move |id| {
        let Some(operation) = admit_operation(&on_playlist_subscription_delete_requested_gate, &delete_subscription_events) else { return; };
        let id = id.to_string();
        let store = delete_subscription_store.clone();
        let review = delete_subscription_review.clone();
        let weak_window = delete_subscription_window.clone();
        let events = delete_subscription_events.clone();
        delete_subscription_handle.spawn(async move {
            let _operation = operation;
            match store.delete_playlist_subscription(id.clone()).await {
                Ok(true) => {
                    let _ = events.send(UiEvent::Status(
                        "Removed the saved playlist and its tracking archive. Downloaded files and queue history were kept.".to_owned(),
                    ));
                    if let Err(error) = refresh_playlist_subscription_view(&store, &review, weak_window, None).await {
                        error!(%error, "refresh subscriptions after removal");
                    }
                }
                Ok(false) => {
                    let _ = events.send(UiEvent::Status("That playlist subscription no longer exists.".to_owned()));
                }
                Err(error) => {
                    error!(%error, subscription_id = %id, "remove playlist subscription");
                    let _ = events.send(UiEvent::Status(format!("Could not remove the subscription: {error}")));
                }
            }
        });
    });

    let toggle_subscription_review = playlist_subscription_review.clone();
    let toggle_subscription_window = window.as_weak();
    let toggle_subscription_events = events_tx.clone();
    window.on_playlist_subscription_entry_toggle_requested(move |media_key| {
        let media_key = media_key.to_string();
        let snapshot = match toggle_subscription_review.lock() {
            Ok(mut review) => {
                if review.entries.iter().any(|entry| {
                    entry.media_key == media_key && entry.state == "new" && entry.available
                }) && !review.selected_media_keys.remove(&media_key)
                {
                    review.selected_media_keys.insert(media_key.clone());
                }
                Some(review.clone())
            }
            Err(_) => None,
        };
        let Some(snapshot) = snapshot else {
            let _ = toggle_subscription_events
                .send(UiEvent::Status("Playlist review state is unavailable.".to_owned()));
            return;
        };
        let rows =
            playlist_subscription_entry_rows(&snapshot.entries, &snapshot.selected_media_keys);
        let summary = if snapshot.selected_media_keys.is_empty() {
            "Select new entries to queue or dismiss them.".to_owned()
        } else {
            format!(
                "{} new {} selected",
                snapshot.selected_media_keys.len(),
                plural_word(snapshot.selected_media_keys.len(), "entry", "entries")
            )
        };
        let selected_count = i32::try_from(snapshot.selected_media_keys.len()).unwrap_or(i32::MAX);
        let weak = toggle_subscription_window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.set_playlist_subscription_entries(ModelRc::new(VecModel::from(rows)));
                window.set_subscription_selection_summary(summary.into());
                window.set_playlist_subscription_selected_count(selected_count);
            }
        });
    });

    let dismiss_subscription_store = store.clone();
    let dismiss_subscription_review = playlist_subscription_review.clone();
    let dismiss_subscription_window = window.as_weak();
    let dismiss_subscription_events = events_tx.clone();
    let dismiss_subscription_handle = handle.clone();
    let on_playlist_subscription_dismiss_selected_requested_gate = operation_gate.clone();
    window.on_playlist_subscription_dismiss_selected_requested(move || {
        let Some(operation) = admit_operation(
            &on_playlist_subscription_dismiss_selected_requested_gate,
            &dismiss_subscription_events,
        ) else {
            return;
        };
        let snapshot = dismiss_subscription_review.lock().ok().map(|review| review.clone());
        let Some(snapshot) = snapshot else {
            return;
        };
        if snapshot.subscription_id.is_empty() || snapshot.selected_media_keys.is_empty() {
            return;
        }
        let store = dismiss_subscription_store.clone();
        let review = dismiss_subscription_review.clone();
        let weak_window = dismiss_subscription_window.clone();
        let events = dismiss_subscription_events.clone();
        let keys = snapshot.selected_media_keys.into_iter().collect::<Vec<_>>();
        let id = snapshot.subscription_id;
        dismiss_subscription_handle.spawn(async move {
            let _operation = operation;
            match store.dismiss_playlist_subscription_entries(id.clone(), keys, now()).await {
                Ok(count) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Dismissed {count} new playlist {}.",
                        plural_word(count, "entry", "entries")
                    )));
                    if let Err(error) =
                        refresh_playlist_subscription_view(&store, &review, weak_window, Some(id))
                            .await
                    {
                        error!(%error, "refresh dismissed playlist entries");
                    }
                }
                Err(error) => {
                    error!(%error, "dismiss new playlist entries");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not dismiss selected entries: {error}"
                    )));
                }
            }
        });
    });

    let queue_subscription_store = store.clone();
    let queue_subscription_review = playlist_subscription_review.clone();
    let queue_subscription_window = window.as_weak();
    let queue_subscription_events = events_tx.clone();
    let queue_subscription_handle = handle.clone();
    let queue_subscription_wake = queue_wake.clone();
    let queue_subscription_filename_template = current_filename_template.clone();
    let queue_subscription_presets = current_download_presets.clone();
    let queue_subscription_dispatch_gate = update_dispatch_gate.clone();
    let queue_subscription_shutdown = shutdown_started.clone();
    let on_playlist_subscription_queue_selected_requested_gate = operation_gate.clone();
    window.on_playlist_subscription_queue_selected_requested(move || {
        let Some(operation) = admit_operation(&on_playlist_subscription_queue_selected_requested_gate, &queue_subscription_events) else { return; };
        if queue_subscription_shutdown.load(Ordering::Acquire) {
            let _ = queue_subscription_events
                .send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let snapshot = queue_subscription_review.lock().ok().map(|review| review.clone());
        let Some(snapshot) = snapshot else {
            return;
        };
        let Some(subscription) = snapshot.subscription.clone() else {
            return;
        };
        if subscription.download_preset_name.is_none()
            && !time_range_is_applied(&queue_subscription_window, &queue_subscription_presets)
        {
            let _ = queue_subscription_events.send(UiEvent::Status("Apply or clear the time range before queueing.".to_owned()));
            return;
        }
        let selected_entries = snapshot
            .entries
            .iter()
            .filter(|entry| snapshot.selected_media_keys.contains(&entry.media_key))
            .cloned()
            .collect::<Vec<_>>();
        if selected_entries.is_empty() {
            return;
        }
        let Some(window) = queue_subscription_window.upgrade() else {
            return;
        };
        let filename_template = match queue_subscription_filename_template.lock() {
            Ok(template) => template.clone(),
            Err(_) => {
                error!("current filename template is unavailable");
                let _ = queue_subscription_events.send(UiEvent::Status(
                    "The filename template is unavailable; restart Yt Save and try again.".to_owned(),
                ));
                return;
            }
        };
        let (
            audio_only,
            video_only,
            subtitle_only,
            metadata_only,
            thumbnail_only,
            audio_format,
            audio_quality,
            video_quality,
            speed_limit_label,
            directory,
            organize_media_folders,
            group_downloads_by_site,
            scheduled,
            local_time,
            schedule_repeat_label,
        ) = (
            window.get_audio_only(),
            window.get_video_only(),
            window.get_subtitle_only(),
            window.get_metadata_only(),
            window.get_thumbnail_only(),
            window.get_audio_format().to_string(),
            window.get_audio_quality().to_string(),
            window.get_video_quality().to_string(),
            window.get_download_speed_limit().to_string(),
            window.get_download_directory().to_string(),
            window.get_organize_media_folders(),
            window.get_group_downloads_by_site(),
            window.get_schedule_download(),
            window.get_schedule_local_time().to_string(),
            window.get_schedule_repeat().to_string(),
        );
        if subtitle_only && subscription.download_preset_name.is_none() {
            let _ = queue_subscription_events.send(UiEvent::Status(
                "Subtitle-only playlist batches are not available yet. Choose Video + audio, Video only, or Audio only."
                    .to_owned(),
            ));
            return;
        }
        let scheduled_at = if scheduled {
            match parse_local_schedule(&local_time, now()) {
                Ok(timestamp) => Some(timestamp),
                Err(error) => {
                    let _ = queue_subscription_events.send(UiEvent::Status(error.to_string()));
                    return;
                }
            }
        } else {
            None
        };
        let schedule_repeat_interval_seconds = scheduled_at
            .and_then(|_| schedule_repeat_interval_from_label(&schedule_repeat_label));
        let current_subtitle_settings = (
            window.get_subtitle_languages().to_string(),
            SubtitleFormat::from_database_value(window.get_subtitle_format().as_str()).unwrap_or_default(),
            window.get_include_auto_subtitles(),
        );
        let mut presets = DownloadPresets::from_ui_values(
            audio_only,
            video_only,
            &audio_format,
            &audio_quality,
            &video_quality,
        )
        .with_download_speed_limit_label(&speed_limit_label);
        if let Ok(current) = queue_subscription_presets.lock() {
            presets.collision_policy = current.collision_policy;
            presets.priority = current.priority;
            presets.video_codec = current.video_codec;
            presets.video_container = current.video_container;
            presets.video_fallback_policy = current.video_fallback_policy;
            presets.embed_metadata = current.embed_metadata;
            presets.embed_subtitles = current.embed_subtitles;
            presets.split_chapters = current.split_chapters;
            presets.range_start_seconds = current.range_start_seconds;
            presets.range_end_seconds = current.range_end_seconds;
        }
        if subscription.download_preset_name.is_none()
            && (presets.range_start_seconds.is_some() || presets.range_end_seconds.is_some())
        {
            let _ = queue_subscription_events.send(UiEvent::Status("Clear the time range before queueing playlist entries.".to_owned()));
            return;
        }
        if metadata_only {
            presets.mode = DownloadMode::MetadataOnly;
        } else if thumbnail_only {
            presets.mode = DownloadMode::ThumbnailOnly;
        }
        presets.embed_subtitles &= matches!(presets.mode, DownloadMode::Video | DownloadMode::VideoOnly);
        presets.embed_thumbnail &= presets.mode == DownloadMode::AudioOnly;
        presets.embed_metadata &= matches!(presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        presets.split_chapters &= matches!(presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        if presets.split_chapters && (presets.range_start_seconds.is_some() || presets.range_end_seconds.is_some()) {
            let _ = queue_subscription_events.send(UiEvent::Status("Clear the time range before splitting chapters.".to_owned()));
            return;
        }
        let store = queue_subscription_store.clone();
        let review = queue_subscription_review.clone();
        let weak_window = queue_subscription_window.clone();
        let events = queue_subscription_events.clone();
        let queue_wake = queue_subscription_wake.clone();
        let handle = queue_subscription_handle.clone();
        let dispatch_gate = queue_subscription_dispatch_gate.clone();
        let shutdown = queue_subscription_shutdown.clone();
        let override_destination = queue_subscription_window.upgrade().is_some_and(|window| window.get_override_queue_rule_destination());
        handle.spawn(async move {
            let _operation = operation;
            let named = match subscription_named_preset(&store, &subscription).await {
                Ok(named) => named,
                Err(error) => {
                    let _ = events.send(UiEvent::Status(error.to_string()));
                    return;
                }
            };
            let (presets, filename_template, directory, organize_media_folders, group_downloads_by_site, subtitle_settings) =
                if let Some(named) = named {
                    (
                        named.presets,
                        named.filename_template,
                        named.download_directory,
                        named.organize_media_folders.unwrap_or(organize_media_folders),
                        named.group_downloads_by_site.unwrap_or(group_downloads_by_site),
                        (named.subtitle_languages, named.subtitle_format, named.include_auto_subtitles),
                    )
                } else {
                    (presets, filename_template, directory, organize_media_folders, group_downloads_by_site, current_subtitle_settings)
                };
            if presets.mode == DownloadMode::SubtitlesOnly
                || presets.range_start_seconds.is_some()
                || presets.range_end_seconds.is_some()
            {
                let _ = events.send(UiEvent::Status(
                    "Choose a preset without subtitle-only mode or a time range for playlist entries.".to_owned(),
                ));
                return;
            }
            let playlist_title = subscription.title.clone();
            let subscription_id = subscription.id.clone();
            let subscription_url = subscription.url.clone();
            let organization_mode = presets.mode;
            let separate_folder = match store.load_separate_playlist_folder().await {
                Ok(value) => value,
                Err(error) => { let _ = events.send(UiEvent::Status(format!("Could not read playlist folder preference: {error}"))); return; }
            };
            let destination = match tokio::task::spawn_blocking(move || {
                let directory = organized_download_directory(
                    Path::new(&directory),
                    organization_mode,
                    organize_media_folders,
                    group_downloads_by_site,
                    &subscription_url,
                );
                if separate_folder {
                    create_playlist_subscription_directory(Path::new(&directory), &playlist_title, &subscription_id)
                } else {
                    ensure_organized_directory_exists(Path::new(&directory))?;
                    validate_download_directory(Path::new(&directory))
                }
            })
            .await
            {
                Ok(Ok(path)) => path.to_string_lossy().into_owned(),
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not use the selected save folder: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not validate the selected save folder: {error}"
                    )));
                    return;
                }
            };
            let group_id = Uuid::new_v4().to_string();
            let mut items = selected_entries
                .into_iter()
                .map(|entry| {
                    let mut record = DownloadRecord::queued(
                        Uuid::new_v4().to_string(),
                        entry.media_url.clone(),
                        now(),
                    );
                    record.title = entry.title;
                    record.source = subscription.source.clone();
                    record.media_id = entry.media_id.clone();
                    if filename_template.contains("{playlist_index}") {
                        record.output_playlist_index = entry.playlist_index.and_then(|index| u32::try_from(index).ok()).filter(|index| (1..=999_999).contains(index));
                    }
                    record.playlist_group_id = Some(group_id.clone());
                    record.separate_playlist_folder = false;
                    record.playlist_group_title = Some(subscription.title.clone());
                    record.collision_policy = presets.collision_policy;
                    record.priority = presets.priority;
                    record.video_codec = presets.video_codec;
                    record.video_container = presets.video_container;
                    record.embed_metadata = presets.embed_metadata;
    record.embed_thumbnail = presets.embed_thumbnail && presets.mode == DownloadMode::AudioOnly;
                    record.embed_subtitles = presets.embed_subtitles
                        && matches!(presets.mode, DownloadMode::Video | DownloadMode::VideoOnly);
                    record.subtitle_languages = subtitle_settings.0.clone();
                    record.subtitle_format = subtitle_settings.1;
                    record.include_auto_subtitles = subtitle_settings.2;
                    record.split_chapters = presets.split_chapters;
                    record.range_start_seconds = presets.range_start_seconds;
                    record.range_end_seconds = presets.range_end_seconds;
            record.download_mode = presets.mode;
                    record.audio_format = presets.audio_format;
                    record.audio_quality = presets.audio_quality;
                    record.video_quality = presets.video_quality;
                    record.video_fallback_policy = presets.video_fallback_policy;
                    record.download_speed_limit_bytes_per_second =
                        presets.download_speed_limit_bytes_per_second;
                    record.filename_template = filename_template.clone();
                    record.scheduled_at = scheduled_at;
                    record.schedule_repeat_interval_seconds = schedule_repeat_interval_seconds;
                    if scheduled_at.is_some() {
                        record.status = "Waiting for schedule".to_owned();
                    }
                    record.download_directory = destination.clone();
                    PlaylistSubscriptionQueueItem { media_key: entry.media_key, record }
                })
                .collect::<Vec<_>>();
            let mut records: Vec<_> = items.iter().map(|item| item.record.clone()).collect();
            if let Err(error) = playlist_queue_rules::apply(&store, &mut records, organize_media_folders, group_downloads_by_site, subscription.download_preset_name.is_some() || override_destination).await {
                let _ = events.send(UiEvent::Status(format!("Could not apply playlist queue rules: {error}")));
                return;
            }
            for (item, record) in items.iter_mut().zip(records) { item.record = record; }
            let _dispatch_guard = dispatch_gate.lock().await;
            if shutdown.load(Ordering::Acquire) {
                let _ = events.send(UiEvent::Status(
                    "Playlist entries were not queued because Yt Save is shutting down.".to_owned(),
                ));
                return;
            }
            match store.queue_playlist_subscription_entries(subscription.id.clone(), items).await {
                Ok(count) => {
                    let _ = events.send(UiEvent::Refresh);
                    let message = if let Some(timestamp) = scheduled_at {
                        format!(
                            "Scheduled {count} new playlist {} for {} local time.",
                            plural_word(count, "entry", "entries"),
                            format_local_schedule(timestamp)
                        )
                    } else {
                        format!(
                            "Queued {count} new playlist {} from the subscription.",
                            plural_word(count, "entry", "entries")
                        )
                    };
                    let _ = events.send(UiEvent::Status(message));
                    queue_wake.notify_one();
                    if let Err(error) = refresh_playlist_subscription_view(
                        &store,
                        &review,
                        weak_window,
                        Some(subscription.id),
                    )
                    .await
                    {
                        error!(%error, "refresh queued playlist subscription entries");
                    }
                }
                Err(error) => {
                    error!(%error, "queue new playlist subscription entries");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not queue new playlist entries: {error}"
                    )));
                }
            }
        });
    });

    let scheduled_subscription_store = store.clone();
    let scheduled_subscription_engine = engine.clone();
    let scheduled_subscription_review = playlist_subscription_review.clone();
    let scheduled_subscription_active = playlist_subscription_check_active.clone();
    let scheduled_subscription_window = window.as_weak();
    let scheduled_subscription_events = events_tx.clone();
    let scheduled_subscription_wake = queue_wake.clone();
    let scheduled_subscription_shutdown = shutdown_started.clone();
    handle.spawn(run_playlist_subscription_scheduler(
        scheduled_subscription_store,
        scheduled_subscription_engine,
        PlaylistSubscriptionSchedulerState {
            operation_gate: operation_gate.clone(),
            queue_wake: scheduled_subscription_wake,
            dispatch_gate: update_dispatch_gate.clone(),
            current_download_presets: current_download_presets.clone(),
            review_state: scheduled_subscription_review,
            check_active: scheduled_subscription_active,
            weak_window: scheduled_subscription_window,
            events: scheduled_subscription_events,
            shutdown_started: scheduled_subscription_shutdown,
        },
    ));

    let enqueue_filename_template = current_filename_template.clone();
    let enqueue_presets = current_download_presets.clone();
    let inbox_review_override = Arc::new(Mutex::new(None::<String>));
    let enqueue_review_override = inbox_review_override.clone();
    let enqueue_folder_preference = separate_playlist_folder.clone();
    let enqueue_operation_gate = operation_gate.clone();
    window.on_enqueue_requested(move |submitted_url| {
        let Some(operation) = admit_operation(&enqueue_operation_gate, &queue_events) else { return; };
        if !time_range_is_applied(&enqueue_window, &enqueue_presets) {
            let _ = queue_events.send(UiEvent::Status("Apply or clear the time range before queueing.".to_owned()));
            return;
        }
        if enqueue_shutdown_started.load(Ordering::Acquire) {
            let _ =
                queue_events.send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let display_url = submitted_url.to_string();
        let url = match validate_url(&submitted_url) {
            Ok(url) => url,
            Err(message) => {
                let _ = queue_events.send(UiEvent::Status(message));
                return;
            }
        };
        let request_id = enqueue_analysis_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = queue_events.send(UiEvent::ClearPreview { request_id });
        let _ = queue_events.send(UiEvent::Status(
            "Checking the link before adding it to the queue…".to_owned(),
        ));
        let (
            audio_only,
            video_only,
            subtitle_only,
            metadata_only,
            thumbnail_only,
            selected_subtitle_languages,
            selected_subtitle_format,
            include_auto_subtitles,
            selected_format,
            (selected_exact_format, format_choice_mode, format_choice_source_url),
            selected_quality,
            selected_video_quality,
            (selected_speed_limit, selected_directory, organize_media_folders, group_downloads_by_site, explicit_destination),
            (schedule_enabled, schedule_local_time, schedule_repeat_label),
        ) = {
            let Some(window) = enqueue_window.upgrade() else {
                return;
            };
            (
                window.get_audio_only(),
                window.get_video_only(),
                window.get_subtitle_only(),
                window.get_metadata_only(),
                window.get_thumbnail_only(),
                window.get_subtitle_languages().to_string(),
                window.get_subtitle_format().to_string(),
                window.get_include_auto_subtitles(),
                window.get_audio_format().to_string(),
                (
                    window.get_selected_format().to_string(),
                    window.get_format_choice_mode().to_string(),
                    window.get_format_choice_source_url().to_string(),
                ),
                window.get_audio_quality().to_string(),
                window.get_video_quality().to_string(),
                (
                    window.get_download_speed_limit().to_string(),
                    window.get_download_directory().to_string(),
                    window.get_organize_media_folders(),
                    window.get_group_downloads_by_site(),
                    window.get_override_queue_rule_destination(),
                ),
                (
                    window.get_schedule_download(),
                    window.get_schedule_local_time().to_string(),
                    window.get_schedule_repeat().to_string(),
                ),
            )
        };
        let scheduled_at = if schedule_enabled {
            match parse_local_schedule(&schedule_local_time, now()) {
                Ok(timestamp) => Some(timestamp),
                Err(error) => {
                    let _ = queue_events.send(UiEvent::Status(error.to_string()));
                    return;
                }
            }
        } else {
            None
        };
        let schedule_repeat_interval_seconds = scheduled_at
            .and_then(|_| schedule_repeat_interval_from_label(&schedule_repeat_label));
        let embed_subtitles = enqueue_presets.lock().is_ok_and(|p| p.embed_subtitles) && !audio_only && !metadata_only && !thumbnail_only && !subtitle_only;
        let normalized_subtitle_languages = if subtitle_only || embed_subtitles {
            match normalize_subtitle_languages(&selected_subtitle_languages) {
                Some(languages) => languages,
                None => {
                    let _ = queue_events.send(UiEvent::Status(
                        "Enter one or more subtitle language codes, such as en or en,fr.".to_owned(),
                    ));
                    return;
                }
            }
        } else {
            "en".to_owned()
        };
        let inspection_url = url.clone();
        let mut record = DownloadRecord::queued(Uuid::new_v4().to_string(), url, now());
        record.separate_playlist_folder = enqueue_folder_preference.load(Ordering::Acquire);
        record.filename_template = match enqueue_filename_template.lock() {
            Ok(template) => template.clone(),
            Err(_) => {
                error!("current filename template is unavailable");
                let _ = queue_events.send(UiEvent::Status(
                    "The filename template is unavailable; restart Yt Save and try again.".to_owned(),
                ));
                return;
            }
        };
        let mut download_presets = DownloadPresets::from_ui_values(
            audio_only,
            video_only,
            &selected_format,
            &selected_quality,
            &selected_video_quality,
        )
        .with_download_speed_limit_label(&selected_speed_limit);
        if let Ok(current) = enqueue_presets.lock() {
            download_presets.collision_policy = current.collision_policy;
            download_presets.priority = current.priority;
            download_presets.video_codec = current.video_codec;
            download_presets.video_container = current.video_container;
            download_presets.video_fallback_policy = current.video_fallback_policy;
            download_presets.embed_metadata = current.embed_metadata;
                    download_presets.embed_thumbnail = current.embed_thumbnail;

            download_presets.embed_subtitles = current.embed_subtitles;
            download_presets.split_chapters = current.split_chapters;
            download_presets.range_start_seconds = current.range_start_seconds;
            download_presets.range_end_seconds = current.range_end_seconds;
        }
        if subtitle_only {
            download_presets.mode = DownloadMode::SubtitlesOnly;
        } else if metadata_only {
            download_presets.mode = DownloadMode::MetadataOnly;
        } else if thumbnail_only {
            download_presets.mode = DownloadMode::ThumbnailOnly;
        }
        download_presets.embed_subtitles &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly);
        download_presets.embed_thumbnail &= download_presets.mode == DownloadMode::AudioOnly;
        download_presets.embed_metadata &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        download_presets.split_chapters &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        if download_presets.split_chapters && (download_presets.range_start_seconds.is_some() || download_presets.range_end_seconds.is_some()) {
            let _ = queue_events.send(UiEvent::Status("Clear the time range before splitting chapters.".to_owned()));
            return;
        }
        if (download_presets.range_start_seconds.is_some() || download_presets.range_end_seconds.is_some())
            && !matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly)
        {
            let _ = queue_events.send(UiEvent::Status("Clear the time range for sidecar downloads.".to_owned()));
            return;
        }
        record.collision_policy = download_presets.collision_policy;
        record.priority = download_presets.priority;
        record.video_codec = download_presets.video_codec;
        record.video_container = download_presets.video_container;
        record.embed_metadata = download_presets.embed_metadata;
    record.embed_thumbnail = download_presets.embed_thumbnail && download_presets.mode == DownloadMode::AudioOnly;
        record.embed_subtitles = download_presets.embed_subtitles;
        record.split_chapters = download_presets.split_chapters;
        record.range_start_seconds = download_presets.range_start_seconds;
        record.range_end_seconds = download_presets.range_end_seconds;
        record.download_mode = download_presets.mode;
        let selected_format_id = match selected_format_id_from_ui(
            &selected_exact_format,
            &format_choice_source_url,
            &format_choice_mode,
            &inspection_url,
            record.download_mode,
        ) {
            Ok(format_id) => format_id,
            Err(message) => {
                let _ = queue_events.send(UiEvent::Status(message.to_owned()));
                return;
            }
        };
        record.audio_format = download_presets.audio_format;
        record.audio_quality = download_presets.audio_quality;
        record.video_quality = download_presets.video_quality;
        record.video_fallback_policy = download_presets.video_fallback_policy;
        record.download_speed_limit_bytes_per_second =
            download_presets.download_speed_limit_bytes_per_second;
        record.subtitle_languages = normalized_subtitle_languages;
        record.subtitle_format = SubtitleFormat::from_database_value(&selected_subtitle_format)
            .unwrap_or_default();
        record.include_auto_subtitles = include_auto_subtitles;
        record.scheduled_at = scheduled_at;
        if scheduled_at.is_some() {
            record.status = "Waiting for schedule".to_owned();
        }
        let store = queue_store.clone();
        let engine = queue_engine.clone();
        let events = queue_events.clone();
        let queue_wake = enqueue_queue_wake.clone();
        let inspector = engine.clone();
        let analysis_generation = enqueue_analysis_generation.clone();
        let dispatch_gate = enqueue_dispatch_gate.clone();
        let shutdown = enqueue_shutdown_started.clone();
        let review_override = enqueue_review_override.clone();
        queue_handle.spawn(async move {
            let _operation = operation;
            let reviewed = review_override.lock().ok().is_some_and(|mut current| {
                if current.as_deref() == Some(inspection_url.as_str()) {
                    current.take();
                    true
                } else {
                    false
                }
            });
            if !reviewed {
                let rules = match store.load_download_intent_rules().await {
                    Ok(rules) => rules,
                    Err(error) => {
                        error!(%error, "load website rules before queueing");
                        let _ = events.send(UiEvent::Status(format!("Could not load website rules: {error}")));
                        return;
                    }
                };
                if crate::model::resolve_download_intent(&inspection_url, &rules, None) == crate::model::DownloadIntent::QueueOnly {
                    match store.add_inbox(inspection_url, now()).await {
                        Ok(()) => { let _ = events.send(UiEvent::Status("Website rule saved this link to the inbox.".into())); }
                        Err(error) => {
                            error!(%error, "save website rule link");
                            let _ = events.send(UiEvent::Status(format!("Could not save link to inbox: {error}")));
                        }
                    }
                    return;
                }
            }
            let estimated_bytes = match inspector.inspect(&inspection_url).await {
                Ok(metadata) if metadata.is_playlist => {
                    let playlist_message = if record.range_start_seconds.is_some() || record.range_end_seconds.is_some() {
                        "This URL contains a playlist. Clear the time range to queue playlist entries, or use an individual media URL."
                    } else if record.download_mode == DownloadMode::SubtitlesOnly {
                        "Subtitle-only downloads support one media URL at a time. Choose a single video or audio URL."
                    } else {
                        "This URL contains a playlist. Review its entries and select what to queue."
                    };
                    if analysis_generation.load(Ordering::Acquire) == request_id {
                        let _ = events.send(UiEvent::Metadata {
                            request_id,
                            source_url: inspection_url,
                            display_url,
                            selection_mode: record.download_mode,
                            metadata: Box::new(metadata),
                        });
                        let _ = events.send(UiEvent::Status(playlist_message.to_owned()));
                    } else {
                        let stale_message = if record.range_start_seconds.is_some() || record.range_end_seconds.is_some() {
                            "This link contains a playlist. Time ranges require an individual media URL."
                        } else if record.download_mode == DownloadMode::SubtitlesOnly {
                            "This link contains a playlist. Subtitle-only downloads support one media URL at a time."
                        } else {
                            "This link contains a playlist. Analyze it again to review its entries before queueing."
                        };
                        let _ = events.send(UiEvent::Status(stale_message.to_owned()));
                    }
                    return;
                }
                Ok(metadata) => {
                    if let Some(format_id) = selected_format_id.as_deref() {
                        if !format_is_available(&metadata.formats, format_id, record.download_mode) {
                            let _ = events.send(UiEvent::Status(
                                "The selected format is no longer available for this link. Analyze it again and choose another format."
                                    .to_owned(),
                            ));
                            return;
                        }
                        record.selected_format_id = Some(format_id.to_owned());
                    }
                    if record.download_mode == DownloadMode::SubtitlesOnly {
                        let mut available = metadata.manual_subtitle_languages.clone();
                        if record.include_auto_subtitles {
                            available.extend(metadata.automatic_subtitle_languages.iter().cloned());
                        }
                        if !subtitle_languages_available(&record.subtitle_languages, &available) {
                            let _ = events.send(UiEvent::Status(if record.include_auto_subtitles {
                                "yt-dlp did not report captions in the selected language(s) for this link.".to_owned()
                            } else {
                                "yt-dlp did not report manual captions in the selected language(s). Enable auto captions or choose another language.".to_owned()
                            }));
                            return;
                        }
                    }
                    record.media_id = (!metadata.id.trim().is_empty()).then_some(metadata.id.clone());
                    record.title = metadata.title;
                    record.source = metadata.source;
                    metadata.estimated_size_bytes
                }
                Err(error) => {
                    error!(%error, "inspect media link before queueing");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not check this link before queueing: {error}"
                    )));
                    return;
                }
            };

            let mut rule_destination = None;
            match store.queue_rules_enabled().await {
                Ok(true) => {
                    let rules = match store.load_queue_rules().await {
                        Ok(rules) => rules,
                        Err(error) => { let _ = events.send(UiEvent::Status(format!("Could not load queue rules: {error}"))); return; }
                    };
                    match queue_rules::apply(&rules, &mut record, Some(false), estimated_bytes, explicit_destination) {
                        Ok(destination) => rule_destination = destination,
                        Err(error) => { let _ = events.send(UiEvent::Status(format!("Could not apply queue rules: {error}"))); return; }
                    }
                }
                Ok(false) => {}
                Err(error) => { let _ = events.send(UiEvent::Status(format!("Could not read queue automation settings: {error}"))); return; }
            }
            let selected_directory = rule_destination.unwrap_or_else(|| PathBuf::from(selected_directory));
            let url_for_directory = record.url.clone();
            let mode_for_directory = record.download_mode;
            let destination = match tokio::task::spawn_blocking(move || {
                let root = validate_download_directory(&selected_directory)?;
                let directory = organized_download_directory(
                    &root,
                    mode_for_directory,
                    organize_media_folders,
                    group_downloads_by_site,
                    &url_for_directory,
                );
                ensure_organized_directory_exists(&directory)?;
                validate_download_directory(&directory)
            })
            .await
            {
                Ok(Ok(path)) => path,
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not use the selected save folder: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not validate the selected save folder: {error}"
                    )));
                    return;
                }
            };
            record.download_directory = destination.to_string_lossy().into_owned();
            record.schedule_repeat_interval_seconds = schedule_repeat_interval_seconds;
            let _dispatch_guard = dispatch_gate.lock().await;
            if shutdown.load(Ordering::Acquire) {
                let _ = events.send(UiEvent::Status(
                    "The queue item was not added because Yt Save is shutting down.".to_owned(),
                ));
                return;
            }
            if record.schedule_repeat_interval_seconds.is_none()
                && store.load_skip_duplicate_media().await.unwrap_or(false)
            {
                match store.find_duplicate_media(&record).await {
                    Ok(Some(duplicate)) => {
                        let _ = events.send(UiEvent::Status(format!("Skipped matching media already in the queue or archive ({}).", duplicate.status)));
                        return;
                    }
                    Err(error) => warn!(%error, "check duplicate media"),
                    Ok(None) => {}
                }
            }
            if let Err(error) = store.save_download(record.clone()).await {
                let _ = events.send(UiEvent::Status(format!("Could not save queue item: {error}")));
                return;
            }
            let schedule_status = record.scheduled_at.map_or_else(
                || "Added to the download queue.".to_owned(),
                |timestamp| {
                    let mut message = format!(
                        "Scheduled for {} local time.",
                        format_local_schedule(timestamp),
                    );
                    if let Some(interval) = schedule_repeat_interval_seconds {
                        message.push_str(&format!(
                            " Repeats {} after each successful run.",
                            schedule_repeat_interval_label(Some(interval)),
                        ));
                    }
                    message
                },
            );
            let _ = events.send(UiEvent::Refresh);
            let _ = events.send(UiEvent::Status(schedule_status));
            queue_wake.notify_one();
        });
    });

    let batch_store = store.clone();
    let batch_engine = engine.clone();
    let batch_events = events_tx.clone();
    let batch_wake = queue_wake.clone();
    let batch_handle = handle.clone();
    let batch_window = window.as_weak();
    let batch_filename_template = current_filename_template.clone();
    let batch_presets = current_download_presets.clone();
    let batch_in_progress = Arc::new(AtomicBool::new(false));
    let batch_in_progress_handler = batch_in_progress.clone();
    let batch_preview_state = Arc::new(Mutex::new(batch_preview::Preview::default()));
    let batch_preview_generation = Arc::new(AtomicU64::new(0));
    let reset_preview = batch_preview_state.clone();
    let reset_generation = batch_preview_generation.clone();
    let reset_window = batch_window.clone();
    window.on_batch_preview_input_changed(move || {
        reset_generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut preview) = reset_preview.lock() {
            *preview = Default::default();
        }
        if let Some(window) = reset_window.upgrade() {
            window.set_batch_preview_busy(false);
            window.set_batch_preview_summary(SharedString::default());
            window.set_batch_preview_rows(ModelRc::new(VecModel::from(Vec::new())));
            window.set_batch_preview_selected_count(0);
        }
    });
    let preview_state = batch_preview_state.clone();
    let preview_generation = batch_preview_generation.clone();
    let preview_window = batch_window.clone();
    let preview_engine = batch_engine.clone();
    let preview_handle = batch_handle.clone();
    let preview_events = batch_events.clone();
    let preview_shutdown = batch_shutdown.clone();
    let batch_preview_gate = operation_gate.clone();
    window.on_batch_preview_requested(move |input| {
        let Some(operation) = admit_operation(&batch_preview_gate, &preview_events) else {
            return;
        };
        let parsed = match parse_batch_urls(&input) {
            Ok(parsed) => parsed,
            Err(message) => {
                let _ = preview_events.send(UiEvent::Status(message));
                return;
            }
        };
        let generation = preview_generation.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(window) = preview_window.upgrade() {
            window.set_batch_preview_busy(true);
            window.set_batch_preview_summary("Inspecting links with yt-dlp...".into());
            window.set_batch_preview_filter(SharedString::default());
            window.set_batch_preview_rows(ModelRc::new(VecModel::from(Vec::new())));
            window.set_batch_preview_selected_count(0);
        }
        let state = preview_state.clone();
        let generation_state = preview_generation.clone();
        let weak = preview_window.clone();
        let engine = preview_engine.clone();
        let shutdown = preview_shutdown.clone();
        preview_handle.spawn(async move {
            let _operation = operation;
            let preview = batch_preview::inspect(engine, parsed, shutdown).await;
            let _ = slint::invoke_from_event_loop(move || {
                if generation_state.load(Ordering::Acquire) != generation {
                    return;
                }
                if let Ok(mut current) = state.lock() {
                    *current = preview;
                    if let Some(window) = weak.upgrade() {
                        window.set_batch_preview_busy(false);
                        current.publish(&window);
                    }
                }
            });
        });
    });
    let toggle_preview = batch_preview_state.clone();
    let toggle_window = batch_window.clone();
    window.on_batch_preview_toggle(move |index| {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let Ok(mut preview) = toggle_preview.lock() else {
            return;
        };
        if let Some(item) = preview.items.get_mut(index)
            && item.metadata.is_some()
            && item.issue.is_none()
        {
            item.selected = !item.selected;
        }
        if let Some(window) = toggle_window.upgrade() {
            preview.publish(&window);
        }
    });
    let select_preview = batch_preview_state.clone();
    let select_window = batch_window.clone();
    window.on_batch_preview_select(move |selected| {
        let Ok(mut preview) = select_preview.lock() else {
            return;
        };
        let visible: Vec<bool> = preview.items.iter().map(|item| preview.visible(item)).collect();
        for (item, visible) in preview.items.iter_mut().zip(visible) {
            if visible && item.metadata.is_some() && item.issue.is_none() {
                item.selected = selected;
            }
        }
        if let Some(window) = select_window.upgrade() {
            preview.publish(&window);
        }
    });
    let filter_preview = batch_preview_state.clone();
    let filter_window = batch_window.clone();
    window.on_batch_preview_filter_changed(move |filter| {
        let Ok(mut preview) = filter_preview.lock() else {
            return;
        };
        preview.filter = filter.to_string();
        if let Some(window) = filter_window.upgrade() {
            preview.publish(&window);
        }
    });
    let queue_preview = batch_preview_state.clone();
    let queue_preview_window = batch_window.clone();
    window.on_batch_preview_queue(move || {
        let urls =
            queue_preview.lock().ok().map(|preview| preview.selected_urls()).unwrap_or_default();
        if !urls.is_empty()
            && let Some(window) = queue_preview_window.upgrade()
        {
            window.invoke_enqueue_batch_requested(urls.join("\n").into());
        }
    });
    let batch_cached_preview = batch_preview_state.clone();
    let batch_folder_preference = separate_playlist_folder.clone();
    let batch_operation_gate = operation_gate.clone();
    window.on_enqueue_batch_requested(move |submitted_urls| {
        let Some(operation) = admit_operation(&batch_operation_gate, &batch_events) else { return; };
        if !time_range_is_applied(&batch_window, &batch_presets) {
            let _ = batch_events.send(UiEvent::Status("Apply or clear the time range before queueing.".to_owned()));
            return;
        }
        if batch_shutdown.load(Ordering::Acquire) {
            let _ =
                batch_events.send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let parsed = match parse_batch_urls(&submitted_urls) {
            Ok(parsed) => parsed,
            Err(message) => {
                let _ = batch_events.send(UiEvent::Status(message));
                return;
            }
        };
        let total_count = parsed.urls.len() + parsed.issues.len();
        let inspection_count = parsed.urls.len();
        let Some((
            audio_only,
            video_only,
            subtitle_only,
            metadata_only,
            thumbnail_only,
            selected_subtitle_languages,
            selected_subtitle_format,
            include_auto_subtitles,
            selected_format,
            selected_quality,
            selected_video_quality,
            selected_speed_limit,
            selected_directory,
            organize_media_folders,
            group_downloads_by_site,
            explicit_destination,
            schedule_enabled,
            schedule_local_time,
            schedule_repeat_label,
        )) = batch_window.upgrade().map(|window| {
            (
                window.get_audio_only(),
                window.get_video_only(),
                window.get_subtitle_only(),
                window.get_metadata_only(),
                window.get_thumbnail_only(),
                window.get_subtitle_languages().to_string(),
                window.get_subtitle_format().to_string(),
                window.get_include_auto_subtitles(),
                window.get_audio_format().to_string(),
                window.get_audio_quality().to_string(),
                window.get_video_quality().to_string(),
                window.get_download_speed_limit().to_string(),
                window.get_download_directory().to_string(),
                window.get_organize_media_folders(),
                window.get_group_downloads_by_site(),
                window.get_override_queue_rule_destination(),
                window.get_schedule_download(),
                window.get_schedule_local_time().to_string(),
                window.get_schedule_repeat().to_string(),
            )
        })
        else {
            let _ = batch_events
                .send(UiEvent::Status("The download window is unavailable.".to_owned()));
            return;
        };
        let scheduled_at = if schedule_enabled {
            match parse_local_schedule(&schedule_local_time, now()) {
                Ok(timestamp) => Some(timestamp),
                Err(error) => {
                    let _ = batch_events.send(UiEvent::Status(error.to_string()));
                    return;
                }
            }
        } else {
            None
        };
        let schedule_repeat_interval_seconds = scheduled_at
            .and_then(|_| schedule_repeat_interval_from_label(&schedule_repeat_label));
        let embed_subtitles = batch_presets.lock().is_ok_and(|p| p.embed_subtitles) && !audio_only && !metadata_only && !thumbnail_only && !subtitle_only;
        let normalized_subtitle_languages = if subtitle_only || embed_subtitles {
            match normalize_subtitle_languages(&selected_subtitle_languages) {
                Some(languages) => languages,
                None => {
                    let _ = batch_events.send(UiEvent::Status(
                        "Enter one or more subtitle language codes, such as en or en,fr."
                            .to_owned(),
                    ));
                    return;
                }
            }
        } else {
            "en".to_owned()
        };
        let mut download_presets = DownloadPresets::from_ui_values(
            audio_only,
            video_only,
            &selected_format,
            &selected_quality,
            &selected_video_quality,
        )
        .with_download_speed_limit_label(&selected_speed_limit);
        if let Ok(current) = batch_presets.lock() {
            download_presets.collision_policy = current.collision_policy;
            download_presets.priority = current.priority;
            download_presets.video_codec = current.video_codec;
            download_presets.video_container = current.video_container;
            download_presets.video_fallback_policy = current.video_fallback_policy;
            download_presets.embed_metadata = current.embed_metadata;
                    download_presets.embed_thumbnail = current.embed_thumbnail;

            download_presets.embed_subtitles = current.embed_subtitles;
            download_presets.split_chapters = current.split_chapters;
            download_presets.range_start_seconds = current.range_start_seconds;
            download_presets.range_end_seconds = current.range_end_seconds;
        }
        if subtitle_only {
            download_presets.mode = DownloadMode::SubtitlesOnly;
        } else if metadata_only {
            download_presets.mode = DownloadMode::MetadataOnly;
        } else if thumbnail_only {
            download_presets.mode = DownloadMode::ThumbnailOnly;
        }
        download_presets.embed_subtitles &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly);
        download_presets.embed_thumbnail &= download_presets.mode == DownloadMode::AudioOnly;
        download_presets.embed_metadata &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        download_presets.split_chapters &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        if download_presets.split_chapters && (download_presets.range_start_seconds.is_some() || download_presets.range_end_seconds.is_some()) {
            let _ = batch_events.send(UiEvent::Status("Clear the time range before splitting chapters.".to_owned()));
            return;
        }
        if (download_presets.range_start_seconds.is_some() || download_presets.range_end_seconds.is_some())
            && !matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly)
        {
            let _ = batch_events.send(UiEvent::Status("Clear the time range for sidecar downloads.".to_owned()));
            return;
        }
        let subtitle_format =
            SubtitleFormat::from_database_value(&selected_subtitle_format).unwrap_or_default();
        let filename_template = match batch_filename_template.lock() {
            Ok(template) => template.clone(),
            Err(_) => {
                error!("current filename template is unavailable");
                let _ = batch_events.send(UiEvent::Status(
                    "The filename template is unavailable; restart Yt Save and try again.".to_owned(),
                ));
                return;
            }
        };
        let Some(batch_guard) =
            BatchEnqueueGuard::start(&batch_in_progress_handler, batch_window.clone())
        else {
            let _ = batch_events.send(UiEvent::Status(
                "A media-link batch is already being checked.".to_owned(),
            ));
            return;
        };
        let store = batch_store.clone();
        let engine = batch_engine.clone();
        let events = batch_events.clone();
        let queue_wake = batch_wake.clone();
        let dispatch_gate = batch_dispatch_gate.clone();
        let shutdown = batch_shutdown.clone();
        let cached_preview = batch_cached_preview.clone();
        let separate_folder = batch_folder_preference.load(Ordering::Acquire);
        batch_handle.spawn(async move {
            let _operation = operation;
            let _batch_guard = batch_guard;
            let rules = match store.queue_rules_enabled().await {
                Ok(true) => match store.load_queue_rules().await {
                    Ok(rules) => rules,
                    Err(error) => { let _ = events.send(UiEvent::Status(format!("Could not load queue rules: {error}"))); return; }
                },
                Ok(false) => Vec::new(),
                Err(error) => { let _ = events.send(UiEvent::Status(format!("Could not read queue rules: {error}"))); return; }
            };
            let destination = match tokio::task::spawn_blocking(move || {
                validate_download_directory(Path::new(&selected_directory))
            })
            .await
            {
                Ok(Ok(path)) => path,
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not use the selected save folder: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not validate the selected save folder: {error}"
                    )));
                    return;
                }
            };
            let settings = BatchDownloadSettings {
                presets: download_presets,
                subtitle_languages: normalized_subtitle_languages,
                subtitle_format,
                include_auto_subtitles,
                scheduled_at,
                schedule_repeat_interval_seconds,
                organize_media_folders,
                group_downloads_by_site,
                download_directory: destination.to_string_lossy().into_owned(),
                filename_template,
            };
            let mut issues = parsed.issues;
            let mut records = Vec::with_capacity(parsed.urls.len());
            for (index, item) in parsed.urls.into_iter().enumerate() {
                if shutdown.load(Ordering::Acquire) {
                    let _ = events.send(UiEvent::Status(
                        "Batch checking stopped because Yt Save is shutting down; no links from this batch were queued."
                            .to_owned(),
                    ));
                    return;
                }
                let _ = events.send(UiEvent::Status(format!(
                    "Checking link on line {} ({} of {}) before adding the batch…",
                    item.line_number,
                    index + 1,
                    inspection_count
                )));
                let cached = cached_preview.lock().ok().and_then(|preview| preview.cached(&item.url));
                let inspected = match cached {
                    Some(metadata) => Ok(metadata),
                    None => engine.inspect(&item.url).await,
                };
                match inspected {
                    Ok(metadata) if metadata.is_playlist => {
                        issues.push(format!(
                            "line {}: playlist links need entry review; add them separately",
                            item.line_number
                        ));
                    }
                    Ok(metadata) => {
                        if settings.presets.mode == DownloadMode::SubtitlesOnly {
                            let mut available = metadata.manual_subtitle_languages.clone();
                            if settings.include_auto_subtitles {
                                available
                                    .extend(metadata.automatic_subtitle_languages.iter().cloned());
                            }
                            if !subtitle_languages_available(
                                &settings.subtitle_languages,
                                &available,
                            ) {
                                issues.push(format!(
                                    "line {}: selected subtitle language(s) are unavailable",
                                    item.line_number
                                ));
                                continue;
                            }
                        }
                        let estimated_bytes = metadata.estimated_size_bytes;
                        let mut record = queued_batch_record(
                            item.url,
                            metadata.title,
                            metadata.source,
                            now(),
                            &settings,
                        );
                        record.separate_playlist_folder = separate_folder;
                        record.media_id = (!metadata.id.trim().is_empty()).then_some(metadata.id);
                        match queue_rules::apply(&rules, &mut record, Some(false), estimated_bytes, explicit_destination) {
                            Ok(Some(root)) => {
                                let snapshot = record.clone();
                                match tokio::task::spawn_blocking(move || queue_rules::destination(
                                    &root, &snapshot, organize_media_folders, group_downloads_by_site,
                                )).await {
                                    Ok(Ok(path)) => record.download_directory = path.to_string_lossy().into_owned(),
                                    error => {
                                        issues.push(format!("line {}: queue rule destination unavailable ({error:?})", item.line_number));
                                        continue;
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(error) => {
                                issues.push(format!("line {}: queue rule could not be applied ({error})", item.line_number));
                                continue;
                            }
                        }
                        records.push(record);
                    }
                    Err(error) => {
                        error!(line = item.line_number, %error, "inspect batch media link");
                        issues.push(format!(
                            "line {}: yt-dlp could not read this media link",
                            item.line_number
                        ));
                    }
                }
            }

            if records.is_empty() {
                let _ = events.send(UiEvent::Status(batch_result_status(
                    0,
                    total_count,
                    &issues,
                    scheduled_at,
                )));
                return;
            }
            let output_directories = records
                .iter()
                .map(|record| PathBuf::from(&record.download_directory))
                .collect::<HashSet<_>>();
            match tokio::task::spawn_blocking(move || {
                for directory in output_directories {
                    ensure_organized_directory_exists(&directory)?;
                    validate_download_directory(&directory)?;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not prepare the grouped save folders: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not prepare the grouped save folders: {error}"
                    )));
                    return;
                }
            }
            let _dispatch_guard = dispatch_gate.lock().await;
            if shutdown.load(Ordering::Acquire) {
                let _ = events.send(UiEvent::Status(
                    "The links were not queued because Yt Save is shutting down.".to_owned(),
                ));
                return;
            }
            let (records, duplicates) = filter_duplicate_records(&store, records).await;
            let queued_count = records.len();
            if duplicates > 0 { issues.push(format!("{duplicates} matching media item(s) skipped")); }
            if let Err(error) = store.save_downloads(records).await {
                error!(%error, "persist validated media URL batch");
                let _ = events.send(UiEvent::Refresh);
                let _ = events
                    .send(UiEvent::Status(format!("Could not save the media link batch: {error}")));
                return;
            }
            let mut status = batch_result_status(queued_count, total_count, &issues, scheduled_at);
            if let Some(interval) = schedule_repeat_interval_seconds {
                status.push_str(&format!(
                    " Repeats {} after successful runs.",
                    schedule_repeat_interval_label(Some(interval))
                ));
            }
            let _ = events.send(UiEvent::Refresh);
            let _ = events.send(UiEvent::Status(status));
            queue_wake.notify_one();
        });
    });

    let toggle_selection = playlist_selection.clone();
    let toggle_window = window.as_weak();
    window.on_playlist_entry_toggle_requested(move |row_index| {
        let Ok(row_index) = usize::try_from(row_index) else { return };
        let Ok(mut selection) = toggle_selection.lock() else { return };
        let Some(selection) = selection.as_mut() else { return };
        if selection.entries.get(row_index).is_none_or(|entry| entry.playlist_index.is_none()) {
            return;
        }
        let Some(selected) = selection.selected.get_mut(row_index) else { return };
        *selected = !*selected;
        let rows = playlist_entry_rows(selection);
        let selected_count = selection.selected_count();
        let selectable_count = selection.selectable_count();
        let summary = playlist_selection_summary(selection);
        if let Some(window) = toggle_window.upgrade() {
            window.set_playlist_entries(ModelRc::new(VecModel::from(rows)));
            window.set_selected_playlist_count(selected_count as i32);
            window.set_selectable_playlist_count(selectable_count as i32);
            window.set_playlist_selection_summary(summary);
        }
    });

    let set_selection_state = playlist_selection.clone();
    let set_selection_window = window.as_weak();
    window.on_playlist_selection_set_requested(move |selected| {
        let Ok(mut state) = set_selection_state.lock() else { return };
        let Some(selection) = state.as_mut() else { return };
        set_playlist_selection(selection, selected);
        let rows = playlist_entry_rows(selection);
        let selected_count = selection.selected_count();
        let selectable_count = selection.selectable_count();
        let summary = playlist_selection_summary(selection);
        if let Some(window) = set_selection_window.upgrade() {
            window.set_playlist_entries(ModelRc::new(VecModel::from(rows)));
            window.set_selected_playlist_count(selected_count as i32);
            window.set_selectable_playlist_count(selectable_count as i32);
            window.set_playlist_selection_summary(summary);
        }
    });

    let playlist_page_loader = PlaylistPageLoader {
        operation_gate: operation_gate.clone(),
        selection_state: playlist_selection.clone(),
        engine: engine.clone(),
        handle: handle.clone(),
        events: events_tx.clone(),
        weak_window: window.as_weak(),
    };
    let load_more_loader = playlist_page_loader.clone();
    window.on_playlist_load_more_requested(move || {
        let requested = load_more_loader.selection_state.lock().ok().and_then(|state| {
            let selection = state.as_ref()?;
            selection.has_more_entries.then_some((selection.request_id, selection.next_page_start))
        });
        let Some((request_id, start_index)) = requested else { return };
        let end_index = start_index.saturating_add(PLAYLIST_PAGE_SIZE.saturating_sub(1));
        if let Err(error) =
            request_playlist_page(&load_more_loader, request_id, start_index, end_index, None)
        {
            let _ = load_more_loader.events.send(UiEvent::Status(error));
        }
    });

    let range_selection_state = playlist_selection.clone();
    let range_selection_window = window.as_weak();
    let range_selection_events = events_tx.clone();
    let range_page_loader = playlist_page_loader;
    window.on_playlist_range_selection_requested(move |first, last| {
        let first_index = match first.as_str().parse::<i64>() {
            Ok(index) if index > 0 => index,
            _ => {
                let _ = range_selection_events
                    .send(UiEvent::Status("Enter a positive starting playlist index.".to_owned()));
                return;
            }
        };
        let last_index = match last.as_str().parse::<i64>() {
            Ok(index) if index >= first_index => index,
            _ => {
                let _ = range_selection_events.send(UiEvent::Status(
                    "The ending index must be a number at or after the starting index.".to_owned(),
                ));
                return;
            }
        };
        if last_index.saturating_sub(first_index).saturating_add(1)
            > i64::try_from(PLAYLIST_PAGE_SIZE).unwrap_or(i64::MAX)
        {
            let _ = range_selection_events.send(UiEvent::Status(format!(
                "Select ranges of at most {PLAYLIST_PAGE_SIZE} entries at a time."
            )));
            return;
        }
        let Ok(mut state) = range_selection_state.lock() else { return };
        let Some(selection) = state.as_mut() else {
            let _ = range_selection_events
                .send(UiEvent::Status("Analyze a playlist before selecting a range.".to_owned()));
            return;
        };
        let request_id = selection.request_id;
        let missing_entries = (first_index..=last_index).any(|index| {
            !selection.entries.iter().any(|entry| entry.playlist_index == Some(index))
        });
        if missing_entries {
            drop(state);
            let start_index = match usize::try_from(first_index) {
                Ok(index) => index,
                Err(_) => {
                    let _ = range_selection_events.send(UiEvent::Status(
                        "The starting playlist index is too large.".to_owned(),
                    ));
                    return;
                }
            };
            let end_index = match usize::try_from(last_index) {
                Ok(index) => index,
                Err(_) => {
                    let _ = range_selection_events.send(UiEvent::Status(
                        "The ending playlist index is too large.".to_owned(),
                    ));
                    return;
                }
            };
            if let Err(error) = request_playlist_page(
                &range_page_loader,
                request_id,
                start_index,
                end_index,
                Some((first_index, last_index)),
            ) {
                let _ = range_selection_events.send(UiEvent::Status(error));
            }
            return;
        }
        if !select_playlist_range(selection, first_index, last_index) {
            let _ = range_selection_events.send(UiEvent::Status(
                "That range contains no selectable playlist entries.".to_owned(),
            ));
            return;
        }
        let rows = playlist_entry_rows(selection);
        let selected_count = selection.selected_count();
        let selectable_count = selection.selectable_count();
        let summary = playlist_selection_summary(selection);
        if let Some(window) = range_selection_window.upgrade() {
            window.set_playlist_entries(ModelRc::new(VecModel::from(rows)));
            window.set_selected_playlist_count(selected_count as i32);
            window.set_selectable_playlist_count(selectable_count as i32);
            window.set_playlist_selection_summary(summary);
        }
        let _ = range_selection_events.send(UiEvent::Status(format!(
            "Selected available entries from playlist index {first_index} to {last_index}."
        )));
    });

    let selected_queue_store = store.clone();
    let selected_queue_events = events_tx.clone();
    let selected_queue_handle = handle.clone();
    let selected_queue_wake = queue_wake.clone();
    let selected_playlist = playlist_selection.clone();
    let selected_queue_window = window.as_weak();
    let selected_shutdown_started = shutdown_started.clone();
    let selected_dispatch_gate = update_dispatch_gate.clone();
    let selected_filename_template_state = current_filename_template.clone();
    let selected_presets = current_download_presets.clone();
    let selected_operation_gate = operation_gate.clone();
    let selected_folder_preference = separate_playlist_folder.clone();
    window.on_enqueue_selected_playlist_entries_requested(move || {
        let Some(operation) = admit_operation(&selected_operation_gate, &selected_queue_events) else { return; };
        let Some(window) = selected_queue_window.upgrade() else { return; };
        let starting_index = if window.get_preserve_playlist_numbering() {
            None
        } else {
            match crate::playlist_numbering::parse_start(&window.get_playlist_starting_index()) {
                Ok(value) => Some(value),
                Err(message) => { let _ = selected_queue_events.send(UiEvent::Status(message)); return; }
            }
        };
        let playlist_limit = match window.get_playlist_concurrency_limit().trim().parse::<usize>() {
            Ok(0) => None,
            Ok(limit @ 1..=8) => Some(limit),
            _ => { let _ = selected_queue_events.send(UiEvent::Status("Enter a playlist concurrency limit from 0 to 8.".to_owned())); return; }
        };
        drop(window);
        if !time_range_is_applied(&selected_queue_window, &selected_presets) {
            let _ = selected_queue_events.send(UiEvent::Status("Apply or clear the time range before queueing.".to_owned()));
            return;
        }
        if selected_shutdown_started.load(Ordering::Acquire) {
            let _ = selected_queue_events
                .send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        if selected_queue_window
            .upgrade()
            .is_some_and(|window| window.get_subtitle_only())
        {
            let _ = selected_queue_events.send(UiEvent::Status(
                "Subtitle-only playlist queues are not available yet. Add one media URL at a time.".to_owned(),
            ));
            return;
        }
        let selection = selected_playlist.lock().ok().and_then(|state| state.clone());
        let Some(selection) = selection else {
            let _ = selected_queue_events
                .send(UiEvent::Status("Analyze a playlist before selecting entries.".to_owned()));
            return;
        };
        let mut selected_entries = selection
            .entries
            .iter()
            .zip(selection.selected.iter())
            .filter_map(|(entry, selected)| {
                (*selected)
                    .then_some(entry.playlist_index)
                    .flatten()
                    .map(|index| (entry.title.clone(), index))
            })
            .collect::<Vec<_>>();
        selected_entries.sort_by_key(|(_, playlist_index)| *playlist_index);
        if let Some(start) = starting_index
            && let Err(message) = crate::playlist_numbering::number_at(start, selected_entries.len().saturating_sub(1))
        {
            let _ = selected_queue_events.send(UiEvent::Status(message));
            return;
        }
        if selected_entries.is_empty() {
            let _ = selected_queue_events.send(UiEvent::Status(
                "Select one or more entries with a valid playlist index.".to_owned(),
            ));
            return;
        }
        let (
            audio_only,
            video_only,
            metadata_only,
            thumbnail_only,
            subtitle_languages,
            subtitle_format,
            include_auto_subtitles,
            selected_format,
            selected_quality,
            selected_video_quality,
            selected_speed_limit,
            selected_directory,
            organize_media_folders,
            group_downloads_by_site,
            schedule_enabled,
            schedule_local_time,
            schedule_repeat_label,
        ) = {
            let Some(window) = selected_queue_window.upgrade() else {
                return;
            };
            (
                window.get_audio_only(),
                window.get_video_only(),
                window.get_metadata_only(),
                window.get_thumbnail_only(),
                window.get_subtitle_languages().to_string(),
                window.get_subtitle_format().to_string(),
                window.get_include_auto_subtitles(),
                window.get_audio_format().to_string(),
                window.get_audio_quality().to_string(),
                window.get_video_quality().to_string(),
                window.get_download_speed_limit().to_string(),
                window.get_download_directory().to_string(),
                window.get_organize_media_folders(),
                window.get_group_downloads_by_site(),
                window.get_schedule_download(),
                window.get_schedule_local_time().to_string(),
                window.get_schedule_repeat().to_string(),
            )
        };
        let scheduled_at = if schedule_enabled {
            match parse_local_schedule(&schedule_local_time, now()) {
                Ok(timestamp) => Some(timestamp),
                Err(error) => {
                    let _ = selected_queue_events.send(UiEvent::Status(error.to_string()));
                    return;
                }
            }
        } else {
            None
        };
        let schedule_repeat_interval_seconds = scheduled_at
            .and_then(|_| schedule_repeat_interval_from_label(&schedule_repeat_label));
        let mut download_presets = DownloadPresets::from_ui_values(
            audio_only,
            video_only,
            &selected_format,
            &selected_quality,
            &selected_video_quality,
        )
        .with_download_speed_limit_label(&selected_speed_limit);
        if let Ok(current) = selected_presets.lock() {
            download_presets.collision_policy = current.collision_policy;
            download_presets.priority = current.priority;
            download_presets.video_codec = current.video_codec;
            download_presets.video_container = current.video_container;
            download_presets.video_fallback_policy = current.video_fallback_policy;
            download_presets.embed_metadata = current.embed_metadata;
                    download_presets.embed_thumbnail = current.embed_thumbnail;

            download_presets.embed_subtitles = current.embed_subtitles;
            download_presets.split_chapters = current.split_chapters;
            download_presets.range_start_seconds = current.range_start_seconds;
            download_presets.range_end_seconds = current.range_end_seconds;
        }
        if download_presets.range_start_seconds.is_some() || download_presets.range_end_seconds.is_some() {
            let _ = selected_queue_events.send(UiEvent::Status("Clear the time range before queueing playlist entries.".to_owned()));
            return;
        }
        if metadata_only {
            download_presets.mode = DownloadMode::MetadataOnly;
        } else if thumbnail_only {
            download_presets.mode = DownloadMode::ThumbnailOnly;
        }
        download_presets.embed_subtitles &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly);
        let subtitle_languages = if download_presets.embed_subtitles {
            match normalize_subtitle_languages(&subtitle_languages) {
                Some(languages) => languages,
                None => {
                    let _ = selected_queue_events.send(UiEvent::Status("Enter valid subtitle language codes, such as en or en,fr.".to_owned()));
                    return;
                }
            }
        } else {
            "en".to_owned()
        };
        let subtitle_format = SubtitleFormat::from_database_value(&subtitle_format).unwrap_or_default();
        download_presets.embed_thumbnail &= download_presets.mode == DownloadMode::AudioOnly;
        download_presets.embed_metadata &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        download_presets.split_chapters &= matches!(download_presets.mode, DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly);
        if download_presets.split_chapters && (download_presets.range_start_seconds.is_some() || download_presets.range_end_seconds.is_some()) {
            let _ = selected_queue_events.send(UiEvent::Status("Clear the time range before splitting chapters.".to_owned()));
            return;
        }
        let filename_template = match selected_filename_template_state.lock() {
            Ok(template) => template.clone(),
            Err(_) => {
                error!("current filename template is unavailable");
                let _ = selected_queue_events.send(UiEvent::Status(
                    "The filename template is unavailable; restart Yt Save and try again.".to_owned(),
                ));
                return;
            }
        };
        let _ = selected_queue_events.send(UiEvent::Status(format!(
            "Adding {} selected playlist entries to the queue…",
            selected_entries.len()
        )));
        let store = selected_queue_store.clone();
        let events = selected_queue_events.clone();
        let queue_wake = selected_queue_wake.clone();
        let dispatch_gate = selected_dispatch_gate.clone();
        let shutdown = selected_shutdown_started.clone();
        let override_destination = selected_queue_window.upgrade().is_some_and(|window| window.get_override_queue_rule_destination());
        let separate_folder = selected_folder_preference.load(Ordering::Acquire);
        selected_queue_handle.spawn(async move {
            let _operation = operation;
            let playlist_url_for_directory = selection.source_url.clone();
            let destination = match tokio::task::spawn_blocking(move || {
                let root = validate_download_directory(Path::new(&selected_directory))?;
                let directory = organized_download_directory(
                    &root,
                    download_presets.mode,
                    organize_media_folders,
                    group_downloads_by_site,
                    &playlist_url_for_directory,
                );
                ensure_organized_directory_exists(&directory)?;
                validate_download_directory(&directory)
            })
            .await
            {
                Ok(Ok(path)) => path,
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not use the selected save folder: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not validate the selected save folder: {error}"
                    )));
                    return;
                }
            };
            let destination = destination.to_string_lossy().into_owned();
            let playlist_group_id = Uuid::new_v4().to_string();
            let playlist_group_title = selection.title.clone();
            let mut records = Vec::with_capacity(selected_entries.len());
            for (ordinal, (title, playlist_index)) in selected_entries.into_iter().enumerate() {
                let mut record = DownloadRecord::queued(
                    Uuid::new_v4().to_string(),
                    selection.source_url.clone(),
                    now(),
                );
                record.title = title;
                record.source = selection.source.clone();
                record.playlist_index = Some(playlist_index);
                record.output_playlist_index = match starting_index {
                    Some(start) => crate::playlist_numbering::number_at(start, ordinal).ok(),
                    None => u32::try_from(playlist_index).ok().filter(|index| (1..=999_999).contains(index)),
                };
                record.playlist_concurrency_limit = playlist_limit;
                record.playlist_group_id = Some(playlist_group_id.clone());
                record.separate_playlist_folder = separate_folder;
                record.playlist_group_title = Some(playlist_group_title.clone());
                record.collision_policy = download_presets.collision_policy;
                record.priority = download_presets.priority;
                record.video_codec = download_presets.video_codec;
                record.video_container = download_presets.video_container;
                record.subtitle_languages = subtitle_languages.clone();
                record.subtitle_format = subtitle_format;
                record.include_auto_subtitles = include_auto_subtitles;
                record.embed_metadata = download_presets.embed_metadata;
    record.embed_thumbnail = download_presets.embed_thumbnail && download_presets.mode == DownloadMode::AudioOnly;
        record.embed_subtitles = download_presets.embed_subtitles;
        record.split_chapters = download_presets.split_chapters;
                record.range_start_seconds = download_presets.range_start_seconds;
                record.range_end_seconds = download_presets.range_end_seconds;
        record.download_mode = download_presets.mode;
                record.audio_format = download_presets.audio_format;
                record.audio_quality = download_presets.audio_quality;
                record.video_quality = download_presets.video_quality;
                record.video_fallback_policy = download_presets.video_fallback_policy;
                record.download_speed_limit_bytes_per_second =
                    download_presets.download_speed_limit_bytes_per_second;
                record.filename_template = filename_template.clone();
                record.scheduled_at = scheduled_at;
                record.schedule_repeat_interval_seconds = schedule_repeat_interval_seconds;
                if scheduled_at.is_some() {
                    record.status = "Waiting for schedule".to_owned();
                }
                record.download_directory = destination.clone();
                records.push(record);
            }
            if let Err(error) = playlist_queue_rules::apply(&store, &mut records, organize_media_folders, group_downloads_by_site, override_destination).await {
                let _ = events.send(UiEvent::Status(format!("Could not apply playlist queue rules: {error}")));
                return;
            }
            let _dispatch_guard = dispatch_gate.lock().await;
            if shutdown.load(Ordering::Acquire) {
                let _ = events.send(UiEvent::Status(
                    "Playlist entries were not queued because Yt Save is shutting down.".to_owned(),
                ));
                return;
            }
            let (records, duplicates) = filter_duplicate_records(&store, records).await;
            let selected_count = records.len();
            if let Err(error) = store.save_downloads(records).await {
                error!(%error, "persist selected playlist batch");
                let _ = events.send(UiEvent::Refresh);
                let _ = events.send(UiEvent::Status(format!(
                    "Could not queue the selected playlist entries: {error}"
                )));
                return;
            }
            let _ = events.send(UiEvent::Refresh);
            let mut status = scheduled_at.map_or_else(
                || format!("Queued {selected_count} selected playlist entries. Each item will download separately."),
                |timestamp| {
                    format!("Scheduled {selected_count} playlist entries for {} local time.", format_local_schedule(timestamp))
                },
            );
            if let Some(interval) = schedule_repeat_interval_seconds {
                status.push_str(&format!(
                    " Repeats {} after successful runs.",
                    schedule_repeat_interval_label(Some(interval))
                ));
            }
            if duplicates > 0 { status.push_str(&format!(" Skipped {duplicates} matching media item(s).")); }
            let _ = events.send(UiEvent::Status(status));
            queue_wake.notify_one();
        });
    });

    let retry_store = store.clone();
    let retry_events = events_tx.clone();
    let retry_wake = queue_wake.clone();
    let retry_handle = handle.clone();
    let retry_shutdown_started = shutdown_started.clone();
    let retry_operation_gate = operation_gate.clone();
    window.on_retry_download_requested(move |id| {
        let Some(operation) = admit_operation(&retry_operation_gate, &retry_events) else {
            return;
        };
        if retry_shutdown_started.load(Ordering::Acquire) {
            let _ =
                retry_events.send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let id = id.to_string();
        let store = retry_store.clone();
        let events = retry_events.clone();
        let queue_wake = retry_wake.clone();
        retry_handle.spawn(async move {
            let _operation = operation;
            match store.retry_download(&id, now()).await {
                Ok(Some(_record)) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(
                        "Retry queued. yt-dlp will continue a compatible partial file.".to_owned(),
                    ));
                    queue_wake.notify_one();
                }
                Ok(None) => {
                    let _ = events.send(UiEvent::Status(
                        "Only failed, interrupted, or canceled downloads can be retried."
                            .to_owned(),
                    ));
                }
                Err(error) => {
                    error!(%error, job_id = %id, "queue download retry");
                    let _ = events.send(UiEvent::Status(format!("Could not queue retry: {error}")));
                }
            }
        });
    });

    let resume_store = store.clone();
    let resume_events = events_tx.clone();
    let resume_wake = queue_wake.clone();
    let resume_handle = handle.clone();
    let resume_shutdown_started = shutdown_started.clone();
    let resume_operation_gate = operation_gate.clone();
    window.on_resume_download_requested(move |id| {
        let Some(operation) = admit_operation(&resume_operation_gate, &resume_events) else {
            return;
        };
        if resume_shutdown_started.load(Ordering::Acquire) {
            let _ =
                resume_events.send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let id = id.to_string();
        let store = resume_store.clone();
        let events = resume_events.clone();
        let queue_wake = resume_wake.clone();
        resume_handle.spawn(async move {
            let _operation = operation;
            match store.resume_download(&id, now()).await {
                Ok(Some(_record)) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(
                        "Resumed. yt-dlp will continue a compatible partial file.".to_owned(),
                    ));
                    queue_wake.notify_one();
                }
                Ok(None) => {
                    let _ = events
                        .send(UiEvent::Status("Only paused downloads can be resumed.".to_owned()));
                }
                Err(error) => {
                    error!(%error, job_id = %id, "resume paused download");
                    let _ =
                        events.send(UiEvent::Status(format!("Could not resume download: {error}")));
                }
            }
        });
    });

    let move_store = store.clone();
    let move_events = events_tx.clone();
    let move_wake = queue_wake.clone();
    let move_handle = handle.clone();
    window.on_queue_move_requested(move |id, direction| {
        let movement = match direction.as_str() {
            "up" => QueueMove::Up,
            "down" => QueueMove::Down,
            "top" => QueueMove::Top,
            "bottom" => QueueMove::Bottom,
            _ => return,
        };
        let id = id.to_string();
        let store = move_store.clone();
        let events = move_events.clone();
        let queue_wake = move_wake.clone();
        move_handle.spawn(async move {
            match store.move_download(&id, movement).await {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    queue_wake.notify_one();
                }
                Ok(false) => {}
                Err(error) => {
                    error!(%error, job_id = %id, "reorder queued download");
                    let _ =
                        events.send(UiEvent::Status(format!("Could not reorder item: {error}")));
                }
            }
        });
    });

    let priority_store = store.clone();
    let priority_events = events_tx.clone();
    let priority_wake = queue_wake.clone();
    let priority_handle = handle.clone();
    window.on_download_priority_requested(move |id, priority| {
        let id = id.to_string();
        let store = priority_store.clone();
        let events = priority_events.clone();
        let queue_wake = priority_wake.clone();
        priority_handle.spawn(async move {
            match store.set_download_priority(&id, priority, now()).await {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    queue_wake.notify_one();
                }
                Ok(false) => {}
                Err(error) => {
                    error!(%error, job_id = %id, "change download priority");
                    let _ =
                        events.send(UiEvent::Status(format!("Could not change priority: {error}")));
                }
            }
        });
    });

    let subtitle_preferences_store = store.clone();
    let subtitle_preferences_events = events_tx.clone();
    let subtitle_preferences_handle = handle.clone();
    let subtitle_preferences_generation = Arc::new(AtomicU64::new(0));
    let subtitle_preferences_lock = Arc::new(AsyncMutex::new(()));
    window.on_subtitle_preferences_changed(move |languages, format, include_auto| {
        let generation_state = subtitle_preferences_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let Some(languages) = normalize_subtitle_languages(languages.as_str()) else {
            return;
        };
        let Some(format) = SubtitleFormat::from_database_value(format.as_str()) else {
            return;
        };
        let store = subtitle_preferences_store.clone();
        let events = subtitle_preferences_events.clone();
        let write_lock = subtitle_preferences_lock.clone();
        subtitle_preferences_handle.spawn(async move {
            let _guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) =
                store.set_subtitle_preferences(languages, format, include_auto, now()).await
            {
                error!(%error, "save subtitle preferences");
                let _ = events
                    .send(UiEvent::Status(format!("Could not save subtitle preferences: {error}")));
            }
        });
    });

    let scheduled_limits_store = store.clone();
    let scheduled_limits_events = events_tx.clone();
    let scheduled_limits_wake = queue_wake.clone();
    let scheduled_limits_handle = handle.clone();
    window.on_scheduled_limits_save_requested(move |enabled, start, end, concurrency, speed| {
        let concurrency = concurrency.parse::<usize>().unwrap_or_default();
        let speed_value = crate::model::download_speed_limit_from_label(&speed);
        if download_speed_limit_label(speed_value) != speed.as_str() {
            let _ = scheduled_limits_events
                .send(UiEvent::Status("Choose a supported scheduled speed.".to_owned()));
            return;
        }
        let policy = match crate::scheduled_limits::ScheduledLimits::from_inputs(
            enabled,
            &start,
            &end,
            concurrency,
            speed_value,
        ) {
            Ok(policy) => policy,
            Err(message) => {
                let _ = scheduled_limits_events.send(UiEvent::Status(message));
                return;
            }
        };
        let store = scheduled_limits_store.clone();
        let events = scheduled_limits_events.clone();
        let wake = scheduled_limits_wake.clone();
        scheduled_limits_handle.spawn(async move {
            match store.set_scheduled_limits(policy, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status(
                        "Scheduled limits saved. They apply to newly started jobs.".to_owned(),
                    ));
                    wake.notify_one();
                }
                Err(error) => {
                    error!(%error, "save scheduled limits");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not save scheduled limits: {error}")));
                }
            }
        });
    });

    let network_store = store.clone();
    let network_events = events_tx.clone();
    let network_wake = queue_wake.clone();
    let network_handle = handle.clone();
    window.on_network_policy_save_requested(move |avoid_metered, profiles| {
        let policy =
            match crate::network_policy::NetworkPolicy::from_inputs(avoid_metered, &profiles) {
                Ok(policy) => policy,
                Err(message) => {
                    let _ = network_events.send(UiEvent::Status(message));
                    return;
                }
            };
        let store = network_store.clone();
        let events = network_events.clone();
        let wake = network_wake.clone();
        network_handle.spawn(async move {
            match store.set_network_policy(policy, now()).await {
                Ok(()) => {
                    let _ = events
                        .send(UiEvent::Status("Network scheduling preferences saved.".to_owned()));
                    wake.notify_one();
                }
                Err(error) => {
                    error!(%error, "save network scheduling preferences");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save network preferences: {error}"
                    )));
                }
            }
        });
    });
    let inspect_network_window = window.as_weak();
    let inspect_network_handle = handle.clone();
    window.on_network_inspect_requested(move || {
        let weak_window = inspect_network_window.clone();
        if let Some(window) = weak_window.upgrade() {
            window.set_network_policy_status("Checking Windows network state…".into());
        }
        inspect_network_handle.spawn(async move {
            use crate::network_policy::{NetworkCost, NetworkSnapshot};
            let status = match crate::network_policy::network_snapshot().await {
                NetworkSnapshot::Unknown => "Windows network state unavailable.".to_owned(),
                NetworkSnapshot::Offline => "Windows reports no Internet connection.".to_owned(),
                NetworkSnapshot::Connected { profile, cost } => {
                    let cost = match cost {
                        NetworkCost::Unknown => "cost unknown",
                        NetworkCost::Unrestricted => "unrestricted",
                        NetworkCost::Metered => "metered or restricted",
                    };
                    format!("Windows profile: {profile} · {cost}")
                }
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade() {
                    window.set_network_policy_status(status.into());
                }
            });
        });
    });

    let inbox_store = store.clone();
    window.on_inbox_review_requested({
        let weak = window.as_weak();
        move |url| {
            if let Ok(mut current) = inbox_review_override.lock() {
                *current = validate_url(&url).ok();
            }
            if let Some(window) = weak.upgrade() {
                window.set_url_input(url);
                window.set_show_inbox(false);
                window.set_show_library(false);
                window.set_show_subscriptions(false);
            }
        }
    });
    let history_store = store.clone();
    let history_window = window.as_weak();
    let history_events = events_tx.clone();
    let history_handle = handle.clone();
    let history_selection = clipboard_history_selection.clone();
    window.on_clipboard_history_save_requested(move |enabled| {
        let store = history_store.clone();
        let window = history_window.clone();
        let selection = history_selection.clone();
        let events = history_events.clone();
        history_handle.spawn(async move {
            match store.set_clipboard_history_enabled(enabled, now()).await {
                Ok(()) => {
                    if !enabled && let Ok(mut selected) = selection.lock() {
                        selected.clear();
                    }
                    if let Err(error) = refresh_clipboard_history(&store, window, selection).await {
                        error!(%error, "refresh clipboard history");
                    }
                    let _ =
                        events.send(UiEvent::Status("Clipboard history preference saved.".into()));
                }
                Err(error) => {
                    error!(%error, "save clipboard history preference");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save clipboard history preference: {error}"
                    )));
                }
            }
        });
    });
    let selected_history = clipboard_history_selection.clone();
    let selection_store = store.clone();
    let selection_window = window.as_weak();
    let selection_handle = handle.clone();
    let selection_events = events_tx.clone();
    window.on_clipboard_history_select_requested(move |url, selected| {
        if let Ok(mut selection) = selected_history.lock() {
            if selected {
                selection.insert(url.to_string());
            } else {
                selection.remove(url.as_str());
            }
        }
        let store = selection_store.clone();
        let window = selection_window.clone();
        let selection = selected_history.clone();
        let events = selection_events.clone();
        selection_handle.spawn(async move {
            if let Err(error) = refresh_clipboard_history(&store, window, selection).await {
                error!(%error, "refresh clipboard selection");
                let _ = events
                    .send(UiEvent::Status(format!("Could not refresh clipboard history: {error}")));
            }
        });
    });
    let clear_store = store.clone();
    let clear_window = window.as_weak();
    let clear_selection = clipboard_history_selection.clone();
    let clear_events = events_tx.clone();
    let clear_handle = handle.clone();
    window.on_clipboard_history_clear_requested(move || {
        let store = clear_store.clone();
        let window = clear_window.clone();
        let selection = clear_selection.clone();
        let events = clear_events.clone();
        clear_handle.spawn(async move {
            match store.clear_clipboard_history().await {
                Ok(()) => {
                    if let Ok(mut selected) = selection.lock() {
                        selected.clear();
                    }
                    if let Err(error) = refresh_clipboard_history(&store, window, selection).await {
                        error!(%error, "refresh clipboard history");
                    }
                    let _ = events.send(UiEvent::Status("Clipboard history cleared.".into()));
                }
                Err(error) => {
                    error!(%error, "clear clipboard history");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not clear clipboard history: {error}"
                    )));
                }
            }
        });
    });
    let queue_history = clipboard_history_selection.clone();
    let queue_history_window = window.as_weak();
    window.on_clipboard_history_queue_requested(move || {
        let Ok(selection) = queue_history.lock() else {
            return;
        };
        let mut urls = selection.iter().cloned().collect::<Vec<_>>();
        urls.sort();
        if !urls.is_empty()
            && let Some(window) = queue_history_window.upgrade()
        {
            window.invoke_enqueue_batch_requested(urls.join("\n").into());
        }
    });
    let queue_rules_store = store.clone();
    let queue_rules_events = events_tx.clone();
    let queue_rules_handle = handle.clone();
    window.on_queue_rules_save_requested(move |json, enabled| {
        let rules = match serde_json::from_str::<Vec<crate::queue_rules::QueueRule>>(&json) {
            Ok(rules) => rules,
            Err(error) => {
                let _ = queue_rules_events
                    .send(UiEvent::Status(format!("Invalid queue rules JSON: {error}")));
                return;
            }
        };
        if let Err(error) = crate::queue_rules::validate_rules(&rules) {
            let _ = queue_rules_events.send(UiEvent::Status(error));
            return;
        }
        let store = queue_rules_store.clone();
        let events = queue_rules_events.clone();
        queue_rules_handle.spawn(async move {
            let result = async {
                let timestamp = now();
                store.set_queue_rules(rules, timestamp).await?;
                store.set_queue_rules_enabled(enabled, timestamp).await
            }
            .await;
            let message = match result {
                Ok(()) => "Queue automation settings saved.".to_owned(),
                Err(error) => {
                    error!(%error, "save queue rules");
                    format!("Could not save queue rules: {error}")
                }
            };
            let _ = events.send(UiEvent::Status(message));
        });
    });
    let intent_store = store.clone();
    let intent_events = events_tx.clone();
    let intent_handle = handle.clone();
    window.on_intent_rules_save_requested(move |json| {
        let parsed = serde_json::from_str::<Vec<crate::model::DownloadIntentRule>>(&json);
        let Ok(rules) = parsed else {
            let _ = intent_events
                .send(UiEvent::Status("Website rules must be a JSON array of valid rules.".into()));
            return;
        };
        let store = intent_store.clone();
        let events = intent_events.clone();
        intent_handle.spawn(async move {
            match store.set_download_intent_rules(rules, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status("Website rules saved.".into()));
                }
                Err(error) => {
                    error!(%error, "save website rules");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not save website rules: {error}")));
                }
            }
        });
    });
    let initial_history_store = store.clone();
    let initial_history_window = window.as_weak();
    let initial_history_selection = clipboard_history_selection.clone();
    handle.spawn(async move {
        if let Err(error) = refresh_clipboard_history(
            &initial_history_store,
            initial_history_window,
            initial_history_selection,
        )
        .await
        {
            error!(%error, "load clipboard history");
        }
    });
    let inbox_window = window.as_weak();
    let inbox_events = events_tx.clone();
    let inbox_handle = handle.clone();
    let open_store = inbox_store.clone();
    let open_window = inbox_window.clone();
    let open_events = inbox_events.clone();
    let open_handle = inbox_handle.clone();
    window.on_inbox_opened(move || {
        let store = open_store.clone();
        let window = open_window.clone();
        let events = open_events.clone();
        open_handle.spawn(async move {
            if let Err(error) = refresh_inbox(&store, window).await {
                error!(%error, "load download inbox");
                let _ = events.send(UiEvent::Status(format!("Could not load inbox: {error}")));
            }
        });
    });
    let add_store = inbox_store.clone();
    let add_window = inbox_window.clone();
    let add_events = inbox_events.clone();
    let add_handle = inbox_handle.clone();
    window.on_inbox_add_requested(move |value| {
        let value = value.to_string();
        let store = add_store.clone();
        let window = add_window.clone();
        let events = add_events.clone();
        add_handle.spawn(async move {
            match store.add_inbox(value.clone(), now()).await {
                Ok(()) => {
                    let refresh = refresh_inbox(&store, window.clone()).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = window.upgrade()
                            && window.get_inbox_input().as_str() == value
                        {
                            window.set_inbox_input("".into());
                        }
                    });
                    if let Err(error) = refresh {
                        error!(%error, "refresh download inbox");
                    }
                    let _ = events.send(UiEvent::Status("Link saved to inbox.".to_owned()));
                }
                Err(error) => {
                    error!(%error, "save download inbox link");
                    let _ = events.send(UiEvent::Status(format!("Could not save link: {error}")));
                }
            }
        });
    });
    window.on_inbox_remove_requested(move |value| {
        let store = inbox_store.clone();
        let window = inbox_window.clone();
        let events = inbox_events.clone();
        inbox_handle.spawn(async move {
            match store.remove_inbox(value.to_string()).await {
                Ok(()) => {
                    if let Err(error) = refresh_inbox(&store, window).await {
                        error!(%error, "refresh download inbox");
                    }
                    let _ = events.send(UiEvent::Status("Link removed from inbox.".to_owned()));
                }
                Err(error) => {
                    error!(%error, "remove download inbox link");
                    let _ = events.send(UiEvent::Status(format!("Could not remove link: {error}")));
                }
            }
        });
    });
    let after_queue_store = store.clone();
    let after_queue_events = events_tx.clone();
    let after_queue_handle = handle.clone();
    let after_queue_gate = operation_gate.clone();
    let after_queue_window = window.as_weak();
    window.on_after_queue_save_requested(
        move |show_notification, open_destination, exit_application, sound, power| {
            let Some(operation) = admit_operation(&after_queue_gate, &after_queue_events) else {
                return;
            };
            let Some(sound) = after_queue::CompletionSound::from_label(&sound) else {
                let _ = after_queue_events
                    .send(UiEvent::Status("Invalid completion sound.".to_owned()));
                return;
            };
            let Some(power_action) = power_action::PowerAction::from_label(&power) else {
                let _ =
                    after_queue_events.send(UiEvent::Status("Invalid power action.".to_owned()));
                return;
            };
            let actions = after_queue::AfterQueueActions {
                show_notification,
                open_destination,
                exit_application: exit_application
                    && power_action == power_action::PowerAction::None,
                sound,
                power_action,
            };
            if !actions.exit_application
                && let Some(window) = after_queue_window.upgrade()
            {
                window.set_after_queue_exit(false);
            }
            let store = after_queue_store.clone();
            let events = after_queue_events.clone();
            after_queue_handle.spawn(async move {
                let _operation = operation;
                match store.set_after_queue_actions(actions, now()).await {
                    Ok(()) => {
                        let _ =
                            events.send(UiEvent::Status("After-queue actions saved.".to_owned()));
                    }
                    Err(error) => {
                        error!(%error, "save after-queue actions");
                        let _ = events.send(UiEvent::Status(format!(
                            "Could not save after-queue actions: {error}"
                        )));
                    }
                }
            });
        },
    );

    let bandwidth_store = store.clone();
    let quiet_store = store.clone();
    let quiet_state = quiet_policy_state.clone();
    let quiet_events = events_tx.clone();
    let quiet_wake = queue_wake.clone();
    let quiet_handle = handle.clone();
    window.on_quiet_save_requested(move |enabled, window_enabled, start, end| {
        let policy = match crate::quiet_policy::QuietPolicy::from_inputs(
            enabled,
            window_enabled,
            &start,
            &end,
        ) {
            Ok(policy) => policy,
            Err(message) => {
                let _ = quiet_events.send(UiEvent::Status(message));
                return;
            }
        };
        let store = quiet_store.clone();
        let state = quiet_state.clone();
        let events = quiet_events.clone();
        let wake = quiet_wake.clone();
        quiet_handle.spawn(async move {
            match store.set_quiet_policy(policy, now()).await {
                Ok(()) => {
                    if let Ok(mut current) = state.lock() {
                        *current = policy;
                    }
                    wake.notify_one();
                    let _ = events.send(UiEvent::Status(
                        "Quiet mode saved. Limits apply to newly started jobs.".to_owned(),
                    ));
                }
                Err(error) => {
                    error!(%error, "save quiet mode");
                    let _ =
                        events.send(UiEvent::Status(format!("Could not save quiet mode: {error}")));
                }
            }
        });
    });
    let bandwidth_window = window.as_weak();
    let bandwidth_events = events_tx.clone();
    let bandwidth_wake = queue_wake.clone();
    let bandwidth_handle = handle.clone();
    window.on_bandwidth_save_requested(move |profile, speed| {
        let Some(profile) = crate::bandwidth_profile::BandwidthProfile::from_label(&profile) else {
            return;
        };
        let settings = crate::bandwidth_profile::BandwidthSettings {
            profile,
            custom_bytes_per_second: crate::model::download_speed_limit_from_label(&speed),
        };
        let store = bandwidth_store.clone();
        let window = bandwidth_window.clone();
        let events = bandwidth_events.clone();
        let wake = bandwidth_wake.clone();
        bandwidth_handle.spawn(async move {
            match store.set_bandwidth_settings(settings, now()).await {
                Ok(()) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = window.upgrade() {
                            window.set_download_speed_limit(
                                download_speed_limit_label(settings.bytes_per_second()).into(),
                            );
                        }
                    });
                    let _ = events.send(UiEvent::Status(
                        "Bandwidth profile applied to new downloads.".to_owned(),
                    ));
                    wake.notify_one();
                }
                Err(error) => {
                    error!(%error, "save bandwidth profile");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save bandwidth profile: {error}"
                    )));
                }
            }
        });
    });
    let battery_store = store.clone();
    let battery_events = events_tx.clone();
    let battery_wake = queue_wake.clone();
    let battery_handle = handle.clone();
    window.on_battery_save_requested(move |value| {
        let policy = value
            .parse::<u32>()
            .ok()
            .and_then(|n| crate::battery_policy::BatteryPolicy::from_percent(n).ok());
        let Some(policy) = policy else {
            let _ = battery_events
                .send(UiEvent::Status("Battery threshold must be 0 or 5–100.".to_owned()));
            return;
        };
        let store = battery_store.clone();
        let events = battery_events.clone();
        let wake = battery_wake.clone();
        battery_handle.spawn(async move {
            match store.set_battery_policy(policy, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status("Battery policy saved.".to_owned()));
                    wake.notify_one();
                }
                Err(error) => {
                    error!(%error, "save battery policy");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not save battery policy: {error}")));
                }
            }
        });
    });
    let queue_window_store = store.clone();
    let queue_window_events = events_tx.clone();
    let queue_window_wake = queue_wake.clone();
    let queue_window_handle = handle.clone();
    window.on_queue_window_save_requested(move |enabled, start, end, pause_active| {
        let policy = match crate::queue_window::QueueWindow::from_inputs(enabled, &start, &end) {
            Ok(policy) => policy.with_pause_active(pause_active),
            Err(message) => {
                let _ = queue_window_events.send(UiEvent::Status(message));
                return;
            }
        };
        let store = queue_window_store.clone();
        let events = queue_window_events.clone();
        let wake = queue_window_wake.clone();
        queue_window_handle.spawn(async move {
            match store.set_queue_window(policy, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status("Daily queue window saved.".to_owned()));
                    wake.notify_one();
                }
                Err(error) => {
                    error!(%error, "save daily queue window");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not save queue window: {error}")));
                }
            }
        });
    });

    let workflow_store = store.clone();
    let workflow_events = events_tx.clone();
    let workflow_handle = handle.clone();
    window.on_workflow_policy_save_requested(move |probe_media, local_sha256, notify| {
        let store = workflow_store.clone();
        let events = workflow_events.clone();
        workflow_handle.spawn(async move {
            let policy =
                crate::workflow_policy::WorkflowPolicy { probe_media, local_sha256, notify };
            match store.set_workflow_policy(policy, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status("Download workflow saved.".to_owned()));
                }
                Err(error) => {
                    error!(%error, "save workflow policy");
                    let _ =
                        events.send(UiEvent::Status(format!("Could not save workflow: {error}")));
                }
            }
        });
    });
    let storage_store = store.clone();
    let storage_events = events_tx.clone();
    let storage_handle = handle.clone();
    let storage_wake = queue_wake.clone();
    window.on_storage_profiles_save_requested(move |json| {
        let profiles =
            match serde_json::from_str::<Vec<crate::storage_profiles::StorageProfile>>(&json) {
                Ok(profiles) => profiles,
                Err(error) => {
                    let _ = storage_events
                        .send(UiEvent::Status(format!("Invalid storage profiles JSON: {error}")));
                    return;
                }
            };
        let store = storage_store.clone();
        let events = storage_events.clone();
        let wake = storage_wake.clone();
        storage_handle.spawn(async move {
            match store.set_storage_profiles(profiles, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status("Storage profiles saved.".to_owned()));
                    wake.notify_one();
                }
                Err(error) => {
                    error!(%error, "save storage profiles");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not save storage profiles: {error}")));
                }
            }
        });
    });
    let disk_policy_store = store.clone();
    let disk_policy_events = events_tx.clone();
    let disk_policy_wake = queue_wake.clone();
    let disk_policy_handle = handle.clone();
    window.on_disk_policy_save_requested(move |value| {
        let policy = value
            .trim()
            .parse::<u32>()
            .ok()
            .and_then(|value| crate::disk_policy::DiskPolicy::from_gib(value).ok());
        let Some(policy) = policy else {
            let _ = disk_policy_events.send(UiEvent::Status(
                "Enter a whole number from 0 to 10240 GiB. Zero disables the limit.".to_owned(),
            ));
            return;
        };
        let store = disk_policy_store.clone();
        let events = disk_policy_events.clone();
        let wake = disk_policy_wake.clone();
        disk_policy_handle.spawn(async move {
            match store.set_disk_policy(policy, now()).await {
                Ok(()) => {
                    let _ =
                        events.send(UiEvent::Status("Minimum free space limit saved.".to_owned()));
                    wake.notify_one();
                }
                Err(error) => {
                    error!(%error, "save minimum free space limit");
                    let _ =
                        events.send(UiEvent::Status(format!("Could not save disk limit: {error}")));
                }
            }
        });
    });

    let concurrency_store = store.clone();
    let concurrency_events = events_tx.clone();
    let concurrency_wake = queue_wake.clone();
    let concurrency_handle = handle.clone();
    let concurrency_generation = Arc::new(AtomicU64::new(0));
    let concurrency_write_lock = Arc::new(AsyncMutex::new(()));
    let concurrency_window = window.as_weak();
    window.on_max_concurrent_downloads_requested(move |value| {
        let Ok(limit) = value.parse::<usize>() else {
            return;
        };
        if !(1..=8).contains(&limit) {
            return;
        }
        let store = concurrency_store.clone();
        let events = concurrency_events.clone();
        let queue_wake = concurrency_wake.clone();
        let generation_state = concurrency_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = concurrency_write_lock.clone();
        let weak_window = concurrency_window.clone();
        concurrency_handle.spawn(async move {
            let _write_guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            let previous_limit = store.load_max_concurrent_downloads().await.unwrap_or(1);
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            match store.set_max_concurrent_downloads(limit, now()).await {
                Ok(()) => {
                    queue_wake.notify_one();
                    let _ = events.send(UiEvent::Status(format!(
                        "The queue can now run up to {limit} downloads at once."
                    )));
                }
                Err(error) => {
                    error!(%error, "save maximum concurrent downloads");
                    if generation_state.load(Ordering::Acquire) == generation {
                        let previous_value = previous_limit.to_string().into();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak_window.upgrade() {
                                window.set_max_concurrent_downloads(previous_value);
                            }
                        });
                    }
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save the parallel download limit: {error}"
                    )));
                }
            }
        });
    });

    let host_limit_store = store.clone();
    let host_limit_events = events_tx.clone();
    let host_limit_wake = queue_wake.clone();
    let host_limit_handle = handle.clone();
    let host_limit_generation = Arc::new(AtomicU64::new(0));
    let host_limit_write_lock = Arc::new(AsyncMutex::new(()));
    let host_limit_window = window.as_weak();
    window.on_max_concurrent_per_host_requested(move |value| {
        let Ok(limit) = value.parse::<usize>() else {
            return;
        };
        if !(1..=MAX_CONCURRENT_PER_HOST).contains(&limit) {
            return;
        }
        let store = host_limit_store.clone();
        let events = host_limit_events.clone();
        let queue_wake = host_limit_wake.clone();
        let generation_state = host_limit_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = host_limit_write_lock.clone();
        let weak_window = host_limit_window.clone();
        host_limit_handle.spawn(async move {
            let _write_guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            let previous_limit = store
                .load_max_concurrent_per_host()
                .await
                .unwrap_or(DEFAULT_MAX_CONCURRENT_PER_HOST);
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            match store.set_max_concurrent_per_host(limit, now()).await {
                Ok(()) => {
                    queue_wake.notify_one();
                    let _ = events.send(UiEvent::Status(format!(
                        "Each website can now run up to {limit} downloads at once."
                    )));
                }
                Err(error) => {
                    error!(%error, "save per-website concurrency limit");
                    if generation_state.load(Ordering::Acquire) == generation {
                        let previous_value = previous_limit.to_string().into();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak_window.upgrade() {
                                window.set_max_concurrent_per_host(previous_value);
                            }
                        });
                    }
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save the per-website download limit: {error}"
                    )));
                }
            }
        });
    });

    let fragments_store = store.clone();
    let fragments_events = events_tx.clone();
    let fragments_handle = handle.clone();
    let fragments_generation = Arc::new(AtomicU64::new(0));
    let fragments_write_lock = Arc::new(AsyncMutex::new(()));
    let fragments_window = window.as_weak();
    window.on_concurrent_fragments_requested(move |value| {
        let Ok(count) = value.parse::<usize>() else {
            return;
        };
        if !(1..=8).contains(&count) {
            return;
        }
        let store = fragments_store.clone();
        let events = fragments_events.clone();
        let generation_state = fragments_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = fragments_write_lock.clone();
        let weak_window = fragments_window.clone();
        fragments_handle.spawn(async move {
            let _write_guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            let previous_count =
                store.load_concurrent_fragments().await.unwrap_or(DEFAULT_CONCURRENT_FRAGMENTS);
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            match store.set_concurrent_fragments(count, now()).await {
                Ok(()) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "New downloads can now use up to {count} fragments per download."
                    )));
                }
                Err(error) => {
                    error!(%error, "save concurrent fragments setting");
                    if generation_state.load(Ordering::Acquire) == generation {
                        let previous_value = previous_count.to_string().into();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak_window.upgrade() {
                                window.set_concurrent_fragments(previous_value);
                            }
                        });
                    }
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save the fragment concurrency limit: {error}"
                    )));
                }
            }
        });
    });

    let presets_store = store.clone();
    let presets_events = events_tx.clone();
    let presets_handle = handle.clone();
    let presets_state = current_download_presets.clone();
    let preset_apply_guard = applying_named_download_preset.clone();
    let presets_generation = Arc::new(AtomicU64::new(0));
    let presets_write_lock = Arc::new(AsyncMutex::new(()));
    let priority_state = presets_state.clone();
    let priority_generation = presets_generation.clone();
    let priority_lock = presets_write_lock.clone();
    let priority_store = presets_store.clone();
    let priority_events = presets_events.clone();
    let priority_handle = presets_handle.clone();
    let priority_apply_guard = preset_apply_guard.clone();
    window.on_download_priority_default_requested(move |high| {
        if priority_apply_guard.load(Ordering::Acquire) {
            return;
        }
        let current = match priority_state.lock() {
            Ok(mut presets) => {
                presets.priority = i32::from(high);
                *presets
            }
            Err(_) => return,
        };
        let generation_state = priority_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = priority_lock.clone();
        let store = priority_store.clone();
        let events = priority_events.clone();
        priority_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save default download priority");
                let _ = events
                    .send(UiEvent::Status(format!("Could not save default priority: {error}")));
            }
        });
    });
    let fallback_state = current_download_presets.clone();
    let fallback_generation = presets_generation.clone();
    let fallback_lock = presets_write_lock.clone();
    let fallback_store = store.clone();
    let fallback_events = events_tx.clone();
    let fallback_handle = handle.clone();
    window.on_video_fallback_save_requested(move |label| {
        let Some(policy) = video_fallback_from_label(&label) else {
            return;
        };
        let current = match fallback_state.lock() {
            Ok(mut current) => {
                current.video_fallback_policy = policy;
                *current
            }
            Err(_) => return,
        };
        let generation = fallback_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let generation_state = fallback_generation.clone();
        let lock = fallback_lock.clone();
        let store = fallback_store.clone();
        let events = fallback_events.clone();
        fallback_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save video fallback policy");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not save video fallback policy: {error}"
                )));
            }
        });
    });

    let subtitle_state = presets_state.clone();
    let subtitle_generation = presets_generation.clone();
    let subtitle_lock = presets_write_lock.clone();
    let subtitle_store = presets_store.clone();
    let subtitle_events = presets_events.clone();
    let subtitle_handle = presets_handle.clone();
    window.on_embed_subtitles_changed(move |enabled| {
        let current = match subtitle_state.lock() {
            Ok(mut current) => {
                current.embed_subtitles = enabled;
                *current
            }
            Err(_) => {
                error!("current New Download choices are unavailable");
                return;
            }
        };
        let generation_state = subtitle_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = subtitle_lock.clone();
        let store = subtitle_store.clone();
        let events = subtitle_events.clone();
        subtitle_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save embedded subtitle preference");
                let _ = events
                    .send(UiEvent::Status(format!("Could not save subtitle preference: {error}")));
            }
        });
    });
    let metadata_state = presets_state.clone();
    let metadata_generation = presets_generation.clone();
    let metadata_lock = presets_write_lock.clone();
    let metadata_store = presets_store.clone();
    let metadata_events = presets_events.clone();
    let metadata_handle = presets_handle.clone();
    window.on_embed_metadata_changed(move |enabled| {
        let current = match metadata_state.lock() {
            Ok(mut current) => {
                current.embed_metadata = enabled;
                *current
            }
            Err(_) => {
                error!("current New Download choices are unavailable");
                return;
            }
        };
        let generation_state = metadata_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = metadata_lock.clone();
        let store = metadata_store.clone();
        let events = metadata_events.clone();
        metadata_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save embedded metadata preference");
                let _ = events
                    .send(UiEvent::Status(format!("Could not save metadata preference: {error}")));
            }
        });
    });
    let thumbnail_state = presets_state.clone();
    let thumbnail_generation = presets_generation.clone();
    let thumbnail_lock = presets_write_lock.clone();
    let thumbnail_store = presets_store.clone();
    let thumbnail_events = presets_events.clone();
    let thumbnail_handle = presets_handle.clone();
    window.on_embed_thumbnail_changed(move |enabled| {
        let current = match thumbnail_state.lock() {
            Ok(mut current) => {
                current.embed_thumbnail = enabled;
                *current
            }
            Err(_) => {
                error!("current New Download choices are unavailable");
                return;
            }
        };
        let generation_state = thumbnail_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = thumbnail_lock.clone();
        let store = thumbnail_store.clone();
        let events = thumbnail_events.clone();
        thumbnail_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save embedded thumbnail preference");
                let _ = events
                    .send(UiEvent::Status(format!("Could not save thumbnail preference: {error}")));
            }
        });
    });
    let split_state = presets_state.clone();
    let split_generation = presets_generation.clone();
    let split_lock = presets_write_lock.clone();
    let split_store = presets_store.clone();
    let split_events = presets_events.clone();
    let split_handle = presets_handle.clone();
    window.on_split_chapters_changed(move |enabled| {
        let current = match split_state.lock() {
            Ok(mut current) => {
                current.split_chapters = enabled;
                *current
            }
            Err(_) => {
                error!("current New Download choices are unavailable");
                return;
            }
        };
        let generation = split_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let generation_state = split_generation.clone();
        let lock = split_lock.clone();
        let store = split_store.clone();
        let events = split_events.clone();
        split_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save chapter splitting preference");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not save chapter splitting preference: {error}"
                )));
            }
        });
    });
    let range_state = presets_state.clone();
    let range_generation = presets_generation.clone();
    let range_lock = presets_write_lock.clone();
    let range_store = presets_store.clone();
    let range_events = presets_events.clone();
    let range_handle = presets_handle.clone();
    window.on_time_range_save_requested(move |start, end| {
        let parsed = parse_time_range_fields(start.as_str(), end.as_str());
        let (start, end) = match parsed {
            Ok(range) => range,
            Err(message) => {
                let _ = range_events.send(UiEvent::Status(message));
                return;
            }
        };
        let current = match range_state.lock() {
            Ok(mut current) => {
                current.range_start_seconds = start;
                current.range_end_seconds = end;
                *current
            }
            Err(_) => {
                error!("current New Download choices are unavailable");
                return;
            }
        };
        let generation_state = range_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = range_lock.clone();
        let store = range_store.clone();
        let events = range_events.clone();
        range_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save time range");
                let _ =
                    events.send(UiEvent::Status(format!("Could not save the time range: {error}")));
            } else {
                let _ =
                    events.send(UiEvent::Status("Time range saved for new downloads.".to_owned()));
            }
        });
    });
    let apply_presets_generation = presets_generation.clone();
    let apply_presets_write_lock = presets_write_lock.clone();
    let duplicate_store = store.clone();
    let duplicate_events = events_tx.clone();
    let duplicate_handle = handle.clone();
    let duplicate_generation = Arc::new(AtomicU64::new(0));
    let duplicate_write_lock = Arc::new(AsyncMutex::new(()));
    window.on_skip_duplicate_media_changed(move |enabled| {
        let generation_state = duplicate_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = duplicate_write_lock.clone();
        let store = duplicate_store.clone();
        let events = duplicate_events.clone();
        duplicate_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_skip_duplicate_media(enabled, now()).await {
                error!(%error, "save duplicate media setting");
                let _ = events
                    .send(UiEvent::Status(format!("Could not save duplicate detection: {error}")));
            }
        });
    });
    let collision_generation = presets_generation.clone();
    let collision_write_lock = presets_write_lock.clone();
    let collision_state = presets_state.clone();
    let collision_store = presets_store.clone();
    let collision_events = presets_events.clone();
    let collision_handle = presets_handle.clone();
    window.on_collision_policy_changed(move |value| {
        let Some(policy) = collision_policy_from_label(value.as_str()) else {
            return;
        };
        let current = match collision_state.lock() {
            Ok(mut current) => {
                current.collision_policy = policy;
                *current
            }
            Err(_) => {
                error!("current New Download choices are unavailable");
                return;
            }
        };
        let generation_state = collision_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = collision_write_lock.clone();
        let store = collision_store.clone();
        let events = collision_events.clone();
        collision_handle.spawn(async move {
            let _guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save file collision policy");
                let _ = events.send(UiEvent::Status(format!(
                    "The file policy is active for this session but could not be saved: {error}"
                )));
            }
        });
    });
    let video_state = presets_state.clone();
    let video_generation = presets_generation.clone();
    let video_lock = presets_write_lock.clone();
    let video_store = presets_store.clone();
    let video_events = presets_events.clone();
    let video_handle = presets_handle.clone();
    window.on_video_output_preferences_changed(move |codec, container| {
        let Some(codec) = video_codec_from_label(codec.as_str()) else {
            return;
        };
        let Some(container) = video_container_from_label(container.as_str()) else {
            return;
        };
        let current = match video_state.lock() {
            Ok(mut current) => {
                current.video_codec = codec;
                current.video_container = container;
                *current
            }
            Err(_) => {
                error!("current New Download choices are unavailable");
                return;
            }
        };
        let generation_state = video_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let lock = video_lock.clone();
        let store = video_store.clone();
        let events = video_events.clone();
        video_handle.spawn(async move {
            let _guard = lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_download_presets(current, now()).await {
                error!(%error, "save video output preferences");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not save video output preferences: {error}"
                )));
            }
        });
    });
    window.on_download_presets_changed(
        move |audio_only, video_only, subtitle_only, metadata_only, thumbnail_only, audio_format, audio_quality, video_quality, speed_limit| {
            if preset_apply_guard.load(Ordering::Acquire) {
                return;
            }
            let mut presets = DownloadPresets::from_ui_values(
                audio_only,
                video_only,
                audio_format.as_str(),
                audio_quality.as_str(),
                video_quality.as_str(),
            )
            .with_download_speed_limit_label(speed_limit.as_str());
            if subtitle_only {
                presets.mode = DownloadMode::SubtitlesOnly;
            } else if metadata_only {
                presets.mode = DownloadMode::MetadataOnly;
            } else if thumbnail_only {
                presets.mode = DownloadMode::ThumbnailOnly;
            }
            match presets_state.lock() {
                Ok(mut current) => {
                    presets.collision_policy = current.collision_policy;
                    presets.priority = current.priority;
                    presets.video_codec = current.video_codec;
                    presets.video_container = current.video_container;
                    presets.video_fallback_policy = current.video_fallback_policy;
                    presets.range_start_seconds = current.range_start_seconds;
                    presets.range_end_seconds = current.range_end_seconds;
                    presets.embed_metadata = current.embed_metadata;
            presets.embed_subtitles = current.embed_subtitles;
            presets.split_chapters = current.split_chapters;
                    *current = presets;
                }
                Err(_) => {
                    error!("current New Download choices are unavailable");
                    return;
                }
            }

            let generation_state = presets_generation.clone();
            let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
            let write_lock = presets_write_lock.clone();
            let state = presets_state.clone();
            let store = presets_store.clone();
            let events = presets_events.clone();
            presets_handle.spawn(async move {
                let _write_guard = write_lock.lock().await;
                if generation_state.load(Ordering::Acquire) != generation {
                    return;
                }
                let current = match state.lock() {
                    Ok(current) => *current,
                    Err(_) => {
                        error!("current New Download choices are unavailable");
                        return;
                    }
                };
                if let Err(error) = store.set_download_presets(current, now()).await {
                    error!(%error, "save New Download choices");
                    let _ = events.send(UiEvent::Status(format!(
                        "Your New Download choices are active for this session but could not be saved: {error}"
                    )));
                }
            });
        },
    );

    let filename_template_store = store.clone();
    let filename_template_state = current_filename_template.clone();
    let filename_template_events = events_tx.clone();
    let filename_template_handle = handle.clone();
    let filename_template_window = window.as_weak();
    let filename_template_generation = Arc::new(AtomicU64::new(0));
    let filename_template_write_lock = Arc::new(AsyncMutex::new(()));
    let apply_template_generation = filename_template_generation.clone();
    let apply_template_write_lock = filename_template_write_lock.clone();
    window.on_filename_template_save_requested(move |value| {
        let template = match normalize_filename_template(value.as_str()) {
            Ok(template) => template,
            Err(message) => {
                let _ = filename_template_events.send(UiEvent::Status(message));
                return;
            }
        };
        match filename_template_state.lock() {
            Ok(mut current) => *current = template.clone(),
            Err(_) => {
                error!("current filename template is unavailable");
                let _ = filename_template_events.send(UiEvent::Status(
                    "The filename template is unavailable; restart Yt Save and try again.".to_owned(),
                ));
                return;
            }
        }
        let generation_state = filename_template_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = filename_template_write_lock.clone();
        let store = filename_template_store.clone();
        let events = filename_template_events.clone();
        let weak_window = filename_template_window.clone();
        let ui_generation = generation_state.clone();
        filename_template_handle.spawn(async move {
            let _write_guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_filename_template(template.clone(), now()).await {
                error!(%error, "save filename template");
                let _ = events.send(UiEvent::Status(format!(
                    "The filename pattern is active for this session but could not be saved: {error}"
                )));
                return;
            }
            let _ = events.send(UiEvent::Status(
                "Filename pattern saved for new queue items. Existing jobs keep their saved pattern."
                    .to_owned(),
            ));
            let _ = slint::invoke_from_event_loop(move || {
                if ui_generation.load(Ordering::Acquire) == generation
                    && let Some(window) = weak_window.upgrade()
                {
                    window.set_filename_template(template.into());
                }
            });
        });
    });

    let organization_store = store.clone();
    let organization_events = events_tx.clone();
    let organization_handle = handle.clone();
    let organization_generation = Arc::new(AtomicU64::new(0));
    let organization_write_lock = Arc::new(AsyncMutex::new(()));
    let manual_organization_generation = organization_generation.clone();
    let manual_organization_write_lock = organization_write_lock.clone();
    window.on_media_organization_changed(move |enabled| {
        let generation_state = manual_organization_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = manual_organization_write_lock.clone();
        let store = organization_store.clone();
        let events = organization_events.clone();
        organization_handle.spawn(async move {
            let _write_guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_organize_media_folders(enabled, now()).await {
                error!(%error, "save media-type organization rule");
                let _ = events.send(UiEvent::Status(format!(
                    "This folder rule is active for the session but could not be saved: {error}"
                )));
            }
        });
    });

    let folder_store = store.clone();
    let folder_events = events_tx.clone();
    let folder_handle = handle.clone();
    let folder_preference = separate_playlist_folder.clone();
    let folder_write_lock = Arc::new(AsyncMutex::new(()));
    window.on_separate_playlist_folder_changed(move |enabled| {
        folder_preference.store(enabled, Ordering::Release);
        let store = folder_store.clone();
        let events = folder_events.clone();
        let preference = folder_preference.clone();
        let lock = folder_write_lock.clone();
        folder_handle.spawn(async move {
            let _guard = lock.lock().await;
            if preference.load(Ordering::Acquire) != enabled {
                return;
            }
            if let Err(error) = store.set_separate_playlist_folder(enabled, now()).await {
                error!(%error, "save playlist folder preference");
                let _ = events.send(UiEvent::Status(format!(
                    "Could not save playlist folder preference: {error}"
                )));
            }
        });
    });

    let site_organization_store = store.clone();
    let site_organization_events = events_tx.clone();
    let site_organization_handle = handle.clone();
    let site_organization_generation = Arc::new(AtomicU64::new(0));
    let site_organization_write_lock = Arc::new(AsyncMutex::new(()));
    let manual_site_generation = site_organization_generation.clone();
    let manual_site_write_lock = site_organization_write_lock.clone();
    window.on_group_downloads_by_site_changed(move |enabled| {
        let generation_state = manual_site_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = manual_site_write_lock.clone();
        let store = site_organization_store.clone();
        let events = site_organization_events.clone();
        site_organization_handle.spawn(async move {
            let _write_guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_group_downloads_by_site(enabled, now()).await {
                error!(%error, "save site folder organization rule");
                let _ = events.send(UiEvent::Status(format!(
                    "This site folder rule is active for the session but could not be saved: {error}"
                )));
            }
        });
    });

    let save_named_presets_store = store.clone();
    let save_named_presets_state = saved_download_presets_state.clone();
    let save_named_presets_current = current_download_presets.clone();
    let save_named_presets_handle = handle.clone();
    let save_named_presets_events = events_tx.clone();
    let save_named_presets_window = window.as_weak();
    window.on_save_saved_download_preset_requested(
        move |name,
              subtitle_languages,
              subtitle_format,
              include_auto_subtitles,
              download_directory,
              filename_template,
              organize_media_folders,
              group_downloads_by_site| {
            let presets = match save_named_presets_current.lock() {
                Ok(presets) => *presets,
                Err(_) => {
                    error!("current New Download choices are unavailable");
                    return;
                }
            };
            let store = save_named_presets_store.clone();
            let state = save_named_presets_state.clone();
            let events = save_named_presets_events.clone();
            let weak_window = save_named_presets_window.clone();
            save_named_presets_handle.spawn(async move {
                match store
                    .save_named_download_preset(
                        name.to_string(),
                        presets,
                        subtitle_languages.to_string(),
                        SubtitleFormat::from_database_value(subtitle_format.as_str())
                            .unwrap_or_default(),
                        include_auto_subtitles,
                        download_directory.to_string(),
                        filename_template.to_string(),
                        organize_media_folders,
                        group_downloads_by_site,
                        now(),
                    )
                    .await
                {
                    Ok(saved) => {
                        let selected_name = saved
                            .iter()
                            .find(|preset| preset.name.eq_ignore_ascii_case(name.as_str()))
                            .map(|preset| preset.name.clone())
                            .unwrap_or_else(|| name.to_string().trim().to_owned());
                        if let Ok(mut current) = state.lock() {
                            *current = saved.clone();
                        }
                        let preset_names =
                            saved.iter().map(|preset| preset.name.clone()).collect::<Vec<_>>();
                        let selected_name_for_ui = selected_name.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak_window.upgrade() {
                                let model = ModelRc::new(VecModel::from(
                                    preset_names
                                        .into_iter()
                                        .map(SharedString::from)
                                        .collect::<Vec<_>>(),
                                ));
                                window.set_saved_download_preset_names(model);
                                window.set_saved_download_preset_selection(
                                    selected_name_for_ui.into(),
                                );
                                window
                                    .set_saved_download_preset_name_input(SharedString::default());
                            }
                        });
                        let _ = events.send(UiEvent::Status(format!(
                            "Saved download preset ‘{selected_name}’."
                        )));
                    }
                    Err(error) => {
                        error!(%error, "save named download preset");
                        let _ = events.send(UiEvent::Status(format!(
                            "Could not save this download preset: {error}"
                        )));
                    }
                }
            });
        },
    );

    let apply_named_presets_state = saved_download_presets_state.clone();
    let directory_generation = Arc::new(AtomicU64::new(0));
    let directory_write_lock = Arc::new(AsyncMutex::new(()));
    let apply_directory_generation = directory_generation.clone();
    let apply_directory_lock = directory_write_lock.clone();
    let apply_named_presets_current = current_download_presets.clone();
    let apply_named_presets_guard = applying_named_download_preset.clone();
    let apply_named_presets_store = store.clone();
    let apply_named_presets_handle = handle.clone();
    let apply_named_presets_events = events_tx.clone();
    let apply_named_presets_window = window.as_weak();
    window.on_apply_saved_download_preset_requested(move |name| {
        let preset = match apply_named_presets_state.lock() {
            Ok(saved) => saved.iter().find(|preset| preset.name == name.as_str()).cloned(),
            Err(_) => {
                error!("saved download presets are unavailable");
                None
            }
        };
        let Some(preset) = preset else {
            let _ = apply_named_presets_events.send(UiEvent::Status(
                "Choose an available saved download preset first.".to_owned(),
            ));
            return;
        };
        if let Ok(mut current) = apply_named_presets_current.lock() {
            *current = preset.presets;
        }
        let Some(window) = apply_named_presets_window.upgrade() else {
            return;
        };
        let folder_preferences = (
            preset.organize_media_folders.unwrap_or_else(|| window.get_organize_media_folders()),
            preset.group_downloads_by_site.unwrap_or_else(|| window.get_group_downloads_by_site()),
        );
        let destination = validate_download_directory(Path::new(&preset.download_directory))
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
        let destination_error = destination.is_none().then(|| {
            "The saved destination is unavailable; the current folder was kept.".to_owned()
        });
        if let Ok(mut current) = current_filename_template.lock() {
            *current = preset.filename_template.clone();
        }
        apply_named_presets_guard.store(true, Ordering::Release);
        window.set_organize_media_folders(folder_preferences.0);
        window.set_group_downloads_by_site(folder_preferences.1);
        window.set_filename_template(preset.filename_template.clone().into());
        window.set_audio_only(preset.presets.mode == DownloadMode::AudioOnly);
        window.set_video_only(preset.presets.mode == DownloadMode::VideoOnly);
        window.set_subtitle_only(preset.presets.mode == DownloadMode::SubtitlesOnly);
        window.set_metadata_only(preset.presets.mode == DownloadMode::MetadataOnly);
        window.set_thumbnail_only(preset.presets.mode == DownloadMode::ThumbnailOnly);
        window.set_collision_policy(collision_policy_label(preset.presets.collision_policy).into());
        window.set_high_priority(preset.presets.priority == 1);
        window.set_video_codec(video_codec_label(preset.presets.video_codec).into());
        window.set_video_container(video_container_label(preset.presets.video_container).into());
        window.set_range_start(time_range_label(preset.presets.range_start_seconds).into());
        window.set_range_end(time_range_label(preset.presets.range_end_seconds).into());
        window.set_embed_metadata(preset.presets.embed_metadata);
        window.set_embed_thumbnail(preset.presets.embed_thumbnail);
        window.set_embed_subtitles(preset.presets.embed_subtitles);
        window.set_split_chapters(preset.presets.split_chapters);
        window.set_audio_format(preset.presets.audio_format.as_database_value().into());
        window.set_audio_quality(preset.presets.audio_quality.as_database_value().into());
        window.set_video_quality(preset.presets.video_quality.label().into());
        window.set_video_fallback_policy(
            video_fallback_label(preset.presets.video_fallback_policy).into(),
        );
        window.set_download_speed_limit(
            download_speed_limit_label(preset.presets.download_speed_limit_bytes_per_second).into(),
        );
        window.set_subtitle_languages(preset.subtitle_languages.clone().into());
        window.set_subtitle_format(preset.subtitle_format.as_database_value().into());
        window.set_include_auto_subtitles(preset.include_auto_subtitles);
        if let Some(directory) = destination.as_ref() {
            window.set_download_directory(directory.clone().into());
        }
        window.set_saved_download_preset_selection(preset.name.clone().into());
        apply_named_presets_guard.store(false, Ordering::Release);
        let preset_gen = apply_presets_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let template_gen = apply_template_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let organization_gen = organization_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let site_gen = site_organization_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let directory_gen = apply_directory_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let directory_generation = apply_directory_generation.clone();
        let directory_lock = apply_directory_lock.clone();
        let preset_generation = apply_presets_generation.clone();
        let preset_lock = apply_presets_write_lock.clone();
        let template_generation = apply_template_generation.clone();
        let template_lock = apply_template_write_lock.clone();
        let organization_generation = organization_generation.clone();
        let organization_lock = organization_write_lock.clone();
        let site_generation = site_organization_generation.clone();
        let site_lock = site_organization_write_lock.clone();
        let store = apply_named_presets_store.clone();
        let events = apply_named_presets_events.clone();
        apply_named_presets_handle.spawn(async move {
            let mut persistence_error = None;
            {
                let _guard = organization_lock.lock().await;
                if organization_generation.load(Ordering::Acquire) == organization_gen
                    && let Err(error) =
                        store.set_organize_media_folders(folder_preferences.0, now()).await
                {
                    error!(%error, "persist preset media folders");
                    persistence_error = Some(error.to_string());
                }
            }
            {
                let _guard = site_lock.lock().await;
                if site_generation.load(Ordering::Acquire) == site_gen
                    && let Err(error) =
                        store.set_group_downloads_by_site(folder_preferences.1, now()).await
                {
                    error!(%error, "persist preset site folders");
                    persistence_error = Some(error.to_string());
                }
            }
            {
                let _guard = template_lock.lock().await;
                if template_generation.load(Ordering::Acquire) == template_gen
                    && let Err(error) =
                        store.set_filename_template(preset.filename_template.clone(), now()).await
                {
                    error!(%error, "persist applied preset output pattern");
                    persistence_error = Some(error.to_string());
                }
            }
            {
                let _guard = preset_lock.lock().await;
                if preset_generation.load(Ordering::Acquire) == preset_gen
                    && let Err(error) = store.set_download_presets(preset.presets, now()).await
                {
                    error!(%error, "persist applied named download preset");
                    persistence_error = Some(error.to_string());
                }
            }
            {
                let _guard = directory_lock.lock().await;
                if directory_generation.load(Ordering::Acquire) == directory_gen
                    && let Some(directory) = destination.as_ref()
                    && let Err(error) =
                        store.set_default_download_directory(directory.clone(), now()).await
                {
                    error!(%error, "persist named preset destination");
                    persistence_error = Some(error.to_string());
                }
            }
            let message = if let Some(error) = persistence_error {
                format!(
                    "Applied ‘{}’ for this session, but could not save all defaults: {error}",
                    preset.name
                )
            } else if let Some(error) = destination_error {
                format!("Applied ‘{}’. {error}", preset.name)
            } else {
                format!("Applied download preset ‘{}’.", preset.name)
            };
            let _ = events.send(UiEvent::Status(message));
        });
    });

    let delete_named_presets_store = store.clone();
    let delete_named_presets_state = saved_download_presets_state.clone();
    let delete_named_presets_handle = handle.clone();
    let delete_named_presets_events = events_tx.clone();
    let delete_named_presets_window = window.as_weak();
    window.on_delete_saved_download_preset_requested(move |name| {
        let store = delete_named_presets_store.clone();
        let state = delete_named_presets_state.clone();
        let events = delete_named_presets_events.clone();
        let weak_window = delete_named_presets_window.clone();
        let selected_name = name.to_string();
        delete_named_presets_handle.spawn(async move {
            match store.delete_named_download_preset(selected_name.clone(), now()).await {
                Ok(saved) => {
                    if let Ok(mut current) = state.lock() {
                        *current = saved.clone();
                    }
                    let preset_names =
                        saved.iter().map(|preset| preset.name.clone()).collect::<Vec<_>>();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak_window.upgrade() {
                            let model = ModelRc::new(VecModel::from(
                                preset_names
                                    .into_iter()
                                    .map(SharedString::from)
                                    .collect::<Vec<_>>(),
                            ));
                            window.set_saved_download_preset_names(model);
                            window.set_saved_download_preset_selection(SharedString::default());
                        }
                    });
                    let _ = events.send(UiEvent::Status(format!(
                        "Removed saved download preset ‘{selected_name}’."
                    )));
                }
                Err(error) => {
                    error!(%error, "remove named download preset");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not remove this download preset: {error}"
                    )));
                }
            }
        });
    });

    let retry_settings_store = store.clone();
    let retry_settings_events = events_tx.clone();
    let retry_settings_wake = queue_wake.clone();
    let retry_settings_handle = handle.clone();
    let retry_settings_generation = Arc::new(AtomicU64::new(0));
    let retry_settings_write_lock = Arc::new(AsyncMutex::new(()));
    let retry_settings_window = window.as_weak();
    window.on_auto_retry_attempts_requested(move |value| {
        let count = if value.as_str() == "Off" { Some(0) } else { value.parse::<usize>().ok() };
        let Some(count) = count.filter(|count| *count <= MAX_AUTO_RETRY_ATTEMPTS) else {
            return;
        };
        let store = retry_settings_store.clone();
        let events = retry_settings_events.clone();
        let queue_wake = retry_settings_wake.clone();
        let generation_state = retry_settings_generation.clone();
        let generation = generation_state.fetch_add(1, Ordering::AcqRel) + 1;
        let write_lock = retry_settings_write_lock.clone();
        let weak_window = retry_settings_window.clone();
        retry_settings_handle.spawn(async move {
            let _write_guard = write_lock.lock().await;
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            let previous_count =
                store.load_auto_retry_attempts().await.unwrap_or(DEFAULT_AUTO_RETRY_ATTEMPTS);
            if generation_state.load(Ordering::Acquire) != generation {
                return;
            }
            match store.set_auto_retry_attempts(count, now()).await {
                Ok(canceled_waits) => {
                    queue_wake.notify_one();
                    let setting_label =
                        if count == 0 { "off".to_owned() } else { count.to_string() };
                    let _ = events.send(UiEvent::Status(format!(
                        "Automatic transient-error retries set to {setting_label}; canceled {canceled_waits} scheduled retry(s)."
                    )));
                }
                Err(error) => {
                    error!(%error, "save automatic retry setting");
                    if generation_state.load(Ordering::Acquire) == generation {
                        let previous_value = if previous_count == 0 {
                            "Off".to_owned()
                        } else {
                            previous_count.to_string()
                        };
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak_window.upgrade() {
                                window.set_auto_retry_attempts(previous_value.into());
                            }
                        });
                    }
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not save the automatic retry limit: {error}"
                    )));
                }
            }
        });
    });

    let pause_store = store.clone();
    let pause_events = events_tx.clone();
    let pause_handle = handle.clone();
    let pause_active_jobs = active_jobs.clone();
    let pause_handle_operation_gate = operation_gate.clone();
    window.on_pause_download_requested(move |id| {
        let Some(operation) = admit_operation(&pause_handle_operation_gate, &pause_events) else {
            return;
        };
        let id = id.to_string();
        let store = pause_store.clone();
        let events = pause_events.clone();
        let active_jobs = pause_active_jobs.clone();
        pause_handle.spawn(async move {
            let _operation = operation;
            match store.pause_queued_download(&id, now()).await {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status("Paused the queued item.".to_owned()));
                }
                Ok(false) => {
                    let control = active_jobs.lock().ok().and_then(|jobs| jobs.get(&id).cloned());
                    let Some(control) = control else {
                        let _ = events.send(UiEvent::Refresh);
                        let _ = events.send(UiEvent::Status(
                            "This item is no longer queued or active.".to_owned(),
                        ));
                        return;
                    };
                    match store.request_active_pause(&id, now()).await {
                        Ok(true) => {
                            control.send_replace(JobSignal::Pause);
                            let _ = events.send(UiEvent::Refresh);
                            let _ = events.send(UiEvent::Status(
                                "Pausing the active item and keeping partial files.".to_owned(),
                            ));
                        }
                        Ok(false) => {
                            let _ = events.send(UiEvent::Refresh);
                            let _ = events.send(UiEvent::Status(
                                "This item has already stopped or is being changed.".to_owned(),
                            ));
                        }
                        Err(error) => {
                            error!(%error, job_id = %id, "request active download pause");
                            let _ = events.send(UiEvent::Status(format!(
                                "Could not pause that download: {error}"
                            )));
                        }
                    }
                }
                Err(error) => {
                    error!(%error, job_id = %id, "pause queued download");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not pause that download: {error}")));
                }
            }
        });
    });

    let group_store = store.clone();
    let group_events = events_tx.clone();
    let group_wake = queue_wake.clone();
    let group_active_jobs = active_jobs.clone();
    let group_handle = handle.clone();
    let group_shutdown_started = shutdown_started.clone();
    let group_handle_operation_gate = operation_gate.clone();
    window.on_playlist_group_action_requested(move |group_id, action| {
        let Some(operation) = admit_operation(&group_handle_operation_gate, &group_events) else { return; };
        if group_shutdown_started.load(Ordering::Acquire) {
            let _ = group_events
                .send(UiEvent::Status("The application is shutting down.".to_owned()));
            return;
        }
        let group_id = group_id.to_string();
        let action = action.to_string();
        let store = group_store.clone();
        let events = group_events.clone();
        let active_jobs = group_active_jobs.clone();
        let queue_wake = group_wake.clone();
        group_handle.spawn(async move {
            let _operation = operation;
            match action.as_str() {
                "pause" => match pause_playlist_group(&store, &active_jobs, &group_id).await {
                    Ok((queued, active)) => {
                        let _ = events.send(UiEvent::Refresh);
                        let _ = events.send(UiEvent::Status(format!(
                            "Paused {queued} queued playlist items and requested pauses for {active} active items."
                        )));
                    }
                    Err(error) => {
                        error!(%error, playlist_group_id = %group_id, "pause playlist group");
                        let _ = events.send(UiEvent::Status(format!(
                            "Could not pause the playlist group: {error}"
                        )));
                    }
                },
                "resume" => match resume_playlist_group(&store, &group_id).await {
                    Ok(resumed) => {
                        let _ = events.send(UiEvent::Refresh);
                        let _ = events.send(UiEvent::Status(format!(
                            "Resumed {resumed} paused playlist items."
                        )));
                        if resumed > 0 {
                            queue_wake.notify_one();
                        }
                    }
                    Err(error) => {
                        error!(%error, playlist_group_id = %group_id, "resume playlist group");
                        let _ = events.send(UiEvent::Status(format!(
                            "Could not resume the playlist group: {error}"
                        )));
                    }
                },
                _ => {}
            }
        });
    });

    let folder_events = events_tx.clone();
    let folder_window = window.as_weak();
    let folder_handle = handle.clone();
    window.on_open_download_folder(move || {
        let Some(window) = folder_window.upgrade() else { return };
        let folder = PathBuf::from(window.get_download_directory().as_str());
        let events = folder_events.clone();
        folder_handle.spawn_blocking(move || {
            if let Err(error) = open_folder(&folder) {
                let _ = events
                    .send(UiEvent::Status(format!("Could not open download folder: {error}")));
            }
        });
    });

    let diagnostic_paths = dependencies.clone();
    let diagnostic_engine = engine.clone();
    let diagnostic_window = window.as_weak();
    let diagnostic_folder = paths.data_local.join("logs");
    let diagnostic_handle = handle.clone();
    window.on_diagnostics_requested(move || {
        let mut paths = diagnostic_paths.clone();
        paths.yt_dlp = diagnostic_engine.current_yt_dlp_path();
        let weak = diagnostic_window.clone();
        let folder = diagnostic_folder.clone();
        if let Some(window) = weak.upgrade() {
            window.set_diagnostics_report("Checking bundled tools...".into());
        }
        diagnostic_handle.spawn(async move {
            let readiness = paths.preflight().await;
            let report =
                tokio::task::spawn_blocking(move || diagnostics::report(&readiness, &folder)).await;
            let report =
                report.unwrap_or_else(|_| "Diagnostics could not be collected.".to_owned());
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.set_diagnostics_report(report.into());
                }
            });
        });
    });
    let diagnostic_export_events = events_tx.clone();
    let diagnostic_export_handle = handle.clone();
    let diagnostic_export_gate = operation_gate.clone();
    window.on_diagnostics_export_requested(move |report| {
        let Some(operation) = admit_operation(&diagnostic_export_gate, &diagnostic_export_events)
        else {
            return;
        };
        let events = diagnostic_export_events.clone();
        let report = report.to_string();
        diagnostic_export_handle.spawn(async move {
            let _operation = operation;
            let result = tokio::task::spawn_blocking(move || -> Result<Option<PathBuf>> {
                let Some(path) = pick_diagnostics_export_path()? else {
                    return Ok(None);
                };
                std::fs::write(&path, report).context("Write diagnostics report")?;
                Ok(Some(path))
            })
            .await;
            let message = match result {
                Ok(Ok(Some(path))) => format!("Diagnostics exported to {}.", path.display()),
                Ok(Ok(None)) => "Diagnostics export canceled.".to_owned(),
                Ok(Err(error)) => format!("Could not export diagnostics: {error}"),
                Err(error) => format!("Diagnostics export did not complete: {error}"),
            };
            let _ = events.send(UiEvent::Status(message));
        });
    });

    let log_folder = paths.data_local.join("logs");
    let log_events = events_tx.clone();
    let log_handle = handle.clone();
    window.on_open_application_logs(move || {
        let events = log_events.clone();
        let folder = log_folder.clone();
        log_handle.spawn_blocking(move || {
            let result = std::fs::create_dir_all(&folder)
                .with_context(|| format!("create application log folder {}", folder.display()))
                .and_then(|()| open_folder(&folder));
            match result {
                Ok(()) => {
                    let _ = events
                        .send(UiEvent::Status("Opened the application logs folder.".to_owned()));
                }
                Err(error) => {
                    error!(%error, log_folder = %folder.display(), "open application logs folder");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not open application logs: {error}")));
                }
            }
        });
    });

    let choose_store = store.clone();
    let choose_events = events_tx.clone();
    let choose_window = window.as_weak();
    let choose_handle = handle.clone();
    let choose_directory_generation = directory_generation.clone();
    let choose_directory_lock = directory_write_lock.clone();
    window.on_choose_download_directory_requested(move || {
        let store = choose_store.clone();
        let events = choose_events.clone();
        let weak_window = choose_window.clone();
        let handle = choose_handle.clone();
        let directory_generation = choose_directory_generation.clone();
        let directory_lock = choose_directory_lock.clone();
        let _ = events.send(UiEvent::Status("Choose an existing save folder…".to_owned()));
        handle.spawn(async move {
            let selected = match tokio::task::spawn_blocking(pick_download_directory).await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => {
                    let _ = events.send(UiEvent::Status("Folder selection canceled.".to_owned()));
                    return;
                }
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not open the folder picker: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "The folder picker did not complete: {error}"
                    )));
                    return;
                }
            };
            let selected =
                match tokio::task::spawn_blocking(move || validate_download_directory(&selected))
                    .await
                {
                    Ok(Ok(path)) => path,
                    Ok(Err(error)) => {
                        let _ = events
                            .send(UiEvent::Status(format!("Choose an accessible folder: {error}")));
                        return;
                    }
                    Err(error) => {
                        let _ = events.send(UiEvent::Status(format!(
                            "Could not validate the selected folder: {error}"
                        )));
                        return;
                    }
                };
            let directory = selected.to_string_lossy().into_owned();
            let generation = directory_generation.fetch_add(1, Ordering::AcqRel) + 1;
            let _directory_guard = directory_lock.lock().await;
            if directory_generation.load(Ordering::Acquire) != generation {
                return;
            }
            if let Err(error) = store.set_default_download_directory(directory.clone(), now()).await
            {
                let _ = events
                    .send(UiEvent::Status(format!("Could not save the default folder: {error}")));
                return;
            }
            let weak = weak_window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if directory_generation.load(Ordering::Acquire) == generation
                    && let Some(window) = weak.upgrade()
                {
                    window.set_download_directory(directory.into());
                }
            });
            let _ = events.send(UiEvent::Status(
                "Default save folder updated. Existing queue items keep their saved folder."
                    .to_owned(),
            ));
        });
    });

    let clear_store = store.clone();
    let clear_events = events_tx.clone();
    let clear_handle = handle.clone();
    window.on_clear_completed_requested(move || {
        let store = clear_store.clone();
        let events = clear_events.clone();
        clear_handle.spawn(async move {
            match store.clear_completed_downloads().await {
                Ok(0) => {
                    let _ = events.send(UiEvent::Status("There are no completed downloads to clear.".to_owned()));
                }
                Ok(count) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(format!(
                        "Removed {count} completed items from history. Downloaded files were left in place."
                    )));
                }
                Err(error) => {
                    error!(%error, "clear completed download history");
                    let _ = events.send(UiEvent::Status(format!("Could not clear completed history: {error}")));
                }
            }
        });
    });

    let main_pause_store = store.clone();
    let main_pause_active_jobs = active_jobs.clone();
    let main_pause_events = events_tx.clone();
    let main_pause_handle = handle.clone();
    let main_pause_shutdown = shutdown_started.clone();
    let main_pause_handle_operation_gate = operation_gate.clone();
    window.on_pause_all_requested(move || {
        let Some(operation) = admit_operation(&main_pause_handle_operation_gate, &main_pause_events) else { return; };
        if main_pause_shutdown.load(Ordering::Acquire) {
            return;
        }
        let store = main_pause_store.clone();
        let active_jobs = main_pause_active_jobs.clone();
        let events = main_pause_events.clone();
        main_pause_handle.spawn(async move {
            let _operation = operation;
            match pause_all_downloads(&store, &active_jobs, true).await {
                Ok((pending, active)) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(format!(
                        "Paused {pending} queued item(s) and requested a safe pause for {active} active item(s)."
                    )));
                }
                Err(error) => {
                    error!(%error, "pause all downloads from queue");
                    let _ = events.send(UiEvent::Status(format!("Could not pause all downloads: {error}")));
                }
            }
        });
    });

    let main_resume_store = store.clone();
    let main_resume_events = events_tx.clone();
    let main_resume_wake = queue_wake.clone();
    let main_resume_handle = handle.clone();
    let main_resume_shutdown = shutdown_started.clone();
    let main_resume_handle_operation_gate = operation_gate.clone();
    window.on_resume_all_requested(move || {
        let Some(operation) =
            admit_operation(&main_resume_handle_operation_gate, &main_resume_events)
        else {
            return;
        };
        if main_resume_shutdown.load(Ordering::Acquire) {
            return;
        }
        let store = main_resume_store.clone();
        let events = main_resume_events.clone();
        let queue_wake = main_resume_wake.clone();
        main_resume_handle.spawn(async move {
            let _operation = operation;
            match resume_all_downloads(store).await {
                Ok(count) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ =
                        events.send(UiEvent::Status(format!("Resumed {count} paused item(s).")));
                    if count > 0 {
                        queue_wake.notify_one();
                    }
                }
                Err(error) => {
                    error!(%error, "resume all downloads from queue");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not resume downloads: {error}")));
                }
            }
        });
    });

    let main_cancel_store = store.clone();
    let main_cancel_active_jobs = active_jobs.clone();
    let main_cancel_events = events_tx.clone();
    let main_cancel_handle = handle.clone();
    let main_cancel_shutdown = shutdown_started.clone();
    let main_cancel_handle_operation_gate = operation_gate.clone();
    window.on_cancel_all_requested(move || {
        let Some(operation) = admit_operation(&main_cancel_handle_operation_gate, &main_cancel_events) else { return; };
        if main_cancel_shutdown.load(Ordering::Acquire) {
            return;
        }
        let store = main_cancel_store.clone();
        let active_jobs = main_cancel_active_jobs.clone();
        let events = main_cancel_events.clone();
        main_cancel_handle.spawn(async move {
            let _operation = operation;
            match cancel_all_downloads(&store, &active_jobs).await {
                Ok((queued, active)) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(format!(
                        "Canceled {queued} queued or paused item(s) and requested cancellation for {active} active item(s). Partial files were kept."
                    )));
                }
                Err(error) => {
                    error!(%error, "cancel all downloads");
                    let _ = events.send(UiEvent::Status(format!("Could not cancel all downloads: {error}")));
                }
            }
        });
    });

    let retry_all_store = store.clone();
    let retry_all_events = events_tx.clone();
    let retry_all_wake = queue_wake.clone();
    let retry_all_handle = handle.clone();
    let retry_all_shutdown = shutdown_started.clone();
    let retry_all_handle_operation_gate = operation_gate.clone();
    window.on_retry_all_failed_requested(move || {
        let Some(operation) = admit_operation(&retry_all_handle_operation_gate, &retry_all_events)
        else {
            return;
        };
        if retry_all_shutdown.load(Ordering::Acquire) {
            return;
        }
        let store = retry_all_store.clone();
        let events = retry_all_events.clone();
        let queue_wake = retry_all_wake.clone();
        retry_all_handle.spawn(async move {
            let _operation = operation;
            match retry_all_failed_downloads(&store).await {
                Ok(count) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(format!(
                        "Queued {count} failed or interrupted item(s) for retry."
                    )));
                    if count > 0 {
                        queue_wake.notify_one();
                    }
                }
                Err(error) => {
                    error!(%error, "retry all failed downloads");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not retry failed downloads: {error}"
                    )));
                }
            }
        });
    });

    backup::wire(
        &window,
        store.clone(),
        paths.data_local.join("restore"),
        paths.data_local.clone(),
        handle.clone(),
        events_tx.clone(),
        operation_gate.clone(),
    );

    let export_store = store.clone();
    let export_events = events_tx.clone();
    let export_handle = handle.clone();
    let export_gate = operation_gate.clone();
    window.on_export_history_requested(move || {
        let Some(operation) = admit_operation(&export_gate, &export_events) else { return };
        let store = export_store.clone();
        let events = export_events.clone();
        let _ = events.send(UiEvent::Status("Choose a CSV file for download history…".to_owned()));
        export_handle.spawn(async move {
            let _operation = operation;
            let path = match tokio::task::spawn_blocking(pick_history_export_path).await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => {
                    let _ = events.send(UiEvent::Status("History export canceled.".to_owned()));
                    return;
                }
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not open the CSV save dialog: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "The CSV save dialog did not complete: {error}"
                    )));
                    return;
                }
            };
            let records = match store.list_downloads().await {
                Ok(records) => records,
                Err(error) => {
                    error!(%error, "load history for CSV export");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not load download history: {error}")));
                    return;
                }
            };
            let count = records.len();
            let csv = download_history_csv(&records);
            let write = tokio::task::spawn_blocking(move || {
                std::fs::write(&path, csv)
                    .with_context(|| format!("write download history to {}", path.display()))?;
                Ok::<_, anyhow::Error>(path)
            })
            .await;
            match write {
                Ok(Ok(path)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Exported {count} history {} to {}.",
                        if count == 1 { "entry" } else { "entries" },
                        path.display()
                    )));
                }
                Ok(Err(error)) => {
                    error!(%error, "write download history CSV");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not write the history CSV: {error}")));
                }
                Err(error) => {
                    error!(%error, "join download history CSV writer");
                    let _ = events.send(UiEvent::Status(format!(
                        "The history CSV writer did not complete: {error}"
                    )));
                }
            }
        });
    });

    let remove_store = store.clone();
    let remove_events = events_tx.clone();
    let remove_handle = handle.clone();
    window.on_remove_download_requested(move |id| {
        let id = id.to_string();
        let store = remove_store.clone();
        let events = remove_events.clone();
        remove_handle.spawn(async move {
            match store.remove_download(&id).await {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(
                        "Removed the history entry. Any downloaded file was left in place."
                            .to_owned(),
                    ));
                }
                Ok(false) => {
                    let _ = events.send(UiEvent::Status(
                        "Only finished or stopped downloads can be removed from the queue."
                            .to_owned(),
                    ));
                }
                Err(error) => {
                    error!(%error, job_id = %id, "remove download history entry");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not remove that history entry: {error}"
                    )));
                }
            }
        });
    });

    let cancel_store = store.clone();
    let cancel_events = events_tx.clone();
    let cancel_handle = handle.clone();
    let cancel_active_jobs = active_jobs.clone();
    let cancel_handle_operation_gate = operation_gate.clone();
    window.on_cancel_download_requested(move |id| {
        let Some(operation) = admit_operation(&cancel_handle_operation_gate, &cancel_events) else {
            return;
        };
        let id = id.to_string();
        let store = cancel_store.clone();
        let events = cancel_events.clone();
        let active_jobs = cancel_active_jobs.clone();
        cancel_handle.spawn(async move {
            let _operation = operation;
            match store.cancel_queued_download(&id, now()).await {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(
                        "Canceled the queued item before it started.".to_owned(),
                    ));
                }
                Ok(false) => {
                    let cancel_sender =
                        active_jobs.lock().ok().and_then(|jobs| jobs.get(&id).cloned());
                    let Some(cancel_sender) = cancel_sender else {
                        let _ = events.send(UiEvent::Refresh);
                        let _ = events.send(UiEvent::Status(
                            "This item has already started or is no longer queued.".to_owned(),
                        ));
                        return;
                    };
                    match store.request_active_cancel(&id, now()).await {
                        Ok(true) => {
                            cancel_sender.send_replace(JobSignal::Cancel);
                            let _ = events.send(UiEvent::Refresh);
                            let _ = events.send(UiEvent::Status(
                                "Stopping the active download; partial files will be kept."
                                    .to_owned(),
                            ));
                        }
                        Ok(false) => {
                            let _ = events.send(UiEvent::Refresh);
                            let _ = events.send(UiEvent::Status(
                                "This item has already finished or is being stopped.".to_owned(),
                            ));
                        }
                        Err(error) => {
                            error!(%error, job_id = %id, "request active download cancellation");
                            let _ = events.send(UiEvent::Status(format!(
                                "Could not stop that active download: {error}"
                            )));
                        }
                    }
                }
                Err(error) => {
                    error!(%error, job_id = %id, "request download cancellation");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not cancel that download: {error}")));
                }
            }
        });
    });

    let output_events = events_tx.clone();
    let output_handle = handle.clone();
    window.on_open_output_requested(move |output_path| {
        let path = PathBuf::from(output_path.as_str());
        let events = output_events.clone();
        output_handle.spawn_blocking(move || {
            if let Err(error) = open_file(&path) {
                let _ = events
                    .send(UiEvent::Status(format!("Could not open downloaded file: {error}")));
            }
        });
    });

    let reveal_events = events_tx.clone();
    let reveal_handle = handle.clone();
    window.on_reveal_output_requested(move |output_path| {
        let path = PathBuf::from(output_path.as_str());
        let events = reveal_events.clone();
        reveal_handle.spawn_blocking(move || {
            if let Err(error) = reveal_file(&path) {
                let _ = events.send(UiEvent::Status(format!(
                    "Could not show the downloaded file in its folder: {error}"
                )));
            }
        });
    });

    let convert_cancel = Arc::new(Mutex::new(None::<watch::Sender<bool>>));
    let cancel_convert = convert_cancel.clone();
    window.on_library_convert_cancel_requested(move || {
        if let Ok(current) = cancel_convert.lock()
            && let Some(sender) = current.as_ref()
        {
            let _ = sender.send(true);
        }
    });
    let convert_store = store.clone();
    let convert_ffmpeg = dependencies.ffmpeg.clone();
    let convert_window = window.as_weak();
    let convert_handle = handle.clone();
    let convert_shutdown = shutdown_started.clone();
    let convert_gate = operation_gate.clone();
    let convert_events = events_tx.clone();
    window.on_library_convert_requested(move |id, label| {
        let Some(operation) = admit_operation(&convert_gate, &convert_events) else {
            if let Some(window) = convert_window.upgrade() {
                window.set_convert_busy(false);
            }
            return;
        };
        let id = id.to_string();
        let format = local_convert::Format::from_label(&label);
        if format.is_none() || convert_shutdown.load(Ordering::Acquire) {
            if let Some(window) = convert_window.upgrade() {
                window.set_convert_busy(false);
                window.set_convert_status(
                    "Choose a supported format while the app is running.".into(),
                );
            }
            return;
        }
        let format = format.unwrap();
        let (sender, receiver) = watch::channel(false);
        if let Ok(mut current) = convert_cancel.lock() {
            *current = Some(sender.clone());
        } else {
            if let Some(window) = convert_window.upgrade() {
                window.set_convert_busy(false);
                window.set_convert_status("Could not start conversion.".into());
            }
            return;
        }
        let store = convert_store.clone();
        let ffmpeg = convert_ffmpeg.clone();
        let weak_window = convert_window.clone();
        let cancel_state = convert_cancel.clone();
        let shutdown = convert_shutdown.clone();
        convert_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let record = store
                    .list_downloads()
                    .await?
                    .into_iter()
                    .find(|record| record.id == id && record.status == "Completed")
                    .context("This completed library item no longer exists.")?;
                anyhow::ensure!(
                    matches!(
                        record.download_mode,
                        DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
                    ),
                    "Only audio and video files can be converted."
                );
                let input =
                    PathBuf::from(record.output_path.context("This item has no local file.")?);
                let dialog_input = input.clone();
                let output = tokio::task::spawn_blocking(move || {
                    local_convert::pick_output(&dialog_input, format)
                })
                .await
                .context("Join conversion save dialog")??;
                let Some(output) = output else { return Ok(None) };
                anyhow::ensure!(!shutdown.load(Ordering::Acquire), "Conversion canceled.");
                let conversion = local_convert::convert(&ffmpeg, &input, &output, format, receiver);
                tokio::pin!(conversion);
                loop {
                    tokio::select! {
                        result = &mut conversion => { result?; break; }
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {
                            if shutdown.load(Ordering::Acquire) { let _ = sender.send(true); }
                        }
                    }
                }
                Ok::<_, anyhow::Error>(Some(output.clone()))
            }
            .await;
            if let Ok(mut current) = cancel_state.lock() {
                *current = None;
            }
            let status = match result {
                Ok(Some(output)) => format!("Converted copy saved to {}.", output.display()),
                Ok(None) => "Conversion canceled.".to_owned(),
                Err(error) => format!("Could not convert media: {error}"),
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade()
                    && window.get_convert_id().as_str() == id
                {
                    window.set_convert_status(status.into());
                    window.set_convert_busy(false);
                }
            });
        });
    });

    let inspector_store = store.clone();
    let inspector_window = window.as_weak();
    let inspector_handle = handle.clone();
    window.on_inspect_temporary_files_requested(move || {
        let Some(window) = inspector_window.upgrade() else { return };
        let folder = PathBuf::from(window.get_download_directory().as_str());
        let store = inspector_store.clone();
        let weak_window = inspector_window.clone();
        inspector_handle.spawn(async move {
            let result = async {
                let records = store.list_downloads().await?;
                temp_inspector::inspect_async(folder, records).await
            }
            .await;
            let report =
                result.unwrap_or_else(|error| format!("Could not inspect partial files: {error}"));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade() {
                    window.set_inspector_report(report.into());
                    window.set_inspector_busy(false);
                }
            });
        });
    });

    let trim_cancel = Arc::new(Mutex::new(None::<watch::Sender<bool>>));
    let cancel_trim = trim_cancel.clone();
    window.on_library_trim_cancel_requested(move || {
        if let Ok(current) = cancel_trim.lock()
            && let Some(sender) = current.as_ref()
        {
            let _ = sender.send(true);
        }
    });
    let trim_store = store.clone();
    let trim_ffmpeg = dependencies.ffmpeg.clone();
    let trim_window = window.as_weak();
    let trim_handle = handle.clone();
    let trim_shutdown = shutdown_started.clone();
    let trim_gate = operation_gate.clone();
    let trim_events = events_tx.clone();
    window.on_library_trim_requested(move |id, start, end| {
        let Some(operation) = admit_operation(&trim_gate, &trim_events) else {
            if let Some(window) = trim_window.upgrade() {
                window.set_trim_busy(false);
            }
            return;
        };
        let id = id.to_string();
        let parse_seconds = |value: &str| value.trim().parse::<f64>().ok();
        let range = parse_seconds(&start)
            .zip(parse_seconds(&end))
            .filter(|(start, end)| validate_time_range(Some(*start), Some(*end)).is_ok());
        let Some((start, end)) = range else {
            if let Some(window) = trim_window.upgrade() {
                window.set_trim_busy(false);
                window.set_trim_status(
                    "Enter valid start and end seconds, with end after start.".into(),
                );
            }
            return;
        };
        if trim_shutdown.load(Ordering::Acquire) {
            if let Some(window) = trim_window.upgrade() {
                window.set_trim_busy(false);
                window.set_trim_status("The application is shutting down.".into());
            }
            return;
        }
        let (cancel_sender, cancel_receiver) = watch::channel(false);
        if let Ok(mut current) = trim_cancel.lock() {
            *current = Some(cancel_sender.clone());
        } else {
            if let Some(window) = trim_window.upgrade() {
                window.set_trim_busy(false);
                window.set_trim_status("Could not start trimming.".into());
            }
            return;
        }
        let store = trim_store.clone();
        let ffmpeg = trim_ffmpeg.clone();
        let weak_window = trim_window.clone();
        let cancel_state = trim_cancel.clone();
        let shutdown = trim_shutdown.clone();
        trim_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let record = store
                    .list_downloads()
                    .await?
                    .into_iter()
                    .find(|record| record.id == id && record.status == "Completed")
                    .context("This completed library item no longer exists.")?;
                anyhow::ensure!(
                    matches!(
                        record.download_mode,
                        DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
                    ),
                    "Only audio and video files can be trimmed."
                );
                let input =
                    PathBuf::from(record.output_path.context("This item has no local file.")?);
                let dialog_input = input.clone();
                let output =
                    tokio::task::spawn_blocking(move || local_trim::pick_output(&dialog_input))
                        .await
                        .context("Join trim save dialog")??;
                let Some(output) = output else { return Ok(None) };
                anyhow::ensure!(!shutdown.load(Ordering::Acquire), "Trim canceled.");
                let trim = local_trim::trim(&ffmpeg, &input, &output, start, end, cancel_receiver);
                tokio::pin!(trim);
                loop {
                    tokio::select! {
                        result = &mut trim => { result?; break; }
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {
                            if shutdown.load(Ordering::Acquire) {
                                let _ = cancel_sender.send(true);
                            }
                        }
                    }
                }
                Ok::<_, anyhow::Error>(Some(output.clone()))
            }
            .await;
            if let Ok(mut current) = cancel_state.lock() {
                *current = None;
            }
            let status = match result {
                Ok(Some(output)) => format!(
                    "Trimmed copy saved to {}. Refresh the folder to view it.",
                    output.display()
                ),
                Ok(None) => "Trim canceled.".to_owned(),
                Err(error) => format!("Could not trim media: {error}"),
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade()
                    && window.get_trim_id().as_str() == id
                {
                    window.set_trim_status(status.into());
                    window.set_trim_busy(false);
                }
            });
        });
    });

    local_metadata::register(
        &window,
        store.clone(),
        dependencies.clone(),
        handle.clone(),
        events_tx.clone(),
        operation_gate.clone(),
    );

    let verification_store = store.clone();
    let verification_ffprobe = dependencies.ffprobe.clone();
    let verification_window = window.as_weak();
    let verification_handle = handle.clone();
    let verification_gate = operation_gate.clone();
    let verification_events = events_tx.clone();
    window.on_library_verify_requested(move |id| {
        let Some(operation) = admit_operation(&verification_gate, &verification_events) else {
            if let Some(window) = verification_window.upgrade() {
                window.set_verification_busy(false);
            }
            return;
        };
        let id = id.to_string();
        let store = verification_store.clone();
        let ffprobe = verification_ffprobe.clone();
        let weak_window = verification_window.clone();
        verification_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let record = store
                    .list_downloads()
                    .await?
                    .into_iter()
                    .find(|record| record.id == id)
                    .context("This library item no longer exists.")?;
                let path = record
                    .output_path
                    .as_deref()
                    .context("This library item has no local file.")?;
                let report =
                    media_tools::verify(Path::new(path), &ffprobe, record.download_mode).await?;
                Ok::<_, anyhow::Error>(report.summary())
            }
            .await;
            let report = result.unwrap_or_else(|error| format!("Verification failed: {error}"));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade()
                    && window.get_verification_id().as_str() == id
                {
                    window.set_verification_report(report.into());
                    window.set_verification_busy(false);
                }
            });
        });
    });

    let transcript_preview_root = paths.data_local.join("cache").join("transcript-previews");
    let startup_preview_root = transcript_preview_root.clone();
    handle.spawn(async move {
        let _ = tokio::task::spawn_blocking(move || {
            transcript::clean_preview_cache(&startup_preview_root)
        })
        .await;
    });
    let preview_store = store.clone();
    let preview_window = window.as_weak();
    let preview_events = events_tx.clone();
    let preview_handle = handle.clone();
    let preview_ffmpeg = dependencies.ffmpeg.clone();
    let preview_gate = operation_gate.clone();
    window.on_transcript_preview_requested(move |id, timestamp| {
        let Some(operation) = admit_operation(&preview_gate, &preview_events) else {
            if let Some(window) = preview_window.upgrade() {
                window.set_transcript_busy(false);
            }
            return;
        };
        let id = id.to_string();
        let timestamp = timestamp.to_string();
        let store = preview_store.clone();
        let weak = preview_window.clone();
        let events = preview_events.clone();
        let ffmpeg = preview_ffmpeg.clone();
        let root = transcript_preview_root.clone();
        if let Some(window) = weak.upgrade() {
            window.set_transcript_busy(true);
        }
        preview_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let record = store
                    .list_downloads()
                    .await?
                    .into_iter()
                    .find(|record| record.id == id)
                    .context("This library item no longer exists.")?;
                let clip = transcript::preview_clip(&ffmpeg, &record, &timestamp, &root).await?;
                tokio::task::spawn_blocking(move || open_file(&clip))
                    .await
                    .context("Join media player launch")??;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let text = match result {
                Ok(()) => "Opened a 15-second local caption preview in the default media player."
                    .to_owned(),
                Err(error) => {
                    error!(%error, "open transcript preview");
                    format!("Could not open local preview: {error:#}")
                }
            };
            let _ = events.send(UiEvent::Status(text));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade()
                    && window.get_transcript_id().as_str() == id
                {
                    window.set_transcript_busy(false);
                }
            });
        });
    });

    let transcript_store = store.clone();
    let transcript_window = window.as_weak();
    let transcript_handle = handle.clone();
    let transcript_events = events_tx.clone();
    let transcript_gate = operation_gate.clone();
    let show_transcript = move |id: String, query: String| {
        let Some(operation) = admit_operation(&transcript_gate, &transcript_events) else {
            if let Some(window) = transcript_window.upgrade() {
                window.set_transcript_busy(false);
            }
            return;
        };
        let store = transcript_store.clone();
        let weak_window = transcript_window.clone();
        let events = transcript_events.clone();
        transcript_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let record = store
                    .list_downloads()
                    .await?
                    .into_iter()
                    .find(|record| record.id == id)
                    .context("This library item no longer exists.")?;
                let preview = tokio::task::spawn_blocking(move || {
                    transcript::load_transcript(&record)
                        .map(|transcript| transcript.preview(&query))
                })
                .await
                .context("Join transcript reader")??;
                Ok::<_, anyhow::Error>(preview)
            }
            .await;
            let preview = match result {
                Ok(preview) => preview,
                Err(error) => {
                    let _ =
                        events.send(UiEvent::Status(format!("Could not read transcript: {error}")));
                    format!("Could not read transcript: {error}")
                }
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade()
                    && window.get_transcript_id().as_str() == id
                {
                    window.set_transcript_preview(preview.into());
                    window.set_transcript_busy(false);
                }
            });
        });
    };
    let show_transcript = Arc::new(show_transcript);
    let open_transcript = show_transcript.clone();
    window.on_transcript_open_requested(move |id| open_transcript(id.to_string(), String::new()));
    let search_transcript = show_transcript.clone();
    let search_transcript_window = window.as_weak();
    window.on_transcript_search_requested(move |query| {
        if let Some(window) = search_transcript_window.upgrade() {
            let id = window.get_transcript_id().to_string();
            if !id.is_empty() {
                window.set_transcript_busy(true);
                search_transcript(id, query.to_string());
            }
        }
    });
    let export_transcript_store = store.clone();
    let export_transcript_window = window.as_weak();
    let export_transcript_events = events_tx.clone();
    let export_transcript_handle = handle.clone();
    let export_transcript_gate = operation_gate.clone();
    window.on_transcript_export_requested(move |id, timestamps| {
        let Some(operation) = admit_operation(&export_transcript_gate, &export_transcript_events)
        else {
            if let Some(window) = export_transcript_window.upgrade() {
                window.set_transcript_busy(false);
            }
            return;
        };
        let id = id.to_string();
        let store = export_transcript_store.clone();
        let weak_window = export_transcript_window.clone();
        let events = export_transcript_events.clone();
        if let Some(window) = weak_window.upgrade() {
            window.set_transcript_busy(true);
        }
        export_transcript_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let record = store
                    .list_downloads()
                    .await?
                    .into_iter()
                    .find(|record| record.id == id)
                    .context("This library item no longer exists.")?;
                tokio::task::spawn_blocking(move || {
                    let transcript = transcript::load_transcript(&record)?;
                    let Some(path) = transcript::pick_export_path()? else {
                        return Ok(None);
                    };
                    anyhow::ensure!(
                        path.extension()
                            .and_then(|extension| extension.to_str())
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("txt")),
                        "Choose a .txt file for the transcript."
                    );
                    if let Ok(destination) = std::fs::canonicalize(&path) {
                        anyhow::ensure!(
                            std::fs::canonicalize(&transcript.source_path).ok().as_ref()
                                != Some(&destination)
                                && record
                                    .output_path
                                    .as_deref()
                                    .and_then(|output| std::fs::canonicalize(output).ok())
                                    .as_ref()
                                    != Some(&destination),
                            "The transcript cannot overwrite its source or media file."
                        );
                    }
                    std::fs::write(&path, transcript.render(timestamps))
                        .with_context(|| format!("Write transcript to {}", path.display()))?;
                    Ok::<_, anyhow::Error>(Some(path))
                })
                .await
                .context("Join transcript export")?
            }
            .await;
            let message = match result {
                Ok(Some(path)) => format!("Transcript exported to {}.", path.display()),
                Ok(None) => "Transcript export canceled.".to_owned(),
                Err(error) => format!("Could not export transcript: {error}"),
            };
            let _ = events.send(UiEvent::Status(message));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_window.upgrade()
                    && window.get_transcript_id().as_str() == id
                {
                    window.set_transcript_busy(false);
                }
            });
        });
    });

    let annotations_store = store.clone();
    let annotations_events = events_tx.clone();
    let annotations_handle = handle.clone();
    let annotations_window = window.as_weak();
    window.on_library_annotations_save_requested(move |id, notes, tags| {
        if annotations_window.upgrade().is_none_or(|window| !window.get_annotation_saving()) {
            return;
        }
        let id = id.to_string();
        let store = annotations_store.clone();
        let events = annotations_events.clone();
        let weak = annotations_window.clone();
        annotations_handle.spawn(async move {
            let result =
                store.update_download_annotations(&id, notes.to_string(), tags.to_string()).await;
            let saved = matches!(result, Ok(true));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.set_annotation_saving(false);
                    if saved && window.get_annotation_id().as_str() == id {
                        window.set_annotation_id(SharedString::default());
                    }
                }
            });
            match result {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status("Notes and tags saved.".to_owned()));
                }
                Ok(false) => {
                    let _ =
                        events.send(UiEvent::Status("This download no longer exists.".to_owned()));
                }
                Err(error) => {
                    error!(%error, "save download notes and tags");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not save notes and tags: {error}")));
                }
            }
        });
    });

    let locate_store = store.clone();
    let locate_events = events_tx.clone();
    let locate_handle = handle.clone();
    window.on_locate_library_file_requested(move |id| {
        let id = id.to_string();
        let store = locate_store.clone();
        let events = locate_events.clone();
        let handle = locate_handle.clone();
        let _ =
            events.send(UiEvent::Status("Choose the moved download file to relink it.".to_owned()));
        handle.spawn(async move {
            let selected = match tokio::task::spawn_blocking(pick_library_media_file).await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => {
                    let _ = events.send(UiEvent::Status("Library relink canceled.".to_owned()));
                    return;
                }
                Ok(Err(error)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not open the media file picker: {error}"
                    )));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "The media file picker did not complete: {error}"
                    )));
                    return;
                }
            };
            if !has_supported_media_extension(&selected) {
                let _ = events.send(UiEvent::Status(
                    "Choose a supported audio, video, subtitle, metadata, or image file."
                        .to_owned(),
                ));
                return;
            }
            let canonical = match tokio::task::spawn_blocking(move || {
                validate_output_file(&selected)?;
                std::fs::canonicalize(&selected)
                    .with_context(|| format!("resolve moved media file {}", selected.display()))
            })
            .await
            {
                Ok(Ok(path)) => path,
                Ok(Err(error)) => {
                    let _ = events
                        .send(UiEvent::Status(format!("Choose an existing media file: {error}")));
                    return;
                }
                Err(error) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not validate the selected media file: {error}"
                    )));
                    return;
                }
            };
            match store
                .update_completed_output_path(&id, canonical.to_string_lossy().into_owned())
                .await
            {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(
                        "Updated the library path. The selected file was left in place.".to_owned(),
                    ));
                }
                Ok(false) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(
                        "This item is no longer a completed download.".to_owned(),
                    ));
                }
                Err(error) => {
                    error!(%error, job_id = %id, "relink moved library file");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not relink the media file: {error}")));
                }
            }
        });
    });

    clipboard_popup::configure_clipboard_popup(
        &popup,
        clipboard_popup::ClipboardPopupContext {
            main_window: window.as_weak(),
            popup_window: popup.as_weak(),
            popup_generation: clipboard_popup_generation.clone(),
            shutdown_started: shutdown_started.clone(),
        },
    );

    let startup_store = store.clone();
    let startup_handle = handle.clone();
    let startup_events = events_tx.clone();
    let startup_window = window.as_weak();
    let startup_write_lock = Arc::new(AsyncMutex::new(()));
    window.on_startup_save_requested(move |enabled, label| {
        let Some(mode) = crate::startup::StartupPresentation::from_label(&label) else {
            let _ =
                startup_events.send(UiEvent::Status("Invalid startup presentation.".to_owned()));
            return;
        };
        if let Some(window) = startup_window.upgrade() {
            window.set_windows_startup_supported(false);
        }
        let store = startup_store.clone();
        let events = startup_events.clone();
        let window = startup_window.clone();
        let write_lock = startup_write_lock.clone();
        startup_handle.spawn(async move {
            let _guard = write_lock.lock().await;
            let result = async {
                tokio::task::spawn_blocking(move || crate::startup::set_enabled(enabled))
                    .await
                    .context("join Windows startup registration")??;
                store.set_startup_presentation(mode, now()).await
            }
            .await;
            let actual_enabled = tokio::task::spawn_blocking(crate::startup::enabled)
                .await
                .ok()
                .and_then(Result::ok);
            let message = match result {
                Ok(()) => "Windows startup settings saved.".to_owned(),
                Err(error) => {
                    error!(%error, "save Windows startup settings");
                    format!("Could not save all Windows startup settings: {error}")
                }
            };
            let _ = events.send(UiEvent::Status(message));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window.upgrade() {
                    window.set_windows_startup_supported(cfg!(windows));
                    if let Some(enabled) = actual_enabled {
                        window.set_windows_startup_enabled(enabled);
                    }
                }
            });
        });
    });

    tray::configure_tray(
        &window,
        &tray,
        tray::TrayContext {
            operation_gate: operation_gate.clone(),
            store: store.clone(),
            handle: handle.clone(),
            events: events_tx.clone(),
            active_jobs: active_jobs.clone(),
            subscription_check_active: playlist_subscription_check_active.clone(),
            dispatch_gate: update_dispatch_gate.clone(),
            queue_wake: queue_wake.clone(),
            preferences: tray_preferences_state.clone(),
            shutdown_started,
            shutdown_committed,
        },
    );

    info!(product = env!("YT_SAVE_PRODUCT_NAME"), "application started");
    use crate::startup::StartupPresentation;
    let presentation = if crate::startup::is_startup_launch() {
        startup_presentation
    } else {
        StartupPresentation::Normal
    };
    if presentation != StartupPresentation::Normal {
        window.window().set_minimized(true);
    }
    window.show().context("show main window")?;
    if presentation == StartupPresentation::Tray && crate::startup::shell_available() {
        let weak = window.as_weak();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade()
                && let Err(error) = window.hide()
            {
                warn!(%error, "hide startup window to tray");
            }
        });
    }
    // Start listening after the startup hide is queued, so an early activation
    // always restores the window after that hide.
    #[cfg(windows)]
    let activation_listener = {
        let weak = window.as_weak();
        instance_guard.listen(move || {
            let weak = weak.clone();
            if let Err(error) = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.window().set_minimized(false);
                    if let Err(error) = window.show() {
                        warn!(%error, "restore window for instance activation");
                    }
                }
            }) {
                warn!(%error, "schedule instance activation");
            }
        })?
    };
    slint::run_event_loop().context("run Slint event loop")?;
    #[cfg(windows)]
    drop(activation_listener);
    let _ = clipboard_popup::stop_clipboard_monitor(
        &clipboard_monitor_slot,
        &clipboard_monitor_generation,
    );
    runtime.shutdown_timeout(Duration::from_secs(3));
    Ok(())
}

#[cfg(windows)]
struct CookieAuthContext<'a> {
    operation_gate: operation_gate::OperationGate,
    main_window: &'a MainWindow,
    login_window: &'a CookieLoginWindow,
    cookie_store: CookieStore,
    handle: tokio::runtime::Handle,
    events: mpsc::UnboundedSender<UiEvent>,
    generation: Arc<AtomicU64>,
    login_session: Arc<AtomicU64>,
    shutdown_started: Arc<AtomicBool>,
}

async fn pause_all_downloads(
    store: &Store,
    active_jobs: &ActiveJobs,
    pause_retry_waits: bool,
) -> Result<(usize, usize)> {
    let records = store.list_downloads().await?;
    let mut pending_count = 0;
    let mut active_count = 0;
    for record in records {
        if (record.status == "Queued"
            || (pause_retry_waits
                && matches!(record.status.as_str(), "Waiting for retry" | "Waiting for schedule")))
            && store.pause_queued_download(&record.id, now()).await?
        {
            pending_count += 1;
            continue;
        }
        if matches!(
            record.status.as_str(),
            "Analyzing" | "Downloading" | "Post-processing" | "Pausing" | "Canceling"
        ) && request_pause_for_active_record(store, active_jobs, &record).await?
        {
            active_count += 1;
        }
    }
    Ok((pending_count, active_count))
}

async fn cancel_all_downloads(store: &Store, active_jobs: &ActiveJobs) -> Result<(usize, usize)> {
    let records = store.list_downloads().await?;
    let mut pending_count = 0;
    let mut active_count = 0;
    for record in records {
        if matches!(
            record.status.as_str(),
            "Queued" | "Waiting for retry" | "Paused" | "Waiting for schedule"
        ) && store.cancel_queued_download(&record.id, now()).await?
        {
            pending_count += 1;
            continue;
        }
        if !matches!(
            record.status.as_str(),
            "Queued"
                | "Waiting for retry"
                | "Analyzing"
                | "Downloading"
                | "Post-processing"
                | "Pausing"
                | "Canceling"
        ) {
            continue;
        }
        let control = active_jobs
            .lock()
            .map_err(|_| anyhow::anyhow!("active download state is unavailable"))?
            .get(&record.id)
            .cloned();
        let Some(control) = control else { continue };
        if record.status == "Canceling"
            || store.request_active_cancel(&record.id, now()).await?
            || store.is_canceling(&record.id).await?
        {
            control.send_replace(JobSignal::Cancel);
            active_count += 1;
        }
    }
    Ok((pending_count, active_count))
}

async fn pause_playlist_group(
    store: &Store,
    active_jobs: &ActiveJobs,
    group_id: &str,
) -> Result<(usize, usize)> {
    let records = store.list_downloads().await?;
    let mut pending_count = 0;
    let mut active_count = 0;
    for record in
        records.into_iter().filter(|record| record.playlist_group_id.as_deref() == Some(group_id))
    {
        if matches!(record.status.as_str(), "Queued" | "Waiting for retry" | "Waiting for schedule")
            && store.pause_queued_download(&record.id, now()).await?
        {
            pending_count += 1;
            continue;
        }
        if matches!(
            record.status.as_str(),
            "Analyzing" | "Downloading" | "Post-processing" | "Pausing"
        ) && request_pause_for_active_record(store, active_jobs, &record).await?
        {
            active_count += 1;
        }
    }
    Ok((pending_count, active_count))
}

async fn resume_playlist_group(store: &Store, group_id: &str) -> Result<usize> {
    let records = store.list_downloads().await?;
    let mut resumed_count = 0;
    for record in records.into_iter().filter(|record| {
        record.playlist_group_id.as_deref() == Some(group_id) && record.status == "Paused"
    }) {
        if store.resume_download(&record.id, now()).await?.is_some() {
            resumed_count += 1;
        }
    }
    Ok(resumed_count)
}

async fn request_pause_for_active_record(
    store: &Store,
    active_jobs: &ActiveJobs,
    record: &DownloadRecord,
) -> Result<bool> {
    let control = active_jobs
        .lock()
        .map_err(|_| anyhow::anyhow!("active download state is unavailable"))?
        .get(&record.id)
        .cloned();
    let Some(control) = control else {
        return Ok(false);
    };

    match record.status.as_str() {
        "Pausing" => {
            control.send_replace(JobSignal::Pause);
            return Ok(false);
        }
        "Canceling" => {
            control.send_replace(JobSignal::Cancel);
            return Ok(false);
        }
        _ => {}
    }

    if store.request_active_pause(&record.id, now()).await? {
        control.send_replace(JobSignal::Pause);
        return Ok(true);
    }
    if store.is_pausing(&record.id).await? {
        control.send_replace(JobSignal::Pause);
        return Ok(false);
    }
    if store.is_canceling(&record.id).await? {
        control.send_replace(JobSignal::Cancel);
        return Ok(false);
    }
    Ok(false)
}

async fn resume_all_downloads(store: Store) -> Result<usize> {
    let records = store.list_downloads().await?;
    let mut resumed_count = 0;
    for record in records.into_iter().filter(|record| record.status == "Paused") {
        if store.resume_download(&record.id, now()).await?.is_some() {
            resumed_count += 1;
        }
    }
    Ok(resumed_count)
}

async fn retry_all_failed_downloads(store: &Store) -> Result<usize> {
    let records = store.list_downloads().await?;
    let mut retried_count = 0;
    for record in records
        .into_iter()
        .filter(|record| matches!(record.status.as_str(), "Failed" | "Interrupted"))
    {
        if store.retry_download(&record.id, now()).await?.is_some() {
            retried_count += 1;
        }
    }
    Ok(retried_count)
}

fn is_active_status(status: &str) -> bool {
    matches!(status, "Analyzing" | "Downloading" | "Post-processing" | "Pausing" | "Canceling")
}

fn can_dispatch_more(active_workers: usize, max_concurrent_downloads: usize) -> bool {
    active_workers < max_concurrent_downloads
}

fn tray_tooltip(active_count: usize, paused_count: usize) -> String {
    if active_count == 0 && paused_count == 0 {
        "Yt Save".to_owned()
    } else {
        format!("Yt Save — {active_count} active, {paused_count} paused")
    }
}

async fn recover_pending(store: &Store) -> Result<Vec<DownloadRecord>> {
    let mut pending = Vec::new();
    for mut record in store.list_downloads().await? {
        if matches!(record.status.as_str(), "Canceling" | "Pausing") {
            let operation = if record.status == "Pausing" { "pause" } else { "cancellation" };
            record.status = "Failed".to_owned();
            record.error = Some(format!(
                "The app closed before it could confirm process-tree {operation}. Partial files were kept; check that no media process is still using them before retrying."
            ));
            record.updated_at = now();
            store.save_download(record.clone()).await?;
            continue;
        }
        if matches!(record.status.as_str(), "Analyzing" | "Downloading" | "Post-processing") {
            record.status = "Interrupted".to_owned();
            record.error =
                Some("The app closed while this item was active; it will resume now.".to_owned());
            record.updated_at = now();
        }
        if matches!(record.status.as_str(), "Queued" | "Interrupted") {
            record.status = "Queued".to_owned();
            record.error = None;
            record.updated_at = now();
            store.save_download(record.clone()).await?;
            pending.push(record);
        }
    }
    pending.sort_by(|left, right| {
        right.priority.cmp(&left.priority).then_with(|| left.queue_order.cmp(&right.queue_order))
    });
    Ok(pending)
}

struct DispatcherLifecycle {
    operation_gate: operation_gate::OperationGate,
    handle: tokio::runtime::Handle,
    window: slint::Weak<MainWindow>,
    subscription_check_active: Arc<AtomicBool>,
    shutdown: ShutdownState,
}

async fn run_queue_dispatcher(
    store: Store,
    engine: DownloadEngine,
    events: mpsc::UnboundedSender<UiEvent>,
    queue_wake: Arc<Notify>,
    active_jobs: ActiveJobs,
    update_dispatch_gate: Arc<AsyncMutex<()>>,
    lifecycle: DispatcherLifecycle,
) {
    let DispatcherLifecycle { operation_gate, handle, window, subscription_check_active, shutdown } =
        lifecycle;
    let ShutdownState { started: shutdown_started, committed: shutdown_committed } = shutdown;
    let mut workers = JoinSet::new();
    let mut batch_success_destination: Option<PathBuf> = None;
    let mut batch_unsuccessful = false;
    let mut policy_paused = HashSet::<String>::new();
    let mut storage_monitor = crate::active_storage::StorageMonitor::default();
    let mut storage_cursor = 0usize;
    let active_host_counts: ActiveHostCounts = Arc::new(Mutex::new(HashMap::new()));
    loop {
        if shutdown_started.load(Ordering::Acquire) {
            if drain_workers_during_shutdown(
                &mut workers,
                &queue_wake,
                &shutdown_started,
                &shutdown_committed,
            )
            .await
            {
                return;
            }
            continue;
        }

        let notified = queue_wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let mut retry_after_error = false;
        match store.promote_due_retries(now()).await {
            Ok(count) if count > 0 => {
                let _ = events.send(UiEvent::Refresh);
            }
            Ok(_) => {}
            Err(error) => {
                error!(%error, "promote due automatic retries");
                retry_after_error = true;
            }
        }
        match store.promote_due_scheduled_downloads(now()).await {
            Ok(count) if count > 0 => {
                let _ = events.send(UiEvent::Refresh);
            }
            Ok(_) => {}
            Err(error) => {
                error!(%error, "promote due scheduled downloads");
                retry_after_error = true;
            }
        }
        let queue_window = match store.load_queue_window().await {
            Ok(window) => Some(window),
            Err(error) => {
                error!(%error, "read daily queue window; delaying dispatch");
                retry_after_error = true;
                None
            }
        };
        let window_blocked =
            queue_window.is_some_and(|window| window.pause_active() && !window.allows_now());
        if window_blocked && !workers.is_empty() {
            match store.list_downloads().await {
                Ok(records) => {
                    for record in records.iter().filter(|record| {
                        matches!(
                            record.status.as_str(),
                            "Analyzing" | "Downloading" | "Post-processing"
                        )
                    }) {
                        match request_pause_for_active_record(&store, &active_jobs, record).await {
                            Ok(true) => {
                                policy_paused.insert(record.id.clone());
                                let _ = events.send(UiEvent::Status(
                                    "Pausing outside the daily window. Partial files are kept."
                                        .to_owned(),
                                ));
                            }
                            Ok(false) => {}
                            Err(error) => {
                                error!(%error, job_id = %record.id, "pause outside daily window")
                            }
                        }
                    }
                }
                Err(error) => {
                    error!(%error, "check daily window downloads");
                    retry_after_error = true;
                }
            }
        }
        let disk_policy = match store.load_disk_policy().await {
            Ok(policy) => Some(policy),
            Err(error) => {
                error!(%error, "read disk policy; delaying dispatch");
                retry_after_error = true;
                None
            }
        };
        let storage_profiles = match store.load_storage_profiles().await {
            Ok(profiles) => Some(profiles),
            Err(error) => {
                error!(%error, "read storage profiles; delaying dispatch");
                retry_after_error = true;
                None
            }
        };
        let mut policy_blocked = false;
        let network_policy = match store.load_network_policy().await {
            Ok(policy) => Some(policy),
            Err(error) => {
                error!(%error, "read network policy; delaying dispatch");
                retry_after_error = true;
                None
            }
        };
        let mut network_blocked = false;
        if let Some(policy) = network_policy.as_ref()
            && policy.enabled()
        {
            let snapshot = crate::network_policy::network_snapshot().await;
            if let Err(message) = policy.allows(&snapshot) {
                network_blocked = true;
                if !workers.is_empty() {
                    match store.list_downloads().await {
                        Ok(records) => {
                            for record in records.iter().filter(|record| {
                                matches!(
                                    record.status.as_str(),
                                    "Analyzing" | "Downloading" | "Post-processing"
                                )
                            }) {
                                match request_pause_for_active_record(&store, &active_jobs, record)
                                    .await
                                {
                                    Ok(true) => {
                                        policy_paused.insert(record.id.clone());
                                        let _ = events.send(UiEvent::Status(format!("{message} Pausing the download. Resume it when the connection is suitable.")));
                                    }
                                    Ok(false) => {}
                                    Err(error) => {
                                        error!(%error, job_id = %record.id, "pause for network policy")
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            error!(%error, "check active downloads for network policy");
                            retry_after_error = true;
                        }
                    }
                }
            }
        }
        let battery_policy = match store.load_battery_policy().await {
            Ok(policy) => Some(policy),
            Err(error) => {
                error!(%error, "read battery policy; delaying dispatch");
                retry_after_error = true;
                None
            }
        };
        let mut battery_blocked = battery_policy.is_none();
        if let Some(policy) = battery_policy
            && policy.enabled()
        {
            let snapshot = crate::battery_policy::battery_snapshot().await;
            if let Err(message) = policy.allows(&snapshot) {
                battery_blocked = true;
                if !workers.is_empty() {
                    match store.list_downloads().await {
                        Ok(records) => {
                            for record in records.iter().filter(|record| {
                                matches!(
                                    record.status.as_str(),
                                    "Analyzing" | "Downloading" | "Post-processing"
                                )
                            }) {
                                match request_pause_for_active_record(&store, &active_jobs, record)
                                    .await
                                {
                                    Ok(true) => {
                                        policy_paused.insert(record.id.clone());
                                        let _ = events.send(UiEvent::Status(format!(
                                            "{message} Pausing the download."
                                        )));
                                    }
                                    Ok(false) => {}
                                    Err(error) => {
                                        error!(%error, job_id = %record.id, "pause for battery policy")
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            error!(%error, "check active downloads for battery policy");
                            retry_after_error = true;
                        }
                    }
                }
            }
        }
        // Probe a bounded number of destinations per pass. Rotate the starting
        // record so a stalled share cannot starve other destinations.
        let storage_paused = match store.storage_pause_requirements().await {
            Ok(ids) => ids,
            Err(error) => {
                error!(%error, "load storage-owned pauses");
                retry_after_error = true;
                HashMap::new()
            }
        };
        if let (Some(disk), Some(profiles)) = (disk_policy, storage_profiles.as_ref())
            && (!workers.is_empty() || !storage_paused.is_empty() || !policy_paused.is_empty())
        {
            match store.list_downloads().await {
                Ok(records) => {
                    let other_policies_allow = !network_blocked
                        && !battery_blocked
                        && !window_blocked
                        && network_policy.is_some()
                        && battery_policy.is_some()
                        && queue_window.is_some();
                    let ids: HashSet<_> = records.iter().map(|record| record.id.as_str()).collect();
                    policy_paused.retain(|id| ids.contains(id.as_str()));
                    storage_monitor.retain_existing(&ids);
                    let mut observations = HashMap::new();
                    let count = records.len();
                    let start = if count == 0 { 0 } else { storage_cursor % count };
                    let mut visited = 0;
                    for offset in 0..count {
                        let record = &records[(start + offset) % count];
                        let active = matches!(
                            record.status.as_str(),
                            "Analyzing" | "Downloading" | "Post-processing"
                        );
                        if active
                            && (storage_monitor.owns_pause(&record.id)
                                || policy_paused.contains(&record.id))
                        {
                            // An externally resumed job no longer belongs to the policy.
                            storage_monitor.forget(&record.id);
                            policy_paused.remove(&record.id);
                        }
                        let owned = storage_paused.contains_key(&record.id);
                        let policy_owned = policy_paused.contains(&record.id);
                        if !active && !owned && !policy_owned {
                            storage_monitor.forget(&record.id);
                            continue;
                        }
                        if !active && record.status != "Paused" && record.status != "Pausing" {
                            storage_monitor.forget(&record.id);
                            policy_paused.remove(&record.id);
                            continue;
                        }
                        if record.status == "Pausing" {
                            continue;
                        }
                        if !active && !other_policies_allow {
                            continue;
                        }
                        let destination = PathBuf::from(&record.download_directory);
                        let required = match crate::active_storage::required_bytes(
                            &destination,
                            profiles,
                            disk,
                        ) {
                            Ok(bytes) => {
                                bytes.max(storage_paused.get(&record.id).copied().unwrap_or(0))
                            }
                            Err(message) => {
                                warn!(job_id = %record.id, %message, "calculate storage reserve");
                                continue;
                            }
                        };
                        let probe_key = (destination.clone(), required);
                        if !observations.contains_key(&probe_key) && observations.len() >= 4 {
                            break;
                        }
                        if !observations.contains_key(&probe_key) {
                            let observation =
                                crate::active_storage::probe(destination, required).await;
                            observations.insert(probe_key.clone(), observation);
                        }
                        let observation = &observations[&probe_key];
                        let decision = storage_monitor.observe(
                            &record.id,
                            active,
                            other_policies_allow,
                            observation,
                        );
                        if active && !owned {
                            if let crate::active_storage::Decision::Pause(message) = decision {
                                // Only claim ownership when this request actually changed the
                                // database state. A concurrent user pause remains user-owned.
                                let control = active_jobs
                                    .lock()
                                    .ok()
                                    .and_then(|jobs| jobs.get(&record.id).cloned());
                                if let Some(control) = control {
                                    match store.request_storage_pause(&record.id, now()).await {
                                        Ok(true) => {
                                            storage_monitor.mark_paused(&record.id);
                                            control.send_replace(JobSignal::Pause);
                                            let _ = events.send(UiEvent::Status(format!(
                                                "{message} Pausing the download. Partial files are kept."
                                            )));
                                        }
                                        Ok(false) => {}
                                        Err(error) => {
                                            error!(%error, job_id = %record.id, "pause for storage policy")
                                        }
                                    }
                                }
                            }
                        } else if record.status == "Paused"
                            && other_policies_allow
                            && matches!(observation, crate::active_storage::Observation::Available)
                            && (owned || policy_owned)
                        {
                            let resumed = if owned {
                                store.resume_storage_download(&record.id, now()).await
                            } else {
                                store
                                    .resume_download(&record.id, now())
                                    .await
                                    .map(|row| row.is_some())
                            };
                            match resumed {
                                Ok(true) => {
                                    storage_monitor.forget(&record.id);
                                    policy_paused.remove(&record.id);
                                    let _ = events.send(UiEvent::Refresh);
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    error!(%error, job_id = %record.id, "resume policy-paused download")
                                }
                            }
                        }
                        visited = offset + 1;
                    }
                    if count > 0 {
                        storage_cursor = (start + visited.max(1)) % count;
                    }
                }
                Err(error) => {
                    error!(%error, "check active storage and policy-paused downloads");
                    retry_after_error = true;
                }
            }
        }
        let mut storage_excluded = HashSet::<String>::new();
        let mut storage_checks = HashMap::new();
        let mut disk_checks = HashMap::new();
        loop {
            if shutdown_started.load(Ordering::Acquire) {
                break;
            }
            if !queue_window.is_some_and(|window| window.allows_now()) {
                break;
            }
            if disk_policy.is_none()
                || storage_profiles.is_none()
                || network_policy.is_none()
                || network_blocked
                || battery_blocked
            {
                break;
            }
            let mut limit = match store.load_max_concurrent_downloads().await {
                Ok(limit) => limit,
                Err(error) => {
                    error!(%error, "read maximum concurrent downloads; using one worker");
                    retry_after_error = true;
                    1
                }
            };
            match store.load_scheduled_limits().await {
                Ok(limits) if limits.active_now() => limit = limit.min(limits.concurrency()),
                Ok(_) => {}
                Err(error) => {
                    error!(%error, "read scheduled limits; delaying dispatch");
                    retry_after_error = true;
                    break;
                }
            }
            match store.load_quiet_policy().await {
                Ok(policy) if policy.active_now() => limit = policy.effective_concurrency(limit),
                Ok(_) => {}
                Err(error) => {
                    error!(%error, "read quiet policy; delaying dispatch");
                    retry_after_error = true;
                    break;
                }
            }
            if !can_dispatch_more(workers.len(), limit) {
                break;
            }
            let per_host_limit = match store.load_max_concurrent_per_host().await {
                Ok(limit) => limit,
                Err(error) => {
                    error!(%error, "read per-website concurrency limit; using default");
                    retry_after_error = true;
                    DEFAULT_MAX_CONCURRENT_PER_HOST
                }
            };
            let active_host_snapshot = active_host_counts_snapshot(&active_host_counts);
            if shutdown_started.load(Ordering::Acquire) {
                break;
            }
            let pending = match store
                .next_queued_download_excluding(
                    active_host_snapshot.clone(),
                    per_host_limit,
                    storage_excluded.clone(),
                )
                .await
            {
                Ok(Some(pending)) => pending,
                Ok(None) => break,
                Err(error) => {
                    error!(%error, "read next queue item");
                    retry_after_error = true;
                    break;
                }
            };
            if let Some(profiles) = storage_profiles.as_ref() {
                let first_check = !storage_checks.contains_key(&pending.download_directory);
                let check = if let Some(check) = storage_checks.get(&pending.download_directory) {
                    check
                } else {
                    let check =
                        storage_profile_gate(profiles, &pending).await.map_err(|e| e.to_string());
                    storage_checks.entry(pending.download_directory.clone()).or_insert(check)
                };
                match check {
                    Ok(None) => {}
                    Ok(Some((true, message))) => {
                        if first_check {
                            let _ = events.send(UiEvent::Status(message.clone()));
                        }
                        policy_blocked = true;
                        storage_excluded.insert(pending.id.clone());
                        continue;
                    }
                    Ok(Some((false, _))) => {}
                    Err(error) => {
                        error!(%error, "check storage profile; delaying dispatch");
                        retry_after_error = true;
                        break;
                    }
                }
            }
            if let Some(policy) = disk_policy
                && policy.min_free_gib() > 0
            {
                let destination = PathBuf::from(&pending.download_directory);
                let first_check = !disk_checks.contains_key(&destination);
                let check = if let Some(check) = disk_checks.get(&destination) {
                    check
                } else {
                    let check = policy.check_async(destination.clone()).await;
                    disk_checks.entry(destination).or_insert(check)
                };
                match check {
                    Ok(()) => {}
                    Err(message) => {
                        if first_check {
                            let _ = events.send(UiEvent::Status(message.clone()));
                        }
                        policy_blocked = true;
                        storage_excluded.insert(pending.id.clone());
                        continue;
                    }
                }
            }
            let _dispatch_guard = update_dispatch_gate.lock().await;
            if shutdown_started.load(Ordering::Acquire) {
                break;
            }
            let Ok(operation) = operation_gate.try_admit() else {
                // Retry without claiming a job while admission is frozen.
                retry_after_error = true;
                break;
            };
            let (signal_sender, signal_receiver) = watch::channel(JobSignal::Continue);
            let signal_sender = Arc::new(signal_sender);
            match active_jobs.lock() {
                Ok(mut jobs) => {
                    jobs.insert(pending.id.clone(), signal_sender.clone());
                }
                Err(_) => {
                    let _ = events.send(UiEvent::Status(
                        "Could not register controls for this queue item.".to_owned(),
                    ));
                    retry_after_error = true;
                    break;
                }
            }
            let registration = ActiveJobRegistration {
                id: pending.id.clone(),
                jobs: active_jobs.clone(),
                sender: signal_sender,
            };
            if shutdown_started.load(Ordering::Acquire) {
                drop(registration);
                break;
            }
            let active = match store
                .claim_queued_download_excluding(
                    &pending.id,
                    active_host_snapshot,
                    per_host_limit,
                    storage_excluded.clone(),
                    now(),
                )
                .await
            {
                Ok(Some(record)) => record,
                Ok(None) => {
                    drop(registration);
                    let _ = events.send(UiEvent::Refresh);
                    continue;
                }
                Err(error) => {
                    drop(registration);
                    error!(%error, job_id = %pending.id, "claim queued download");
                    let _ = events
                        .send(UiEvent::Status(format!("Could not start queued item: {error}")));
                    retry_after_error = true;
                    break;
                }
            };
            let job_store = store.clone();
            let job_engine = engine.clone();
            let job_events = events.clone();
            let job_wake = queue_wake.clone();
            let job_destination = PathBuf::from(&active.download_directory);
            let host_registration = ActiveHostRegistration::register(
                normalized_host_key(&active.url).unwrap_or_default(),
                active_host_counts.clone(),
            );
            workers.spawn(async move {
                let _operation = operation;
                let completed = run_download_job(
                    active,
                    job_store,
                    job_engine,
                    job_events,
                    signal_receiver,
                    registration,
                )
                .await;
                drop(host_registration);
                job_wake.notify_one();
                completed.then_some(job_destination)
            });
        }

        if shutdown_started.load(Ordering::Acquire) {
            continue;
        }
        if workers.is_empty() && (batch_success_destination.is_some() || batch_unsuccessful) {
            match store.list_downloads().await {
                Ok(records) => {
                    let outstanding = records.iter().any(|record| {
                        matches!(
                            record.status.as_str(),
                            "Queued"
                                | "Waiting for retry"
                                | "Waiting for schedule"
                                | "Paused"
                                | "Analyzing"
                                | "Downloading"
                                | "Post-processing"
                                | "Pausing"
                                | "Canceling"
                        )
                    });
                    if !outstanding {
                        let destination = batch_success_destination.take();
                        let unsuccessful = std::mem::take(&mut batch_unsuccessful);
                        if !unsuccessful && let Some(destination) = destination {
                            match store.load_after_queue_actions().await {
                                Ok(mut actions) if !shutdown_started.load(Ordering::Acquire) => {
                                    let quiet = store
                                        .load_quiet_policy()
                                        .await
                                        .map(|policy| !policy.allows_nonessential_notifications())
                                        .unwrap_or(false);
                                    if quiet {
                                        actions.show_notification = false;
                                        actions.sound = after_queue::CompletionSound::None;
                                    }
                                    if !store
                                        .load_workflow_policy()
                                        .await
                                        .map(|policy| policy.notify)
                                        .unwrap_or(true)
                                    {
                                        actions.show_notification = false;
                                    }
                                    if actions.show_notification {
                                        let _ = events.send(UiEvent::Status(
                                            "Download queue completed successfully.".to_owned(),
                                        ));
                                    }
                                    let result = tokio::task::spawn_blocking(move || {
                                        after_queue::execute(actions, Some(&destination))
                                    })
                                    .await;
                                    match result {
                                        Ok(errors) => {
                                            for message in errors {
                                                warn!(%message, "after-queue action failed");
                                                let _ = events.send(UiEvent::Status(message));
                                            }
                                        }
                                        Err(error) => error!(%error, "join after-queue actions"),
                                    }

                                    if actions.power_action != power_action::PowerAction::None {
                                        let _ =
                                            events.send(UiEvent::PowerPrompt(actions.power_action));
                                    } else if actions.exit_application {
                                        let _guard = update_dispatch_gate.lock().await;
                                        let records = store.list_downloads().await;
                                        let active_count =
                                            active_jobs.lock().map(|jobs| jobs.len());
                                        if let (Ok(records), Ok(active_count)) =
                                            (records, active_count)
                                        {
                                            let outstanding = records
                                                .iter()
                                                .filter(|record| {
                                                    matches!(
                                                        record.status.as_str(),
                                                        "Queued"
                                                            | "Waiting for retry"
                                                            | "Waiting for schedule"
                                                            | "Paused"
                                                            | "Analyzing"
                                                            | "Downloading"
                                                            | "Post-processing"
                                                            | "Pausing"
                                                            | "Canceling"
                                                    )
                                                })
                                                .count();
                                            if after_queue::may_exit(
                                                actions,
                                                true,
                                                outstanding,
                                                active_count
                                                    + usize::from(
                                                        subscription_check_active
                                                            .load(Ordering::Acquire),
                                                    ),
                                                shutdown_started.load(Ordering::Acquire),
                                            ) {
                                                tray::begin_orderly_quit(tray::QuitContext {
                                                    handle: handle.clone(),
                                                    store: store.clone(),
                                                    active_jobs: active_jobs.clone(),
                                                    subscription_check_active:
                                                        subscription_check_active.clone(),
                                                    queue_wake: queue_wake.clone(),
                                                    events: events.clone(),
                                                    window: window.clone(),
                                                    dispatch_gate: update_dispatch_gate.clone(),
                                                    shutdown: ShutdownState {
                                                        started: shutdown_started.clone(),
                                                        committed: shutdown_committed.clone(),
                                                    },
                                                });
                                            }
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(error) => error!(%error, "read after-queue actions"),
                            }
                        }
                    }
                }
                Err(error) => {
                    error!(%error, "check whether queue drained");
                    retry_after_error = true;
                }
            }
        }
        let retry_deadline = match store.next_retry_at().await {
            Ok(deadline) => deadline,
            Err(error) => {
                error!(%error, "read next automatic retry deadline");
                retry_after_error = true;
                None
            }
        };
        let schedule_deadline = match store.next_scheduled_at().await {
            Ok(deadline) => deadline,
            Err(error) => {
                error!(%error, "read next scheduled download deadline");
                retry_after_error = true;
                None
            }
        };
        let next_deadline = [retry_deadline, schedule_deadline].into_iter().flatten().min();
        let retry_wait = next_deadline.map(|deadline| {
            Duration::from_secs(
                u64::try_from(deadline.saturating_sub(now()).max(0)).unwrap_or_default(),
            )
        });
        let wait_duration = if retry_after_error {
            Some(
                retry_wait
                    .map_or(Duration::from_secs(5), |delay| delay.min(Duration::from_secs(5))),
            )
        } else {
            retry_wait
        };
        // Recheck local time while the daily window is closed, including after clock changes.
        let wait_duration = if queue_window
            .is_some_and(|window| window.enabled() && !window.allows_now())
        {
            Some(
                wait_duration
                    .map_or(Duration::from_secs(30), |delay| delay.min(Duration::from_secs(30))),
            )
        } else {
            wait_duration
        };
        let scheduled_window_enabled =
            store.load_scheduled_limits().await.map(|limits| limits.enabled()).unwrap_or(false);
        let wait_duration = if policy_blocked
            || network_blocked
            || battery_blocked
            || (queue_window.is_some_and(|window| window.pause_active()) && !workers.is_empty())
            || !policy_paused.is_empty()
            || !storage_paused.is_empty()
            || scheduled_window_enabled
            || store.load_quiet_policy().await.map(|policy| policy.enabled()).unwrap_or(false)
            || (network_policy.as_ref().is_some_and(|policy| policy.enabled())
                && !workers.is_empty())
            || (battery_policy.is_some_and(|policy| policy.enabled()) && !workers.is_empty())
            || !workers.is_empty()
        {
            Some(
                wait_duration
                    .map_or(Duration::from_secs(30), |delay| delay.min(Duration::from_secs(30))),
            )
        } else {
            wait_duration
        };
        if workers.is_empty() {
            if let Some(delay) = wait_duration {
                tokio::select! {
                    _ = notified.as_mut() => {},
                    _ = tokio::time::sleep(delay) => {},
                }
            } else {
                notified.await;
            }
        } else if let Some(delay) = wait_duration {
            tokio::select! {
                _ = notified.as_mut() => {},
                result = workers.join_next() => {
                    record_queue_worker_result(result, &mut batch_success_destination, &mut batch_unsuccessful);
                },
                _ = tokio::time::sleep(delay) => {},
            }
        } else {
            tokio::select! {
                _ = notified.as_mut() => {},
                result = workers.join_next() => {
                    record_queue_worker_result(result, &mut batch_success_destination, &mut batch_unsuccessful);
                },
            }
        }
    }
}

fn record_queue_worker_result(
    result: Option<Result<Option<PathBuf>, tokio::task::JoinError>>,
    destination: &mut Option<PathBuf>,
    unsuccessful: &mut bool,
) {
    match result {
        Some(Ok(Some(path))) => *destination = Some(path),
        Some(Ok(None)) => *unsuccessful = true,
        Some(Err(error)) => {
            error!(%error, "queue worker task failed");
            *unsuccessful = true;
        }
        None => {}
    }
}

async fn drain_workers_during_shutdown(
    workers: &mut JoinSet<Option<PathBuf>>,
    queue_wake: &Notify,
    shutdown_started: &AtomicBool,
    shutdown_committed: &AtomicBool,
) -> bool {
    loop {
        if shutdown_committed.load(Ordering::Acquire) {
            return true;
        }
        if !shutdown_started.load(Ordering::Acquire) {
            return false;
        }
        let notified = queue_wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if shutdown_committed.load(Ordering::Acquire) {
            return true;
        }
        if !shutdown_started.load(Ordering::Acquire) {
            return false;
        }
        if workers.is_empty() {
            notified.await;
            continue;
        }
        tokio::select! {
            result = workers.join_next() => {
                if let Some(Err(error)) = result {
                    error!(%error, "queue worker task failed while shutting down");
                }
            }
            _ = notified.as_mut() => {}
        }
    }
}

async fn storage_profile_gate(
    profiles: &[crate::storage_profiles::StorageProfile],
    record: &DownloadRecord,
) -> Result<Option<(bool, String)>> {
    use crate::storage_profiles::{
        DisconnectedAction, StorageDecision, check_destination, match_profile,
    };
    let destination = PathBuf::from(&record.download_directory);
    let Some(profile) = match_profile(profiles, &destination).map_err(anyhow::Error::msg)? else {
        return Ok(None);
    };
    let decision = check_destination(profile, destination).await.map_err(anyhow::Error::msg)?;
    Ok(match decision {
        StorageDecision::Available { .. } => None,
        StorageDecision::LowSpace { available_bytes, required_bytes } => Some((
            true,
            format!(
                "Storage profile ‘{}’ requires {required_bytes} free bytes; {available_bytes} are available. Waiting in queue.",
                profile.name
            ),
        )),
        StorageDecision::Unavailable { action, reason } => Some((
            action == DisconnectedAction::Hold,
            format!("Storage profile ‘{}’ is unavailable: {reason}", profile.name),
        )),
    })
}

async fn run_download_job(
    mut active: DownloadRecord,
    store: Store,
    engine: DownloadEngine,
    events: mpsc::UnboundedSender<UiEvent>,
    mut signal_receiver: watch::Receiver<JobSignal>,
    _registration: ActiveJobRegistration,
) -> bool {
    let _ = events.send(UiEvent::Refresh);

    let workflow = match store.load_workflow_policy().await {
        Ok(policy) => policy,
        Err(error) => {
            warn!(%error, "read workflow policy; using standard verification");
            crate::workflow_policy::WorkflowPolicy::default()
        }
    };

    let storage_gate = async {
        let profiles = store.load_storage_profiles().await?;
        storage_profile_gate(&profiles, &active).await
    }
    .await;
    let storage_error = match storage_gate {
        Ok(None) => None,
        Ok(Some(decision)) => Some(decision),
        Err(error) => Some((true, format!("Could not check storage profile: {error}"))),
    };
    if let Some((hold, message)) = storage_error {
        active.updated_at = now();
        if hold {
            match store.pause_for_storage_error(active.clone(), message.clone()).await {
                Ok(true) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(message));
                    return false;
                }
                Ok(false) => {
                    finish_requested_stop(active, store, events).await;
                    return false;
                }
                Err(error) => error!(%error, "persist storage profile pause"),
            }
        }
        active.status = "Failed".to_owned();
        active.error = Some(message.clone());
        if let Err(error) = finish_failed_job(active.clone(), &store).await {
            error!(%error, "persist storage profile failure");
        }
        let _ = events.send(UiEvent::Refresh);
        let _ = events.send(UiEvent::Status(message));
        return false;
    }

    let mut quality_plan = None;
    let mut expected_duration = None;
    match engine
        .inspect_with_playlist_index_cancellable(
            &active.url,
            active.playlist_index,
            &mut signal_receiver,
        )
        .await
    {
        Ok(EngineOutcome::Completed(metadata)) => {
            if active.selected_format_id.is_none() {
                let plan = crate::model::plan_video_quality(
                    active.video_quality,
                    active.video_fallback_policy,
                    active.download_mode,
                    &metadata.formats,
                );
                if let Some(message) = &plan.explanation {
                    let _ = events.send(UiEvent::Status(message.clone()));
                }
                quality_plan = Some(plan);
            }
            if *signal_receiver.borrow() != JobSignal::Continue {
                finish_requested_stop(active, store, events).await;
                return false;
            }
            if let Some(format_id) = active.selected_format_id.as_deref()
                && !format_is_available(&metadata.formats, format_id, active.download_mode)
            {
                active.status = "Failed".to_owned();
                active.error = Some(
                    "The selected format is no longer available. Remove this item, analyze the link again, and add a new item with another format."
                        .to_owned(),
                );
                active.updated_at = now();
                let message = active.error.clone().unwrap_or_default();
                match finish_failed_job(active.clone(), &store).await {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = events.send(UiEvent::Refresh);
                        return false;
                    }
                    Err(error) => {
                        error!(%error, job_id = %active.id, "persist stale format failure")
                    }
                }
                let _ = events.send(UiEvent::Refresh);
                let _ = events.send(UiEvent::Status(message));
                return false;
            }
            if active.range_start_seconds.is_none()
                && active.range_end_seconds.is_none()
                && !active.split_chapters
            {
                expected_duration = metadata.duration_seconds;
            }
            active.media_id = (!metadata.id.trim().is_empty()).then_some(metadata.id);
            active.title = metadata.title;
            active.source = metadata.source;
            if active.schedule_repeat_interval_seconds.is_none()
                && store.load_skip_duplicate_media().await.unwrap_or(false)
            {
                match store.find_duplicate_media(&active).await {
                    Ok(Some(duplicate)) if duplicate.status == "Completed" => {
                        active.status = "Skipped".to_owned();
                        active.error = Some(format!(
                            "Skipped: matching media was already completed ({}).",
                            duplicate.download_id
                        ));
                        active.updated_at = now();
                        if let Err(error) = store.finish_download(active).await {
                            error!(%error, "persist skipped duplicate download");
                        }
                        let _ = events.send(UiEvent::Refresh);
                        let _ = events.send(UiEvent::Status(
                            "Skipped an item already in the media archive.".to_owned(),
                        ));
                        return false;
                    }
                    Err(error) => {
                        warn!(%error, job_id = %active.id, "check playlist media archive")
                    }
                    _ => {}
                }
            }
            let destination = PathBuf::from(&active.download_directory);
            let media = matches!(
                active.download_mode,
                DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
            );
            let estimate = if media { metadata.estimated_size_bytes } else { None };
            let space_check = crate::storage_profiles::probe_available(destination).await
                .map_err(|error| format!("The save folder is unavailable. Reconnect the drive or select an available folder, then retry. {error}"))
                .and_then(|available| crate::disk_space::check_available_space(available, estimate, media));
            if let Err(message) = space_check {
                if crate::smart_retry::classify(&message)
                    == crate::smart_retry::FailureKind::DiskFull
                {
                    active.updated_at = now();
                    let reason = crate::smart_retry::FailureKind::DiskFull.guidance().to_owned();
                    let required = crate::disk_space::required_space(estimate, media);
                    match store
                        .pause_for_storage_requirement(
                            active.clone(),
                            reason.clone(),
                            Some(required),
                        )
                        .await
                    {
                        Ok(true) => {
                            let _ = events.send(UiEvent::Refresh);
                            let _ = events.send(UiEvent::Status(reason));
                            return false;
                        }
                        Ok(false) => {
                            finish_requested_stop(active, store, events).await;
                            return false;
                        }
                        Err(error) => error!(%error, "pause download after disk preflight"),
                    }
                }
                active.status = "Failed".to_owned();
                active.error = Some(message.clone());
                active.updated_at = now();
                if let Err(error) = finish_failed_job(active.clone(), &store).await {
                    error!(%error, job_id = %active.id, "persist destination preflight failure");
                }
                let _ = events.send(UiEvent::Refresh);
                let _ = events.send(UiEvent::Status(message));
                return false;
            }
            if media && estimate.is_none() {
                let _ = events.send(UiEvent::Status(
                    "Destination checked. The source did not provide a size estimate; only the minimum free-space reserve was checked.".to_owned(),
                ));
            }
            active.status = "Downloading".to_owned();
            active.updated_at = now();
            active.error = None;
            match store.update_active_download(active.clone()).await {
                Ok(true) => {}
                Ok(false) => {
                    let _ = events.send(UiEvent::Refresh);
                    let pausing = match store.is_pausing(&active.id).await {
                        Ok(pausing) => pausing,
                        Err(error) => {
                            error!(%error, job_id = %active.id, "check pause after rejected phase update");
                            false
                        }
                    };
                    let canceling = match store.is_canceling(&active.id).await {
                        Ok(canceling) => canceling,
                        Err(error) => {
                            error!(%error, job_id = %active.id, "check cancellation after rejected phase update");
                            false
                        }
                    };
                    if *signal_receiver.borrow() != JobSignal::Continue || pausing || canceling {
                        finish_requested_stop(active, store, events).await;
                    }
                    return false;
                }
                Err(error) => {
                    error!(%error, job_id = %active.id, "persist download state");
                }
            }
            let _ = events.send(UiEvent::Refresh);
        }
        Ok(EngineOutcome::Paused | EngineOutcome::Canceled) => {
            finish_requested_stop(active, store, events).await;
            return false;
        }
        Err(error) => {
            match schedule_automatic_retry(active.clone(), &error, &store).await {
                Ok(Some(message)) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(message));
                    return false;
                }
                Ok(None) => {}
                Err(schedule_error) => {
                    error!(%schedule_error, job_id = %active.id, "schedule automatic retry");
                }
            }
            active.status = "Failed".to_owned();
            active.error = Some(error.to_string());
            active.updated_at = now();
            match finish_failed_job(active.clone(), &store).await {
                Ok(true) => {}
                Ok(false) => {
                    let _ = events.send(UiEvent::Refresh);
                    return false;
                }
                Err(save_error) => {
                    error!(%save_error, job_id = %active.id, "persist analysis failure");
                }
            }
            let _ = events.send(UiEvent::Refresh);
            let _ = events.send(UiEvent::Status(error.to_string()));
            return false;
        }
    }

    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<ProgressUpdate>();
    let progress_store = store.clone();
    let progress_events = events.clone();
    let mut progress_record = active.clone();
    let progress_task = tokio::spawn(async move {
        let mut last_persist = tokio::time::Instant::now() - Duration::from_secs(5);
        let mut processing_started = None;
        let mut processing_finished = None;
        while let Some(progress) = progress_rx.recv().await {
            if let Some((phase, stage)) = progress.status.as_deref().and_then(|s| s.split_once(':'))
                && matches!(phase, "postprocess-start" | "postprocess-finish")
            {
                progress_record.status = "Post-processing".to_owned();
                if phase == "postprocess-start" {
                    processing_started.get_or_insert_with(tokio::time::Instant::now);
                    let _ = progress_events.send(UiEvent::Status(stage.to_owned()));
                } else if processing_started.is_some() {
                    processing_finished = Some(tokio::time::Instant::now());
                }
                continue;
            }
            if let Some(phase) = progress.status.as_deref() {
                progress_record.status = match phase {
                    "downloading" => "Downloading".to_owned(),
                    "finished" => "Post-processing".to_owned(),
                    _ => progress_record.status.clone(),
                };
            }
            progress_record.progress = progress.percent().unwrap_or(progress_record.progress);
            progress_record.downloaded_bytes = progress.downloaded_bytes;
            progress_record.total_bytes = progress.total_bytes.or(progress.estimated_total_bytes);
            progress_record.speed_bytes_per_second = progress.speed_bytes_per_second;
            progress_record.eta_seconds = progress.eta_seconds;
            progress_record.updated_at = now();
            if last_persist.elapsed() >= Duration::from_secs(2) {
                if let Err(error) =
                    progress_store.update_download_progress(progress_record.clone()).await
                {
                    error!(%error, job_id = %progress_record.id, "persist progress");
                }
                last_persist = tokio::time::Instant::now();
                let _ = progress_events.send(UiEvent::Refresh);
            }
        }
        let processing_seconds = processing_started
            .zip(processing_finished)
            .map(|(start, end)| end.saturating_duration_since(start).as_secs());
        (progress_record, processing_seconds)
    });

    let concurrent_fragments = match store.load_concurrent_fragments().await {
        Ok(count) => count,
        Err(error) => {
            error!(%error, job_id = %active.id, "read fragment concurrency setting; using one fragment");
            DEFAULT_CONCURRENT_FRAGMENTS
        }
    };
    let speed_limit = match store.load_scheduled_limits().await {
        Ok(limits) if limits.active_now() => {
            limits.effective_speed(active.download_speed_limit_bytes_per_second)
        }
        Ok(_) => active.download_speed_limit_bytes_per_second,
        Err(error) => {
            error!(%error, job_id = %active.id, "read scheduled speed limit");
            active.download_speed_limit_bytes_per_second
        }
    };
    let speed_limit = match store.load_quiet_policy().await {
        Ok(policy) if policy.active_now() => policy.effective_speed(speed_limit),
        Ok(_) => speed_limit,
        Err(error) => {
            error!(%error, job_id = %active.id, "read quiet policy");
            match speed_limit {
                0 => 500_000,
                cap => cap.min(500_000),
            }
        }
    };
    let download_result = match prepare_recurring_run_output_directory(&active).await {
        Ok(output_directory) => {
            engine
                .download_with_playlist_index_cancellable(
                    &active.url,
                    active.playlist_index,
                    DownloadOptions::new(
                        active.download_mode,
                        active.audio_format,
                        active.audio_quality,
                    )
                    .with_video_quality(active.video_quality)
                    .with_video_quality_plan(quality_plan)
                    .with_selected_format_id(active.selected_format_id.clone())
                    .with_concurrent_fragments(concurrent_fragments)
                    .with_download_speed_limit(speed_limit)
                    .with_filename_template(active.filename_template.clone())
                    .with_separate_playlist_folder(active.separate_playlist_folder)
                    .with_output_playlist_index(active.output_playlist_index)
                    .with_collision_policy(active.collision_policy, &active.id)
                    .with_video_output_preferences(active.video_codec, active.video_container)
                    .with_time_range(active.range_start_seconds, active.range_end_seconds)
                    .with_split_chapters(
                        active.split_chapters
                            && matches!(
                                active.download_mode,
                                DownloadMode::Video
                                    | DownloadMode::VideoOnly
                                    | DownloadMode::AudioOnly
                            ),
                    )
                    .with_embed_thumbnail(
                        active.embed_thumbnail && active.download_mode == DownloadMode::AudioOnly,
                    )
                    .with_embed_subtitles(active.embed_subtitles)
                    .with_embed_metadata(
                        active.embed_metadata
                            && matches!(
                                active.download_mode,
                                DownloadMode::Video
                                    | DownloadMode::VideoOnly
                                    | DownloadMode::AudioOnly
                            ),
                    )
                    .with_subtitle_options(
                        active.subtitle_languages.clone(),
                        active.subtitle_format,
                        active.include_auto_subtitles,
                    )
                    .with_output_directory(output_directory),
                    &mut signal_receiver,
                    move |progress| {
                        let _ = progress_tx.send(progress);
                    },
                )
                .await
        }
        Err(error) => Err(error),
    };
    let (mut final_record, processing_seconds) =
        progress_task.await.unwrap_or_else(|_| (active.clone(), None));
    let (downloaded_successfully, canceled, paused, mut status_message) = match download_result {
        Ok(EngineOutcome::Completed(result)) => {
            if let Some(seconds) = processing_seconds.filter(|seconds| *seconds > 0)
                && let Err(error) =
                    store.record_processing_duration(active.download_mode, seconds).await
            {
                warn!(%error, "record post-processing duration");
            }
            if let Some(format) = &result.selected_format {
                info!(job_id = %active.id, format = %format, "download selected format");
                let _ = events.send(UiEvent::Status(format!("Selected format: {format}")));
            }
            if let Some(warning) = result.artwork_warning.as_deref() {
                warn!(job_id = %active.id, %warning, "download artwork warning");
                let _ = events.send(UiEvent::Status(warning.to_owned()));
            }
            let paths: Vec<&str> = if result.chapter_paths.is_empty() {
                result.output_path.iter().map(String::as_str).collect()
            } else {
                result.chapter_paths.iter().map(String::as_str).collect()
            };
            let expected = crate::download_integrity::ExpectedMedia {
                require_video: matches!(
                    final_record.download_mode,
                    DownloadMode::Video | DownloadMode::VideoOnly
                ),
                require_audio: matches!(
                    final_record.download_mode,
                    DownloadMode::Video | DownloadMode::AudioOnly
                ),
                duration_seconds: expected_duration.filter(|_| {
                    paths.len() == 1
                        && matches!(
                            final_record.download_mode,
                            DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
                        )
                }),
                ..Default::default()
            };
            let probe = (workflow.probe_media
                && matches!(
                    final_record.download_mode,
                    DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
                ))
            .then_some(engine.ffprobe_path());
            let mut verification = Vec::new();
            if paths.is_empty() {
                verification.push("Verification failed: no output path was reported.".to_owned());
            }
            for path in paths {
                let expected = if workflow.probe_media { expected } else { Default::default() };
                match crate::download_integrity::verify_output(Path::new(path), expected, probe)
                    .await
                {
                    Ok(report) => {
                        let label = match report.status {
                            crate::download_integrity::IntegrityStatus::Passed => "Passed",
                            crate::download_integrity::IntegrityStatus::Failed => "Failed",
                            crate::download_integrity::IntegrityStatus::Inconclusive => {
                                "Inconclusive"
                            }
                        };
                        let detail = if report.issues.is_empty() {
                            report.notes.join(" ")
                        } else {
                            report.issues.join(" ")
                        };
                        verification.push(if detail.is_empty() {
                            format!("{label} ({} bytes)", report.bytes)
                        } else {
                            format!("{label}: {detail}")
                        });
                    }
                    Err(error) => verification.push(format!("Verification failed: {error}")),
                }
                if workflow.local_sha256 {
                    match crate::workflow_policy::local_fingerprint(Path::new(path)).await {
                        Ok(hash) => verification.push(format!(
                            "Local SHA-256 {}",
                            crate::workflow_policy::fingerprint_hex(&hash)
                        )),
                        Err(error) => verification.push(format!("Fingerprint failed: {error}")),
                    }
                }
            }
            let summary = verification.join(" | ");
            info!(job_id = %active.id, verification = %summary, "local output verification");
            final_record.verification_summary = Some(summary);
            final_record.status = "Completed".to_owned();
            final_record.progress = 100.0;
            final_record.output_path = result.output_path;
            final_record.chapter_paths = result.chapter_paths;
            final_record.error = None;
            let message = if !final_record.chapter_paths.is_empty() {
                "Chapter files saved."
            } else if final_record.download_mode == DownloadMode::SubtitlesOnly {
                "Subtitle sidecar saved."
            } else if final_record.download_mode == DownloadMode::MetadataOnly {
                "Metadata sidecar saved."
            } else if final_record.download_mode == DownloadMode::ThumbnailOnly {
                "Thumbnail image saved."
            } else {
                "Download complete."
            };
            let mut message = message.to_owned();
            if final_record.verification_summary.as_deref().is_some_and(|summary| {
                summary.contains("Failed:")
                    || summary.contains("Inconclusive:")
                    || summary.contains("Verification failed:")
                    || summary.contains("Fingerprint failed:")
            }) {
                message.push_str(
                    " Verification needs attention. The output was kept; see the item details.",
                );
            }
            (true, false, false, message)
        }
        Ok(EngineOutcome::Paused) => {
            final_record.status = "Paused".to_owned();
            final_record.error = None;
            (false, false, true, "Paused the active download. Partial files were kept.".to_owned())
        }
        Ok(EngineOutcome::Canceled) => {
            final_record.status = "Canceled".to_owned();
            final_record.error = Some("Canceled by user; partial files were kept.".to_owned());
            (
                false,
                true,
                false,
                "Canceled the active download. Partial files were kept.".to_owned(),
            )
        }
        Err(error) => {
            match schedule_automatic_retry(final_record.clone(), &error, &store).await {
                Ok(Some(message)) => {
                    let _ = events.send(UiEvent::Refresh);
                    let _ = events.send(UiEvent::Status(message));
                    return false;
                }
                Ok(None) => {}
                Err(schedule_error) => {
                    error!(%schedule_error, job_id = %final_record.id, "schedule automatic retry");
                }
            }
            final_record.status = "Failed".to_owned();
            final_record.error = Some(error.to_string());
            (false, false, false, error.to_string())
        }
    };
    final_record.updated_at = now();
    let next_scheduled_run = if downloaded_successfully {
        match next_recurring_download(&final_record) {
            Ok(next_run) => next_run,
            Err(error) => {
                error!(%error, job_id = %final_record.id, "schedule next recurring download");
                status_message
                    .push_str(" The repeat could not be scheduled; check the application log.");
                None
            }
        }
    } else {
        None
    };
    if let Some(next_run) = next_scheduled_run.as_ref()
        && let Some(timestamp) = next_run.scheduled_at
    {
        status_message.push_str(&format!(
            " Next run is scheduled for {} local time.",
            format_local_schedule(timestamp)
        ));
    }
    let persisted = if canceled {
        store.finish_canceled_download(final_record.clone()).await
    } else if paused {
        store.finish_paused_download(final_record.clone()).await
    } else if downloaded_successfully {
        match store
            .finish_download_with_next_scheduled_run(
                final_record.clone(),
                next_scheduled_run.clone(),
            )
            .await
        {
            Err(schedule_error) if next_scheduled_run.is_some() => {
                error!(
                    %schedule_error,
                    job_id = %final_record.id,
                    "persist completed recurring download and next run"
                );
                match store.finish_download(final_record.clone()).await {
                    Ok(true) => {
                        status_message.push_str(
                            " The download completed, but its next repeat could not be saved; check the application log.",
                        );
                        Ok(true)
                    }
                    fallback => fallback,
                }
            }
            result => result,
        }
    } else {
        finish_failed_job(final_record.clone(), &store).await
    };
    match persisted {
        Ok(true) => {
            let _ = events.send(UiEvent::Refresh);
            if !downloaded_successfully
                || workflow.notify
                || status_message.contains("needs attention")
            {
                let _ = events.send(UiEvent::Status(status_message));
            }
            return downloaded_successfully;
        }
        Ok(false) => {
            if canceled || downloaded_successfully || paused {
                finish_requested_stop(final_record, store, events).await;
                return false;
            }
            let _ = events.send(UiEvent::Refresh);
            let _ = events.send(UiEvent::Status(
                "The queue item changed before its final state could be saved.".to_owned(),
            ));
        }
        Err(error) => {
            error!(%error, job_id = %active.id, "persist terminal download state");
            let message = if downloaded_successfully {
                "Media downloaded, but the app could not save its completed state to the library."
            } else if canceled {
                "The process stopped, but the app could not save the canceled state."
            } else {
                "The download failed, and the app could not save the final queue state."
            };
            let _ = events.send(UiEvent::Status(message.to_owned()));
        }
    }
    false
}

async fn finish_failed_job(record: DownloadRecord, store: &Store) -> Result<bool> {
    if store.fail_stopping_download(record.clone()).await? {
        return Ok(true);
    }
    if store.finish_download(record.clone()).await? {
        return Ok(true);
    }
    store.fail_stopping_download(record).await
}

#[cfg(test)]
const AUTO_RETRY_BASE_DELAY_SECS: u64 = 15;
#[cfg(test)]
const AUTO_RETRY_MAX_DELAY_SECS: u64 = 4 * 60;

#[cfg(test)]
fn automatic_retry_delay_secs(attempts_already_scheduled: u32) -> u64 {
    let multiplier = 1_u64.checked_shl(attempts_already_scheduled.min(63)).unwrap_or(u64::MAX);
    AUTO_RETRY_BASE_DELAY_SECS.saturating_mul(multiplier).min(AUTO_RETRY_MAX_DELAY_SECS)
}

async fn schedule_automatic_retry(
    mut record: DownloadRecord,
    error: &anyhow::Error,
    store: &Store,
) -> Result<Option<String>> {
    let kind = engine_failure_kind(error);
    if kind == crate::smart_retry::FailureKind::DiskFull {
        record.updated_at = now();
        let reason = kind.guidance().to_owned();
        return Ok(store.pause_for_storage_error(record, reason.clone()).await?.then_some(reason));
    }
    let max_attempts = store.load_auto_retry_attempts().await?.min(u32::MAX as usize) as u32;
    let action = crate::smart_retry::recovery(
        kind,
        record.retry_attempts,
        max_attempts,
        engine_retry_after(error),
    );
    let delay_secs = match action {
        crate::smart_retry::Recovery::RetryAfter(seconds)
        | crate::smart_retry::Recovery::ReextractAfter(seconds) => seconds,
        _ => return Ok(None),
    };
    let retry_number = record.retry_attempts.saturating_add(1);
    record.status = "Waiting for retry".to_owned();
    record.error = Some(error.to_string());
    record.updated_at = now();
    let Some(max_attempts) = store
        .schedule_automatic_retry(
            record.clone(),
            record.updated_at.saturating_add(delay_secs as i64),
        )
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(format!(
        "{} Retry {retry_number} of {max_attempts} is scheduled in {delay_secs} seconds.",
        kind.guidance()
    )))
}

async fn finish_requested_stop(
    record: DownloadRecord,
    store: Store,
    events: mpsc::UnboundedSender<UiEvent>,
) {
    let canceling = match store.is_canceling(&record.id).await {
        Ok(canceling) => canceling,
        Err(error) => {
            error!(%error, job_id = %record.id, "check cancellation before stopping queue item");
            false
        }
    };
    if canceling {
        finish_canceled_job(record, store, events).await;
        return;
    }

    let pausing = match store.is_pausing(&record.id).await {
        Ok(pausing) => pausing,
        Err(error) => {
            error!(%error, job_id = %record.id, "check pause before stopping queue item");
            false
        }
    };
    if pausing {
        finish_paused_job(record, store, events).await;
        return;
    }

    let _ = events.send(UiEvent::Refresh);
    let _ = events.send(UiEvent::Status(
        "The queue item changed before its pause or cancellation could be saved.".to_owned(),
    ));
}

async fn finish_paused_job(
    mut record: DownloadRecord,
    store: Store,
    events: mpsc::UnboundedSender<UiEvent>,
) {
    record.status = "Paused".to_owned();
    record.error = None;
    record.speed_bytes_per_second = None;
    record.eta_seconds = None;
    record.updated_at = now();
    match store.finish_paused_download(record.clone()).await {
        Ok(true) => {
            let _ = events.send(UiEvent::Refresh);
            let _ = events.send(UiEvent::Status(
                "Paused the active download. Partial files were kept.".to_owned(),
            ));
        }
        Ok(false) => {
            let canceling = match store.is_canceling(&record.id).await {
                Ok(canceling) => canceling,
                Err(error) => {
                    error!(%error, job_id = %record.id, "check cancellation after rejected pause transition");
                    false
                }
            };
            if canceling {
                finish_canceled_job(record, store, events).await;
            } else {
                let _ = events.send(UiEvent::Refresh);
                let _ = events.send(UiEvent::Status(
                    "The queue item changed before the paused state could be saved.".to_owned(),
                ));
            }
        }
        Err(error) => {
            error!(%error, job_id = %record.id, "persist paused download state");
            let _ = events.send(UiEvent::Status(
                "The process stopped, but the app could not save the paused state.".to_owned(),
            ));
        }
    }
}

async fn finish_canceled_job(
    mut record: DownloadRecord,
    store: Store,
    events: mpsc::UnboundedSender<UiEvent>,
) {
    let job_id = record.id.clone();
    record.status = "Canceled".to_owned();
    record.error = Some("Canceled by user; partial files were kept.".to_owned());
    record.updated_at = now();
    match store.finish_canceled_download(record).await {
        Ok(true) => {
            let _ = events.send(UiEvent::Refresh);
            let _ = events.send(UiEvent::Status(
                "Canceled the active item. Partial files were kept.".to_owned(),
            ));
        }
        Ok(false) => {
            let _ = events.send(UiEvent::Refresh);
            let _ = events.send(UiEvent::Status(
                "The queue item changed before cancellation could be saved.".to_owned(),
            ));
        }
        Err(error) => {
            error!(%error, job_id = %job_id, "persist canceled download state");
            let _ = events.send(UiEvent::Status(
                "The process stopped, but the app could not save the canceled state.".to_owned(),
            ));
        }
    }
}

fn validate_url(value: &str) -> std::result::Result<String, String> {
    let trimmed = value.trim();
    let parsed =
        url::Url::parse(trimmed).map_err(|_| "Enter a complete http or https URL.".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("Only http and https media URLs are accepted.".to_owned());
    }
    Ok(parsed.to_string())
}

async fn refresh_inbox(store: &Store, window: slint::Weak<MainWindow>) -> Result<()> {
    let links = store.list_inbox().await?;
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = window.upgrade() {
            let links = links.into_iter().map(SharedString::from).collect::<Vec<_>>();
            window.set_inbox_links(ModelRc::new(VecModel::from(links)));
        }
    });
    Ok(())
}

async fn refresh_clipboard_history(
    store: &Store,
    window: slint::Weak<MainWindow>,
    selected: Arc<Mutex<HashSet<String>>>,
) -> Result<()> {
    let entries = store.list_clipboard_history().await?;
    let selection =
        selected.lock().map_err(|_| anyhow::anyhow!("Clipboard selection unavailable"))?.clone();
    let rows = entries
        .into_iter()
        .map(|entry| crate::ClipboardHistoryRow {
            selected: selection.contains(&entry.url),
            url: entry.url.into(),
        })
        .collect::<Vec<_>>();
    let count = rows.iter().filter(|row| row.selected).count() as i32;
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = window.upgrade() {
            window.set_clipboard_history_links(ModelRc::new(VecModel::from(rows)));
            window.set_clipboard_history_selected(count);
        }
    });
    Ok(())
}

const MAX_BATCH_URLS: usize = 100;

#[derive(Debug, PartialEq, Eq)]
struct BatchUrl {
    line_number: usize,
    url: String,
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedBatchUrls {
    urls: Vec<BatchUrl>,
    issues: Vec<String>,
}

fn parse_batch_urls(value: &str) -> std::result::Result<ParsedBatchUrls, String> {
    let mut parsed = ParsedBatchUrls { urls: Vec::new(), issues: Vec::new() };
    let mut seen = HashSet::new();
    let mut nonempty_lines = 0;

    for (index, line) in value.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        nonempty_lines += 1;
        if nonempty_lines > MAX_BATCH_URLS {
            return Err(format!("Paste no more than {MAX_BATCH_URLS} media URLs at a time."));
        }

        match validate_url(line) {
            Ok(url) if seen.insert(url.clone()) => {
                parsed.urls.push(BatchUrl { line_number: index + 1, url });
            }
            Ok(_) => parsed.issues.push(format!("line {}: duplicate URL skipped", index + 1)),
            Err(message) => parsed.issues.push(format!("line {}: {message}", index + 1)),
        }
    }

    if parsed.urls.is_empty() {
        let detail = parsed.issues.first().map_or_else(
            || "Paste one HTTP(S) media URL per line.".to_owned(),
            |issue| format!("No valid media URLs found. {issue}."),
        );
        return Err(detail);
    }

    Ok(parsed)
}

#[derive(Clone)]
struct BatchDownloadSettings {
    presets: DownloadPresets,
    subtitle_languages: String,
    subtitle_format: SubtitleFormat,
    include_auto_subtitles: bool,
    scheduled_at: Option<i64>,
    schedule_repeat_interval_seconds: Option<i64>,
    organize_media_folders: bool,
    group_downloads_by_site: bool,
    download_directory: String,
    filename_template: String,
}

fn queued_batch_record(
    url: String,
    title: String,
    source: String,
    created_at: i64,
    settings: &BatchDownloadSettings,
) -> DownloadRecord {
    let mut record = DownloadRecord::queued(Uuid::new_v4().to_string(), url, created_at);
    record.title = title;
    record.source = source;
    record.collision_policy = settings.presets.collision_policy;
    record.priority = settings.presets.priority;
    record.video_codec = settings.presets.video_codec;
    record.video_container = settings.presets.video_container;
    record.embed_metadata = settings.presets.embed_metadata;
    record.embed_thumbnail =
        settings.presets.embed_thumbnail && settings.presets.mode == DownloadMode::AudioOnly;
    record.embed_subtitles = settings.presets.embed_subtitles;
    record.split_chapters = settings.presets.split_chapters;
    record.range_start_seconds = settings.presets.range_start_seconds;
    record.range_end_seconds = settings.presets.range_end_seconds;
    record.download_mode = settings.presets.mode;
    record.audio_format = settings.presets.audio_format;
    record.audio_quality = settings.presets.audio_quality;
    record.video_quality = settings.presets.video_quality;
    record.video_fallback_policy = settings.presets.video_fallback_policy;
    record.filename_template = settings.filename_template.clone();
    record.download_speed_limit_bytes_per_second =
        settings.presets.download_speed_limit_bytes_per_second;
    record.subtitle_languages = settings.subtitle_languages.clone();
    record.subtitle_format = settings.subtitle_format;
    record.include_auto_subtitles = settings.include_auto_subtitles;
    record.scheduled_at = settings.scheduled_at;
    record.schedule_repeat_interval_seconds = settings.schedule_repeat_interval_seconds;
    record.download_directory = organized_download_directory(
        Path::new(&settings.download_directory),
        settings.presets.mode,
        settings.organize_media_folders,
        settings.group_downloads_by_site,
        &record.url,
    )
    .to_string_lossy()
    .into_owned();
    if settings.scheduled_at.is_some() {
        record.status = "Waiting for schedule".to_owned();
    }
    record
}

fn batch_result_status(
    queued_count: usize,
    total_count: usize,
    issues: &[String],
    scheduled_at: Option<i64>,
) -> String {
    let mut message = if queued_count == 0 {
        "No media links were added.".to_owned()
    } else if let Some(timestamp) = scheduled_at {
        format!(
            "Scheduled {queued_count} of {total_count} links for {} local time.",
            format_local_schedule(timestamp)
        )
    } else {
        format!("Added {queued_count} of {total_count} links to the queue.")
    };

    if !issues.is_empty() {
        message.push_str(" Skipped: ");
        message.push_str(&issues.iter().take(4).cloned().collect::<Vec<_>>().join("; "));
        if issues.len() > 4 {
            message.push_str(&format!("; and {} more", issues.len() - 4));
        }
    }
    message
}

fn row_views(records: &[DownloadRecord]) -> Vec<DownloadRowData> {
    row_views_filtered(records, "")
}

fn row_views_filtered(records: &[DownloadRecord], query: &str) -> Vec<DownloadRowData> {
    let query = query.trim().to_lowercase();
    let mut position = 0usize;
    let mut displayed_groups = HashSet::new();
    records
        .iter()
        .filter_map(|record| {
            let queue_position = if record.status == "Queued" {
                position += 1;
                format!("#{}", position)
            } else if record.status == "Waiting for retry" {
                "Retry".to_owned()
            } else if record.status == "Waiting for schedule" {
                "Scheduled".to_owned()
            } else if record.status == "Paused" {
                "Paused".to_owned()
            } else {
                String::new()
            };
            let matches_query = query.is_empty()
                || [
                    record.title.as_str(),
                    record.source.as_str(),
                    record.url.as_str(),
                    record.status.as_str(),
                    record.output_path.as_deref().unwrap_or_default(),
                    record.error.as_deref().unwrap_or_default(),
                    record.download_mode.as_database_value(),
                    record.audio_format.as_database_value(),
                    record.audio_quality.as_database_value(),
                    record.video_quality.as_database_value(),
                    record.playlist_group_title.as_deref().unwrap_or_default(),
                ]
                .iter()
                .any(|value| value.to_lowercase().contains(&query));
            if !matches_query {
                return None;
            }
            let group_action = record.playlist_group_id.as_deref().and_then(|group_id| {
                displayed_groups
                    .insert(group_id.to_owned())
                    .then(|| playlist_group_action_label(records, group_id))
                    .flatten()
            });
            Some(row_view_with_queue_position(
                record,
                &queue_position,
                group_action.map_or("", |(action, _)| action),
                group_action.map_or("", |(_, group_id)| group_id),
            ))
        })
        .collect()
}

fn playlist_group_action_label<'a>(
    records: &'a [DownloadRecord],
    group_id: &'a str,
) -> Option<(&'static str, &'a str)> {
    let mut has_pending = false;
    let mut has_paused = false;
    for record in
        records.iter().filter(|record| record.playlist_group_id.as_deref() == Some(group_id))
    {
        match record.status.as_str() {
            "Queued"
            | "Waiting for retry"
            | "Waiting for schedule"
            | "Analyzing"
            | "Downloading"
            | "Post-processing"
            | "Pausing" => has_pending = true,
            "Paused" => has_paused = true,
            _ => {}
        }
    }
    if has_pending {
        Some(("Pause group", group_id))
    } else if has_paused {
        Some(("Resume group", group_id))
    } else {
        None
    }
}

async fn load_processing_estimates(
    store: &Store,
) -> HashMap<&'static str, crate::processing_history::ProcessingEstimate> {
    let mut estimates = HashMap::new();
    for mode in [
        DownloadMode::Video,
        DownloadMode::VideoOnly,
        DownloadMode::AudioOnly,
        DownloadMode::SubtitlesOnly,
        DownloadMode::MetadataOnly,
        DownloadMode::ThumbnailOnly,
    ] {
        match store.load_processing_estimate(mode).await {
            Ok(Some(estimate)) => {
                estimates.insert(crate::processing_history::mode_key(mode), estimate);
            }
            Ok(None) => {}
            Err(error) => warn!(%error, "load processing history"),
        }
    }
    estimates
}

fn queue_summary_with_processing(
    records: &[DownloadRecord],
    estimates: &HashMap<&'static str, crate::processing_history::ProcessingEstimate>,
) -> String {
    let summary = queue_summary_text(records);
    if records.iter().any(|r| {
        matches!(
            r.status.as_str(),
            "Paused" | "Waiting for retry" | "Waiting for schedule" | "Analyzing"
        )
    }) {
        return summary;
    }
    let work = records
        .iter()
        .filter(|r| matches!(r.status.as_str(), "Queued" | "Downloading" | "Post-processing"))
        .collect::<Vec<_>>();
    if work.is_empty() {
        return summary;
    }
    let mut processing_upper = 0u64;
    let mut processing_lower = 0u64;
    let mut minimum_samples = usize::MAX;
    let mut bytes = 0u64;
    let mut speed = 0.0f64;
    for record in work {
        let Some(estimate) =
            estimates.get(crate::processing_history::mode_key(record.download_mode))
        else {
            return summary;
        };
        processing_upper = processing_upper.saturating_add(estimate.upper_seconds);
        processing_lower = processing_lower.max(estimate.lower_seconds);
        minimum_samples = minimum_samples.min(estimate.samples);
        if record.status != "Post-processing" {
            let Some(total) = record.total_bytes else {
                return summary;
            };
            bytes = bytes
                .saturating_add(total.saturating_sub(record.downloaded_bytes.unwrap_or_default()));
            if record.status == "Downloading" {
                speed += record
                    .speed_bytes_per_second
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .unwrap_or_default();
            }
        }
    }
    if bytes > 0 && (!speed.is_finite() || speed <= 0.0) {
        return summary;
    }
    let transfer = if bytes == 0 { 0 } else { (bytes as f64 / speed).ceil() as u64 };
    let lower = transfer.max(processing_lower).div_ceil(60).max(1);
    let upper = transfer.saturating_add(processing_upper).div_ceil(60).max(lower);
    if upper > 10_080 {
        return summary;
    }
    format!(
        "{summary} · Estimated completion ~{lower}–{upper} min including processing ({minimum_samples}+ samples per mode)"
    )
}

/// Estimate transfer time from currently observed aggregate throughput.
/// Unknown sizes, paused work and processing make a whole-queue estimate unreliable.
fn queue_transfer_estimate(records: &[DownloadRecord]) -> Option<String> {
    let relevant = records
        .iter()
        .filter(|record| {
            matches!(
                record.status.as_str(),
                "Queued" | "Analyzing" | "Downloading" | "Post-processing"
            )
        })
        .collect::<Vec<_>>();
    if relevant.is_empty()
        || relevant.iter().any(|record| record.status != "Queued" && record.status != "Downloading")
    {
        return None;
    }
    let mut remaining = 0u64;
    let mut speed = 0.0f64;
    for record in relevant {
        remaining = remaining.saturating_add(
            record.total_bytes?.saturating_sub(record.downloaded_bytes.unwrap_or_default()),
        );
        if record.status == "Downloading" {
            speed += record
                .speed_bytes_per_second
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or_default();
        }
    }
    if remaining == 0 || !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    let seconds = (remaining as f64 / speed).ceil();
    if !seconds.is_finite() || seconds > 7.0 * 24.0 * 3600.0 {
        return None;
    }
    let minutes = (seconds as u64).div_ceil(60).max(1);
    Some(if minutes < 60 {
        format!("~{minutes} min transfer")
    } else {
        format!("~{}h {}m transfer", minutes / 60, minutes % 60)
    })
}

fn queue_summary_text(records: &[DownloadRecord]) -> String {
    if records.iter().any(|record| record.status == "Post-processing")
        && !records.iter().any(|record| {
            matches!(
                record.status.as_str(),
                "Queued" | "Waiting for retry" | "Waiting for schedule" | "Paused"
            )
        })
    {
        return "Post-processing active".to_owned();
    }
    let pending = records
        .iter()
        .filter(|record| {
            matches!(
                record.status.as_str(),
                "Queued" | "Waiting for retry" | "Waiting for schedule" | "Paused"
            )
        })
        .collect::<Vec<_>>();
    if pending.is_empty() {
        return queue_transfer_estimate(records).map_or_else(
            || "No pending work".to_owned(),
            |estimate| format!("Active download · {estimate} at current speed"),
        );
    }

    let mut known_sizes = 0usize;
    let mut remaining_bytes = 0u64;
    let queued_count = pending.iter().filter(|record| record.status == "Queued").count();
    let retry_count = pending.iter().filter(|record| record.status == "Waiting for retry").count();
    let scheduled_count =
        pending.iter().filter(|record| record.status == "Waiting for schedule").count();
    let paused_count = pending.iter().filter(|record| record.status == "Paused").count();
    let mut queue_labels = Vec::new();
    if queued_count > 0 {
        queue_labels.push(format!("{queued_count} queued"));
    }
    if retry_count > 0 {
        queue_labels.push(format!("{retry_count} waiting for retry"));
    }
    if scheduled_count > 0 {
        queue_labels.push(format!("{scheduled_count} scheduled"));
    }
    if paused_count > 0 {
        queue_labels.push(format!("{paused_count} paused"));
    }
    let queue_label = queue_labels.join(" · ");
    for record in &pending {
        if let Some(total_bytes) = record.total_bytes {
            known_sizes += 1;
            remaining_bytes = remaining_bytes.saturating_add(
                total_bytes.saturating_sub(record.downloaded_bytes.unwrap_or_default()),
            );
        }
    }
    let summary = if known_sizes == pending.len() {
        format!("{queue_label} · {} remaining", format_bytes(Some(remaining_bytes)))
    } else if known_sizes == 0 {
        format!("{queue_label} · size unknown")
    } else {
        let unknown_sizes = pending.len() - known_sizes;
        format!(
            "{queue_label} · {} known; {unknown_sizes} size{} unknown",
            format_bytes(Some(remaining_bytes)),
            if unknown_sizes == 1 { "" } else { "s" },
        )
    };
    if let Some(estimate) = queue_transfer_estimate(records)
        && paused_count == 0
        && retry_count == 0
        && scheduled_count == 0
    {
        format!("{summary} · {estimate} at current speed")
    } else {
        summary
    }
}

fn queue_action_state(records: &[DownloadRecord]) -> QueueActionState {
    let mut state = QueueActionState::default();
    for record in records {
        match record.status.as_str() {
            "Queued" | "Waiting for retry" | "Waiting for schedule" => {
                state.can_pause_all = true;
                state.can_cancel_all = true;
            }
            "Analyzing" | "Downloading" | "Post-processing" | "Pausing" => {
                state.can_pause_all = true;
                state.can_cancel_all = true;
            }
            "Canceling" => state.can_cancel_all = true,
            "Paused" => {
                state.can_resume_all = true;
                state.can_cancel_all = true;
            }
            "Failed" | "Interrupted" => state.can_retry_failed = true,
            _ => {}
        }
    }
    state
}

fn row_view_with_queue_position(
    record: &DownloadRecord,
    queue_position: &str,
    group_action: &str,
    group_id: &str,
) -> DownloadRowData {
    let details = if record.status == "Completed" && record.verification_summary.is_some() {
        format!("Verification · {}", record.verification_summary.as_deref().unwrap_or_default())
    } else if record.status == "Paused" && record.scheduled_at.is_some() {
        let scheduled = record.scheduled_at.map(format_local_schedule).unwrap_or_default();
        format!(
            "Paused · planned for {scheduled} local time; resume manually{}",
            record.schedule_repeat_interval_seconds.map_or_else(String::new, |interval| {
                format!(" · repeats {}", schedule_repeat_interval_label(Some(interval)))
            })
        )
    } else if record.status == "Waiting for schedule" && record.scheduled_at.is_some() {
        let scheduled = record.scheduled_at.map(format_local_schedule).unwrap_or_default();
        format!(
            "Starts {scheduled} local time · The app must be running{}",
            record.schedule_repeat_interval_seconds.map_or_else(String::new, |interval| {
                format!(
                    " · repeats {} after success",
                    schedule_repeat_interval_label(Some(interval))
                )
            })
        )
    } else if record.status == "Waiting for schedule" {
        "Scheduled time unavailable".to_owned()
    } else if record.status == "Waiting for retry" {
        let scheduled = record
            .next_retry_at
            .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0))
            .map(|timestamp| timestamp.format("%H:%M:%S UTC").to_string())
            .unwrap_or_else(|| "soon".to_owned());
        format!(
            "Retry {} scheduled for {scheduled} · {}",
            record.retry_attempts,
            record.error.as_deref().unwrap_or("temporary network issue"),
        )
    } else {
        match (
            record.status.as_str(),
            record.error.as_deref(),
            record.downloaded_bytes,
            record.total_bytes,
        ) {
            ("Failed" | "Canceled" | "Interrupted" | "Skipped", Some(error), _, _) => {
                error.to_owned()
            }
            (_, _, Some(downloaded), Some(total)) => {
                format!("{} of {}", format_bytes(Some(downloaded)), format_bytes(Some(total)))
            }
            (_, _, Some(downloaded), None) => {
                format!("{} downloaded", format_bytes(Some(downloaded)))
            }
            (_, Some(error), _, _) => error.to_owned(),
            _ => record.url.clone(),
        }
    };
    let selection = match (record.download_mode, record.selected_format_id.as_deref()) {
        (DownloadMode::Video, Some(format_id)) => format!("Video + audio · Format {format_id}"),
        (DownloadMode::VideoOnly, Some(format_id)) => format!("Video only · Format {format_id}"),
        (DownloadMode::AudioOnly, Some(format_id))
            if record.audio_format.supports_quality_setting() =>
        {
            format!(
                "Audio · {} · {} · Format {format_id}",
                record.audio_format.label(),
                record.audio_quality.label()
            )
        }
        (DownloadMode::AudioOnly, Some(format_id)) => {
            format!("Audio · {} · Format {format_id}", record.audio_format.label())
        }
        (DownloadMode::Video, None) => format!("Video · {}", record.video_quality.label()),
        (DownloadMode::VideoOnly, None) => {
            format!("Video only · {}", record.video_quality.label())
        }
        (DownloadMode::AudioOnly, None) if record.audio_format.supports_quality_setting() => {
            format!("Audio · {} · {}", record.audio_format.label(), record.audio_quality.label())
        }
        (DownloadMode::AudioOnly, None) => format!("Audio · {}", record.audio_format.label()),
        (DownloadMode::SubtitlesOnly, _) => format!(
            "Subtitles · {} · {}{}",
            record.subtitle_languages,
            record.subtitle_format.as_database_value().to_uppercase(),
            if record.include_auto_subtitles { " · auto captions" } else { " · manual captions" }
        ),
        (DownloadMode::MetadataOnly, _) => "Metadata · JSON".to_owned(),
        (DownloadMode::ThumbnailOnly, _) => "Thumbnail · Image".to_owned(),
    };
    let speed_limit = if record.download_speed_limit_bytes_per_second == 0 {
        String::new()
    } else {
        format!(
            " · Max {}",
            download_speed_limit_label(record.download_speed_limit_bytes_per_second)
        )
    };
    let playlist_group = record
        .playlist_group_title
        .as_deref()
        .filter(|title| !title.is_empty())
        .map(|title| format!("Playlist · {title} · "))
        .unwrap_or_default();
    let details = format!("{playlist_group}{selection}{speed_limit} · {details}");
    DownloadRowData {
        id: SharedString::from(record.id.as_str()),
        title: SharedString::from(record.title.as_str()),
        source: SharedString::from(record.source.as_str()),
        url: SharedString::from(record.url.as_str()),
        status: SharedString::from(record.status.as_str()),
        progress: record.progress,
        detail: SharedString::from(details),
        output_path: SharedString::from(record.output_path.as_deref().unwrap_or_default()),
        queue_position: SharedString::from(queue_position),
        priority: record.priority,
        playlist_group_id: SharedString::from(group_id),
        playlist_group_action: SharedString::from(group_action),
    }
}

fn media_format_choice_labels(
    formats: &[MediaFormatOption],
    mode: DownloadMode,
) -> Vec<SharedString> {
    let mut labels = vec![SharedString::from(AUTOMATIC_FORMAT_CHOICE)];
    let mut seen = HashSet::new();
    for format in formats.iter().filter(|format| format.supports_mode(mode)) {
        if seen.insert(format.id.as_str()) && labels.len() <= 100 {
            labels.push(format.choice_label().into());
        }
    }
    labels
}

fn selected_format_id_from_ui(
    selection: &str,
    analyzed_url: &str,
    analyzed_mode: &str,
    queued_url: &str,
    queued_mode: DownloadMode,
) -> std::result::Result<Option<String>, &'static str> {
    if selection == AUTOMATIC_FORMAT_CHOICE {
        return Ok(None);
    }
    if analyzed_url != queued_url || analyzed_mode != queued_mode.as_database_value() {
        return Err(
            "Analyze this link again in the selected download mode before choosing an exact format.",
        );
    }
    let Some((format_id, _)) = selection.split_once(" · ") else {
        return Err(
            "The selected format is invalid. Analyze the link again and choose another format.",
        );
    };
    if !is_safe_format_id(format_id) {
        return Err(
            "The selected format is invalid. Analyze the link again and choose another format.",
        );
    }
    Ok(Some(format_id.to_owned()))
}

async fn filter_duplicate_records(
    store: &Store,
    records: Vec<DownloadRecord>,
) -> (Vec<DownloadRecord>, usize) {
    if !store.load_skip_duplicate_media().await.unwrap_or(false) {
        return (records, 0);
    }
    let mut retained: Vec<DownloadRecord> = Vec::with_capacity(records.len());
    let mut skipped = 0;
    for record in records {
        if record.schedule_repeat_interval_seconds.is_some() {
            retained.push(record);
            continue;
        }
        let in_batch = record.media_id.as_deref().is_some_and(|id| {
            retained.iter().any(|other| {
                other.media_id.as_deref() == Some(id)
                    && other.source.eq_ignore_ascii_case(&record.source)
                    && other.url == record.url
                    && other.download_mode == record.download_mode
                    && other.audio_format == record.audio_format
                    && other.audio_quality == record.audio_quality
                    && other.video_quality == record.video_quality
                    && other.video_fallback_policy == record.video_fallback_policy
                    && other.video_codec == record.video_codec
                    && other.video_container == record.video_container
                    && other.embed_subtitles == record.embed_subtitles
                    && other.embed_thumbnail == record.embed_thumbnail
                    && other.embed_metadata == record.embed_metadata
                    && other.split_chapters == record.split_chapters
                    && other.range_start_seconds == record.range_start_seconds
                    && other.range_end_seconds == record.range_end_seconds
                    && other.selected_format_id == record.selected_format_id
                    && other.subtitle_languages == record.subtitle_languages
                    && other.subtitle_format == record.subtitle_format
                    && other.include_auto_subtitles == record.include_auto_subtitles
            })
        });
        let stored = match store.find_duplicate_media(&record).await {
            Ok(value) => value.is_some(),
            Err(error) => {
                warn!(%error, "check duplicate media");
                false
            }
        };
        if in_batch || stored {
            skipped += 1;
        } else {
            retained.push(record);
        }
    }
    (retained, skipped)
}

fn time_range_label(value: Option<f64>) -> String {
    value.map(|seconds| seconds.to_string()).unwrap_or_default()
}

fn time_range_is_applied(
    window: &slint::Weak<MainWindow>,
    presets: &Mutex<DownloadPresets>,
) -> bool {
    let Some(window) = window.upgrade() else {
        return false;
    };
    let Ok(presets) = presets.lock() else {
        return false;
    };
    parse_time_range_fields(window.get_range_start().as_str(), window.get_range_end().as_str())
        .is_ok_and(|(start, end)| {
            start == presets.range_start_seconds && end == presets.range_end_seconds
        })
}

fn parse_time_range_fields(
    start: &str,
    end: &str,
) -> std::result::Result<(Option<f64>, Option<f64>), String> {
    let parse = |value: &str| -> std::result::Result<Option<f64>, String> {
        if value.trim().is_empty() {
            return Ok(None);
        }
        value
            .trim()
            .parse::<f64>()
            .map(Some)
            .map_err(|_| "Enter time values in seconds, or leave them blank.".to_owned())
    };
    let range = (parse(start)?, parse(end)?);
    validate_time_range(range.0, range.1)?;
    Ok(range)
}

fn video_codec_label(codec: VideoCodecPreference) -> &'static str {
    match codec {
        VideoCodecPreference::Automatic => "Automatic",
        VideoCodecPreference::H264 => "H.264",
        VideoCodecPreference::H265 => "H.265",
        VideoCodecPreference::Vp9 => "VP9",
        VideoCodecPreference::Av1 => "AV1",
    }
}

fn video_codec_from_label(label: &str) -> Option<VideoCodecPreference> {
    match label {
        "Automatic" => Some(VideoCodecPreference::Automatic),
        "H.264" => Some(VideoCodecPreference::H264),
        "H.265" => Some(VideoCodecPreference::H265),
        "VP9" => Some(VideoCodecPreference::Vp9),
        "AV1" => Some(VideoCodecPreference::Av1),
        _ => None,
    }
}

fn video_container_label(container: VideoContainer) -> &'static str {
    match container {
        VideoContainer::Automatic => "Automatic",
        VideoContainer::Mp4 => "MP4",
        VideoContainer::Mkv => "MKV",
        VideoContainer::Webm => "WebM",
    }
}

fn video_fallback_label(policy: crate::model::VideoFallbackPolicy) -> &'static str {
    use crate::model::VideoFallbackPolicy::*;
    match policy {
        Strict => "Strict",
        Lower => "Lower",
        LowerThenBest => "Lower then best",
    }
}

fn video_fallback_from_label(label: &str) -> Option<crate::model::VideoFallbackPolicy> {
    use crate::model::VideoFallbackPolicy::*;
    match label {
        "Strict" => Some(Strict),
        "Lower" => Some(Lower),
        "Lower then best" => Some(LowerThenBest),
        _ => None,
    }
}

fn video_container_from_label(label: &str) -> Option<VideoContainer> {
    match label {
        "Automatic" => Some(VideoContainer::Automatic),
        "MP4" => Some(VideoContainer::Mp4),
        "MKV" => Some(VideoContainer::Mkv),
        "WebM" => Some(VideoContainer::Webm),
        _ => None,
    }
}

fn collision_policy_label(policy: FileCollisionPolicy) -> &'static str {
    match policy {
        FileCollisionPolicy::Preserve => "Preserve",
        FileCollisionPolicy::Replace => "Replace",
        FileCollisionPolicy::SeparateCopy => "Separate copy",
    }
}

fn collision_policy_from_label(label: &str) -> Option<FileCollisionPolicy> {
    match label {
        "Preserve" => Some(FileCollisionPolicy::Preserve),
        "Replace" => Some(FileCollisionPolicy::Replace),
        "Separate copy" => Some(FileCollisionPolicy::SeparateCopy),
        _ => None,
    }
}

fn saved_download_preset_model(presets: &[NamedDownloadPreset]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        presets.iter().map(|preset| SharedString::from(preset.name.as_str())).collect::<Vec<_>>(),
    ))
}

async fn prepare_recurring_run_output_directory(record: &DownloadRecord) -> Result<PathBuf> {
    let base_directory = PathBuf::from(&record.download_directory);
    if record.schedule_repeat_interval_seconds.is_none() {
        return Ok(base_directory);
    }
    let run_directory = base_directory.join("Scheduled Runs").join(&record.id);
    let directory_for_worker = run_directory.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&directory_for_worker).with_context(|| {
            format!("create recurring download folder {}", directory_for_worker.display())
        })?;
        Ok(run_directory)
    })
    .await
    .context("join recurring download folder creation")?
}

fn next_recurring_download(completed: &DownloadRecord) -> Result<Option<DownloadRecord>> {
    let Some(interval_seconds) = completed.schedule_repeat_interval_seconds else {
        return Ok(None);
    };
    anyhow::ensure!(
        is_supported_schedule_repeat_interval(interval_seconds),
        "unsupported scheduled download repeat interval"
    );
    let next_at = completed
        .updated_at
        .checked_add(interval_seconds)
        .context("next recurring download timestamp overflow")?;
    let mut next = DownloadRecord::queued(
        Uuid::new_v4().to_string(),
        completed.url.clone(),
        completed.updated_at,
    );
    next.priority = completed.priority;
    next.playlist_index = completed.playlist_index;
    next.output_playlist_index = completed.output_playlist_index;
    next.playlist_concurrency_limit = completed.playlist_concurrency_limit;
    next.playlist_group_id = completed.playlist_group_id.clone();
    next.playlist_group_title = completed.playlist_group_title.clone();
    next.download_mode = completed.download_mode;
    next.subtitle_languages = completed.subtitle_languages.clone();
    next.subtitle_format = completed.subtitle_format;
    next.include_auto_subtitles = completed.include_auto_subtitles;
    next.audio_format = completed.audio_format;
    next.audio_quality = completed.audio_quality;
    next.video_quality = completed.video_quality;
    next.video_fallback_policy = completed.video_fallback_policy;
    next.selected_format_id = completed.selected_format_id.clone();
    next.download_speed_limit_bytes_per_second = completed.download_speed_limit_bytes_per_second;
    next.queue_rule_host_limit = completed.queue_rule_host_limit;
    next.filename_template = completed.filename_template.clone();
    next.separate_playlist_folder = completed.separate_playlist_folder;
    next.collision_policy = completed.collision_policy;
    next.video_codec = completed.video_codec;
    next.video_container = completed.video_container;
    next.embed_metadata = completed.embed_metadata;
    next.embed_thumbnail = completed.embed_thumbnail;
    next.embed_subtitles = completed.embed_subtitles;
    next.split_chapters = completed.split_chapters;
    next.range_start_seconds = completed.range_start_seconds;
    next.range_end_seconds = completed.range_end_seconds;
    next.download_directory = completed.download_directory.clone();
    next.title = completed.title.clone();
    next.source = completed.source.clone();
    next.status = "Waiting for schedule".to_owned();
    next.scheduled_at = Some(next_at);
    next.schedule_repeat_interval_seconds = Some(interval_seconds);
    Ok(Some(next))
}

fn set_palette_shortcut_fields(
    window: &MainWindow,
    shortcut: &crate::command_palette::PaletteShortcut,
) {
    window.set_palette_shortcut_control(shortcut.control);
    window.set_palette_shortcut_alt(shortcut.alt);
    window.set_palette_shortcut_shift(shortcut.shift);
    window.set_palette_shortcut_key(shortcut.key.to_string().into());
}

fn palette_command_rows(query: &str) -> ModelRc<crate::PaletteCommand> {
    let rows = crate::command_palette::search(query)
        .into_iter()
        .map(|command| crate::PaletteCommand {
            id: command.id.into(),
            title: command.title.into(),
            description: command.description.into(),
        })
        .collect::<Vec<_>>();
    ModelRc::new(VecModel::from(rows))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn parse_local_schedule(value: &str, current_timestamp: i64) -> Result<i64> {
    let local_datetime = chrono::NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M")
        .context("Enter a local date and time as YYYY-MM-DD HH:MM.")?;
    let local_datetime = match local_datetime.and_local_timezone(chrono::Local) {
        chrono::LocalResult::Single(datetime) => datetime,
        chrono::LocalResult::Ambiguous(_, _) => {
            anyhow::bail!(
                "That local time occurs twice during a daylight-saving change; choose another time."
            );
        }
        chrono::LocalResult::None => {
            anyhow::bail!(
                "That local time does not exist during a daylight-saving change; choose another time."
            );
        }
    };
    let timestamp = local_datetime.timestamp();
    if timestamp <= current_timestamp {
        anyhow::bail!("Choose a future local date and time.");
    }
    Ok(timestamp)
}

fn format_local_schedule(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|datetime| {
            datetime.with_timezone(&chrono::Local).format("%b %d, %Y %H:%M").to_string()
        })
        .unwrap_or_else(|| "an unknown time".to_owned())
}

fn app_update_cache_directory() -> Result<PathBuf> {
    let project_dirs =
        ProjectDirs::from("com", env!("YT_SAVE_PUBLISHER"), env!("YT_SAVE_PRODUCT_NAME"))
            .context("determine the per-user update cache directory")?;
    let directory = project_dirs.cache_dir().join("app-updates");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("create application update cache {}", directory.display()))?;
    Ok(directory)
}

fn app_update_notes_preview(body: &str) -> String {
    let mut text = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join(" · ");
    text.retain(|character| !character.is_control() || character == '\t');
    const MAX_NOTES_CHARS: usize = 520;
    if text.chars().count() > MAX_NOTES_CHARS {
        text = text.chars().take(MAX_NOTES_CHARS).collect::<String>();
        text.push('…');
    }
    text
}

fn installer_kind_label(kind: InstallerKind) -> &'static str {
    match kind {
        InstallerKind::Msi => "MSI",
        InstallerKind::SetupExe | InstallerKind::SetupExeCurrentUser => "Inno Setup",
    }
}

fn open_release_page(value: &str) -> Result<()> {
    let url = url::Url::parse(value).context("parse the application release page URL")?;
    anyhow::ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("github.com")
            && url.path().starts_with(&format!(
                "/{}/{}/releases/tag/",
                env!("YT_SAVE_GITHUB_OWNER"),
                env!("YT_SAVE_GITHUB_REPOSITORY")
            )),
        "the application release page did not match the configured GitHub repository"
    );
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd.exe");
        command.args(["/C", "start", "", url.as_str()]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(url.as_str());
        command
    };
    command.spawn().context("open the official application release page")?;
    Ok(())
}

fn validate_download_directory(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        anyhow::bail!("choose an absolute save-folder path");
    }
    let metadata =
        std::fs::metadata(path).with_context(|| format!("read save folder {}", path.display()))?;
    if !metadata.is_dir() {
        anyhow::bail!("{} is not a folder", path.display());
    }
    std::fs::canonicalize(path).with_context(|| format!("resolve save folder {}", path.display()))
}

fn playlist_folder_component(title: &str, subscription_id: &str) -> String {
    let mut component = title
        .chars()
        .map(|character| {
            if character.is_control() || "<>:\"/\\|?*".contains(character) {
                '_'
            } else {
                character
            }
        })
        .take(80)
        .collect::<String>();
    component =
        component.trim().trim_matches(|character| character == '.' || character == ' ').to_owned();
    if component.is_empty() || component == "." || component == ".." {
        component = "Playlist".to_owned();
    }
    let device_name = component.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let reserved_device = matches!(device_name.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (device_name.len() == 4
            && (device_name.starts_with("COM") || device_name.starts_with("LPT"))
            && device_name.as_bytes()[3].is_ascii_digit()
            && device_name.as_bytes()[3] != b'0');
    if reserved_device {
        component.insert(0, '_');
    }
    let suffix = subscription_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .take(32)
        .collect::<String>();
    if suffix.is_empty() {
        format!("{component} [playlist]")
    } else {
        format!("{component} [{suffix}]")
    }
}

fn create_playlist_subscription_directory(
    root: &Path,
    playlist_title: &str,
    subscription_id: &str,
) -> Result<PathBuf> {
    std::fs::create_dir_all(root)
        .with_context(|| format!("create playlist root folder {}", root.display()))?;
    let root = validate_download_directory(root)?;
    let destination = root.join(playlist_folder_component(playlist_title, subscription_id));
    std::fs::create_dir_all(&destination)
        .with_context(|| format!("create playlist folder {}", destination.display()))?;
    validate_download_directory(&destination)
}

#[cfg(windows)]
fn pick_download_directory() -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        UI::Shell::{
            BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
            SHGetPathFromIDListW,
        },
    };

    struct ComApartment;
    impl Drop for ComApartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    let initialized = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    if initialized < 0 {
        anyhow::bail!("initialize the Windows folder picker (HRESULT {initialized:#x})");
    }
    let _apartment = ComApartment;
    let title: Vec<u16> =
        "Choose the default download folder".encode_utf16().chain(Some(0)).collect();
    let mut display_name = [0u16; 260];
    let info = BROWSEINFOW {
        hwndOwner: std::ptr::null_mut(),
        pidlRoot: std::ptr::null_mut(),
        pszDisplayName: display_name.as_mut_ptr(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
        ..Default::default()
    };
    let item = unsafe { SHBrowseForFolderW(&info) };
    if item.is_null() {
        return Ok(None);
    }
    let mut selected_path = [0u16; 260];
    let resolved = unsafe { SHGetPathFromIDListW(item, selected_path.as_mut_ptr()) } != 0;
    unsafe { CoTaskMemFree(item.cast()) };
    if !resolved {
        anyhow::bail!("Windows could not resolve the selected folder path");
    }
    let length = selected_path.iter().position(|unit| *unit == 0).unwrap_or(selected_path.len());
    if length == 0 {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(OsString::from_wide(&selected_path[..length]))))
}

#[cfg(windows)]
fn pick_diagnostics_export_path() -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let filter: Vec<u16> =
        "Text files (*.txt)\0*.txt\0All files (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "Export local diagnostics".encode_utf16().chain(Some(0)).collect();
    let default_extension: Vec<u16> = "txt".encode_utf16().chain(Some(0)).collect();
    let mut file: Vec<u16> = "yt-save-diagnostics.txt".encode_utf16().chain(Some(0)).collect();
    file.resize(32_768, 0);
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: default_extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        let error = unsafe { CommDlgExtendedError() };
        if error == 0 {
            return Ok(None);
        }
        anyhow::bail!("Windows save dialog error {error:#x}");
    }
    let length = file.iter().position(|unit| *unit == 0).unwrap_or(file.len());
    if length == 0 {
        return Ok(None);
    }
    let mut path = PathBuf::from(OsString::from_wide(&file[..length]));
    if path.extension().is_none() {
        path.set_extension("txt");
    }
    Ok(Some(path))
}

#[cfg(not(windows))]
fn pick_diagnostics_export_path() -> Result<Option<PathBuf>> {
    anyhow::bail!("The native diagnostics save dialog is available in Windows builds.")
}

#[cfg(windows)]
fn pick_history_export_path() -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let filter: Vec<u16> =
        "CSV files (*.csv)\0*.csv\0All files (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "Export download history".encode_utf16().chain(Some(0)).collect();
    let default_extension: Vec<u16> = "csv".encode_utf16().chain(Some(0)).collect();
    let mut file: Vec<u16> = "yt-save-history.csv".encode_utf16().chain(Some(0)).collect();
    file.resize(32_768, 0);
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: default_extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        let error = unsafe { CommDlgExtendedError() };
        if error == 0 {
            return Ok(None);
        }
        anyhow::bail!("Windows save dialog error {error:#x}");
    }
    let length = file.iter().position(|unit| *unit == 0).unwrap_or(file.len());
    if length == 0 {
        return Ok(None);
    }
    let mut path = PathBuf::from(OsString::from_wide(&file[..length]));
    if path.extension().is_none() {
        path.set_extension("csv");
    }
    Ok(Some(path))
}

#[cfg(windows)]
fn pick_library_media_file() -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let filter: Vec<u16> = concat!(
        "Download files\0",
        "*.3g2;*.3gp;*.aac;*.ac3;*.aif;*.aiff;*.alac;*.amr;*.ape;*.asf;*.au;*.avi;*.avif;*.bmp;*.caf;*.flac;*.flv;*.gif;*.jpeg;*.jpg;*.m2ts;*.m4a;*.m4b;*.m4v;*.mka;*.mkv;*.mov;*.mp2;*.mp3;*.mp4;*.mpeg;*.mpg;*.oga;*.ogg;*.ogv;*.opus;*.png;*.ra;*.rm;*.srt;*.ts;*.vtt;*.wav;*.webm;*.webp;*.wma;*.wmv\0\0"
    )
    .encode_utf16()
    .collect();
    let title: Vec<u16> = "Locate moved download file".encode_utf16().chain(Some(0)).collect();
    let mut file = vec![0u16; 32_768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        let error = unsafe { CommDlgExtendedError() };
        if error == 0 {
            return Ok(None);
        }
        anyhow::bail!("Windows media file dialog error {error:#x}");
    }
    let length = file.iter().position(|unit| *unit == 0).unwrap_or(file.len());
    if length == 0 {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(OsString::from_wide(&file[..length]))))
}

#[cfg(not(windows))]
fn pick_library_media_file() -> Result<Option<PathBuf>> {
    anyhow::bail!("the native media file picker is available in Windows builds")
}

#[cfg(not(windows))]
fn pick_history_export_path() -> Result<Option<PathBuf>> {
    anyhow::bail!("the native CSV save dialog is available in Windows builds")
}

#[cfg(not(windows))]
fn pick_download_directory() -> Result<Option<PathBuf>> {
    anyhow::bail!("the native folder picker is available in Windows builds")
}

fn open_folder(path: &PathBuf) -> Result<()> {
    let mut command = if cfg!(windows) {
        let mut command = Command::new("explorer.exe");
        command.arg(path);
        command
    } else if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.arg(path);
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    };
    command.spawn().context("launch file manager")?;
    Ok(())
}

fn validate_output_file(path: &Path) -> Result<()> {
    if !path.is_file() {
        anyhow::bail!("file does not exist at {}", path.display());
    }
    Ok(())
}

fn has_supported_media_extension(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "3g2"
            | "3gp"
            | "aac"
            | "ac3"
            | "aif"
            | "aiff"
            | "alac"
            | "amr"
            | "ape"
            | "asf"
            | "au"
            | "avi"
            | "avif"
            | "bmp"
            | "caf"
            | "flac"
            | "flv"
            | "gif"
            | "jpeg"
            | "jpg"
            | "json"
            | "m2ts"
            | "m4a"
            | "m4b"
            | "m4v"
            | "mka"
            | "mkv"
            | "mov"
            | "mp2"
            | "mp3"
            | "mp4"
            | "mpeg"
            | "mpg"
            | "oga"
            | "ogg"
            | "ogv"
            | "opus"
            | "png"
            | "ra"
            | "rm"
            | "ts"
            | "wav"
            | "webm"
            | "webp"
            | "wma"
            | "wmv"
            | "srt"
            | "vtt"
    )
}

fn open_file(path: &Path) -> Result<()> {
    validate_output_file(path)?;

    open_with_platform_handler(path)
}

fn reveal_file(path: &Path) -> Result<()> {
    validate_output_file(path)?;
    reveal_with_platform_file_manager(path)
}

#[cfg(windows)]
fn reveal_with_platform_file_manager(path: &Path) -> Result<()> {
    let selection = format!("/select,{}", path.display());
    Command::new("explorer.exe")
        .arg(selection)
        .spawn()
        .context("launch Explorer for the selected media file")?;
    Ok(())
}

#[cfg(not(windows))]
fn reveal_with_platform_file_manager(path: &Path) -> Result<()> {
    let parent =
        path.parent().ok_or_else(|| anyhow::anyhow!("media file has no containing folder"))?;
    open_folder(&parent.to_path_buf())
}

#[cfg(windows)]
fn open_with_platform_handler(path: &Path) -> Result<()> {
    use std::ffi::OsStr;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    // ShellExecuteW opens the file through its registered Windows association.
    let operation = wide_null_terminated(OsStr::new("open"));
    let file = wide_null_terminated(path.as_os_str());
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) <= 32 {
        anyhow::bail!("Windows could not open the file (ShellExecute error {})", result as isize);
    }
    Ok(())
}

#[cfg(not(windows))]
fn open_with_platform_handler(path: &Path) -> Result<()> {
    let mut command =
        if cfg!(target_os = "macos") { Command::new("open") } else { Command::new("xdg-open") };
    command.arg(path).spawn().context("launch the default media player")?;
    Ok(())
}

#[cfg(windows)]
fn wide_null_terminated(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(Some(0)).collect()
}

struct AppPaths {
    database: PathBuf,
    downloads: PathBuf,
    data_local: PathBuf,
}

impl AppPaths {
    fn discover() -> Result<Self> {
        let project_dirs =
            ProjectDirs::from("com", env!("YT_SAVE_PUBLISHER"), env!("YT_SAVE_PRODUCT_NAME"))
                .context("determine the Yt Save application-data directory")?;
        let downloads = UserDirs::new()
            .and_then(|user_dirs| user_dirs.download_dir().map(PathBuf::from))
            .unwrap_or_else(|| project_dirs.data_local_dir().join("Downloads"))
            .join("Yt Save");
        let data_local = project_dirs.data_local_dir().to_owned();
        Ok(Self { database: data_local.join("library.sqlite3"), downloads, data_local })
    }
}

#[cfg(test)]
mod tests;

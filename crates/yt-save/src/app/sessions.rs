//! Session management for the desktop panel.
use super::*;
use crate::{
    SessionJobRow, SessionRow,
    persistence::{DownloadSessionSettings, SessionAnnotation},
};

async fn refresh(
    store: &Store,
    window: &slint::Weak<MainWindow>,
    selected: &Arc<Mutex<Option<String>>>,
    events: &mpsc::UnboundedSender<UiEvent>,
) {
    let result = async {
        let sessions = store.list_download_sessions().await?;
        let annotations = store.list_session_annotations().await?;
        let id =
            selected.lock().map_err(|_| anyhow::anyhow!("session selection unavailable"))?.clone();
        let id = id.filter(|id| sessions.iter().any(|session| &session.id == id));
        let selected_annotation =
            id.as_ref().and_then(|id| annotations.get(id)).cloned().unwrap_or_default();
        let ids = match id.as_ref() {
            Some(id) => store.list_session_download_ids(id.clone()).await?,
            None => Vec::new(),
        };
        let ids = ids.into_iter().collect::<HashSet<_>>();
        let jobs = store
            .list_downloads()
            .await?
            .into_iter()
            .filter(|job| ids.contains(&job.id))
            .map(|job| SessionJobRow { label: job.title.into(), status: job.status.into() })
            .collect::<Vec<_>>();
        let rows = sessions
            .into_iter()
            .map(|session| {
                let s = session.stats;
                let annotation = annotations.get(&session.id).cloned().unwrap_or_default();
                SessionRow {
                    id: session.id.into(),
                    label: session.name.into(),
                    notes: annotation.notes.into(),
                    tags: annotation.tags.into(),
                    summary: format!(
                        "{} total · {} queued · {} active · {} complete · {} failed · {} other",
                        s.total, s.queued, s.active, s.completed, s.failed, s.other
                    )
                    .into(),
                }
            })
            .collect::<Vec<_>>();
        Ok::<_, anyhow::Error>((id, rows, jobs, selected_annotation))
    }
    .await;
    match result {
        Ok((id, rows, jobs, annotation)) => {
            let weak = window.clone();
            let selection = selected.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if selection.lock().ok().as_deref() != Some(&id) {
                    return;
                }
                if let Some(window) = weak.upgrade() {
                    let new_id = id.unwrap_or_default();
                    // Routine queue/session refreshes must preserve edits in progress.
                    if window.get_session_selected_id().as_str() != new_id {
                        window.set_session_annotation_notes(annotation.notes.into());
                        window.set_session_annotation_tags(annotation.tags.into());
                        window.set_session_selected_id(new_id.into());
                    }
                    window.set_session_rows(ModelRc::new(VecModel::from(rows)));
                    window.set_session_job_rows(ModelRc::new(VecModel::from(jobs)));
                }
            });
        }
        Err(error) => {
            error!(%error, "refresh download sessions");
            let _ = events.send(UiEvent::Status(format!("Could not load sessions: {error}")));
        }
    }
}

fn message(window: &slint::Weak<MainWindow>, text: String) {
    let weak = window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = weak.upgrade() {
            window.set_session_message(text.into());
        }
    });
}

fn capture(
    window: &MainWindow,
    presets: &Mutex<DownloadPresets>,
    template: &Mutex<String>,
) -> Result<DownloadSessionSettings> {
    let presets = *presets.lock().map_err(|_| anyhow::anyhow!("download settings unavailable"))?;
    let filename_template =
        template.lock().map_err(|_| anyhow::anyhow!("filename template unavailable"))?.clone();
    Ok(DownloadSessionSettings {
        presets,
        download_directory: window.get_download_directory().to_string(),
        filename_template,
        subtitle_languages: window.get_subtitle_languages().to_string(),
        subtitle_format: SubtitleFormat::from_database_value(window.get_subtitle_format().as_str())
            .unwrap_or_default(),
        include_auto_subtitles: window.get_include_auto_subtitles(),
        organize_media_folders: window.get_organize_media_folders(),
        group_downloads_by_site: window.get_group_downloads_by_site(),
    })
}

fn apply(window: &MainWindow, settings: &DownloadSessionSettings) {
    let p = settings.presets;
    window.set_organize_media_folders(settings.organize_media_folders);
    window.set_group_downloads_by_site(settings.group_downloads_by_site);
    window.set_filename_template(settings.filename_template.clone().into());
    window.set_download_directory(settings.download_directory.clone().into());
    window.set_audio_only(p.mode == DownloadMode::AudioOnly);
    window.set_video_only(p.mode == DownloadMode::VideoOnly);
    window.set_subtitle_only(p.mode == DownloadMode::SubtitlesOnly);
    window.set_metadata_only(p.mode == DownloadMode::MetadataOnly);
    window.set_thumbnail_only(p.mode == DownloadMode::ThumbnailOnly);
    window.set_collision_policy(collision_policy_label(p.collision_policy).into());
    window.set_video_codec(video_codec_label(p.video_codec).into());
    window.set_video_container(video_container_label(p.video_container).into());
    window.set_range_start(time_range_label(p.range_start_seconds).into());
    window.set_range_end(time_range_label(p.range_end_seconds).into());
    window.set_embed_metadata(p.embed_metadata);
    window.set_embed_thumbnail(p.embed_thumbnail);
    window.set_embed_subtitles(p.embed_subtitles);
    window.set_split_chapters(p.split_chapters);
    window.set_audio_format(p.audio_format.as_database_value().into());
    window.set_audio_quality(p.audio_quality.as_database_value().into());
    window.set_video_quality(p.video_quality.label().into());
    window.set_video_fallback_policy(video_fallback_label(p.video_fallback_policy).into());
    window.set_download_speed_limit(
        download_speed_limit_label(p.download_speed_limit_bytes_per_second).into(),
    );
    window.set_subtitle_languages(settings.subtitle_languages.clone().into());
    window.set_subtitle_format(settings.subtitle_format.as_database_value().into());
    window.set_include_auto_subtitles(settings.include_auto_subtitles);
}

pub(super) fn install(
    window: &MainWindow,
    store: Store,
    handle: tokio::runtime::Handle,
    events: mpsc::UnboundedSender<UiEvent>,
    presets: Arc<Mutex<DownloadPresets>>,
    template: Arc<Mutex<String>>,
) {
    let selected = Arc::new(Mutex::new(None::<String>));
    let weak = window.as_weak();
    let initial_store = store.clone();
    let initial_selected = selected.clone();
    let initial_events = events.clone();
    let initial_weak = weak.clone();
    handle.spawn(async move {
        refresh(&initial_store, &initial_weak, &initial_selected, &initial_events).await;
    });

    let create_store = store.clone();
    let create_selected = selected.clone();
    let create_weak = weak.clone();
    let create_handle = handle.clone();
    let create_events = events.clone();
    let create_presets = presets.clone();
    let create_template = template.clone();
    window.on_session_create_requested(move |name| {
        let Some(window) = create_weak.upgrade() else { return };
        let settings = match capture(&window, &create_presets, &create_template) {
            Ok(settings) => settings,
            Err(error) => {
                message(&create_weak, error.to_string());
                return;
            }
        };
        let store = create_store.clone();
        let selected = create_selected.clone();
        let weak = create_weak.clone();
        let events = create_events.clone();
        let name = name.to_string();
        create_handle.spawn(async move {
            match store.create_download_session(name, settings, now()).await {
                Ok(session) => {
                    if let Ok(mut id) = selected.lock() {
                        *id = Some(session.id);
                    }
                    message(&weak, "Session created from current settings.".into());
                    refresh(&store, &weak, &selected, &events).await;
                }
                Err(error) => {
                    error!(%error, "create download session");
                    message(&weak, format!("Could not create session: {error}"));
                }
            }
        });
    });

    let select_store = store.clone();
    let select_state = selected.clone();
    let select_weak = weak.clone();
    let select_handle = handle.clone();
    let select_events = events.clone();
    window.on_session_select_requested(move |id| {
        if let Ok(mut selection) = select_state.lock() {
            *selection = (!id.is_empty()).then(|| id.to_string());
        }
        let store = select_store.clone();
        let selected = select_state.clone();
        let weak = select_weak.clone();
        let events = select_events.clone();
        select_handle.spawn(async move {
            refresh(&store, &weak, &selected, &events).await;
        });
    });

    let annotation_store = store.clone();
    let annotation_selected = selected.clone();
    let annotation_weak = weak.clone();
    let annotation_handle = handle.clone();
    let annotation_events = events.clone();
    window.on_session_annotation_save_requested(move |id, notes, tags| {
        let store = annotation_store.clone();
        let selected = annotation_selected.clone();
        let weak = annotation_weak.clone();
        let events = annotation_events.clone();
        let annotation = SessionAnnotation {
            session_id: id.to_string(),
            notes: notes.to_string(),
            tags: tags.to_string(),
            updated_at: now(),
        };
        let submitted = annotation.clone();
        annotation_handle.spawn(async move {
            match store.set_session_annotation(annotation).await {
                Ok(true) => {
                    if let Ok(Some(saved)) =
                        store.session_annotation(submitted.session_id.clone()).await
                    {
                        let ui_weak = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = ui_weak.upgrade()
                                && window.get_session_selected_id().as_str() == submitted.session_id
                                && window.get_session_annotation_notes().as_str() == submitted.notes
                                && window.get_session_annotation_tags().as_str() == submitted.tags
                            {
                                window.set_session_annotation_notes(saved.notes.into());
                                window.set_session_annotation_tags(saved.tags.into());
                            }
                        });
                    }
                    message(&weak, "Session notes and tags saved.".into());
                    refresh(&store, &weak, &selected, &events).await;
                }
                Ok(false) => message(&weak, "Session was removed or annotations changed.".into()),
                Err(error) => {
                    error!(%error, "save session annotations");
                    message(&weak, format!("Could not save session notes: {error}"));
                }
            }
        });
    });

    let assign_store = store.clone();
    let assign_state = selected.clone();
    let assign_weak = weak.clone();
    let assign_handle = handle.clone();
    let assign_events = events.clone();
    window.on_session_assign_requested(move |id| {
        let store = assign_store.clone();
        let selected = assign_state.clone();
        let weak = assign_weak.clone();
        let events = assign_events.clone();
        let id = id.to_string();
        assign_handle.spawn(async move {
            match store.assign_unassigned_queued_to_session(id).await {
                Ok(count) => message(&weak, format!("Assigned {count} unassigned queued jobs.")),
                Err(error) => {
                    error!(%error, "assign queued session jobs");
                    message(&weak, format!("Could not assign jobs: {error}"));
                }
            }
            refresh(&store, &weak, &selected, &events).await;
        });
    });

    let delete_store = store.clone();
    let delete_state = selected.clone();
    let delete_weak = weak.clone();
    let delete_handle = handle.clone();
    let delete_events = events.clone();
    window.on_session_delete_requested(move |id| {
        let store = delete_store.clone();
        let selected = delete_state.clone();
        let weak = delete_weak.clone();
        let events = delete_events.clone();
        let id = id.to_string();
        delete_handle.spawn(async move {
            match store.delete_download_session(id.clone()).await {
                Ok(true) => {
                    if let Ok(mut current) = selected.lock()
                        && current.as_ref() == Some(&id)
                    {
                        *current = None;
                    }
                    message(&weak, "Session removed. Downloads and files were preserved.".into());
                }
                Ok(false) => message(&weak, "Session no longer exists.".into()),
                Err(error) => {
                    error!(%error, "delete download session");
                    message(&weak, format!("Could not remove session: {error}"));
                }
            }
            refresh(&store, &weak, &selected, &events).await;
        });
    });

    let apply_store = store;
    let apply_weak = weak;
    let apply_handle = handle;
    window.on_session_apply_requested(move |id| {
        let store = apply_store.clone();
        let weak = apply_weak.clone();
        let id = id.to_string();
        let presets = presets.clone();
        let template = template.clone();
        apply_handle.spawn(async move {
            let result = async {
                let session = store
                    .list_download_sessions()
                    .await?
                    .into_iter()
                    .find(|s| s.id == id)
                    .context("session no longer exists")?;
                let settings = session.settings;
                let path = PathBuf::from(&settings.download_directory);
                tokio::task::spawn_blocking(move || validate_download_directory(&path))
                    .await
                    .context("join destination validation")??;
                store.set_download_presets(settings.presets, now()).await?;
                store.set_filename_template(settings.filename_template.clone(), now()).await?;
                store
                    .set_subtitle_preferences(
                        settings.subtitle_languages.clone(),
                        settings.subtitle_format,
                        settings.include_auto_subtitles,
                        now(),
                    )
                    .await?;
                store.set_organize_media_folders(settings.organize_media_folders, now()).await?;
                store.set_group_downloads_by_site(settings.group_downloads_by_site, now()).await?;
                store
                    .set_default_download_directory(settings.download_directory.clone(), now())
                    .await?;
                Ok::<_, anyhow::Error>(settings)
            }
            .await;
            match result {
                Ok(settings) => {
                    let ui_weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = ui_weak.upgrade() {
                            if let Ok(mut current) = presets.lock() {
                                *current = settings.presets;
                            }
                            if let Ok(mut current) = template.lock() {
                                *current = settings.filename_template.clone();
                            }
                            apply(&window, &settings);
                            window.set_session_message(
                                "Session defaults applied to new downloads.".into(),
                            );
                        }
                    });
                }
                Err(error) => {
                    error!(%error, "apply session defaults");
                    message(&weak, format!("Could not apply session: {error}"));
                }
            }
        });
    });
}

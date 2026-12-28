use super::{UiEvent, now};
use crate::{
    MainWindow,
    dependencies::DependencyPaths,
    local_metadata::{self, LocalMediaInfo, MediaTags},
    persistence::Store,
};
use anyhow::{Context, Result};
use slint::{ComponentHandle, SharedString};
use std::path::{Path, PathBuf};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tracing::error;
use uuid::Uuid;

async fn local_path(store: &Store, id: &str) -> Result<PathBuf> {
    let record = store
        .list_downloads()
        .await?
        .into_iter()
        .find(|record| record.id == id && record.status == "Completed")
        .context("This completed library item no longer exists.")?;
    record.output_path.map(PathBuf::from).context("This library item has no local file.")
}

fn changed_tags(values: [String; 7], info: &LocalMediaInfo) -> MediaTags {
    let keys = ["title", "artist", "album", "track", "date", "description", "comment"];
    let mut changes = values.into_iter().zip(keys).map(|(value, key)| {
        let old = info.tags.get(key).map(String::as_str).unwrap_or("");
        (value != old).then_some(value)
    });
    MediaTags {
        title: changes.next().flatten(),
        artist: changes.next().flatten(),
        album: changes.next().flatten(),
        track: changes.next().flatten(),
        date: changes.next().flatten(),
        description: changes.next().flatten(),
        comment: changes.next().flatten(),
    }
}

pub(super) fn register(
    window: &MainWindow,
    store: Store,
    dependencies: DependencyPaths,
    handle: Handle,
    events: mpsc::UnboundedSender<UiEvent>,
    gate: super::operation_gate::OperationGate,
) {
    let open_store = store.clone();
    let open_dependencies = dependencies.clone();
    let open_handle = handle.clone();
    let open_window = window.as_weak();
    let open_gate = gate.clone();
    let open_events = events.clone();
    window.on_library_media_tags_open_requested(move |id| {
        let Some(operation) = super::admit_operation(&open_gate, &open_events) else {
            if let Some(window) = open_window.upgrade() {
                window.set_media_tags_busy(false);
                window.set_media_tags_id("".into());
            }
            return;
        };
        let id = id.to_string();
        let store = open_store.clone();
        let dependencies = open_dependencies.clone();
        let weak = open_window.clone();
        open_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let path = local_path(&store, &id).await?;
                local_metadata::inspect_local_media(&dependencies, Path::new(&path)).await
            }
            .await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade()
                    && window.get_media_tags_id().as_str() == id
                {
                    match result {
                        Ok(info) => {
                            let value = |key: &str| {
                                SharedString::from(
                                    info.tags.get(key).map(String::as_str).unwrap_or(""),
                                )
                            };
                            window.set_media_tags_title(value("title"));
                            window.set_media_tags_artist(value("artist"));
                            window.set_media_tags_album(value("album"));
                            window.set_media_tags_track(value("track"));
                            window.set_media_tags_date(value("date"));
                            window.set_media_tags_description(value("description"));
                            window.set_media_tags_comment(value("comment"));
                            window.set_media_tags_status(
                                info.duration_seconds
                                    .map_or_else(
                                        || "Changes are saved to a new file.".to_owned(),
                                        |seconds| {
                                            format!(
                                                "Duration {} · changes are saved to a new file.",
                                                super::format_duration(Some(seconds))
                                            )
                                        },
                                    )
                                    .into(),
                            );
                        }
                        Err(error) => {
                            error!(%error, "inspect local media metadata");
                            window.set_media_tags_status(
                                format!("Could not read tags: {error}").into(),
                            );
                            window.set_media_tags_id("".into());
                        }
                    }
                    window.set_media_tags_busy(false);
                }
            });
        });
    });
    let save_window = window.as_weak();
    window.on_library_media_tags_save_requested(move |id, title, artist, album, track, date, description, comment| {
        let Some(operation) = super::admit_operation(&gate, &events) else {
            if let Some(window) = save_window.upgrade() { window.set_media_tags_busy(false); }
            return;
        };
        let id = id.to_string();
        let values = [title, artist, album, track, date, description, comment].map(|value| value.to_string());
        let store = store.clone();
        let dependencies = dependencies.clone();
        let weak = save_window.clone();
        let events = events.clone();
        handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let path = local_path(&store, &id).await?;
                let info = local_metadata::inspect_local_media(&dependencies, &path).await?;
                let tags = changed_tags(values, &info);
                let output = local_metadata::edit_local_media(&dependencies, &path, &tags).await?;
                let registration = async {
                    let mut record = store.list_downloads().await?.into_iter().find(|record| record.id == id)
                        .context("The original library entry was removed.")?;
                    record.id = Uuid::new_v4().to_string();
                    record.output_path = Some(output.to_string_lossy().into_owned());
                    if let Some(title) = tags.title.as_ref().filter(|title| !title.is_empty()) {
                        record.title = title.clone();
                    }
                    record.created_at = now();
                    record.updated_at = now();
                    record.error = None;
                    record.playlist_group_id = None;
                    record.playlist_group_title = None;
                    record.schedule_repeat_interval_seconds = None;
                    record.chapter_paths.clear();
                    store.save_download(record).await
                }.await;
                Ok::<_, anyhow::Error>((output, registration))
            }.await;
            let (message, saved) = match result {
                Ok((output, Ok(()))) => {
                    let _ = events.send(UiEvent::Refresh);
                    (format!("Edited copy saved to {}.", output.display()), true)
                }
                Ok((output, Err(error))) => {
                    error!(%error, "register edited media copy");
                    (format!("Copy saved to {}, but it could not be added to the library: {error}", output.display()), true)
                }
                Err(error) => {
                    error!(%error, "edit local media metadata");
                    (format!("Could not save edited copy: {error}"), false)
                }
            };
            let _ = events.send(UiEvent::Status(message.clone()));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() && window.get_media_tags_id().as_str() == id {
                    window.set_media_tags_status(message.into());
                    window.set_media_tags_busy(false);
                    if saved { window.set_media_tags_id("".into()); }
                }
            });
        });
    });
}

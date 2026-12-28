use std::path::PathBuf;

use anyhow::{Context, Result};
use slint::{ComponentHandle, Weak};
use tokio::{runtime::Handle, sync::mpsc::UnboundedSender};
use tracing::error;

use crate::{MainWindow, persistence::Store};

use super::UiEvent;

pub(super) fn wire(
    window: &MainWindow,
    store: Store,
    restore_directory: PathBuf,
    configuration_directory: PathBuf,
    handle: Handle,
    events: UnboundedSender<UiEvent>,
    gate: super::operation_gate::OperationGate,
) {
    wire_portable_configuration(
        window,
        store.clone(),
        configuration_directory,
        handle.clone(),
        events.clone(),
        gate.clone(),
    );
    let window_weak = window.as_weak();
    let export_handle = handle.clone();
    let export_events = events.clone();
    let export_gate = gate.clone();
    window.on_export_database_backup_requested(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        let Some(operation) = super::admit_operation(&export_gate, &export_events) else { return };
        window.set_database_backup_in_progress(true);
        let owner_hwnd = window_owner_hwnd(&window);

        let store = store.clone();
        let events = export_events.clone();
        let window_weak = window_weak.clone();
        let _ = events
            .send(UiEvent::Status("Choose where to save the SQLite database backup…".to_owned()));
        export_handle.spawn(async move {
            let _operation = operation;
            let result = export_database_backup(store, owner_hwnd).await;
            match result {
                Ok(Some(path)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Database backup saved to {}. Site sign-in cookies were excluded.",
                        path.display()
                    )));
                }
                Ok(None) => {
                    let _ = events.send(UiEvent::Status("Database backup canceled.".to_owned()));
                }
                Err(error) => {
                    error!(error = ?error, "export SQLite database backup");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not export the database backup: {error:#}"
                    )));
                }
            }
            set_backup_in_progress(window_weak, false);
        });
    });

    let window_weak = window.as_weak();
    let restore_handle = handle.clone();
    let restore_events = events.clone();
    let stage_directory = restore_directory.clone();
    let restore_gate = gate.clone();
    window.on_stage_database_restore_requested(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        let Some(operation) = super::admit_operation(&restore_gate, &restore_events) else { return };
        window.set_database_backup_in_progress(true);
        let owner_hwnd = window_owner_hwnd(&window);
        let restore_directory = stage_directory.clone();
        let events = restore_events.clone();
        let window_weak = window_weak.clone();
        let _ = events.send(UiEvent::Status(
            "Choose a Yt Save SQLite backup to stage for the next restart…".to_owned(),
        ));
        restore_handle.spawn(async move {
            let _operation = operation;
            let result = stage_database_restore(restore_directory, owner_hwnd).await;
            let pending_update = if matches!(&result, Ok(Some(_))) { Some(true) } else { None };
            match result {
                Ok(Some(path)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Restore staged at {}. Restart Yt Save to apply it. Existing database state is unchanged until restart; saved paths remain as saved and sign-in cookies are excluded.",
                        path.display()
                    )));
                }
                Ok(None) => {
                    let _ = events.send(UiEvent::Status("Database restore canceled.".to_owned()));
                }
                Err(error) => {
                    error!(error = ?error, "stage SQLite database restore");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not stage the database restore: {error:#}"
                    )));
                }
            }
            set_restore_state(window_weak, false, pending_update);
        });
    });

    let window_weak = window.as_weak();
    let cancel_handle = handle.clone();
    let cancel_events = events.clone();
    let cancel_gate = gate;
    window.on_cancel_pending_database_restore_requested(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        let Some(operation) = super::admit_operation(&cancel_gate, &cancel_events) else { return };
        window.set_database_backup_in_progress(true);
        let restore_directory = restore_directory.clone();
        let events = cancel_events.clone();
        let window_weak = window_weak.clone();
        cancel_handle.spawn(async move {
            let _operation = operation;
            let result = Store::cancel_pending_restore(restore_directory).await;
            let pending_update = if result.is_ok() { Some(false) } else { None };
            match result {
                Ok(Some(path)) => {
                    let _ = events.send(UiEvent::Status(format!(
                        "Pending restore canceled. Its database copy was preserved at {}.",
                        path.display()
                    )));
                }
                Ok(None) => {
                    let _ = events
                        .send(UiEvent::Status("No staged database restore is pending.".to_owned()));
                }
                Err(error) => {
                    error!(error = ?error, "cancel pending SQLite database restore");
                    let _ = events.send(UiEvent::Status(format!(
                        "Could not cancel the pending restore: {error:#}"
                    )));
                }
            }
            set_restore_state(window_weak, false, pending_update);
        });
    });
}

fn wire_portable_configuration(
    window: &MainWindow,
    store: Store,
    configuration_directory: PathBuf,
    handle: Handle,
    events: UnboundedSender<UiEvent>,
    gate: super::operation_gate::OperationGate,
) {
    window.set_configuration_import_pending(
        configuration_directory.join("pending-configuration.json").is_file(),
    );
    let cancel_directory = configuration_directory.clone();
    let cancel_window = window.as_weak();
    let cancel_events = events.clone();
    let cancel_gate = gate.clone();
    window.on_cancel_configuration_import_requested(move || {
        let Some(window) = cancel_window.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        let Some(_operation) = super::admit_operation(&cancel_gate, &cancel_events) else { return };
        let pending = cancel_directory.join("pending-configuration.json");
        match std::fs::remove_file(&pending) {
            Ok(()) => {
                window.set_configuration_import_pending(false);
                let _ = cancel_events
                    .send(UiEvent::Status("Staged configuration import canceled.".to_owned()));
            }
            Err(error) => {
                error!(%error, "cancel staged configuration import");
                let _ = cancel_events.send(UiEvent::Status(format!(
                    "Could not cancel configuration import: {error}"
                )));
            }
        }
    });
    let weak = window.as_weak();
    let export_store = store.clone();
    let export_handle = handle.clone();
    let export_events = events.clone();
    let export_weak = weak.clone();
    let export_gate = gate.clone();
    window.on_export_configuration_requested(move || {
        let Some(window) = export_weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        let Some(operation) = super::admit_operation(&export_gate, &export_events) else { return };
        window.set_database_backup_in_progress(true);
        let owner = window_owner_hwnd(&window);
        let store = export_store.clone();
        let events = export_events.clone();
        let weak = export_weak.clone();
        export_handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let path =
                    tokio::task::spawn_blocking(move || pick_configuration_file(owner, true))
                        .await??;
                let Some(path) = path else {
                    return Ok::<_, anyhow::Error>(false);
                };
                let contents = store.export_portable_configuration().await?;
                tokio::task::spawn_blocking(move || -> Result<()> {
                    use std::io::Write;
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)
                        .with_context(|| format!("create configuration file {}", path.display()))?;
                    file.write_all(contents.as_bytes())?;
                    file.sync_all()?;
                    Ok(())
                })
                .await??;
                Ok(true)
            }
            .await;
            let message = match result {
                Ok(true) => "Portable configuration exported.".to_owned(),
                Ok(false) => "Configuration export canceled.".to_owned(),
                Err(error) => {
                    error!(%error, "export portable configuration");
                    format!("Could not export configuration: {error:#}")
                }
            };
            let _ = events.send(UiEvent::Status(message));
            set_backup_in_progress(weak, false);
        });
    });
    window.on_import_configuration_requested(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() || !window.get_confirm_configuration_import() {
            return;
        }
        let Some(operation) = super::admit_operation(&gate, &events) else { return };
        window.set_database_backup_in_progress(true);
        let owner = window_owner_hwnd(&window);
        let configuration_directory = configuration_directory.clone();
        let events = events.clone();
        let weak = weak.clone();
        handle.spawn(async move {
            let _operation = operation;
            let result = async {
                let path =
                    tokio::task::spawn_blocking(move || pick_configuration_file(owner, false))
                        .await??;
                let Some(path) = path else {
                    return Ok::<_, anyhow::Error>(false);
                };
                let contents = tokio::task::spawn_blocking(move || -> Result<String> {
                    use std::io::Read;
                    let mut contents = String::new();
                    std::fs::File::open(&path)?.take(65_537).read_to_string(&mut contents)?;
                    anyhow::ensure!(contents.len() <= 65_536, "Configuration file exceeds 64 KiB.");
                    Ok(contents)
                })
                .await??;
                Store::validate_portable_configuration(&contents)?;
                let directory = configuration_directory.clone();
                tokio::task::spawn_blocking(move || stage_configuration(&directory, &contents))
                    .await??;
                Ok(true)
            }
            .await;
            let staged = matches!(&result, Ok(true));
            let message = match result {
                Ok(true) => {
                    "Portable configuration staged. Restart Yt Save to apply the preferences."
                        .to_owned()
                }
                Ok(false) => "Configuration import canceled.".to_owned(),
                Err(error) => {
                    error!(%error, "import portable configuration");
                    format!("Could not import configuration: {error:#}")
                }
            };
            let _ = events.send(UiEvent::Status(message));
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.set_database_backup_in_progress(false);
                    window.set_confirm_configuration_import(false);
                    if staged {
                        window.set_configuration_import_pending(true);
                    }
                }
            });
        });
    });
}

fn stage_configuration(directory: &std::path::Path, contents: &str) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(directory)?;
    let pending = directory.join("pending-configuration.json");
    let temporary = directory.join(format!(".configuration-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        publish_configuration(&temporary, &pending)
            .context("publish staged configuration; cancel the existing staged import first")?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

#[cfg(windows)]
fn publish_configuration(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let source = source.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let destination = destination.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn publish_configuration(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<()> {
    std::fs::hard_link(source, destination)
}

/// Apply a validated import before loading any in-memory preferences.
pub(super) fn apply_staged_configuration(
    store: &Store,
    directory: &std::path::Path,
    runtime: &tokio::runtime::Runtime,
) -> Result<()> {
    use std::io::Read;
    let pending = directory.join("pending-configuration.json");
    let file = match std::fs::File::open(&pending) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("open staged configuration"),
    };
    let mut contents = String::new();
    file.take(65_537).read_to_string(&mut contents)?;
    anyhow::ensure!(contents.len() <= 65_536, "Staged configuration exceeds 64 KiB.");
    Store::validate_portable_configuration(&contents)?;
    runtime.block_on(store.import_portable_configuration(&contents, super::now()))?;
    std::fs::remove_file(&pending).context("remove applied staged configuration")?;
    Ok(())
}

#[cfg(windows)]
fn pick_configuration_file(owner_hwnd: Option<isize>, save: bool) -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST,
        OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let filter = "Yt Save configuration (*.json)\0*.json\0All files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect::<Vec<_>>();
    let title =
        if save { "Export portable configuration" } else { "Import portable configuration" };
    let title = title.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let extension = "json".encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let mut file = if save {
        "yt-save-configuration.json".encode_utf16().chain(Some(0)).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    file.resize(32_768, 0);
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner_hwnd
            .map(|hwnd| hwnd as *mut std::ffi::c_void)
            .unwrap_or(std::ptr::null_mut()),
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: extension.as_ptr(),
        Flags: OFN_EXPLORER
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | if save { 0 } else { OFN_FILEMUSTEXIST },
        ..Default::default()
    };
    let selected =
        unsafe { if save { GetSaveFileNameW(&mut dialog) } else { GetOpenFileNameW(&mut dialog) } };
    if selected == 0 {
        let error = unsafe { CommDlgExtendedError() };
        if error == 0 {
            return Ok(None);
        }
        anyhow::bail!("Windows configuration file dialog error {error:#}");
    }
    let length = file.iter().position(|unit| *unit == 0).unwrap_or(file.len());
    if length == 0 {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(OsString::from_wide(&file[..length]))))
}

#[cfg(not(windows))]
fn pick_configuration_file(_: Option<isize>, _: bool) -> Result<Option<PathBuf>> {
    anyhow::bail!("The native configuration file dialog is available on Windows.")
}

async fn export_database_backup(
    store: Store,
    owner_hwnd: Option<isize>,
) -> Result<Option<PathBuf>> {
    let path = tokio::task::spawn_blocking(move || pick_backup_destination(owner_hwnd))
        .await
        .context("wait for SQLite backup save dialog")??;
    let Some(path) = path else {
        return Ok(None);
    };

    store
        .export_backup(path.clone())
        .await
        .with_context(|| format!("write SQLite database backup to {}", path.display()))?;
    Ok(Some(path))
}

async fn stage_database_restore(
    restore_directory: PathBuf,
    owner_hwnd: Option<isize>,
) -> Result<Option<PathBuf>> {
    let source = tokio::task::spawn_blocking(move || pick_restore_source(owner_hwnd))
        .await
        .context("wait for database restore open dialog")??;
    let Some(source) = source else {
        return Ok(None);
    };
    Store::stage_restore(source, restore_directory).await.map(Some)
}

#[cfg(windows)]
fn window_owner_hwnd(window: &MainWindow) -> Option<isize> {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };

    window
        .window()
        .with_winit_window(|native_window| {
            let handle = native_window.window_handle().ok()?;
            match handle.as_raw() {
                RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
                _ => None,
            }
        })
        .flatten()
}

#[cfg(not(windows))]
fn window_owner_hwnd(_: &MainWindow) -> Option<isize> {
    None
}

fn set_backup_in_progress(window: Weak<MainWindow>, in_progress: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = window.upgrade() {
            window.set_database_backup_in_progress(in_progress);
        }
    });
}

fn set_restore_state(window: Weak<MainWindow>, in_progress: bool, pending: Option<bool>) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = window.upgrade() {
            window.set_database_backup_in_progress(in_progress);
            if let Some(pending) = pending {
                window.set_database_restore_pending(pending);
            }
            if !in_progress {
                window.set_confirm_database_restore(false);
            }
        }
    });
}

#[cfg(windows)]
fn pick_backup_destination(owner_hwnd: Option<isize>) -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };

    let filter: Vec<u16> =
        concat!("SQLite backup (*.sqlite3)\0", "*.sqlite3\0", "All files (*.*)\0", "*.*\0\0")
            .encode_utf16()
            .collect();
    let title: Vec<u16> = "Export SQLite database backup".encode_utf16().chain(Some(0)).collect();
    let default_extension: Vec<u16> = "sqlite3".encode_utf16().chain(Some(0)).collect();
    let mut file: Vec<u16> = "yt-save-backup.sqlite3".encode_utf16().chain(Some(0)).collect();
    file.resize(32_768, 0);
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner_hwnd
            .map(|hwnd| hwnd as *mut std::ffi::c_void)
            .unwrap_or(std::ptr::null_mut()),
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: default_extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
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
        path.set_extension("sqlite3");
    }
    Ok(Some(path))
}

#[cfg(windows)]
fn pick_restore_source(owner_hwnd: Option<isize>) -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let filter: Vec<u16> = concat!(
        "Yt Save SQLite backup (*.sqlite3;*.db)\0",
        "*.sqlite3;*.db\0",
        "SQLite files (*.sqlite;*.sqlite3;*.db)\0",
        "*.sqlite;*.sqlite3;*.db\0",
        "All files (*.*)\0",
        "*.*\0\0"
    )
    .encode_utf16()
    .collect();
    let title: Vec<u16> =
        "Choose Yt Save database backup to restore".encode_utf16().chain(Some(0)).collect();
    let mut file = vec![0u16; 32_768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner_hwnd
            .map(|hwnd| hwnd as *mut std::ffi::c_void)
            .unwrap_or(std::ptr::null_mut()),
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
        anyhow::bail!("Windows restore file dialog error {error:#x}");
    }
    let length = file.iter().position(|unit| *unit == 0).unwrap_or(file.len());
    if length == 0 {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(OsString::from_wide(&file[..length]))))
}

#[cfg(not(windows))]
fn pick_backup_destination(_: Option<isize>) -> Result<Option<PathBuf>> {
    anyhow::bail!("the native SQLite backup save dialog is available in Windows builds")
}

#[cfg(not(windows))]
fn pick_restore_source(_: Option<isize>) -> Result<Option<PathBuf>> {
    anyhow::bail!("the native SQLite restore file dialog is available in Windows builds")
}

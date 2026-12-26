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
    handle: Handle,
    events: UnboundedSender<UiEvent>,
) {
    let window_weak = window.as_weak();
    let export_handle = handle.clone();
    let export_events = events.clone();
    window.on_export_database_backup_requested(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        window.set_database_backup_in_progress(true);
        let owner_hwnd = window_owner_hwnd(&window);

        let store = store.clone();
        let events = export_events.clone();
        let window_weak = window_weak.clone();
        let _ = events
            .send(UiEvent::Status("Choose where to save the SQLite database backup…".to_owned()));
        export_handle.spawn(async move {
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
    window.on_stage_database_restore_requested(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        window.set_database_backup_in_progress(true);
        let owner_hwnd = window_owner_hwnd(&window);
        let restore_directory = stage_directory.clone();
        let events = restore_events.clone();
        let window_weak = window_weak.clone();
        let _ = events.send(UiEvent::Status(
            "Choose a Yt Save SQLite backup to stage for the next restart…".to_owned(),
        ));
        restore_handle.spawn(async move {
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
    window.on_cancel_pending_database_restore_requested(move || {
        let Some(window) = window_weak.upgrade() else {
            return;
        };
        if window.get_database_backup_in_progress() {
            return;
        }
        window.set_database_backup_in_progress(true);
        let restore_directory = restore_directory.clone();
        let events = cancel_events.clone();
        let window_weak = window_weak.clone();
        cancel_handle.spawn(async move {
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
                RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as isize),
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

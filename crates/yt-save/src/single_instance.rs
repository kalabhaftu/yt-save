use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, SetLastError, WAIT_FAILED,
        WAIT_OBJECT_0,
    },
    System::Threading::{CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForMultipleObjects},
};

pub struct SingleInstanceGuard {
    mutex: HANDLE,
    activation: OwnedHandle,
}

impl SingleInstanceGuard {
    pub fn acquire() -> Result<Option<Self>> {
        let name = format!(
            r"Local\{}-{}-instance",
            env!("YT_SAVE_PUBLISHER"),
            env!("YT_SAVE_PRODUCT_NAME")
        );
        Self::acquire_named(&name)
    }

    fn acquire_named(name: &str) -> Result<Option<Self>> {
        // Create the shared event before the mutex. A duplicate can signal it
        // even while the first process is still constructing its window.
        let activation = create_event(Some(&format!("{name}-activate")))?;
        let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { SetLastError(0) };
        let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("create the Yt Save instance guard");
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            signal_event(&activation).context("activate the running Yt Save instance")?;
            return Ok(None);
        }
        Ok(Some(Self { mutex: handle, activation }))
    }

    pub fn listen(&self, activate: impl Fn() + Send + 'static) -> Result<ActivationListener> {
        let activation = self.activation.try_clone().context("duplicate activation event")?;
        let stop = create_event(None)?;
        let thread_stop = stop.try_clone().context("duplicate activation stop event")?;
        let thread = thread::Builder::new()
            .name("yt-save-activation".to_owned())
            .spawn(move || {
                let handles = [thread_stop.as_raw_handle(), activation.as_raw_handle()];
                loop {
                    let result = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if result == WAIT_OBJECT_0 {
                        break;
                    }
                    if result == WAIT_OBJECT_0 + 1 {
                        activate();
                    } else {
                        if result == WAIT_FAILED {
                            tracing::error!(error = %std::io::Error::last_os_error(), "wait for instance activation");
                        }
                        break;
                    }
                }
            })
            .context("start instance activation listener")?;
        Ok(ActivationListener { stop, thread: Some(thread) })
    }
}

fn create_event(name: Option<&str>) -> Result<OwnedHandle> {
    let name = name.map(|name| name.encode_utf16().chain([0]).collect::<Vec<_>>());
    let name_ptr = name.as_ref().map_or(ptr::null(), |name| name.as_ptr());
    // Auto-reset events retain a signal until the listener starts waiting.
    let handle = unsafe { CreateEventW(ptr::null(), 0, 0, name_ptr) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error()).context("create instance activation event");
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn signal_event(event: &OwnedHandle) -> Result<()> {
    if unsafe { SetEvent(event.as_raw_handle()) } == 0 {
        return Err(std::io::Error::last_os_error()).context("signal instance activation event");
    }
    Ok(())
}

pub struct ActivationListener {
    stop: OwnedHandle,
    thread: Option<JoinHandle<()>>,
}

impl Drop for ActivationListener {
    fn drop(&mut self) {
        if let Err(error) = signal_event(&self.stop) {
            // Avoid blocking the UI thread forever if the stop signal fails.
            tracing::error!(%error, "stop instance activation listener");
            return;
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("instance activation listener panicked");
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.mutex);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_instance_guard_rejects_a_second_process_and_releases_on_drop() {
        use windows_sys::Win32::{
            Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject,
        };
        let name = format!(r"Local\YtSave-test-{}", uuid::Uuid::new_v4());
        let first = SingleInstanceGuard::acquire_named(&name).unwrap().unwrap();
        assert!(SingleInstanceGuard::acquire_named(&name).unwrap().is_none());
        // A duplicate's signal survives until the primary starts listening.
        assert_eq!(
            unsafe { WaitForSingleObject(first.activation.as_raw_handle(), 0) },
            WAIT_OBJECT_0
        );
        assert_eq!(
            unsafe { WaitForSingleObject(first.activation.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        drop(first);
        assert!(SingleInstanceGuard::acquire_named(&name).unwrap().is_some());
    }
}

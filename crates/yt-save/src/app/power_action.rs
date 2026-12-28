//! Explicit, cancellable after-queue power actions. The caller must hold the
//! queue-admission gate while taking the final snapshot and executing.
use std::time::{Duration, Instant};

use anyhow::Result;

const COUNTDOWN: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PowerAction {
    #[default]
    None,
    Sleep,
    Shutdown,
}

impl PowerAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Off",
            Self::Sleep => "Sleep",
            Self::Shutdown => "Shutdown",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        [Self::None, Self::Sleep, Self::Shutdown].into_iter().find(|action| action.label() == label)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WorkState {
    pub outstanding_jobs: usize,
    pub active_workers: usize,
    pub active_tasks: usize,
    pub state_verified: bool,
    pub shutdown_or_update_started: bool,
}

impl WorkState {
    fn idle(self) -> bool {
        self.state_verified
            && self.outstanding_jobs == 0
            && self.active_workers == 0
            && self.active_tasks == 0
            && !self.shutdown_or_update_started
    }
}

/// A countdown exists only after explicit confirmation for this occurrence.
pub struct Countdown {
    action: PowerAction,
    started: Instant,
}

/// Single-use authorization, constructible only by finishing a countdown.
pub struct Permit(PowerAction);

impl Countdown {
    pub fn start(
        action: PowerAction,
        confirmed: bool,
        work: WorkState,
        now: Instant,
    ) -> Option<Self> {
        if action == PowerAction::None || !confirmed || !work.idle() {
            return None;
        }
        Some(Self { action, started: now })
    }

    pub fn remaining(&self, now: Instant) -> Duration {
        COUNTDOWN.saturating_sub(now.saturating_duration_since(self.started))
    }

    /// Cancellation drops the countdown. Recheck work immediately before finish.
    pub fn finish(self, now: Instant, work: WorkState) -> Option<Permit> {
        (self.remaining(now).is_zero() && work.idle()).then_some(Permit(self.action))
    }
}

/// Call away from the UI thread, under the admission gate. No forced close.
pub fn execute(permit: Permit) -> Result<()> {
    #[cfg(windows)]
    {
        windows::execute(permit.0)
    }
    #[cfg(not(windows))]
    {
        let _ = permit;
        anyhow::bail!("Power actions require Windows.")
    }
}

#[cfg(windows)]
mod windows {
    use super::PowerAction;
    use anyhow::{Context, Result};
    use std::{io, mem::size_of, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, HANDLE, LUID, SetLastError},
        Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
            TOKEN_QUERY,
        },
        System::{
            Power::SetSuspendState,
            Shutdown::{
                EWX_POWEROFF, ExitWindowsEx, SHTDN_REASON_FLAG_PLANNED,
                SHTDN_REASON_MAJOR_APPLICATION, SHTDN_REASON_MINOR_OTHER,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    struct Privilege {
        token: HANDLE,
        previous: TOKEN_PRIVILEGES,
    }

    impl Privilege {
        fn enable() -> Result<Self> {
            let mut token = ptr::null_mut();
            if unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                    &mut token,
                )
            } == 0
            {
                return Err(io::Error::last_os_error()).context("Open process token");
            }
            let mut luid = LUID::default();
            if unsafe { LookupPrivilegeValueW(ptr::null(), SE_SHUTDOWN_NAME, &mut luid) } == 0 {
                let error = io::Error::last_os_error();
                unsafe {
                    CloseHandle(token);
                }
                return Err(error).context("Find shutdown privilege");
            }
            let requested = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
            };
            let mut previous = TOKEN_PRIVILEGES::default();
            let mut returned = 0;
            unsafe {
                SetLastError(0);
            }
            let ok = unsafe {
                AdjustTokenPrivileges(
                    token,
                    0,
                    &requested,
                    size_of::<TOKEN_PRIVILEGES>() as u32,
                    &mut previous,
                    &mut returned,
                )
            };
            let error = unsafe { GetLastError() };
            if ok == 0 || error != 0 {
                unsafe {
                    CloseHandle(token);
                }
                return Err(io::Error::from_raw_os_error(error as i32))
                    .context("Enable existing shutdown privilege");
            }
            Ok(Self { token, previous })
        }
    }

    impl Drop for Privilege {
        fn drop(&mut self) {
            unsafe {
                if self.previous.PrivilegeCount != 0 {
                    AdjustTokenPrivileges(
                        self.token,
                        0,
                        &self.previous,
                        0,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    );
                }
                CloseHandle(self.token);
            }
        }
    }

    pub(super) fn execute(action: PowerAction) -> Result<()> {
        anyhow::ensure!(action != PowerAction::None, "No power action was selected.");
        let _privilege = Privilege::enable()?;
        match action {
            PowerAction::Sleep => {
                if !unsafe { SetSuspendState(false, false, false) } {
                    return Err(io::Error::last_os_error()).context("Request Windows sleep");
                }
            }
            PowerAction::Shutdown => {
                let reason = SHTDN_REASON_FLAG_PLANNED
                    | SHTDN_REASON_MAJOR_APPLICATION
                    | SHTDN_REASON_MINOR_OTHER;
                if unsafe { ExitWindowsEx(EWX_POWEROFF, reason) } == 0 {
                    return Err(io::Error::last_os_error()).context("Request Windows shutdown");
                }
            }
            PowerAction::None => unreachable!(),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> WorkState {
        WorkState { state_verified: true, ..Default::default() }
    }

    #[test]
    fn confirmation_and_full_countdown_are_required() {
        let now = Instant::now();
        assert!(Countdown::start(PowerAction::None, true, idle(), now).is_none());
        assert!(Countdown::start(PowerAction::Sleep, false, idle(), now).is_none());
        assert!(Countdown::start(PowerAction::Sleep, true, WorkState::default(), now).is_none());
        let countdown = Countdown::start(PowerAction::Shutdown, true, idle(), now).unwrap();
        assert_eq!(countdown.remaining(now), COUNTDOWN);
        assert!(countdown.finish(now + Duration::from_secs(29), idle()).is_none());
        let countdown = Countdown::start(PowerAction::Sleep, true, idle(), now).unwrap();
        assert!(countdown.finish(now + COUNTDOWN, idle()).is_some());
    }

    #[test]
    fn new_work_or_shutdown_invalidates_countdown() {
        let now = Instant::now();
        for work in [
            WorkState { outstanding_jobs: 1, ..idle() },
            WorkState { active_workers: 1, ..idle() },
            WorkState { active_tasks: 1, ..idle() },
            WorkState { shutdown_or_update_started: true, ..idle() },
            WorkState::default(),
        ] {
            let countdown = Countdown::start(PowerAction::Shutdown, true, idle(), now).unwrap();
            assert!(countdown.finish(now + COUNTDOWN, work).is_none());
        }
    }
}

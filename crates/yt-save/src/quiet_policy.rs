//! Optional low-impact downloading. Limits apply to newly started jobs.
use serde::{Deserialize, Serialize};

use crate::{model::normalize_download_speed_limit, queue_window::QueueWindow};

const QUIET_SPEED: u64 = 500_000;
const QUIET_CONCURRENCY: usize = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QuietPolicy {
    enabled: bool,
    window: QueueWindow,
}

impl QuietPolicy {
    /// If the window is disabled, enabled quiet mode applies at all times.
    pub(crate) fn from_inputs(
        enabled: bool,
        window_enabled: bool,
        start: &str,
        end: &str,
    ) -> Result<Self, String> {
        Ok(Self { enabled, window: QueueWindow::from_inputs(window_enabled, start, end)? })
    }

    pub(crate) fn is_valid(self) -> bool {
        self.window.is_valid()
    }

    pub(crate) fn enabled(self) -> bool {
        self.enabled
    }

    pub(crate) fn window_enabled(self) -> bool {
        self.window.enabled()
    }

    pub(crate) fn start(self) -> String {
        self.window.start()
    }

    pub(crate) fn end(self) -> String {
        self.window.end()
    }

    pub(crate) fn active_now(self) -> bool {
        self.enabled && self.is_valid() && (!self.window.enabled() || self.window.allows_now())
    }

    /// Combine with other limits without relaxing them. Call only while quiet mode is active.
    pub(crate) fn effective_concurrency(self, normal: usize) -> usize {
        normal.min(QUIET_CONCURRENCY)
    }

    /// Zero denotes unlimited. Call only while quiet mode is active.
    pub(crate) fn effective_speed(self, job_cap: u64) -> u64 {
        match normalize_download_speed_limit(job_cap) {
            0 => QUIET_SPEED,
            cap => cap.min(QUIET_SPEED),
        }
    }

    /// Errors and explicit user action results must always be surfaced separately.
    pub(crate) fn allows_nonessential_notifications(self) -> bool {
        !self.active_now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_mode_is_opt_in_and_keeps_stricter_limits() {
        assert!(!QuietPolicy::default().active_now());
        let policy = QuietPolicy::from_inputs(true, false, "22:00", "07:00").unwrap();
        assert!(policy.active_now());
        assert!(!policy.allows_nonessential_notifications());
        assert_eq!(policy.effective_concurrency(8), 1);
        assert_eq!(policy.effective_speed(0), 500_000);
        assert_eq!(policy.effective_speed(5_000_000), 500_000);
        assert_eq!(policy.effective_speed(250_000), 250_000);
        assert!(QuietPolicy::default().allows_nonessential_notifications());
        assert!(QuietPolicy::from_inputs(true, true, "25:00", "07:00").is_err());
    }
}

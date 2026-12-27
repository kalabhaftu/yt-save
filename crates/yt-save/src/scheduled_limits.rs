//! Optional limits applied to jobs starting during a daily local-time window.

use serde::{Deserialize, Serialize};

use crate::{
    model::{DOWNLOAD_SPEED_LIMIT_CHOICES, normalize_download_speed_limit},
    persistence::MAX_CONCURRENT_DOWNLOADS,
    queue_window::QueueWindow,
};

/// Existing jobs retain the limits they started with. A zero rate imposes no
/// additional cap, and a finite per-job cap is never increased.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledLimits {
    window: QueueWindow,
    concurrency: usize,
    bytes_per_second: u64,
}

impl Default for ScheduledLimits {
    fn default() -> Self {
        Self { window: QueueWindow::default(), concurrency: 1, bytes_per_second: 0 }
    }
}

impl ScheduledLimits {
    pub fn from_inputs(
        enabled: bool,
        start: &str,
        end: &str,
        concurrency: usize,
        bytes_per_second: u64,
    ) -> Result<Self, String> {
        let window = QueueWindow::from_inputs(enabled, start, end)?;
        let limits = Self { window, concurrency, bytes_per_second };
        if !limits.is_valid() {
            return Err("Choose a supported speed and a concurrency from 1 to 8.".to_owned());
        }
        Ok(limits)
    }

    pub fn is_valid(self) -> bool {
        self.window.is_valid()
            && (1..=MAX_CONCURRENT_DOWNLOADS).contains(&self.concurrency)
            && DOWNLOAD_SPEED_LIMIT_CHOICES.contains(&self.bytes_per_second)
    }

    pub fn enabled(self) -> bool {
        self.window.enabled()
    }

    pub fn start(self) -> String {
        self.window.start()
    }

    pub fn end(self) -> String {
        self.window.end()
    }

    pub fn concurrency(self) -> usize {
        self.concurrency
    }

    pub fn bytes_per_second(self) -> u64 {
        self.bytes_per_second
    }

    pub fn active_now(self) -> bool {
        self.enabled() && self.is_valid() && self.window.allows_now()
    }

    pub fn effective_speed(self, job_cap: u64) -> u64 {
        let job_cap = normalize_download_speed_limit(job_cap);
        match (job_cap, self.bytes_per_second) {
            (0, scheduled) => scheduled,
            (job, 0) => job,
            (job, scheduled) => job.min(scheduled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_limits_and_preserves_stricter_job_caps() {
        let limits = ScheduledLimits::from_inputs(true, "22:00", "07:00", 3, 2_000_000).unwrap();
        assert!(limits.is_valid());
        assert_eq!(limits.concurrency(), 3);
        assert_eq!(limits.effective_speed(0), 2_000_000);
        assert_eq!(limits.effective_speed(1_000_000), 1_000_000);
        assert_eq!(limits.effective_speed(5_000_000), 2_000_000);
        assert!(ScheduledLimits::from_inputs(true, "22:00", "07:00", 0, 0).is_err());
        assert!(ScheduledLimits::from_inputs(true, "22:00", "07:00", 9, 0).is_err());
        assert!(ScheduledLimits::from_inputs(true, "22:00", "07:00", 1, u64::MAX).is_err());
        assert!(!ScheduledLimits::default().active_now());
    }
}

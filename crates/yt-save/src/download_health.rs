//! Observed queue health. Samples contain no URLs, cookie data, or raw engine errors.
use std::collections::{HashMap, HashSet};

use crate::{
    dependencies::{DependencyReadiness, ExecutableStatus},
    model::DownloadRecord,
    network_policy::NetworkSnapshot,
};

const STALL_SECONDS: i64 = 60;
const SPEED_FRESH_SECONDS: i64 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HealthLevel {
    Idle,
    Normal,
    Attention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetworkHealth {
    Unknown,
    Offline,
    Connected,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DownloadHealth {
    pub level: HealthLevel,
    pub network: NetworkHealth,
    /// None means no recent speed measurement is available.
    pub bytes_per_second: Option<f64>,
    pub active: usize,
    pub queued: usize,
    pub waiting_for_retry: usize,
    pub processing: usize,
    pub stalled: usize,
    pub failed: usize,
    pub unavailable_dependencies: Vec<&'static str>,
}

#[derive(Clone, Debug)]
struct Observation {
    downloaded: Option<u64>,
    progress: f32,
    last_change: i64,
}

/// Retain between samples so stalls mean observed lack of progress.
#[derive(Default)]
pub(crate) struct HealthMonitor {
    downloads: HashMap<String, Observation>,
}

impl HealthMonitor {
    pub(crate) fn sample(
        &mut self,
        records: &[DownloadRecord],
        dependencies: &DependencyReadiness,
        network: &NetworkSnapshot,
        now: i64,
    ) -> DownloadHealth {
        let mut health = DownloadHealth {
            level: HealthLevel::Idle,
            network: match network {
                NetworkSnapshot::Unknown => NetworkHealth::Unknown,
                NetworkSnapshot::Offline => NetworkHealth::Offline,
                NetworkSnapshot::Connected { .. } => NetworkHealth::Connected,
            },
            bytes_per_second: None,
            active: 0,
            queued: 0,
            waiting_for_retry: 0,
            processing: 0,
            stalled: 0,
            failed: 0,
            unavailable_dependencies: Vec::new(),
        };
        for (name, status) in [
            ("yt-dlp", &dependencies.yt_dlp),
            ("Deno", &dependencies.deno),
            ("FFmpeg", &dependencies.ffmpeg),
            ("FFprobe", &dependencies.ffprobe),
        ] {
            if !matches!(status, ExecutableStatus::Ready(_)) {
                health.unavailable_dependencies.push(name);
            }
        }
        let mut speeds = Vec::new();
        let downloading = records
            .iter()
            .filter(|r| r.status == "Downloading")
            .map(|r| r.id.as_str())
            .collect::<HashSet<_>>();
        self.downloads.retain(|id, _| downloading.contains(id.as_str()));
        for record in records {
            match record.status.as_str() {
                "Downloading" => {
                    health.active += 1;
                    let observation =
                        self.downloads.entry(record.id.clone()).or_insert(Observation {
                            downloaded: record.downloaded_bytes,
                            progress: record.progress,
                            last_change: now,
                        });
                    if observation.downloaded != record.downloaded_bytes
                        || observation.progress != record.progress
                    {
                        observation.downloaded = record.downloaded_bytes;
                        observation.progress = record.progress;
                        observation.last_change = now;
                    }
                    if now < observation.last_change {
                        observation.last_change = now;
                    }
                    if now.saturating_sub(observation.last_change) >= STALL_SECONDS {
                        health.stalled += 1;
                    }
                    if now >= record.updated_at
                        && now.saturating_sub(record.updated_at) <= SPEED_FRESH_SECONDS
                        && let Some(speed) =
                            record.speed_bytes_per_second.filter(|v| v.is_finite() && *v >= 0.0)
                    {
                        speeds.push(speed);
                    }
                }
                "Analyzing" | "Pausing" | "Canceling" => health.active += 1,
                "Post-processing" => {
                    health.active += 1;
                    health.processing += 1;
                }
                "Queued" | "Waiting for schedule" => health.queued += 1,
                "Waiting for retry" => health.waiting_for_retry += 1,
                "Failed" => health.failed += 1,
                _ => {}
            }
        }
        if !speeds.is_empty() {
            health.bytes_per_second = Some(speeds.iter().sum());
        }
        health.level = if health.stalled > 0
            || health.waiting_for_retry > 0
            || health.failed > 0
            || !health.unavailable_dependencies.is_empty()
            || (health.network == NetworkHealth::Offline
                && (health.active > 0 || health.queued > 0))
        {
            HealthLevel::Attention
        } else if health.active > 0 || health.queued > 0 {
            HealthLevel::Normal
        } else {
            HealthLevel::Idle
        };
        health
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> DependencyReadiness {
        let status = ExecutableStatus::Ready("test".to_owned());
        DependencyReadiness {
            yt_dlp: status.clone(),
            deno: status.clone(),
            ffmpeg: status.clone(),
            ffprobe: status,
        }
    }

    #[test]
    fn stalls_require_observed_inactivity_and_clear_on_progress() {
        let mut monitor = HealthMonitor::default();
        let mut record = DownloadRecord::queued("1".into(), "https://example.com".into(), 10);
        record.status = "Downloading".into();
        record.speed_bytes_per_second = Some(1234.0);
        let network = NetworkSnapshot::Unknown;
        let first = monitor.sample(&[record.clone()], &ready(), &network, 10);
        assert_eq!(first.level, HealthLevel::Normal);
        assert_eq!(first.bytes_per_second, Some(1234.0));
        let stalled = monitor.sample(&[record.clone()], &ready(), &network, 70);
        assert_eq!(stalled.stalled, 1);
        assert_eq!(stalled.bytes_per_second, None);
        assert_eq!(stalled.level, HealthLevel::Attention);
        record.downloaded_bytes = Some(100);
        record.updated_at = 71;
        assert_eq!(monitor.sample(&[record], &ready(), &network, 71).stalled, 0);
    }

    #[test]
    fn reports_retry_processing_and_real_dependency_failures() {
        let mut dependencies = ready();
        dependencies.ffmpeg = ExecutableStatus::Missing;
        let mut retry = DownloadRecord::queued("1".into(), "https://example.com".into(), 0);
        retry.status = "Waiting for retry".into();
        let mut processing = retry.clone();
        processing.id = "2".into();
        processing.status = "Post-processing".into();
        let health = HealthMonitor::default().sample(
            &[retry, processing],
            &dependencies,
            &NetworkSnapshot::Offline,
            0,
        );
        assert_eq!(health.waiting_for_retry, 1);
        assert_eq!(health.processing, 1);
        assert_eq!(health.unavailable_dependencies, vec!["FFmpeg"]);
        assert_eq!(health.network, NetworkHealth::Offline);
        assert_eq!(health.level, HealthLevel::Attention);
    }
}

//! Bounded destination monitoring for active downloads. The dispatcher owns
//! pause requests and must only resume pauses recorded by this monitor.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use tokio::sync::Semaphore;

use crate::{
    disk_policy::DiskPolicy,
    storage_profiles::{StorageProfile, match_profile},
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const GIB: u64 = 1024 * 1024 * 1024;
const FAILURE_CONFIRMATIONS: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Available,
    Blocked(String),
    /// Busy, timed-out or failed probe task. Never use this to resume a job.
    Unknown(String),
}

/// One bounded blocking filesystem call at a time. A stalled OS call retains
/// its permit after timeout, preventing repeated calls from exhausting workers.
pub async fn probe(destination: PathBuf, min_free_bytes: u64) -> Observation {
    static SLOT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let slot = SLOT.get_or_init(|| Arc::new(Semaphore::new(1))).clone();
    let Ok(permit) = slot.try_acquire_owned() else {
        return Observation::Unknown("Storage check is busy.".into());
    };
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match std::fs::metadata(&destination) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Observation::Blocked("Destination is no longer a folder.".into()),
            Err(error) if destination_missing(&error) => {
                return Observation::Blocked(format!("Destination is unavailable: {error}"));
            }
            Err(error) => {
                return Observation::Unknown(format!("Cannot inspect destination: {error}"));
            }
        }
        match crate::disk_space::available_bytes(&destination) {
            Ok(bytes) => classify_space(bytes, min_free_bytes),
            Err(error) => Observation::Unknown(format!("Cannot read destination space: {error}")),
        }
    });
    match tokio::time::timeout(PROBE_TIMEOUT, task).await {
        Ok(Ok(observation)) => observation,
        Ok(Err(error)) => Observation::Unknown(format!("Storage check failed: {error}")),
        Err(_) => Observation::Unknown("Storage check timed out.".into()),
    }
}

fn destination_missing(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::NotFound {
        return true;
    }
    // Windows removable media and network shares may report these instead of
    // NotFound. Other errors remain unknown and cannot trigger a resume.
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(21 | 53 | 55 | 64 | 67 | 1167 | 1231)) {
        return true;
    }
    false
}

fn classify_space(available: u64, required: u64) -> Observation {
    if available < required {
        Observation::Blocked(format!(
            "Destination has {available} free bytes; {required} required."
        ))
    } else {
        Observation::Available
    }
}

/// Combine the global disk reserve with the most specific destination profile.
pub(crate) fn required_bytes(
    destination: &Path,
    profiles: &[StorageProfile],
    global: DiskPolicy,
) -> Result<u64, String> {
    if !global.is_valid() {
        return Err("Invalid global disk reserve.".into());
    }
    let profile = match_profile(profiles, destination)?;
    Ok(u64::from(global.min_free_gib().max(profile.map_or(0, |p| p.min_free_gib))) * GIB)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    KeepRunning,
    Pause(String),
    /// Only a pause successfully requested by this monitor can be resumed.
    Resume,
    Wait,
}

#[derive(Default)]
pub struct StorageMonitor {
    failures: HashMap<String, u8>,
    owned_pauses: HashSet<String>,
}

impl StorageMonitor {
    pub fn has_owned_pauses(&self) -> bool {
        !self.owned_pauses.is_empty()
    }

    pub fn retain_existing(&mut self, ids: &HashSet<&str>) {
        self.failures.retain(|id, _| ids.contains(id.as_str()));
        self.owned_pauses.retain(|id| ids.contains(id.as_str()));
    }
    /// Observe one job. `active` excludes manually paused and terminal jobs.
    /// `other_policies_allow` must be freshly evaluated before returning Resume.
    pub fn observe(
        &mut self,
        id: &str,
        active: bool,
        other_policies_allow: bool,
        observation: &Observation,
    ) -> Decision {
        match observation {
            Observation::Available => {
                self.failures.remove(id);
                if !active && self.owned_pauses.contains(id) && other_policies_allow {
                    Decision::Resume
                } else {
                    Decision::KeepRunning
                }
            }
            Observation::Blocked(reason) if active && !self.owned_pauses.contains(id) => {
                let failures = self.failures.entry(id.to_owned()).or_default();
                *failures = failures.saturating_add(1);
                if *failures >= FAILURE_CONFIRMATIONS {
                    Decision::Pause(reason.clone())
                } else {
                    Decision::Wait
                }
            }
            _ => {
                // Unknown results break the confirmation sequence and cannot resume.
                self.failures.remove(id);
                Decision::Wait
            }
        }
    }

    /// Call only after the conditional pause transition succeeds.
    pub fn mark_paused(&mut self, id: &str) {
        self.failures.remove(id);
        self.owned_pauses.insert(id.to_owned());
    }

    /// Forget ownership after resume, manual intervention, removal or completion.
    pub fn forget(&mut self, id: &str) {
        self.failures.remove(id);
        self.owned_pauses.remove(id);
    }

    pub fn owns_pause(&self, id: &str) -> bool {
        self.owned_pauses.contains(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_only_on_confirmed_loss_and_resumes_only_owned_work() {
        let mut monitor = StorageMonitor::default();
        let blocked = Observation::Blocked("unavailable".into());
        let unknown = Observation::Unknown("timeout".into());
        assert_eq!(monitor.observe("a", true, true, &blocked), Decision::Wait);
        assert_eq!(monitor.observe("a", true, true, &unknown), Decision::Wait);
        assert_eq!(monitor.observe("a", true, true, &blocked), Decision::Wait);
        assert!(matches!(monitor.observe("a", true, true, &blocked), Decision::Pause(_)));
        assert_ne!(monitor.observe("a", false, true, &Observation::Available), Decision::Resume);
        monitor.mark_paused("a");
        assert_eq!(
            monitor.observe("a", false, false, &Observation::Available),
            Decision::KeepRunning
        );
        assert_eq!(monitor.observe("a", false, true, &unknown), Decision::Wait);
        assert_eq!(monitor.observe("a", false, true, &Observation::Available), Decision::Resume);
        monitor.forget("a");
        assert_ne!(monitor.observe("a", false, true, &Observation::Available), Decision::Resume);
    }

    #[test]
    fn reserve_boundary_and_profile_selection() {
        use crate::storage_profiles::{DisconnectedAction, StorageProfile};
        let root = std::env::temp_dir();
        let profiles = vec![StorageProfile {
            name: "External".into(),
            root: root.clone(),
            min_free_gib: 4,
            disconnected: DisconnectedAction::Hold,
        }];
        let global = DiskPolicy::from_gib(2).unwrap();
        assert_eq!(required_bytes(&root.join("media"), &profiles, global).unwrap(), 4 * GIB);
        assert_eq!(classify_space(4 * GIB, 4 * GIB), Observation::Available);
        assert!(matches!(classify_space(4 * GIB - 1, 4 * GIB), Observation::Blocked(_)));
    }

    #[tokio::test]
    async fn probe_reports_missing_and_real_directory() {
        let root = std::env::temp_dir();
        assert_eq!(probe(root.clone(), 0).await, Observation::Available);
        assert!(matches!(
            probe(root.join(uuid::Uuid::new_v4().to_string()), 0).await,
            Observation::Blocked(_)
        ));
    }
}

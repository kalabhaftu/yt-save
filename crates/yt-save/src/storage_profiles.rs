//! User-defined storage roots and destination availability policy.
//! Matching is lexical and component-based. It does not resolve symlinks or identify hardware.
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

const MAX_PROFILES: usize = 32;
const MAX_MIN_FREE_GIB: u32 = 10_240;
const GIB: u64 = 1024 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectedAction {
    /// Keep the job queued until the destination becomes available.
    #[default]
    Hold,
    /// Report the destination as unavailable and fail the new job.
    Fail,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageProfile {
    pub name: String,
    /// Absolute path selected by the user, e.g. an external drive or a UNC share.
    pub root: PathBuf,
    pub min_free_gib: u32,
    pub disconnected: DisconnectedAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageDecision {
    Available { available_bytes: u64 },
    LowSpace { available_bytes: u64, required_bytes: u64 },
    Unavailable { action: DisconnectedAction, reason: String },
}

/// Reject traversal and Windows device paths. Components are compared case-insensitively
/// on Windows, without touching the filesystem or accessing a network share.
fn path_key(path: &Path) -> Option<Vec<String>> {
    if !path.is_absolute() {
        return None;
    }
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                #[cfg(windows)]
                if !matches!(
                    prefix.kind(),
                    std::path::Prefix::Disk(_) | std::path::Prefix::UNC(_, _)
                ) {
                    return None;
                }
                parts.push(prefix.as_os_str().to_str()?.to_lowercase());
            }
            Component::RootDir => parts.push("/".into()),
            Component::Normal(part) => {
                let part = part.to_str()?;
                if part.contains('\0') {
                    return None;
                }
                #[cfg(windows)]
                let part = part.to_lowercase();
                #[cfg(not(windows))]
                let part = part.to_owned();
                parts.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir => return None,
        }
    }
    Some(parts)
}

pub fn validate_profiles(profiles: &[StorageProfile]) -> Result<(), String> {
    if profiles.len() > MAX_PROFILES {
        return Err("Use at most 32 storage profiles.".into());
    }
    for (index, profile) in profiles.iter().enumerate() {
        if profile.name.trim().is_empty()
            || profile.name.chars().count() > 80
            || profile.name.chars().any(char::is_control)
        {
            return Err("Storage profile names must contain 1–80 visible characters.".into());
        }
        let key = path_key(&profile.root).ok_or(
            "Storage roots must be absolute paths without parent traversal or device prefixes.",
        )?;
        if profile.min_free_gib > MAX_MIN_FREE_GIB {
            return Err("Minimum free space must be between 0 and 10240 GiB.".into());
        }
        if profiles[..index].iter().any(|prior| {
            prior.name.trim().eq_ignore_ascii_case(profile.name.trim())
                || path_key(&prior.root).as_ref() == Some(&key)
        }) {
            return Err("Storage profile names and roots must be unique.".into());
        }
    }
    Ok(())
}

/// Select the most specific matching root. `C:\\Media` never matches `C:\\Media2`.
pub fn match_profile<'a>(
    profiles: &'a [StorageProfile],
    destination: &Path,
) -> Result<Option<&'a StorageProfile>, String> {
    validate_profiles(profiles)?;
    if profiles.is_empty() {
        return Ok(None);
    }
    let key = path_key(destination).ok_or("Invalid destination path.")?;
    Ok(profiles
        .iter()
        .filter_map(|profile| {
            let root = path_key(&profile.root)?;
            key.starts_with(&root).then_some((root.len(), profile))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, profile)| profile))
}

/// Probe the actual destination without creating directories or redirecting files.
/// A timed-out OS call keeps the single permit until it returns, bounding stuck workers.
pub async fn check_destination(
    profile: &StorageProfile,
    destination: PathBuf,
) -> Result<StorageDecision, String> {
    validate_profiles(std::slice::from_ref(profile))?;
    if !match_profile(std::slice::from_ref(profile), &destination)?.is_some() {
        return Err("Destination is outside the selected storage profile.".into());
    }
    let action = profile.disconnected;
    let required = u64::from(profile.min_free_gib) * GIB;
    let available = probe_available(destination).await;
    Ok(match available {
        Ok(available_bytes) if available_bytes >= required => {
            StorageDecision::Available { available_bytes }
        }
        Ok(available_bytes) => {
            StorageDecision::LowSpace { available_bytes, required_bytes: required }
        }
        Err(reason) => StorageDecision::Unavailable { action, reason },
    })
}

/// A stalled filesystem call keeps the permit until it returns.
pub async fn probe_available(destination: PathBuf) -> Result<u64, String> {
    static SLOT: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let slot = SLOT.get_or_init(|| Arc::new(Semaphore::new(1))).clone();
    let permit = tokio::time::timeout(PROBE_TIMEOUT, slot.acquire_owned())
        .await
        .map_err(|_| "Storage check is busy; timed out waiting for the probe.".to_owned())?
        .map_err(|_| "Storage check is unavailable.".to_owned())?;
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if !destination.is_dir() {
            return Err("Destination folder is unavailable.".to_owned());
        }
        crate::disk_space::available_bytes(&destination)
            .map_err(|error| format!("Cannot read destination space: {error}"))
    });
    match tokio::time::timeout(PROBE_TIMEOUT, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(format!("Storage check failed: {error}")),
        Err(_) => Err("Storage check timed out.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, root: PathBuf) -> StorageProfile {
        StorageProfile {
            name: name.into(),
            root,
            min_free_gib: 5,
            disconnected: DisconnectedAction::Hold,
        }
    }

    #[test]
    fn longest_component_match_and_no_traversal() {
        let root = std::env::temp_dir().join("storage");
        let profiles =
            vec![profile("Disk", root.clone()), profile("Limited", root.join("limited"))];
        assert_eq!(
            match_profile(&profiles, &root.join("limited").join("video")).unwrap().unwrap().name,
            "Limited"
        );
        assert_eq!(match_profile(&profiles, &root.join("limited2")).unwrap().unwrap().name, "Disk");
        assert!(match_profile(&profiles, &root.join("..\u{2f}other")).is_err());
        assert!(match_profile(&profiles, &root.with_file_name("storage2")).unwrap().is_none());
    }

    #[test]
    fn rejects_duplicate_roots_and_invalid_limits() {
        let root = std::env::temp_dir();
        let mut profiles = vec![profile("Internal", root.clone()), profile("External", root)];
        assert!(validate_profiles(&profiles).is_err());
        profiles.pop();
        profiles[0].min_free_gib = MAX_MIN_FREE_GIB + 1;
        assert!(validate_profiles(&profiles).is_err());
        assert!(validate_profiles(&[profile("Relative", "relative".into())]).is_err());
    }
}

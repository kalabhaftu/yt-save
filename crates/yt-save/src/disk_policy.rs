use std::path::Path;

use serde::{Deserialize, Serialize};

const GIB: u64 = 1024 * 1024 * 1024;
const MAX_MIN_FREE_GIB: u32 = 10_240;

/// Minimum space to leave available on each download destination.
/// A zero threshold disables this additional queue policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DiskPolicy {
    min_free_gib: u32,
}

impl DiskPolicy {
    pub(crate) fn from_gib(min_free_gib: u32) -> Result<Self, String> {
        if min_free_gib > MAX_MIN_FREE_GIB {
            return Err(format!(
                "Minimum free space must be between 0 and {MAX_MIN_FREE_GIB} GiB."
            ));
        }
        Ok(Self { min_free_gib })
    }

    pub(crate) fn min_free_gib(self) -> u32 {
        self.min_free_gib
    }

    pub(crate) fn is_valid(self) -> bool {
        self.min_free_gib <= MAX_MIN_FREE_GIB
    }

    /// Check the actual destination filesystem. Errors fail closed when enabled.
    pub(crate) fn check(self, destination: &Path) -> Result<(), String> {
        if !self.is_valid() {
            return Err("Invalid minimum free disk space setting.".to_owned());
        }
        if self.min_free_gib == 0 {
            return Ok(());
        }
        let available = crate::disk_space::available_bytes(destination).map_err(|error| {
            format!("Cannot check free space for {}: {error}", destination.display())
        })?;
        self.check_available(available)
    }

    /// Bound queue checks on network drives. A stalled OS call holds the single
    /// permit until it returns, so repeated checks cannot exhaust blocking workers.
    pub(crate) async fn check_async(self, destination: std::path::PathBuf) -> Result<(), String> {
        use std::sync::{Arc, OnceLock};
        use tokio::sync::Semaphore;
        if self.min_free_gib == 0 {
            return Ok(());
        }
        static SLOT: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let slot = SLOT.get_or_init(|| Arc::new(Semaphore::new(1))).clone();
        let permit =
            slot.try_acquire_owned().map_err(|_| "Disk space check is busy.".to_owned())?;
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            self.check(&destination)
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .map_err(|_| "Disk space check timed out.".to_owned())?
            .map_err(|error| format!("Disk space check failed: {error}"))?
    }

    fn check_available(self, available: u64) -> Result<(), String> {
        let required = u64::from(self.min_free_gib) * GIB;
        if available < required {
            return Err(format!(
                "Waiting for disk space. Available: {:.2} GiB. Minimum: {} GiB.",
                available as f64 / GIB as f64,
                self.min_free_gib
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_threshold_and_checks_exact_boundary() {
        assert!(DiskPolicy::from_gib(MAX_MIN_FREE_GIB + 1).is_err());
        let policy = DiskPolicy::from_gib(4).unwrap();
        assert_eq!(policy.min_free_gib(), 4);
        assert!(policy.check_available(4 * GIB).is_ok());
        assert!(
            policy.check_available(4 * GIB - 1).unwrap_err().contains("Waiting for disk space")
        );
        assert!(DiskPolicy::default().check(Path::new("missing")).is_ok());
    }

    #[test]
    fn rejects_invalid_deserialized_values() {
        let policy: DiskPolicy = serde_json::from_str(r#"{"min_free_gib":10241}"#).unwrap();
        assert!(!policy.is_valid());
        assert!(policy.check(Path::new(".")).is_err());
    }
}

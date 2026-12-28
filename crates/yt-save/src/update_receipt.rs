//! Local installer results reported on the next application launch.
//!
//! Receipts contain only a version and an installer result. The helper writes one
//! after the interactive installer exits, before relaunching the application.
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::Path,
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_RECEIPT_BYTES: u64 = 8192;
const MAX_DIRECTORY_ENTRIES: usize = 1024;
const MAX_RECEIPTS_PER_START: usize = 8;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum InstallerResult {
    Exited { code: Option<i32>, msi: bool },
    CouldNotStart,
}

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    schema: u32,
    version: String,
    outcome: InstallerResult,
}

/// Publish a new receipt without replacing existing files. The caller supplies
/// the already-validated, per-user update cache directory.
pub fn record_result(directory: &Path, version: &Version, outcome: InstallerResult) -> Result<()> {
    let id = Uuid::new_v4();
    let temporary = directory.join(format!("update-result-{id}.tmp"));
    let final_path = directory.join(format!("update-result-{id}.json"));
    let data = serde_json::to_vec(&Receipt { schema: 1, version: version.to_string(), outcome })?;
    ensure!(data.len() as u64 <= MAX_RECEIPT_BYTES, "Update receipt is too large.");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .context("Create update receipt")?;
    let result = (|| -> Result<()> {
        file.write_all(&data).context("Write update receipt")?;
        file.sync_all().context("Flush update receipt")?;
        drop(file);
        fs::rename(&temporary, &final_path).context("Publish update receipt")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn receipt_name(name: &str) -> bool {
    name.strip_prefix("update-result-")
        .and_then(|suffix| suffix.strip_suffix(".json"))
        .and_then(|id| Uuid::parse_str(id).ok().map(|uuid| uuid.to_string() == id))
        == Some(true)
}

fn notice(receipt: &Receipt, installed: &Version) -> String {
    let Ok(expected) = Version::parse(&receipt.version) else {
        return "The update result contained an invalid version.".to_owned();
    };
    match &receipt.outcome {
        InstallerResult::Exited { code: Some(0), .. } => {
            if installed >= &expected {
                format!("The update to {expected} completed.")
            } else {
                format!(
                    "The installer exited successfully, but Yt Save is still {installed}. Check the installation before retrying the update."
                )
            }
        }
        InstallerResult::Exited { code: Some(3010 | 1641), msi: true } => {
            format!(
                "The update to {expected} requires a Windows restart. Save your work and restart when convenient."
            )
        }
        InstallerResult::Exited { code: Some(code), .. } => {
            format!(
                "The update to {expected} did not complete (installer code {code}). Your queue and settings are preserved. Check the installer and retry."
            )
        }
        InstallerResult::Exited { code: None, .. } | InstallerResult::CouldNotStart => {
            format!(
                "The update to {expected} could not complete. Your queue and settings are preserved. Check the installer and retry."
            )
        }
    }
}

/// Read only our named regular files and remove each only after decoding it.
/// Missing cache directories are normal on installations that have never updated.
pub fn take_notices(directory: &Path, installed_version: &str) -> Result<Vec<String>> {
    let installed = Version::parse(installed_version).context("Parse installed version")?;
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("Read update receipt directory"),
    };
    let mut candidates = Vec::new();
    for entry in entries.take(MAX_DIRECTORY_ENTRIES) {
        let entry = entry.context("Read update receipt entry")?;
        if !entry.file_name().to_str().is_some_and(receipt_name) || !entry.file_type()?.is_file() {
            continue;
        }
        let metadata = entry.metadata()?;
        if metadata.len() <= MAX_RECEIPT_BYTES {
            candidates.push((metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH), entry.path()));
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    let mut notices = Vec::new();
    for (_, path) in candidates.into_iter().take(MAX_RECEIPTS_PER_START) {
        let mut data = Vec::new();
        fs::File::open(&path)?.take(MAX_RECEIPT_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_RECEIPT_BYTES {
            continue;
        }
        let Ok(receipt) = serde_json::from_slice::<Receipt>(&data) else { continue };
        if receipt.schema != 1 {
            continue;
        }
        if Version::parse(&receipt.version).is_err() {
            continue;
        }
        notices.push(notice(&receipt, &installed));
        fs::remove_file(path).context("Remove consumed update receipt")?;
    }
    Ok(notices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_consumes_only_its_own_results() {
        let dir = std::env::temp_dir().join(format!("yt-save-receipt-test-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("unrelated.json"), b"{}").unwrap();
        let version = Version::parse("1.2.3").unwrap();
        record_result(&dir, &version, InstallerResult::Exited { code: Some(1603), msi: true })
            .unwrap();
        let notices = take_notices(&dir, "1.2.2").unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("1603"));
        assert!(take_notices(&dir, "1.2.2").unwrap().is_empty());
        assert!(dir.join("unrelated.json").is_file());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn distinguishes_reboot_and_unchanged_installs() {
        let version = Version::parse("1.2.3").unwrap();
        let old = Version::parse("1.2.2").unwrap();
        let success = Receipt {
            schema: 1,
            version: version.to_string(),
            outcome: InstallerResult::Exited { code: Some(0), msi: false },
        };
        assert!(notice(&success, &old).contains("still 1.2.2"));
        assert!(notice(&success, &version).contains("completed"));
        let reboot = Receipt {
            schema: 1,
            version: version.to_string(),
            outcome: InstallerResult::Exited { code: Some(3010), msi: true },
        };
        assert!(notice(&reboot, &old).contains("restart"));
    }
}

//! Safe options for the final local stages of a download workflow.
//! yt-dlp owns the order of merging and its postprocessors.
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkflowPolicy {
    /// Run the additional FFprobe integrity check after yt-dlp finishes.
    pub probe_media: bool,
    /// Compute a local fingerprint of the final bytes for future comparison.
    pub local_sha256: bool,
    /// Show the normal completion notification for this job.
    pub notify: bool,
}

impl Default for WorkflowPolicy {
    fn default() -> Self {
        Self::standard()
    }
}

impl WorkflowPolicy {
    /// Existing behavior remains enabled for old settings and jobs.
    pub fn standard() -> Self {
        Self { probe_media: true, local_sha256: false, notify: true }
    }
}

/// Hash a completed local file in bounded memory. The fingerprint is local
/// evidence only and cannot establish authenticity against the provider.
pub async fn local_fingerprint(path: &Path) -> Result<[u8; 32]> {
    let before = tokio::fs::symlink_metadata(path).await.context("Inspect output")?;
    anyhow::ensure!(
        before.is_file() && !before.file_type().is_symlink(),
        "Output must be a regular file."
    );
    anyhow::ensure!(before.len() > 0, "Output is empty.");
    let mut file = tokio::fs::File::open(path).await.context("Open output")?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 128 * 1024];
    loop {
        let count = file.read(&mut buffer).await.context("Read output")?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    let after = tokio::fs::metadata(path).await.context("Recheck output")?;
    anyhow::ensure!(
        before.len() == after.len() && before.modified().ok() == after.modified().ok(),
        "Output changed while calculating its fingerprint."
    );
    Ok(hash.finalize().into())
}

pub fn fingerprint_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn fingerprints_only_regular_nonempty_files() {
        let path = std::env::temp_dir().join(format!("yt-save-workflow-{}", uuid::Uuid::new_v4()));
        tokio::fs::write(&path, b"abc").await.unwrap();
        assert_eq!(
            fingerprint_hex(&local_fingerprint(&path).await.unwrap()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        tokio::fs::write(&path, []).await.unwrap();
        assert!(local_fingerprint(&path).await.is_err());
        tokio::fs::remove_file(path).await.unwrap();
    }
}

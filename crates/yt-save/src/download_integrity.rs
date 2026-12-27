//! Bounded local output verification. A digest is compared only when the caller
//! has a trusted expected digest for the exact final byte sequence.
use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command};

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PROBE_BYTES: u64 = 1024 * 1024;
const MAX_STDERR_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, Default)]
pub struct ExpectedMedia {
    pub require_video: bool,
    pub require_audio: bool,
    /// An estimate from an extractor is not an exact byte count.
    pub exact_bytes: Option<u64>,
    pub duration_seconds: Option<f64>,
    pub height: Option<u32>,
    /// Supply only for a trusted checksum of the exact output file.
    pub sha256: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntegrityStatus {
    Passed,
    Failed,
    Inconclusive,
}

#[derive(Clone, Debug)]
pub struct IntegrityReport {
    pub status: IntegrityStatus,
    pub bytes: u64,
    pub sha256: Option<[u8; 32]>,
    pub issues: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Deserialize, Default)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    format: Option<Format>,
}

#[derive(Deserialize)]
struct Stream {
    codec_type: Option<String>,
    height: Option<u32>,
    disposition: Option<Disposition>,
}

#[derive(Deserialize)]
struct Disposition {
    attached_pic: Option<u32>,
}

#[derive(Deserialize)]
struct Format {
    duration: Option<String>,
}

fn compare_probe(probe: Probe, expected: &ExpectedMedia, report: &mut IntegrityReport) {
    let video = probe
        .streams
        .iter()
        .filter(|stream| {
            stream.codec_type.as_deref() == Some("video")
                && stream.disposition.as_ref().and_then(|value| value.attached_pic) != Some(1)
        })
        .collect::<Vec<_>>();
    let audio = probe.streams.iter().any(|stream| stream.codec_type.as_deref() == Some("audio"));
    if expected.require_video && video.is_empty() {
        report.issues.push("The expected video stream is missing.".into());
    }
    if expected.require_audio && !audio {
        report.issues.push("The expected audio stream is missing.".into());
    }
    if let Some(height) = expected.height {
        let actual = video.iter().filter_map(|stream| stream.height).max();
        match actual {
            Some(actual) if actual != height => {
                report.issues.push(format!("Expected {height}p, found {actual}p."))
            }
            None => report.notes.push("Video height could not be determined.".into()),
            _ => {}
        }
    }
    if let Some(expected_duration) =
        expected.duration_seconds.filter(|duration| duration.is_finite() && *duration > 0.0)
    {
        let actual = probe
            .format
            .and_then(|format| format.duration)
            .and_then(|duration| duration.parse::<f64>().ok())
            .filter(|duration| duration.is_finite() && *duration >= 0.0);
        match actual {
            Some(actual)
                if (actual - expected_duration).abs() > 2.0_f64.max(expected_duration * 0.02) =>
            {
                report.issues.push(format!("Duration differs from the expected {expected_duration:.1}s (found {actual:.1}s)."));
            }
            None => report.notes.push("Duration could not be determined.".into()),
            _ => {}
        }
    }
}

async fn probe_file(path: &Path, ffprobe: &Path) -> Result<Probe> {
    ensure!(ffprobe.is_file(), "Bundled FFprobe is unavailable.");
    let mut command = Command::new(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "stream=codec_type,height:stream_disposition=attached_pic:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().context("Start FFprobe")?;
    let stdout = child.stdout.take().context("Open FFprobe output")?;
    let stderr = child.stderr.take().context("Open FFprobe error output")?;
    let operation = async {
        let read_out = async {
            let mut bytes = Vec::new();
            stdout.take(MAX_PROBE_BYTES + 1).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() as u64 <= MAX_PROBE_BYTES, "FFprobe output exceeded the limit.");
            Ok::<_, anyhow::Error>(bytes)
        };
        let read_err = async {
            let mut bytes = Vec::new();
            stderr.take(MAX_STDERR_BYTES + 1).read_to_end(&mut bytes).await?;
            ensure!(
                bytes.len() as u64 <= MAX_STDERR_BYTES,
                "FFprobe error output exceeded the limit."
            );
            Ok::<_, anyhow::Error>(())
        };
        let wait = async { child.wait().await.context("Wait for FFprobe") };
        let (bytes, (), status) = tokio::try_join!(read_out, read_err, wait)?;
        ensure!(status.success(), "FFprobe could not read the output file.");
        serde_json::from_slice(&bytes).context("Parse FFprobe output")
    };
    tokio::time::timeout(PROBE_TIMEOUT, operation).await.context("FFprobe timed out")?
}

/// Verify a completed local file. Optional hashing streams the file in fixed-size
/// chunks. A failed or unavailable probe is reported separately from missing data.
pub async fn verify_output(
    path: &Path,
    expected: ExpectedMedia,
    ffprobe: Option<&Path>,
) -> Result<IntegrityReport> {
    let metadata = tokio::fs::symlink_metadata(path).await.context("Inspect output file")?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Output is not a regular file."
    );
    let mut report = IntegrityReport {
        status: IntegrityStatus::Passed,
        bytes: metadata.len(),
        sha256: None,
        issues: Vec::new(),
        notes: Vec::new(),
    };
    if metadata.len() == 0 {
        report.issues.push("The output file is empty.".into());
    }
    if let Some(bytes) = expected.exact_bytes
        && bytes != metadata.len()
    {
        report.issues.push(format!("Expected {bytes} bytes, found {}.", metadata.len()));
    }
    if let Some(expected_hash) = expected.sha256 {
        let mut file = tokio::fs::File::open(path).await.context("Open output for hashing")?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8; 128 * 1024];
        loop {
            let count = file.read(&mut buffer).await.context("Read output for hashing")?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        let actual: [u8; 32] = hash.finalize().into();
        report.sha256 = Some(actual);
        if actual != expected_hash {
            report.issues.push("SHA-256 differs from the supplied checksum.".into());
        }
    } else {
        report.notes.push("No trusted output checksum was supplied.".into());
    }
    if let Some(ffprobe) = ffprobe {
        match probe_file(path, ffprobe).await {
            Ok(probe) => compare_probe(probe, &expected, &mut report),
            Err(error) => report.notes.push(format!("Media probe unavailable: {error}")),
        }
    } else if expected.require_video
        || expected.require_audio
        || expected.height.is_some()
        || expected.duration_seconds.is_some()
    {
        report.notes.push("Media properties were not probed.".into());
    }
    let after = tokio::fs::metadata(path).await.context("Recheck output file")?;
    if after.len() != metadata.len() || after.modified().ok() != metadata.modified().ok() {
        report.issues.push("The file changed during verification.".into());
    }
    report.status = if !report.issues.is_empty() {
        IntegrityStatus::Failed
    } else if report.notes.iter().any(|note| !note.starts_with("No trusted output checksum")) {
        IntegrityStatus::Inconclusive
    } else {
        IntegrityStatus::Passed
    };
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_distinguishes_cover_art_from_video_and_checks_properties() {
        let probe: Probe = serde_json::from_value(serde_json::json!({
            "streams": [
                {"codec_type":"video", "height":1080, "disposition":{"attached_pic":1}},
                {"codec_type":"audio"}
            ], "format":{"duration":"20.0"}
        }))
        .unwrap();
        let mut report = IntegrityReport {
            status: IntegrityStatus::Passed,
            bytes: 12,
            sha256: None,
            issues: vec![],
            notes: vec![],
        };
        compare_probe(
            probe,
            &ExpectedMedia {
                require_video: true,
                require_audio: true,
                duration_seconds: Some(30.0),
                ..Default::default()
            },
            &mut report,
        );
        assert_eq!(report.issues.len(), 2);
    }

    #[tokio::test]
    async fn hashes_only_when_expected_and_detects_mismatch() {
        let path = std::env::temp_dir().join(format!("yt-save-integrity-{}", uuid::Uuid::new_v4()));
        tokio::fs::write(&path, b"abc").await.unwrap();
        let report = verify_output(
            &path,
            ExpectedMedia {
                exact_bytes: Some(3),
                sha256: Some(Sha256::digest(b"abc").into()),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert_eq!(report.status, IntegrityStatus::Passed);
        let wrong = verify_output(
            &path,
            ExpectedMedia { sha256: Some([0; 32]), ..Default::default() },
            None,
        )
        .await
        .unwrap();
        assert_eq!(wrong.status, IntegrityStatus::Failed);
        tokio::fs::remove_file(path).await.unwrap();
    }
}

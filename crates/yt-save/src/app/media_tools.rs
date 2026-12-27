//! Read-only verification of local media with the bundled FFprobe.

use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use tokio::{io::AsyncReadExt, process::Command};

use crate::model::DownloadMode;

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PROBE_BYTES: u64 = 1024 * 1024;
const MAX_ERROR_BYTES: u64 = 64 * 1024;

#[derive(Debug, Deserialize)]
struct ProbeOutput {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    format_name: Option<String>,
}

#[derive(Debug)]
pub(super) struct VerificationReport {
    pub size_bytes: u64,
    pub duration_seconds: Option<f64>,
    pub container: Option<String>,
    pub streams: Vec<StreamReport>,
    pub issues: Vec<String>,
}

#[derive(Debug)]
pub(super) struct StreamReport {
    pub kind: String,
    pub codec: Option<String>,
    pub dimensions: Option<(u32, u32)>,
}

impl VerificationReport {
    pub(super) fn summary(&self) -> String {
        let mut lines = vec![format!("File size: {} bytes", self.size_bytes)];
        if let Some(duration) = self.duration_seconds {
            lines.push(format!("Duration: {duration:.2} seconds"));
        }
        if let Some(container) = &self.container {
            lines.push(format!("Container: {container}"));
        }
        for stream in &self.streams {
            let codec = stream.codec.as_deref().unwrap_or("unknown codec");
            let dimensions = stream
                .dimensions
                .map(|(width, height)| format!(" · {width}×{height}"))
                .unwrap_or_default();
            lines.push(format!("{} · {codec}{dimensions}", stream.kind));
        }
        if self.issues.is_empty() {
            lines.push("Media structure passed verification.".to_owned());
        } else {
            lines.extend(self.issues.iter().map(|issue| format!("Issue: {issue}")));
        }
        lines.push("This checks local file structure and reported streams, not a remote checksum or every frame.".to_owned());
        lines.join("\n")
    }
}

/// Probe a completed local file without modifying it. FFprobe is invoked directly
/// with structured arguments and restricted to local file protocol access.
pub(super) async fn verify(
    path: &Path,
    ffprobe: &Path,
    expected_mode: DownloadMode,
) -> Result<VerificationReport> {
    let path = tokio::fs::canonicalize(path).await.context("Resolve local media file")?;
    let metadata = tokio::fs::metadata(&path).await.context("Inspect local media file")?;
    ensure!(metadata.is_file(), "The selected path is not a regular file.");
    ensure!(metadata.len() > 0, "The selected file is empty.");
    ensure!(ffprobe.is_file(), "The bundled FFprobe executable is missing.");
    ensure!(
        matches!(
            expected_mode,
            DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
        ),
        "Only audio and video files can be probed."
    );

    let mut command = Command::new(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "stream=codec_type,codec_name,width,height:format=duration,format_name",
            "-of",
            "json",
        ])
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().context("Start bundled FFprobe")?;
    let stdout = child.stdout.take().context("Open FFprobe output")?;
    let stderr = child.stderr.take().context("Open FFprobe error output")?;
    let probe = async {
        let read_output = async {
            let mut bytes = Vec::new();
            stdout.take(MAX_PROBE_BYTES + 1).read_to_end(&mut bytes).await?;
            ensure!(
                bytes.len() as u64 <= MAX_PROBE_BYTES,
                "FFprobe output exceeded the size limit."
            );
            Ok::<_, anyhow::Error>(bytes)
        };
        let read_errors = async {
            let mut bytes = Vec::new();
            stderr.take(MAX_ERROR_BYTES + 1).read_to_end(&mut bytes).await?;
            ensure!(
                bytes.len() as u64 <= MAX_ERROR_BYTES,
                "FFprobe error output exceeded the size limit."
            );
            Ok::<_, anyhow::Error>(())
        };
        let wait = async { child.wait().await.context("Wait for FFprobe") };
        let (output, (), status) = tokio::try_join!(read_output, read_errors, wait)?;
        ensure!(status.success(), "FFprobe could not read this media file.");
        Ok::<_, anyhow::Error>(output)
    };
    let output = tokio::time::timeout(PROBE_TIMEOUT, probe)
        .await
        .context("FFprobe timed out after 30 seconds")??;
    parse_report(&output, metadata.len(), expected_mode)
}

fn parse_report(
    bytes: &[u8],
    size_bytes: u64,
    expected_mode: DownloadMode,
) -> Result<VerificationReport> {
    let output: ProbeOutput = serde_json::from_slice(bytes).context("Parse FFprobe output")?;
    if output.streams.is_empty() {
        bail!("FFprobe reported no media streams.");
    }
    let has_video =
        output.streams.iter().any(|stream| stream.codec_type.as_deref() == Some("video"));
    let has_audio =
        output.streams.iter().any(|stream| stream.codec_type.as_deref() == Some("audio"));
    let mut issues = Vec::new();
    if matches!(expected_mode, DownloadMode::Video | DownloadMode::VideoOnly) && !has_video {
        issues.push("The expected video stream is missing.".to_owned());
    }
    if matches!(expected_mode, DownloadMode::Video | DownloadMode::AudioOnly) && !has_audio {
        issues.push("The expected audio stream is missing.".to_owned());
    }
    let duration_seconds = output
        .format
        .as_ref()
        .and_then(|format| format.duration.as_deref())
        .and_then(|duration| duration.parse::<f64>().ok())
        .filter(|duration| duration.is_finite() && *duration > 0.0);
    if duration_seconds.is_none() {
        issues.push("The container did not report a positive duration.".to_owned());
    }
    let container = output.format.and_then(|format| format.format_name);
    let streams = output
        .streams
        .into_iter()
        .map(|stream| StreamReport {
            kind: stream.codec_type.unwrap_or_else(|| "unknown".to_owned()),
            codec: stream.codec_name,
            dimensions: stream.width.zip(stream.height),
        })
        .collect();
    Ok(VerificationReport { size_bytes, duration_seconds, container, streams, issues })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_expected_streams_and_properties() {
        let json = br#"{"streams":[{"codec_type":"video","codec_name":"h264","width":1920,"height":1080}],"format":{"duration":"12.5","format_name":"mov,mp4"}}"#;
        let report = parse_report(json, 123, DownloadMode::Video).unwrap();
        assert_eq!(report.duration_seconds, Some(12.5));
        assert_eq!(report.streams[0].dimensions, Some((1920, 1080)));
        assert_eq!(report.issues.len(), 1);
        assert!(report.summary().contains("expected audio stream"));
        assert!(parse_report(json, 123, DownloadMode::VideoOnly).unwrap().issues.is_empty());
    }

    #[test]
    fn rejects_invalid_probe_and_flags_unknown_duration() {
        assert!(parse_report(b"{}", 1, DownloadMode::AudioOnly).is_err());
        assert!(parse_report(b"not json", 1, DownloadMode::AudioOnly).is_err());
        let report = parse_report(
            br#"{"streams":[{"codec_type":"audio"}],"format":{"duration":"NaN"}}"#,
            1,
            DownloadMode::AudioOnly,
        )
        .unwrap();
        assert_eq!(report.duration_seconds, None);
        assert_eq!(report.issues.len(), 1);
    }
}

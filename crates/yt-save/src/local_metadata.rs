use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::dependencies::DependencyPaths;

/// Editable container-level tags. None leaves the existing value unchanged.
/// An empty string removes the tag when the container supports it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<String>,
    pub date: Option<String>,
    pub description: Option<String>,
    pub comment: Option<String>,
}

impl MediaTags {
    fn changes(&self) -> Result<Vec<(&'static str, &str)>> {
        let values = [
            ("title", self.title.as_deref()),
            ("artist", self.artist.as_deref()),
            ("album", self.album.as_deref()),
            ("track", self.track.as_deref()),
            ("date", self.date.as_deref()),
            ("description", self.description.as_deref()),
            ("comment", self.comment.as_deref()),
        ];
        let mut changes = Vec::new();
        for (key, value) in values {
            if let Some(value) = value {
                ensure!(value.chars().count() <= 4096, "{key} exceeds 4,096 characters");
                ensure!(!value.chars().any(char::is_control), "{key} contains control characters");
                changes.push((key, value));
            }
        }
        ensure!(!changes.is_empty(), "No metadata changes were supplied.");
        Ok(changes)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalStream {
    pub codec_type: String,
    pub codec_name: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct LocalMediaInfo {
    pub duration_seconds: Option<f64>,
    pub tags: BTreeMap<String, String>,
    pub streams: Vec<LocalStream>,
}

#[derive(Deserialize)]
struct ProbeResult {
    #[serde(default)]
    format: ProbeFormat,
    #[serde(default)]
    streams: Vec<ProbeStream>,
}

#[derive(Default, Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ProbeStream {
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    codec_name: String,
    width: Option<u32>,
    height: Option<u32>,
}

fn parse_probe(bytes: &[u8]) -> Result<LocalMediaInfo> {
    let probe: ProbeResult = serde_json::from_slice(bytes).context("Parse FFprobe metadata")?;
    let tags = probe
        .format
        .tags
        .into_iter()
        .map(|(key, value)| (key.to_ascii_lowercase(), value))
        .collect();
    let streams = probe
        .streams
        .into_iter()
        .map(|stream| LocalStream {
            codec_type: stream.codec_type,
            codec_name: stream.codec_name,
            width: stream.width,
            height: stream.height,
        })
        .collect();
    Ok(LocalMediaInfo {
        duration_seconds: probe
            .format
            .duration
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0),
        tags,
        streams,
    })
}

fn supported_extension(path: &Path) -> Result<String> {
    let extension =
        path.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase();
    ensure!(
        matches!(
            extension.as_str(),
            "mp3" | "m4a" | "mp4" | "mkv" | "mka" | "flac" | "opus" | "ogg" | "webm"
        ),
        "Metadata editing is not supported for this file type."
    );
    Ok(extension)
}

async fn checked_input(path: &Path) -> Result<PathBuf> {
    let metadata = tokio::fs::symlink_metadata(path).await.context("Inspect local media file")?;
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Select a regular media file."
    );
    let path = tokio::fs::canonicalize(path).await.context("Resolve local media file")?;
    supported_extension(&path)?;
    Ok(path)
}

fn hidden_command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    command
}

/// Inspect an existing local file without modifying it.
pub async fn inspect_local_media(
    dependencies: &DependencyPaths,
    path: &Path,
) -> Result<LocalMediaInfo> {
    let path = checked_input(path).await?;
    ensure!(dependencies.ffprobe.is_file(), "The bundled FFprobe is unavailable.");
    let mut command = hidden_command(&dependencies.ffprobe);
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:format_tags:stream=codec_type,codec_name,width,height",
            "-of",
            "json",
        ])
        .arg(path);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .context("FFprobe metadata inspection timed out")?
        .context("Start FFprobe")?;
    ensure!(output.status.success(), "FFprobe could not read this media file.");
    parse_probe(&output.stdout)
}

struct StagedFile(PathBuf);

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn output_candidate(input: &Path, extension: &str, index: u32) -> Result<PathBuf> {
    let stem = input.file_stem().context("Media file has no name")?.to_string_lossy();
    let suffix = if index == 1 { "edited".to_owned() } else { format!("edited {index}") };
    Ok(input.with_file_name(format!("{stem} ({suffix}).{extension}")))
}

fn verify_changes(info: &LocalMediaInfo, changes: &[(&str, &str)]) -> Result<()> {
    for &(key, expected) in changes {
        let actual = info.tags.get(key).map(String::as_str).unwrap_or("");
        ensure!(actual == expected, "The output container did not preserve the {key} tag.");
    }
    Ok(())
}

fn stream_signature(info: &LocalMediaInfo) -> Vec<(&str, &str)> {
    let mut streams: Vec<_> = info
        .streams
        .iter()
        .map(|stream| (stream.codec_type.as_str(), stream.codec_name.as_str()))
        .collect();
    streams.sort_unstable();
    streams
}

/// Remux to a new sibling file. The original is never overwritten. A staged file is
/// published using a no-clobber hard link only after stream and tag validation.
pub async fn edit_local_media(
    dependencies: &DependencyPaths,
    path: &Path,
    tags: &MediaTags,
) -> Result<PathBuf> {
    let changes = tags.changes()?;
    let input = checked_input(path).await?;
    let extension = supported_extension(&input)?;
    ensure!(dependencies.ffmpeg.is_file(), "The bundled FFmpeg is unavailable.");
    let before = inspect_local_media(dependencies, &input).await?;
    ensure!(
        before.streams.iter().any(|stream| matches!(stream.codec_type.as_str(), "audio" | "video")),
        "The file has no audio or video streams."
    );

    let stage_path =
        input.with_file_name(format!(".yt-save-edit-{}.{}", uuid::Uuid::new_v4(), extension));
    // Reserve the unique path before handing it to FFmpeg.
    let reserved = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stage_path)
        .context("Create staged metadata output")?;
    drop(reserved);
    let stage = StagedFile(stage_path);
    let mut command = hidden_command(&dependencies.ffmpeg);
    command.args(["-nostdin", "-v", "error", "-y", "-i"]).arg(&input).args([
        "-map",
        "0",
        "-c",
        "copy",
        "-map_metadata",
        "0",
        "-map_chapters",
        "0",
    ]);
    for &(key, value) in &changes {
        command.arg("-metadata").arg(format!("{key}={value}"));
    }
    command.arg(&stage.0);
    let output = command.output().await.context("Run FFmpeg metadata remux")?;
    if !output.status.success() {
        bail!("FFmpeg could not write metadata for this container. The original file was kept.");
    }
    let after = inspect_local_media(dependencies, &stage.0).await?;
    ensure!(
        stream_signature(&before) == stream_signature(&after),
        "The edited output did not preserve all streams. The original file was kept."
    );
    verify_changes(&after, &changes)?;

    for index in 1..=1000 {
        let candidate = output_candidate(&input, &extension, index)?;
        match tokio::fs::hard_link(&stage.0, &candidate).await {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .context("Publish edited copy without overwriting an existing file");
            }
        }
    }
    bail!("Could not find an unused name for the edited copy.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_tag_values_and_checks_reported_tags() {
        assert!(MediaTags::default().changes().is_err());
        let tags = MediaTags { title: Some("A title".into()), ..Default::default() };
        let changes = tags.changes().unwrap();
        let info = parse_probe(
            &serde_json::to_vec(&json!({
                "format": {"duration": "12.5", "tags": {"TITLE": "A title"}},
                "streams": [{"codec_type": "audio", "codec_name": "aac"}]
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(info.duration_seconds, Some(12.5));
        assert!(verify_changes(&info, &changes).is_ok());
        assert!(verify_changes(&info, &[("album", "Missing")]).is_err());
        assert!(
            MediaTags { title: Some("bad\nvalue".into()), ..Default::default() }.changes().is_err()
        );
    }

    #[test]
    fn output_names_preserve_extension_and_never_use_input_name() {
        let input = Path::new("song.m4a");
        assert_eq!(supported_extension(input).unwrap(), "m4a");
        assert_eq!(output_candidate(input, "m4a", 1).unwrap(), PathBuf::from("song (edited).m4a"));
        assert_eq!(
            output_candidate(input, "m4a", 2).unwrap(),
            PathBuf::from("song (edited 2).m4a")
        );
        assert!(supported_extension(Path::new("script.exe")).is_err());
    }
}

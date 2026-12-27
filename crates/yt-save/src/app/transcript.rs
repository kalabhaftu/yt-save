use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};

use crate::model::{DownloadMode, DownloadRecord};

const MAX_SUBTITLE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CUES: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TranscriptCue {
    pub start_ms: u64,
    pub text: String,
}

#[derive(Debug)]
pub(super) struct Transcript {
    pub source_path: PathBuf,
    cues: Vec<TranscriptCue>,
}

impl Transcript {
    /// Resolve a timestamp to an actual caption start for local preview.
    pub(super) fn cue_start(&self, timestamp: &str) -> Result<u64> {
        let requested = parse_timestamp(timestamp.trim())
            .context("Use HH:MM:SS.mmm from a caption timestamp.")?;
        self.cues
            .iter()
            .find(|cue| cue.start_ms == requested)
            .map(|cue| cue.start_ms)
            .context("This timestamp does not match a caption in the local transcript.")
    }
    pub(super) fn preview(&self, query: &str) -> String {
        let cues = if query.trim().is_empty() { self.cues.clone() } else { self.search(query) };
        let total = cues.len();
        let mut lines = cues
            .iter()
            .take(1000)
            .map(|cue| format!("[{}] {}", format_timestamp(cue.start_ms), cue.text))
            .collect::<Vec<_>>();
        if total > 1000 {
            lines.push(format!("Showing the first 1000 of {total} matching cues."));
        }
        if lines.is_empty() { "No matching captions.".to_owned() } else { lines.join("\n") }
    }

    pub(super) fn render(&self, timestamps: bool) -> String {
        self.cues
            .iter()
            .map(|cue| {
                if timestamps {
                    format!("[{}] {}", format_timestamp(cue.start_ms), cue.text)
                } else {
                    cue.text.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    pub(super) fn search(&self, query: &str) -> Vec<TranscriptCue> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.cues.iter().filter(|cue| cue.text.to_lowercase().contains(&query)).cloned().collect()
    }
}

const PREVIEW_MARKER: &str = "Yt Save transcript preview v1";
const PREVIEW_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Remove only recognizable app-created preview files. Never recurse into arbitrary directories.
pub(super) fn clean_preview_cache(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if uuid::Uuid::parse_str(name).is_err() || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let directory = entry.path();
        let marker = directory.join("preview.marker");
        if !fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
            || fs::read_to_string(&marker).ok().as_deref() != Some(PREVIEW_MARKER)
            || !fs::metadata(&marker)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|time| SystemTime::now().duration_since(time).ok())
                .is_some_and(|age| age >= PREVIEW_MAX_AGE)
        {
            continue;
        }
        let _ = fs::remove_file(directory.join("preview.mp4"));
        // Leave the marker in place if the player still holds the preview open.
        if !directory.join("preview.mp4").exists() {
            let _ = fs::remove_file(marker);
            let _ = fs::remove_dir(directory);
        }
    }
}

/// Produce a short, local-only clip at a real caption start for the OS media player.
pub(super) async fn preview_clip(
    ffmpeg: &Path,
    record: &DownloadRecord,
    timestamp: &str,
    root: &Path,
) -> Result<PathBuf> {
    use tokio::{io::AsyncReadExt, process::Command};
    ensure!(record.status == "Completed", "Only completed items can be previewed.");
    ensure!(
        matches!(
            record.download_mode,
            DownloadMode::Video | DownloadMode::VideoOnly | DownloadMode::AudioOnly
        ),
        "This item has no associated media to preview."
    );
    ensure!(ffmpeg.is_file(), "Bundled FFmpeg is unavailable.");
    ensure!(
        record.download_mode != DownloadMode::SubtitlesOnly,
        "This item has no associated media to preview."
    );
    let media = record.output_path.as_deref().context("This item has no local media file.")?;
    let input = tokio::fs::canonicalize(media).await.context("Resolve local media")?;
    ensure!(tokio::fs::metadata(&input).await?.is_file(), "The media is not a regular file.");
    ensure!(
        super::has_supported_media_extension(&input),
        "The saved output is not a supported media file."
    );
    let record = record.clone();
    let timestamp = timestamp.to_owned();
    let start =
        tokio::task::spawn_blocking(move || load_transcript(&record)?.cue_start(&timestamp))
            .await
            .context("Join caption timestamp lookup")??;
    let root = root.to_owned();
    let directory = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        fs::create_dir_all(&root).context("Create transcript preview cache")?;
        clean_preview_cache(&root);
        let directory = root.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&directory).context("Reserve preview directory")?;
        if let Err(error) = fs::write(directory.join("preview.marker"), PREVIEW_MARKER) {
            let _ = fs::remove_dir(&directory);
            return Err(error).context("Mark preview directory");
        }
        Ok(directory)
    })
    .await
    .context("Join preview cache preparation")??;
    let output = directory.join("preview.mp4");
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-n",
            "-protocol_whitelist",
            "file",
            "-ss",
        ])
        .arg(format!("{}.{:03}", start / 1000, start % 1000))
        .arg("-i")
        .arg(input)
        .args([
            "-t",
            "15",
            "-map",
            "0:v:0?",
            "-map",
            "0:a:0?",
            "-sn",
            "-dn",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
        ])
        .arg(&output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let result = async {
        let mut child = command.spawn().context("Start bundled FFmpeg for transcript preview")?;
        let stderr = child.stderr.take().context("Read FFmpeg preview errors")?;
        let run = async {
            let read = async {
                let mut bytes = Vec::new();
                stderr.take(65_537).read_to_end(&mut bytes).await?;
                ensure!(bytes.len() <= 65_536, "FFmpeg preview error output exceeded the limit.");
                Ok::<_, anyhow::Error>(())
            };
            let wait = async { Ok::<_, anyhow::Error>(child.wait().await?) };
            let ((), status) = tokio::try_join!(read, wait)?;
            ensure!(status.success(), "FFmpeg could not create the local preview.");
            Ok::<_, anyhow::Error>(())
        };
        let result = tokio::time::timeout(Duration::from_secs(120), run)
            .await
            .context("Local preview creation timed out")
            .and_then(|r| r);
        if result.is_err() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        result?;
        ensure!(tokio::fs::metadata(&output).await?.len() > 0, "The preview was empty.");
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        let _ = fs::remove_file(&output);
        let _ = fs::remove_file(directory.join("preview.marker"));
        let _ = fs::remove_dir(&directory);
        return Err(error);
    }
    Ok(output)
}

/// Read only local SRT/VTT files associated with this library record.
/// For media with multiple sidecars, prefer the selected language, then sort by name.
pub(super) fn load_transcript(record: &DownloadRecord) -> Result<Transcript> {
    ensure!(record.status == "Completed", "Only completed library items have transcripts.");
    let output = record.output_path.as_deref().context("This item has no local output path.")?;
    let output = Path::new(output);
    let source_path = if record.download_mode == DownloadMode::SubtitlesOnly {
        ensure!(is_subtitle_file(output), "The saved output is not an SRT or VTT subtitle.");
        output.to_owned()
    } else {
        find_sidecar(output, &record.subtitle_languages)?
    };
    let file = fs::File::open(&source_path)
        .with_context(|| format!("Open subtitle file {}", source_path.display()))?;
    ensure!(file.metadata()?.is_file(), "The subtitle path is not a regular file.");
    let mut bytes = Vec::new();
    file.take(MAX_SUBTITLE_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_SUBTITLE_BYTES, "Subtitle file exceeds the 16 MiB limit.");
    let text = std::str::from_utf8(&bytes).context("Subtitle file is not valid UTF-8.")?;
    let cues = parse_cues(text)?;
    Ok(Transcript { source_path, cues })
}

fn is_subtitle_file(path: &Path) -> bool {
    path.extension().and_then(|value| value.to_str()).is_some_and(|extension| {
        extension.eq_ignore_ascii_case("srt") || extension.eq_ignore_ascii_case("vtt")
    })
}

fn find_sidecar(media: &Path, languages: &str) -> Result<PathBuf> {
    let parent = media.parent().context("The media has no parent directory.")?;
    let stem =
        media.file_stem().and_then(|stem| stem.to_str()).context("Invalid media filename.")?;
    let prefix = format!("{stem}.").to_lowercase();
    let preferred =
        languages.split(',').map(|language| language.trim().to_lowercase()).collect::<Vec<_>>();
    let mut candidates = Vec::new();
    for entry in fs::read_dir(parent).context("Read the media folder for subtitle sidecars.")? {
        let entry = entry?;
        let path = entry.path();
        if !is_subtitle_file(&path) || !entry.file_type()?.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let name = name.to_lowercase();
        if !name.starts_with(&prefix) {
            continue;
        }
        // Require a language suffix, or allow the exact stem plus subtitle extension.
        let sidecar_stem = path.file_stem().and_then(|name| name.to_str()).unwrap_or_default();
        let suffix = sidecar_stem.to_lowercase();
        let language =
            suffix.strip_prefix(&format!("{}.", stem.to_lowercase())).unwrap_or_default();
        let priority = if language.is_empty() {
            preferred.len()
        } else {
            preferred.iter().position(|value| value == language).unwrap_or(preferred.len() + 1)
        };
        candidates.push((priority, name, path));
    }
    candidates.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    candidates
        .into_iter()
        .next()
        .map(|(_, _, path)| path)
        .context("No matching local SRT or VTT sidecar was found. Download subtitles first.")
}

fn parse_cues(text: &str) -> Result<Vec<TranscriptCue>> {
    let normalized = text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    let mut block = Vec::new();
    for line in normalized.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if let Some(index) = block.iter().position(|line: &&str| line.contains("-->")) {
                let timing = block[index];
                let Some((start, end)) = timing.split_once("-->") else {
                    block.clear();
                    continue;
                };
                let start = parse_timestamp(start.trim());
                let end = end.split_whitespace().next().and_then(parse_timestamp);
                if let (Some(start_ms), Some(end_ms)) = (start, end)
                    && end_ms >= start_ms
                {
                    let text = block[index + 1..]
                        .iter()
                        .map(|line| clean_caption_text(line))
                        .filter(|line| !line.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !text.is_empty() {
                        ensure!(cues.len() < MAX_CUES, "Subtitle file exceeds the cue limit.");
                        cues.push(TranscriptCue { start_ms, text });
                    }
                }
            }
            block.clear();
        } else {
            block.push(line);
        }
    }
    if cues.is_empty() {
        bail!("No valid subtitle cues were found in this file.");
    }
    Ok(cues)
}

fn parse_timestamp(value: &str) -> Option<u64> {
    let (time, fraction) = value.rsplit_once(['.', ','])?;
    if fraction.len() != 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let parts = time.split(':').map(str::parse::<u64>).collect::<Result<Vec<_>, _>>().ok()?;
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (0, *minutes, *seconds),
        [hours, minutes, seconds] => (*hours, *minutes, *seconds),
        _ => return None,
    };
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes * 60_000)?
        .checked_add(seconds * 1_000)?
        .checked_add(fraction.parse::<u64>().ok()?)
}

fn format_timestamp(milliseconds: u64) -> String {
    let hours = milliseconds / 3_600_000;
    let minutes = milliseconds / 60_000 % 60;
    let seconds = milliseconds / 1_000 % 60;
    let fraction = milliseconds % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}.{fraction:03}")
}

fn clean_caption_text(value: &str) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    for character in value.chars() {
        match character {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => text.push(character),
            _ => {}
        }
    }
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(windows)]
pub(super) fn pick_export_path() -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let filter: Vec<u16> = "Text files (*.txt)\0*.txt\0\0".encode_utf16().collect();
    let title: Vec<u16> = "Export transcript".encode_utf16().chain(Some(0)).collect();
    let extension: Vec<u16> = "txt".encode_utf16().chain(Some(0)).collect();
    let mut file: Vec<u16> = "transcript.txt".encode_utf16().chain(Some(0)).collect();
    file.resize(32_768, 0);
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        let error = unsafe { CommDlgExtendedError() };
        ensure!(error == 0, "Windows save dialog error {error:#x}");
        return Ok(None);
    }
    let length = file.iter().position(|unit| *unit == 0).unwrap_or(file.len());
    if length == 0 {
        return Ok(None);
    }
    let mut path = PathBuf::from(OsString::from_wide(&file[..length]));
    if path.extension().is_none() {
        path.set_extension("txt");
    }
    Ok(Some(path))
}

#[cfg(not(windows))]
pub(super) fn pick_export_path() -> Result<Option<PathBuf>> {
    bail!("The native transcript save dialog is available in Windows builds.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt_and_vtt_with_markup_and_timestamps() {
        let cues = parse_cues(
            "\u{feff}WEBVTT\r\n\r\nNOTE comment\r\nignored\r\n\r\ncue-1\r\n00:01.250 --> 00:02.500 align:start\r\n<v Name>Hello &amp; welcome</v>\r\nworld\r\n\r\n2\r\n01:02:03,004 --> 01:02:04,000\r\nSecond",
        )
        .unwrap();
        assert_eq!(
            cues[0],
            TranscriptCue { start_ms: 1250, text: "Hello & welcome world".to_owned() }
        );
        assert_eq!(cues[1].start_ms, 3_723_004);
        let transcript = Transcript { source_path: PathBuf::new(), cues };
        assert!(transcript.render(true).starts_with("[00:00:01.250] Hello"));
        assert_eq!(transcript.search("WELCOME").len(), 1);
        assert_eq!(transcript.cue_start("00:00:01.250").unwrap(), 1250);
        assert!(transcript.cue_start("00:00:01.251").is_err());
        assert!(transcript.cue_start("not a timestamp").is_err());
        assert!(transcript.search("").is_empty());
        assert!(!transcript.render(false).contains("[00:"));
    }

    #[test]
    fn rejects_invalid_timing_and_empty_captions() {
        assert!(parse_cues("00:00:70,000 --> 00:00:71,000\nInvalid").is_err());
        assert!(parse_cues("00:00:02,000 --> 00:00:01,000\nBackwards").is_err());
        assert!(parse_cues("WEBVTT\n\n").is_err());
        assert_eq!(parse_timestamp("99999999999999999999:00:00.000"), None);
    }

    #[test]
    fn finds_only_matching_sidecars_and_prefers_requested_language() {
        let dir = std::env::temp_dir().join(format!("yt-save-transcript-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("clip.en.vtt"), "captions").unwrap();
        fs::write(dir.join("clip.fr.srt"), "captions").unwrap();
        fs::write(dir.join("clip extra.en.srt"), "captions").unwrap();
        assert_eq!(find_sidecar(&dir.join("clip.mp4"), "fr").unwrap(), dir.join("clip.fr.srt"));
        assert!(find_sidecar(&dir.join("other.mp4"), "en").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}

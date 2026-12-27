//! Convert local media with the bundled FFmpeg into a new file.
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::watch,
};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_ERROR_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    Mp3,
    Flac,
    Opus,
    Wav,
    Mp4,
    Webm,
}

impl Format {
    pub(super) fn from_label(label: &str) -> Option<Self> {
        match label {
            "MP3" => Some(Self::Mp3),
            "FLAC" => Some(Self::Flac),
            "Opus" => Some(Self::Opus),
            "WAV" => Some(Self::Wav),
            "MP4" => Some(Self::Mp4),
            "WebM" => Some(Self::Webm),
            _ => None,
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
            Self::Opus => "opus",
            Self::Wav => "wav",
            Self::Mp4 => "mp4",
            Self::Webm => "webm",
        }
    }

    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Mp3 => &["-map", "0:a:0", "-vn", "-c:a", "libmp3lame", "-q:a", "2"],
            Self::Flac => &["-map", "0:a:0", "-vn", "-c:a", "flac"],
            Self::Opus => &["-map", "0:a:0", "-vn", "-c:a", "libopus", "-b:a", "192k"],
            Self::Wav => &["-map", "0:a:0", "-vn", "-c:a", "pcm_s16le"],
            Self::Mp4 => &[
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-c:v",
                "mpeg4",
                "-q:v",
                "3",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
                "-movflags",
                "+faststart",
            ],
            Self::Webm => &[
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-c:v",
                "libvpx-vp9",
                "-crf",
                "32",
                "-b:v",
                "0",
                "-c:a",
                "libopus",
                "-b:a",
                "160k",
            ],
        }
    }
}

struct RemoveOnDrop(Option<PathBuf>);
impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Output is created exclusively. Cancellation preserves the input and existing files.
pub(super) async fn convert(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    format: Format,
    mut cancel: watch::Receiver<bool>,
) -> Result<()> {
    ensure!(!*cancel.borrow(), "Conversion canceled.");
    ensure!(ffmpeg.is_file(), "The bundled FFmpeg executable is missing.");
    let input = tokio::fs::canonicalize(input).await.context("Resolve source file")?;
    let metadata = tokio::fs::metadata(&input).await.context("Inspect source file")?;
    ensure!(metadata.is_file() && metadata.len() > 0, "Choose a nonempty local media file.");
    ensure!(
        output
            .extension()
            .and_then(|v| v.to_str())
            .is_some_and(|v| v.eq_ignore_ascii_case(format.extension())),
        "Choose an output with the selected format's extension."
    );
    let filename = output.file_name().context("Choose an output filename.")?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .context("Choose an output folder.")?;
    let parent = tokio::fs::canonicalize(parent).await.context("Resolve output folder")?;
    let output = parent.join(filename);
    ensure!(
        !tokio::fs::try_exists(&output).await?,
        "The output already exists. Choose a new filename."
    );
    let temp = parent.join(format!(".yt-save-convert-{}.{}", Uuid::new_v4(), format.extension()));
    let reserved = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .context("Reserve temporary conversion output")?;
    drop(reserved);
    let _temp_guard = RemoveOnDrop(Some(temp.clone()));
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-protocol_whitelist",
            "file",
            "-i",
        ])
        .arg(&input)
        .args(format.arguments())
        .arg(&temp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().context("Start bundled FFmpeg")?;
    let stderr = child.stderr.take().context("Open FFmpeg error output")?;
    let run = async {
        let read = async {
            let mut stderr = stderr;
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            loop {
                let count = stderr.read(&mut chunk).await?;
                if count == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..count]);
                if bytes.len() > MAX_ERROR_BYTES {
                    bytes.drain(..bytes.len() - MAX_ERROR_BYTES);
                }
            }
            Ok::<_, anyhow::Error>(
                String::from_utf8_lossy(&bytes)
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
                    .collect::<String>()
                    .trim()
                    .to_owned(),
            )
        };
        let wait = async { child.wait().await.context("Wait for FFmpeg") };
        let (error_text, status) = tokio::try_join!(read, wait)?;
        if !status.success() {
            if error_text.is_empty() {
                anyhow::bail!(
                    "FFmpeg could not convert this media to the selected format ({status})."
                );
            }
            anyhow::bail!("FFmpeg conversion failed ({status}): {error_text}");
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        result = tokio::time::timeout(TIMEOUT, run) => result.context("Conversion timed out").and_then(|r| r),
        _ = cancel.changed() => Err(anyhow::anyhow!("Conversion canceled.")),
    };
    if let Err(error) = result {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(error);
    }
    let size = tokio::fs::metadata(&temp).await.context("Inspect converted output")?.len();
    ensure!(size > 0 && !*cancel.borrow(), "Conversion canceled or produced an empty file.");
    let mut guard = RemoveOnDrop(None);
    let mut destination = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)
        .await
        .context("Create new conversion destination")?;
    guard.0 = Some(output);
    let copy = async {
        let mut source = tokio::fs::File::open(&temp).await?;
        let copied = tokio::io::copy(&mut source, &mut destination).await?;
        ensure!(copied == size, "The converted output changed while saving.");
        destination.flush().await?;
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        result = tokio::time::timeout(TIMEOUT, copy) => result.context("Saving converted output timed out").and_then(|r| r),
        _ = cancel.changed() => Err(anyhow::anyhow!("Conversion canceled.")),
    };
    drop(destination);
    result?;
    guard.0 = None;
    Ok(())
}

#[cfg(windows)]
pub(super) fn pick_output(source: &Path, format: Format) -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    let extension = format.extension();
    let filter: Vec<u16> =
        format!("Media files (*.{extension})\0*.{extension}\0\0").encode_utf16().collect();
    let title: Vec<u16> =
        "Save converted media as a new file".encode_utf16().chain(Some(0)).collect();
    let default_extension: Vec<u16> = extension.encode_utf16().chain(Some(0)).collect();
    let stem = source.file_stem().and_then(|s| s.to_str()).unwrap_or("media");
    let mut file: Vec<u16> =
        format!("{stem} - converted.{extension}").encode_utf16().chain(Some(0)).collect();
    file.resize(32_768, 0);
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrDefExt: default_extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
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
        path.set_extension(extension);
    }
    Ok(Some(path))
}

#[cfg(not(windows))]
pub(super) fn pick_output(_: &Path, _: Format) -> Result<Option<PathBuf>> {
    anyhow::bail!("The native conversion save dialog is available in Windows builds.")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_use_fixed_arguments_and_extensions() {
        for label in ["MP3", "FLAC", "Opus", "WAV", "MP4", "WebM"] {
            let format = Format::from_label(label).unwrap();
            assert!(!format.extension().is_empty());
            assert!(!format.arguments().is_empty());
        }
        assert!(Format::from_label("-exec").is_none());
    }
}

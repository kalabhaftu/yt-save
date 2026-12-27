//! Lossless local media trimming with the bundled FFmpeg.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::{io::AsyncReadExt, process::Command, sync::watch};
use uuid::Uuid;

use crate::model::validate_time_range;

const PROCESS_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const MAX_ERROR_BYTES: u64 = 64 * 1024;

/// Removes only a file created by this operation if the operation does not finish.
struct TemporaryFile {
    path: PathBuf,
    keep: bool,
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Trim a local file without re-encoding. The destination must not exist and must
/// use the same extension as the source. Cancellation leaves the source intact.
pub(super) async fn trim(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    start_seconds: f64,
    end_seconds: f64,
    mut cancel: watch::Receiver<bool>,
) -> Result<()> {
    validate_time_range(Some(start_seconds), Some(end_seconds)).map_err(anyhow::Error::msg)?;
    ensure!(!*cancel.borrow(), "Trim canceled.");
    ensure!(ffmpeg.is_file(), "The bundled FFmpeg executable is missing.");
    let input = tokio::fs::canonicalize(input).await.context("Resolve source file")?;
    let metadata = tokio::fs::metadata(&input).await.context("Inspect source file")?;
    ensure!(metadata.is_file() && metadata.len() > 0, "The source must be a nonempty local file.");
    let extension = media_extension(&input)?;
    ensure!(
        media_extension(output)? == extension,
        "The output must have the same extension as the source."
    );
    let filename = output.file_name().context("Choose an output filename.")?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .context("Choose an output folder.")?;
    let parent = tokio::fs::canonicalize(parent).await.context("Resolve output folder")?;
    ensure!(tokio::fs::metadata(&parent).await?.is_dir(), "The output folder is unavailable.");
    let output = parent.join(filename);
    ensure!(
        !tokio::fs::try_exists(&output).await?,
        "The output already exists. Choose a new filename."
    );
    let temp = parent.join(format!(".yt-save-trim-{}.{}", Uuid::new_v4(), extension));
    let temp_handle = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .context("Reserve temporary trim output")?;
    drop(temp_handle);
    let _temp_guard = TemporaryFile { path: temp.clone(), keep: false };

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
            "-ss",
        ])
        .arg(crate::model::time_range_seconds(start_seconds))
        .arg("-i")
        .arg(&input)
        .arg("-t")
        .arg(crate::model::time_range_seconds(end_seconds - start_seconds))
        .args(["-map", "0", "-c", "copy"])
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
            let mut bytes = Vec::new();
            stderr
                .take(MAX_ERROR_BYTES + 1)
                .read_to_end(&mut bytes)
                .await
                .context("Read FFmpeg errors")?;
            ensure!(
                bytes.len() as u64 <= MAX_ERROR_BYTES,
                "FFmpeg error output exceeded the limit."
            );
            Ok::<_, anyhow::Error>(())
        };
        let wait = async { child.wait().await.context("Wait for FFmpeg") };
        let ((), status) = tokio::try_join!(read, wait)?;
        ensure!(
            status.success(),
            "FFmpeg could not trim this file. Check that the container supports stream copying."
        );
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        result = tokio::time::timeout(PROCESS_TIMEOUT, run) => {
            result.context("FFmpeg trim timed out").and_then(|result| result)
        }
        _ = cancel.changed() => Err(anyhow::anyhow!("Trim canceled.")),
    };
    if let Err(error) = result {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(error);
    }
    let size = tokio::fs::metadata(&temp).await.context("Inspect trimmed output")?.len();
    ensure!(size > 0, "FFmpeg produced an empty output.");
    ensure!(!*cancel.borrow(), "Trim canceled.");

    // Create the final file exclusively so another process cannot be overwritten
    // between the earlier existence check and publication.
    let mut destination = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)
        .await
        .context("Create new trim destination")?;
    let mut output_guard = TemporaryFile { path: output, keep: false };
    let copy_result = async {
        let mut source = tokio::fs::File::open(&temp).await.context("Open trimmed output")?;
        let copied =
            tokio::io::copy(&mut source, &mut destination).await.context("Save trimmed output")?;
        ensure!(copied == size, "The trimmed output changed while saving.");
        use tokio::io::AsyncWriteExt;
        destination.flush().await.context("Flush trimmed output")?;
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        result = tokio::time::timeout(PROCESS_TIMEOUT, copy_result) => {
            result.context("Saving trimmed output timed out").and_then(|result| result)
        }
        _ = cancel.changed() => Err(anyhow::anyhow!("Trim canceled.")),
    };
    drop(destination);
    result?;
    output_guard.keep = true;
    Ok(())
}

fn media_extension(path: &Path) -> Result<String> {
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        bail!("Choose a media file with a supported extension.");
    };
    let extension = extension.to_ascii_lowercase();
    ensure!(
        matches!(
            extension.as_str(),
            "mp4"
                | "mkv"
                | "webm"
                | "m4a"
                | "mp3"
                | "opus"
                | "flac"
                | "wav"
                | "mov"
                | "avi"
                | "ogg"
                | "aac"
        ),
        "Unsupported media extension for stream-copy trimming."
    );
    Ok(extension)
}

#[cfg(windows)]
pub(super) fn pick_output(source: &Path) -> Result<Option<PathBuf>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    let extension = media_extension(source)?;
    let filter: Vec<u16> =
        format!("Media files (*.{extension})\0*.{extension}\0\0").encode_utf16().collect();
    let title: Vec<u16> =
        "Save trimmed media as a new file".encode_utf16().chain(Some(0)).collect();
    let default_extension: Vec<u16> = extension.encode_utf16().chain(Some(0)).collect();
    let stem = source.file_stem().and_then(|stem| stem.to_str()).unwrap_or("media");
    let mut file: Vec<u16> =
        format!("{stem} - trimmed.{extension}").encode_utf16().chain(Some(0)).collect();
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
pub(super) fn pick_output(_: &Path) -> Result<Option<PathBuf>> {
    bail!("The native trim save dialog is available in Windows builds.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_supported_container_extensions() {
        assert_eq!(media_extension(Path::new("media.MP4")).unwrap(), "mp4");
        assert_eq!(media_extension(Path::new("media.flac")).unwrap(), "flac");
        assert!(media_extension(Path::new("media.m3u8")).is_err());
        assert!(media_extension(Path::new("media")).is_err());
    }

    #[tokio::test]
    async fn rejects_invalid_range_before_starting_ffmpeg() {
        let (_, cancel) = watch::channel(false);
        let result = trim(
            Path::new("missing"),
            Path::new("input.mp4"),
            Path::new("output.mp4"),
            5.0,
            2.0,
            cancel,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("greater"));
    }
}

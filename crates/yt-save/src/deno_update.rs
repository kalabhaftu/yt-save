//! User-initiated Deno updates from the official GitHub release.
//! The packaged runtime is never modified. Updates are extracted into a per-user
//! version directory and activated only after archive and executable validation.
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};
use uuid::Uuid;

const API: &str = "https://api.github.com/repos/denoland/deno/releases/latest";
const MAX_METADATA: u64 = 2 * 1024 * 1024;
const MAX_ARCHIVE: u64 = 150 * 1024 * 1024;
const MAX_EXE: u64 = 250 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);
const ASSET: &str = "deno-x86_64-pc-windows-msvc.zip";

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    AlreadyCurrent { installed: String, latest: String },
    Updated { previous: String, installed: String },
}

fn stable_tag(tag: &str) -> Result<Version> {
    let raw = tag.strip_prefix('v').context("Deno release tag must begin with v")?;
    let version = Version::parse(raw).context("invalid Deno release version")?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty() && version.major == 2,
        "only stable Deno 2 releases are supported"
    );
    Ok(version)
}

fn asset_digest(asset: &Asset, version: &Version) -> Result<[u8; 32]> {
    let expected_url =
        format!("https://github.com/denoland/deno/releases/download/v{version}/{ASSET}");
    ensure!(
        asset.name == ASSET && asset.browser_download_url == expected_url,
        "Deno asset does not match the official release path"
    );
    let hex = asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .context("GitHub did not provide a SHA-256 digest for the Deno archive")?;
    ensure!(
        hex.len() == 64 && hex.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid SHA-256 digest"
    );
    let mut digest = [0u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)?;
    }
    Ok(digest)
}

async fn response_bytes(mut response: reqwest::Response, max: u64) -> Result<Vec<u8>> {
    ensure!(
        response.content_length().is_none_or(|size| size <= max),
        "response exceeds size limit"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.context("read Deno release response")? {
        ensure!(bytes.len() as u64 + chunk.len() as u64 <= max, "response exceeds size limit");
        bytes.extend_from_slice(&chunk);
    }
    ensure!(!bytes.is_empty(), "empty Deno release response");
    Ok(bytes)
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(windows)]
fn system_tar() -> Result<PathBuf> {
    let root = std::env::var_os("SystemRoot").context("Windows system directory is unavailable")?;
    let root = PathBuf::from(root);
    ensure!(root.is_absolute(), "Windows system directory is not absolute");
    let tar = root.join("System32").join("tar.exe");
    ensure!(tar.is_file(), "Windows tar.exe is required to unpack the Deno release");
    Ok(tar)
}

async fn probe(executable: &Path) -> Result<Version> {
    let mut command = Command::new(executable);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().context("launch Deno version check")?;
    let stdout = child.stdout.take().context("capture Deno version")?;
    let result = timeout(PROCESS_TIMEOUT, async {
        let mut bytes = Vec::new();
        stdout.take(8193).read_to_end(&mut bytes).await?;
        ensure!(bytes.len() <= 8192, "Deno version output exceeds size limit");
        let status = child.wait().await?;
        ensure!(status.success(), "Deno version check failed");
        Ok::<_, anyhow::Error>(bytes)
    })
    .await
    .context("Deno version check timed out")??;
    let line = std::str::from_utf8(&result)?.lines().next().context("missing Deno version")?;
    let raw = line
        .strip_prefix("deno ")
        .and_then(|s| s.split_whitespace().next())
        .context("unexpected Deno version output")?;
    let version = Version::parse(raw).context("invalid Deno version output")?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty() && version.major == 2,
        "installed Deno must be a stable version 2 release"
    );
    Ok(version)
}

#[cfg(windows)]
async fn extract_executable(archive: &Path) -> Result<Vec<u8>> {
    // Stream one fixed member to memory. No archive-provided paths are written.
    let mut command = Command::new(system_tar()?);
    command
        .arg("-xOf")
        .arg(archive)
        .arg("deno.exe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .kill_on_drop(true);
    let mut child = command.spawn().context("start Windows tar to extract Deno")?;
    let stdout = child.stdout.take().context("capture extracted Deno")?;
    timeout(PROCESS_TIMEOUT, async {
        let mut bytes = Vec::new();
        stdout.take(MAX_EXE + 1).read_to_end(&mut bytes).await?;
        ensure!(!bytes.is_empty() && bytes.len() as u64 <= MAX_EXE, "invalid extracted Deno size");
        let status = child.wait().await?;
        ensure!(status.success(), "Deno archive did not contain the expected executable");
        ensure!(bytes.starts_with(b"MZ"), "extracted Deno is not a Windows executable");
        Ok::<_, anyhow::Error>(bytes)
    })
    .await
    .context("Deno extraction timed out")?
}

#[cfg(not(windows))]
async fn extract_executable(_: &Path) -> Result<Vec<u8>> {
    bail!("Deno updates are available on Windows only")
}

struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        // Delete only the specific files created in our uniquely named staging directory.
        for name in ["archive.zip", "deno.exe", "deno.exe.sha256"] {
            let _ = std::fs::remove_file(self.0.join(name));
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn regular_directory(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path).context("inspect Deno update directory")?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "unsafe Deno update directory"
    );
    Ok(())
}

async fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .with_context(|| format!("create {}", path.display()))?;
    file.write_all(bytes).await.context("write staged Deno update")?;
    file.sync_all().await.context("flush staged Deno update")?;
    Ok(())
}

/// Download and activate a stable official Deno release. Caller must hold the
/// application dispatch gate and prevent new jobs while installing.
pub async fn check_and_install(
    current_executable: &Path,
    directory: &Path,
) -> Result<UpdateOutcome> {
    ensure!(cfg!(windows), "Deno updates are available on Windows only");
    let current = probe(current_executable).await?;
    let client = reqwest::Client::builder()
        .user_agent(concat!("YtSave/", env!("CARGO_PKG_VERSION")))
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() < 5
                && url.scheme() == "https"
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && matches!(
                    url.host_str(),
                    Some(
                        "api.github.com"
                            | "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.error("redirect left approved GitHub hosts")
            }
        }))
        .build()
        .context("create Deno update client")?;
    let response = client
        .get(API)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .context("request official Deno release")?
        .error_for_status()
        .context("official Deno release service returned an error")?;
    let release: Release = serde_json::from_slice(&response_bytes(response, MAX_METADATA).await?)
        .context("parse official Deno release")?;
    ensure!(!release.draft && !release.prerelease, "Deno release is not stable");
    let latest = stable_tag(&release.tag_name)?;
    ensure!(latest >= Version::new(2, 3, 0), "Deno release is below the supported runtime floor");
    if latest <= current {
        return Ok(UpdateOutcome::AlreadyCurrent {
            installed: current.to_string(),
            latest: latest.to_string(),
        });
    }
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == ASSET)
        .context("official release has no Windows x64 Deno archive")?;
    let expected = asset_digest(asset, &latest)?;
    let response = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .context("download Deno archive")?
        .error_for_status()
        .context("Deno archive download failed")?;
    let archive = response_bytes(response, MAX_ARCHIVE).await?;
    ensure!(digest(&archive) == expected, "Deno archive SHA-256 mismatch");

    tokio::fs::create_dir_all(directory).await.context("create Deno update directory")?;
    regular_directory(directory)?;
    let versions = directory.join("versions");
    tokio::fs::create_dir_all(&versions).await.context("create Deno versions directory")?;
    regular_directory(&versions)?;
    let stage = Stage(directory.join(format!("stage-{}", Uuid::new_v4())));
    tokio::fs::create_dir(&stage.0).await.context("create unique Deno staging directory")?;
    let archive_path = stage.0.join("archive.zip");
    write_new(&archive_path, &archive).await?;
    let reread = tokio::fs::read(&archive_path).await.context("re-read staged Deno archive")?;
    ensure!(digest(&reread) == expected, "staged Deno archive SHA-256 mismatch");
    drop(reread);
    drop(archive);
    let executable = extract_executable(&archive_path).await?;
    let checksum = hex(&digest(&executable));
    let stage_exe = stage.0.join("deno.exe");
    write_new(&stage_exe, &executable).await?;
    ensure!(probe(&stage_exe).await? == latest, "staged Deno version did not match the release");
    write_new(&stage.0.join("deno.exe.sha256"), checksum.as_bytes()).await?;
    let target = versions.join(latest.to_string());
    // Never replace an existing version directory, including links.
    match std::fs::symlink_metadata(&target) {
        Ok(_) => bail!("Deno version directory already exists; it was preserved"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect Deno version destination"),
    }
    tokio::fs::rename(&stage.0, &target).await.context("publish verified Deno version")?;
    // The archive is not needed after extraction. Remove only our own staged file.
    let _ = tokio::fs::remove_file(target.join("archive.zip")).await;
    activate(directory, &latest)?;
    Ok(UpdateOutcome::Updated { previous: current.to_string(), installed: latest.to_string() })
}

fn activate(directory: &Path, version: &Version) -> Result<()> {
    let active = directory.join("active-version");
    let previous = directory.join("previous-version");
    for marker in [&active, &previous] {
        match std::fs::symlink_metadata(marker) {
            Ok(meta) => ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "unsafe Deno version marker"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect Deno version marker"),
        }
    }
    let stage = directory.join(format!("active-{}.tmp", Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stage)
        .context("create Deno activation marker")?;
    use std::io::Write as _;
    file.write_all(version.to_string().as_bytes())?;
    file.sync_all()?;
    drop(file);
    if previous.exists() {
        std::fs::remove_file(&previous).context("remove old Deno rollback marker")?;
    }
    let had_active = active.exists();
    if had_active {
        std::fs::rename(&active, &previous).context("preserve previous Deno marker")?;
    }
    if let Err(error) = std::fs::rename(&stage, &active) {
        if had_active {
            let _ = std::fs::rename(&previous, &active);
        }
        let _ = std::fs::remove_file(&stage);
        return Err(error).context("activate Deno version");
    }
    Ok(())
}

/// Resolve a previously installed version only after rechecking its checksum
/// and reported version. Return the packaged runtime if neither marker is valid.
pub async fn recover(directory: &Path, packaged: &Path) -> PathBuf {
    for marker in ["active-version", "previous-version"] {
        let path = directory.join(marker);
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > 64 {
            continue;
        }
        let Ok(value) = tokio::fs::read_to_string(&path).await else { continue };
        let Ok(version) = stable_tag(&format!("v{}", value.trim())) else { continue };
        let folder = directory.join("versions").join(version.to_string());
        if regular_directory(directory).is_err()
            || regular_directory(&directory.join("versions")).is_err()
            || regular_directory(&folder).is_err()
        {
            continue;
        }
        let exe = folder.join("deno.exe");
        let checksum = folder.join("deno.exe.sha256");
        let mut safe = true;
        for (path, max) in [(&exe, MAX_EXE), (&checksum, 64)] {
            match std::fs::symlink_metadata(path) {
                Ok(m)
                    if m.is_file()
                        && !m.file_type().is_symlink()
                        && m.len() > 0
                        && m.len() <= max => {}
                _ => safe = false,
            }
        }
        if !safe {
            continue;
        }
        let (Ok(bytes), Ok(expected)) =
            (tokio::fs::read(&exe).await, tokio::fs::read_to_string(&checksum).await)
        else {
            continue;
        };
        if hex(&digest(&bytes)) != expected.trim() {
            continue;
        }
        if probe(&exe).await.is_ok_and(|actual| actual == version) {
            return exe;
        }
    }
    packaged.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_tags_and_assets_are_strict() {
        let version = stable_tag("v2.9.7").unwrap();
        for tag in ["2.9.7", "v2.9.7-rc.1", "v3.0.0", "v2.9.7+custom", "../v2.9.7"] {
            assert!(stable_tag(tag).is_err());
        }
        let mut asset = Asset {
            name: ASSET.to_owned(),
            browser_download_url: format!(
                "https://github.com/denoland/deno/releases/download/v{version}/{ASSET}"
            ),
            digest: Some(format!("sha256:{}", "ab".repeat(32))),
        };
        assert_eq!(asset_digest(&asset, &version).unwrap(), [0xab; 32]);
        asset.browser_download_url = "https://example.com/deno.zip".to_owned();
        assert!(asset_digest(&asset, &version).is_err());
    }
}

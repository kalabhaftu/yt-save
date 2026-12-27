//! Local diagnostics reports deliberately exclude raw logs, URLs and cookie data.
use crate::dependencies::{DependencyReadiness, ExecutableStatus};
use std::path::Path;

fn status(value: &ExecutableStatus) -> String {
    match value {
        ExecutableStatus::Ready(version) => {
            let words: Vec<_> =
                version.lines().next().unwrap_or("").split_whitespace().take(3).collect();
            let safe = |word: &str| {
                word.len() <= 80
                    && word.chars().all(|c| c.is_ascii_alphanumeric() || ".-_+".contains(c))
            };
            if words.len() >= 3 && words[1] == "version" && words[..3].iter().all(|word| safe(word))
            {
                words[..3].join(" ")
            } else if words.len() >= 2 && safe(words[0]) && safe(words[1]) {
                words[..2].join(" ")
            } else if words.len() == 1 && safe(words[0]) {
                words[0].to_owned()
            } else {
                "Available".to_owned()
            }
        }
        ExecutableStatus::Missing => "Missing".to_owned(),
        ExecutableStatus::Failed(_) => "Failed to start or respond".to_owned(),
    }
}

pub(super) fn report(readiness: &DependencyReadiness, log_directory: &Path) -> String {
    let mut lines = vec![
        format!("Yt Save {}", env!("CARGO_PKG_VERSION")),
        format!("Platform {} / {}", std::env::consts::OS, std::env::consts::ARCH),
        format!("yt-dlp: {}", status(&readiness.yt_dlp)),
        format!("Deno: {}", status(&readiness.deno)),
        format!("FFmpeg: {}", status(&readiness.ffmpeg)),
        format!("FFprobe: {}", status(&readiness.ffprobe)),
    ];
    // Count recent errors without copying log lines, which can contain private URLs.
    let log = log_directory.join("yt-save.log");
    match read_recent_counts(&log) {
        Ok((errors, warnings)) => {
            lines.push(format!("Recent log excerpt: {errors} errors, {warnings} warnings"))
        }
        Err(_) => lines.push("Recent log excerpt unavailable".to_owned()),
    }
    lines.push("Raw log lines, URLs, paths and sign-in cookies are excluded.".to_owned());
    lines.join("\n")
}

fn read_recent_counts(path: &Path) -> std::io::Result<(usize, usize)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(64 * 1024)))?;
    let mut bytes = Vec::new();
    file.take(64 * 1024).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let errors = text.lines().filter(|line| line.contains(" ERROR ")).count();
    let warnings = text.lines().filter(|line| line.contains(" WARN ")).count();
    Ok((errors, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_tool_details_are_not_exported() {
        assert_eq!(
            status(&ExecutableStatus::Failed("secret URL".into())),
            "Failed to start or respond"
        );
        assert_eq!(status(&ExecutableStatus::Missing), "Missing");
        assert_eq!(status(&ExecutableStatus::Ready("version 1\nextra".into())), "version 1");
    }
}

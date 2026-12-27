//! Classify downloader failures without retaining URLs, credentials or raw stderr.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Network,
    RateLimited,
    ExpiredMediaUrl,
    DiskFull,
    MissingDependency,
    UnsupportedUrl,
    AccessDenied,
    Unavailable,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    RetryAfter(u64),
    ReextractAfter(u64),
    Pause,
    Repair,
    Explain,
}

impl FailureKind {
    pub fn guidance(self) -> &'static str {
        match self {
            Self::Network => {
                "The network connection was interrupted. Check your connection if retries fail."
            }
            Self::RateLimited => {
                "The site is limiting requests. The app will wait before retrying."
            }
            Self::ExpiredMediaUrl => {
                "The media link expired. Refresh the media details before retrying."
            }
            Self::DiskFull => {
                "The destination is full. Free space or choose another folder, then resume."
            }
            Self::MissingDependency => {
                "A required media tool is missing. Repair or reinstall the bundled dependencies."
            }
            Self::UnsupportedUrl => {
                "This URL is not supported by the installed yt-dlp version. Check the link or update yt-dlp."
            }
            Self::AccessDenied => {
                "The site denied access. Check availability and sign in explicitly if required."
            }
            Self::Unavailable => "The media is unavailable. Check the URL and its availability.",
            Self::Unknown => {
                "The download failed. Check the application log or try again manually."
            }
        }
    }
}

/// Classify raw yt-dlp or filesystem error text. Specific permanent failures take
/// precedence over generic network words in the same diagnostic.
pub fn classify(message: &str) -> FailureKind {
    let text = message.to_ascii_lowercase();
    let contains = |patterns: &[&str]| patterns.iter().any(|pattern| text.contains(pattern));
    if contains(&[
        "no space left on device",
        "disk full",
        "not enough space",
        "insufficient disk space",
        "error 112",
        "os error 112",
        "disk quota exceeded",
        "quota exceeded",
    ]) {
        FailureKind::DiskFull
    } else if contains(&[
        "ffmpeg not found",
        "ffprobe not found",
        "ffmpeg-location",
        "no supported javascript runtime",
        "javascript runtime could not be found",
        "yt-dlp-ejs",
        "missing executable",
        "bundled yt-dlp executable is missing",
    ]) {
        FailureKind::MissingDependency
    } else if contains(&["unsupported url", "no suitable extractor"]) {
        FailureKind::UnsupportedUrl
    } else if contains(&[
        "expired media url",
        "media url has expired",
        "url has expired",
        "signed url expired",
        "signature has expired",
        "request has expired",
    ]) {
        FailureKind::ExpiredMediaUrl
    } else if contains(&["http error 429", "too many requests", "rate limit", "rate-limit"]) {
        FailureKind::RateLimited
    } else if contains(&[
        "sign in",
        "login required",
        "private video",
        "http error 403",
        "forbidden",
        "access denied",
        "authentication required",
    ]) {
        FailureKind::AccessDenied
    } else if contains(&[
        "http error 404",
        "http error 410",
        "video unavailable",
        "media unavailable",
        "requested format is not available",
        "requested formats are not available",
    ]) {
        FailureKind::Unavailable
    } else if contains(&[
        "http error 408",
        "http error 500",
        "http error 502",
        "http error 503",
        "http error 504",
        "temporarily unavailable",
        "temporary failure",
        "timed out",
        "timeout",
        "connection reset",
        "connection refused",
        "connection aborted",
        "connection was forcibly closed",
        "connection was closed",
        "winerror 10053",
        "winerror 10054",
        "winerror 10060",
        "winerror 10051",
        "remote end closed",
        "network is unreachable",
        "network unreachable",
        "getaddrinfo failed",
        "name or service not known",
        "could not resolve host",
    ]) {
        FailureKind::Network
    } else {
        FailureKind::Unknown
    }
}

/// Parse an explicit numeric Retry-After header if yt-dlp includes it in diagnostics.
/// HTTP-date values are ignored; the bounded default delay applies instead.
pub fn retry_after_seconds(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let (_, tail) = lower.split_once("retry-after:")?;
    let digits: String = tail.trim_start().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Compute a bounded recovery action. The caller also enforces the user's retry
/// limit. Expired URLs get one automatic re-extraction, and 403 alone never does.
pub fn recovery(
    kind: FailureKind,
    attempts_already_scheduled: u32,
    max_attempts: u32,
    retry_after_seconds: Option<u64>,
) -> Recovery {
    match kind {
        FailureKind::DiskFull => Recovery::Pause,
        FailureKind::MissingDependency => Recovery::Repair,
        FailureKind::Network | FailureKind::RateLimited | FailureKind::ExpiredMediaUrl
            if attempts_already_scheduled < max_attempts =>
        {
            let multiplier =
                1u64.checked_shl(attempts_already_scheduled.min(20)).unwrap_or(u64::MAX);
            match kind {
                FailureKind::Network => {
                    Recovery::RetryAfter(15u64.saturating_mul(multiplier).min(240))
                }
                FailureKind::RateLimited => Recovery::RetryAfter(
                    60u64.saturating_mul(multiplier).max(retry_after_seconds.unwrap_or(0)).min(900),
                ),
                FailureKind::ExpiredMediaUrl if attempts_already_scheduled == 0 => {
                    Recovery::ReextractAfter(5)
                }
                _ => Recovery::Explain,
            }
        }
        _ => Recovery::Explain,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specific_errors_take_priority_and_access_is_not_assumed_expired() {
        assert_eq!(classify("HTTP Error 403: signed URL expired"), FailureKind::ExpiredMediaUrl);
        assert_eq!(classify("HTTP Error 403: Forbidden"), FailureKind::AccessDenied);
        assert_eq!(classify("disk full while connection timed out"), FailureKind::DiskFull);
        assert_eq!(classify("Unsupported URL: https://example.test"), FailureKind::UnsupportedUrl);
        assert_eq!(classify("ffmpeg not found"), FailureKind::MissingDependency);
        assert_eq!(classify("HTTP Error 429: Too Many Requests"), FailureKind::RateLimited);
        assert_eq!(classify("WinError 10054 connection reset"), FailureKind::Network);
    }

    #[test]
    fn retries_are_bounded_and_use_distinct_delays() {
        assert_eq!(recovery(FailureKind::Network, 0, 3, None), Recovery::RetryAfter(15));
        assert_eq!(recovery(FailureKind::Network, 3, 3, None), Recovery::Explain);
        assert_eq!(recovery(FailureKind::RateLimited, 0, 3, Some(120)), Recovery::RetryAfter(120));
        assert_eq!(
            recovery(FailureKind::RateLimited, 100, 101, Some(5000)),
            Recovery::RetryAfter(900)
        );
        assert_eq!(recovery(FailureKind::ExpiredMediaUrl, 0, 3, None), Recovery::ReextractAfter(5));
        assert_eq!(recovery(FailureKind::ExpiredMediaUrl, 1, 3, None), Recovery::Explain);
        assert_eq!(recovery(FailureKind::DiskFull, 0, 0, None), Recovery::Pause);
        assert_eq!(retry_after_seconds("Retry-After: 120\n"), Some(120));
        assert_eq!(retry_after_seconds("Retry-After: Wed, 21 Oct"), None);
        assert_eq!(recovery(FailureKind::MissingDependency, 0, 3, None), Recovery::Repair);
    }
}

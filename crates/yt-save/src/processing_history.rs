//! Bounded estimates from observed post-processing durations, in seconds.
use crate::model::DownloadMode;

pub const SAMPLES_PER_MODE: usize = 64;
const MIN_SAMPLES: usize = 5;
pub const MAX_SAMPLE_SECONDS: u64 = 24 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcessingEstimate {
    pub lower_seconds: u64,
    pub upper_seconds: u64,
    pub samples: usize,
}

/// Use the middle half and upper tail of observed durations. This is a rough
/// per-job range, not a guarantee. Unknown or insufficient history returns None.
pub fn estimate(samples: &[u64]) -> Option<ProcessingEstimate> {
    let mut values: Vec<_> = samples
        .iter()
        .copied()
        .filter(|n| (1..=MAX_SAMPLE_SECONDS).contains(n))
        .take(SAMPLES_PER_MODE)
        .collect();
    if values.len() < MIN_SAMPLES {
        return None;
    }
    values.sort_unstable();
    let last = values.len() - 1;
    Some(ProcessingEstimate {
        lower_seconds: values[last / 4],
        upper_seconds: values[(last * 9).div_ceil(10)],
        samples: values.len(),
    })
}

/// Separate materially different processing workloads in the local history.
pub fn mode_key(mode: DownloadMode) -> &'static str {
    match mode {
        DownloadMode::Video => "video",
        DownloadMode::VideoOnly => "video_only",
        DownloadMode::AudioOnly => "audio",
        DownloadMode::SubtitlesOnly => "subtitles",
        DownloadMode::MetadataOnly => "metadata",
        DownloadMode::ThumbnailOnly => "thumbnail",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requires_valid_observations_and_reports_a_range() {
        assert!(estimate(&[0, 1, 2, 3, u64::MAX]).is_none());
        let range = estimate(&[1, 2, 3, 4, 5, 6, 7, 8, 9]).unwrap();
        assert_eq!(range.lower_seconds, 3);
        assert_eq!(range.upper_seconds, 9);
        assert_eq!(range.samples, 9);
    }
}

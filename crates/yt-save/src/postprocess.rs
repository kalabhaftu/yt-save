//! Bounded, display-safe interpretation of yt-dlp postprocessor progress.
//!
//! Request `postprocess:__YT_SAVE_POSTPROCESS__%(progress.postprocessor)s|%(progress.status)s`
//! with `--progress-template`. Only the fixed set of display labels leaves this module.

pub const PROGRESS_PREFIX: &str = "__YT_SAVE_POSTPROCESS__";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Merge,
    Convert,
    Tag,
    Thumbnail,
    Subtitles,
    Chapters,
    Move,
    Other,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "Merging streams",
            Self::Convert => "Converting media",
            Self::Tag => "Writing metadata",
            Self::Thumbnail => "Embedding artwork",
            Self::Subtitles => "Processing subtitles",
            Self::Chapters => "Processing chapters",
            Self::Move => "Moving output",
            Self::Other => "Post-processing",
        }
    }

    fn from_processor(name: &str) -> Self {
        match name {
            "Merger" => Self::Merge,
            "ExtractAudio" | "VideoRemuxer" | "VideoConvertor" => Self::Convert,
            "Metadata" => Self::Tag,
            "EmbedThumbnail" | "ThumbnailsConvertor" => Self::Thumbnail,
            "EmbedSubtitle" | "SubtitlesConvertor" => Self::Subtitles,
            "ModifyChapters" | "SplitChapters" => Self::Chapters,
            "MoveFiles" => Self::Move,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Started,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub stage: Stage,
    pub phase: Phase,
}

/// Parse a complete machine-readable line. Unknown processors are deliberately
/// displayed generically, and malformed or oversized input is discarded.
pub fn parse_line(line: &str) -> Option<Event> {
    let payload = line.strip_prefix(PROGRESS_PREFIX)?;
    if payload.len() > 128 {
        return None;
    }
    let (processor, status) = payload.split_once('|')?;
    if processor.is_empty() || !processor.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let phase = match status {
        "started" => Phase::Started,
        "finished" => Phase::Finished,
        _ => return None,
    };
    Some(Event { stage: Stage::from_processor(processor), phase })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_real_processors_and_hides_unknown_names() {
        let event = parse_line("__YT_SAVE_POSTPROCESS__Merger|started").unwrap();
        assert_eq!(event, Event { stage: Stage::Merge, phase: Phase::Started });
        assert_eq!(event.stage.label(), "Merging streams");
        assert_eq!(
            parse_line("__YT_SAVE_POSTPROCESS__FutureProcessor|finished"),
            Some(Event { stage: Stage::Other, phase: Phase::Finished })
        );
    }

    #[test]
    fn rejects_malformed_or_unbounded_events() {
        for line in [
            "Merger|started",
            "__YT_SAVE_POSTPROCESS__|started",
            "__YT_SAVE_POSTPROCESS__Merger|failed",
            "__YT_SAVE_POSTPROCESS__Merger|started|extra",
            "__YT_SAVE_POSTPROCESS__path/to/file|started",
        ] {
            assert!(parse_line(line).is_none());
        }
        assert!(parse_line(&format!("{PROGRESS_PREFIX}{}|started", "a".repeat(129))).is_none());
    }
}

use serde::{Deserialize, Serialize};

pub const DOWNLOAD_SPEED_LIMIT_CHOICES: [u64; 9] =
    [0, 250_000, 500_000, 1_000_000, 2_000_000, 5_000_000, 10_000_000, 25_000_000, 50_000_000];

pub fn normalize_download_speed_limit(bytes_per_second: u64) -> u64 {
    if DOWNLOAD_SPEED_LIMIT_CHOICES.contains(&bytes_per_second) { bytes_per_second } else { 0 }
}

pub fn download_speed_limit_from_database(value: Option<&str>) -> u64 {
    value
        .and_then(|value| value.parse::<u64>().ok())
        .map(normalize_download_speed_limit)
        .unwrap_or_default()
}

pub fn download_speed_limit_from_label(value: &str) -> u64 {
    match value {
        "250 KB/s" => 250_000,
        "500 KB/s" => 500_000,
        "1 MB/s" => 1_000_000,
        "2 MB/s" => 2_000_000,
        "5 MB/s" => 5_000_000,
        "10 MB/s" => 10_000_000,
        "25 MB/s" => 25_000_000,
        "50 MB/s" => 50_000_000,
        _ => 0,
    }
}

pub fn download_speed_limit_label(bytes_per_second: u64) -> &'static str {
    match normalize_download_speed_limit(bytes_per_second) {
        250_000 => "250 KB/s",
        500_000 => "500 KB/s",
        1_000_000 => "1 MB/s",
        2_000_000 => "2 MB/s",
        5_000_000 => "5 MB/s",
        10_000_000 => "10 MB/s",
        25_000_000 => "25 MB/s",
        50_000_000 => "50 MB/s",
        _ => "Unlimited",
    }
}

pub fn download_speed_limit_argument(bytes_per_second: u64) -> Option<String> {
    let bytes_per_second = normalize_download_speed_limit(bytes_per_second);
    (bytes_per_second != 0).then(|| bytes_per_second.to_string())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadMode {
    #[default]
    Video,
    VideoOnly,
    AudioOnly,
    SubtitlesOnly,
    MetadataOnly,
    ThumbnailOnly,
}

pub const SCHEDULE_REPEAT_INTERVAL_HOURLY: i64 = 60 * 60;
pub const SCHEDULE_REPEAT_INTERVAL_DAILY: i64 = 24 * 60 * 60;
pub const SCHEDULE_REPEAT_INTERVAL_WEEKLY: i64 = 7 * 24 * 60 * 60;

pub fn schedule_repeat_interval_from_label(value: &str) -> Option<i64> {
    match value.trim() {
        "Every hour" => Some(SCHEDULE_REPEAT_INTERVAL_HOURLY),
        "Every day" => Some(SCHEDULE_REPEAT_INTERVAL_DAILY),
        "Every week" => Some(SCHEDULE_REPEAT_INTERVAL_WEEKLY),
        _ => None,
    }
}

pub fn schedule_repeat_interval_label(value: Option<i64>) -> &'static str {
    match value {
        Some(SCHEDULE_REPEAT_INTERVAL_HOURLY) => "hourly",
        Some(SCHEDULE_REPEAT_INTERVAL_DAILY) => "daily",
        Some(SCHEDULE_REPEAT_INTERVAL_WEEKLY) => "weekly",
        _ => "once",
    }
}

pub fn is_supported_schedule_repeat_interval(value: i64) -> bool {
    matches!(
        value,
        SCHEDULE_REPEAT_INTERVAL_HOURLY
            | SCHEDULE_REPEAT_INTERVAL_DAILY
            | SCHEDULE_REPEAT_INTERVAL_WEEKLY
    )
}

impl DownloadMode {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::VideoOnly => "video_only",
            Self::AudioOnly => "audio",
            Self::SubtitlesOnly => "subtitles",
            Self::MetadataOnly => "metadata",
            Self::ThumbnailOnly => "thumbnail",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "video" => Some(Self::Video),
            "video_only" => Some(Self::VideoOnly),
            "audio" => Some(Self::AudioOnly),
            "subtitles" => Some(Self::SubtitlesOnly),
            "metadata" => Some(Self::MetadataOnly),
            "thumbnail" => Some(Self::ThumbnailOnly),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleFormat {
    Srt,
    #[default]
    Vtt,
}

impl SubtitleFormat {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Vtt => "vtt",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "srt" => Some(Self::Srt),
            "vtt" => Some(Self::Vtt),
            _ => None,
        }
    }
}

pub fn normalize_subtitle_languages(value: &str) -> Option<String> {
    let mut languages = Vec::new();
    for language in value.split(',').map(str::trim) {
        if language.is_empty()
            || language.len() > 32
            || !language.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
            || languages.iter().any(|existing: &String| existing.eq_ignore_ascii_case(language))
        {
            return None;
        }
        languages.push(language.to_owned());
    }
    if languages.is_empty() || languages.len() > 8 {
        return None;
    }
    let includes_all = languages.iter().any(|language| language.eq_ignore_ascii_case("all"));
    if includes_all && languages.len() != 1 {
        return None;
    }
    Some(languages.join(","))
}

pub fn subtitle_languages_available(requested: &str, available: &[String]) -> bool {
    if available.is_empty() {
        return false;
    }
    requested.eq_ignore_ascii_case("all")
        || requested.split(',').map(str::trim).all(|language| {
            available.iter().any(|candidate| candidate.eq_ignore_ascii_case(language))
        })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    #[default]
    Original,
    Mp3,
    M4a,
    Opus,
    Aac,
    Alac,
    Flac,
    Vorbis,
    Wav,
}

impl AudioFormat {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Mp3 => "mp3",
            Self::M4a => "m4a",
            Self::Opus => "opus",
            Self::Aac => "aac",
            Self::Alac => "alac",
            Self::Flac => "flac",
            Self::Vorbis => "vorbis",
            Self::Wav => "wav",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "original" => Some(Self::Original),
            "mp3" => Some(Self::Mp3),
            "m4a" => Some(Self::M4a),
            "opus" => Some(Self::Opus),
            "aac" => Some(Self::Aac),
            "alac" => Some(Self::Alac),
            "flac" => Some(Self::Flac),
            "vorbis" => Some(Self::Vorbis),
            "wav" => Some(Self::Wav),
            _ => None,
        }
    }

    pub fn yt_dlp_name(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::Mp3 => Some("mp3"),
            Self::M4a => Some("m4a"),
            Self::Opus => Some("opus"),
            Self::Aac => Some("aac"),
            Self::Alac => Some("alac"),
            Self::Flac => Some("flac"),
            Self::Vorbis => Some("vorbis"),
            Self::Wav => Some("wav"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Mp3 => "MP3",
            Self::M4a => "M4A",
            Self::Opus => "Opus",
            Self::Aac => "AAC",
            Self::Alac => "ALAC",
            Self::Flac => "FLAC",
            Self::Vorbis => "Vorbis",
            Self::Wav => "WAV",
        }
    }

    pub fn supports_quality_setting(self) -> bool {
        matches!(self, Self::Mp3 | Self::M4a | Self::Opus | Self::Aac | Self::Vorbis)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioQuality {
    #[default]
    Best,
    K320,
    K192,
    K128,
}

impl AudioQuality {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Best => "best",
            Self::K320 => "320k",
            Self::K192 => "192k",
            Self::K128 => "128k",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "best" => Some(Self::Best),
            "320k" => Some(Self::K320),
            "192k" => Some(Self::K192),
            "128k" => Some(Self::K128),
            _ => None,
        }
    }

    pub fn yt_dlp_argument(self) -> &'static str {
        match self {
            Self::Best => "0",
            Self::K320 => "320K",
            Self::K192 => "192K",
            Self::K128 => "128K",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Best => "Best",
            Self::K320 => "320 kbps",
            Self::K192 => "192 kbps",
            Self::K128 => "128 kbps",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoQuality {
    #[default]
    Best,
    P2160,
    P1440,
    P1080,
    P720,
    P480,
    P360,
    Lowest,
}

/// Controls how automatic video selection handles an unavailable requested height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoFallbackPolicy {
    Strict,
    #[default]
    Lower,
    LowerThenBest,
}

impl VideoFallbackPolicy {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Lower => "lower",
            Self::LowerThenBest => "lower_then_best",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "strict" => Some(Self::Strict),
            "lower" => Some(Self::Lower),
            "lower_then_best" => Some(Self::LowerThenBest),
            _ => None,
        }
    }
}

/// A selector and explanation based on the inspected formats. Explicit format IDs bypass this plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoQualityPlan {
    pub selector: String,
    pub explanation: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecPreference {
    #[default]
    Automatic,
    H264,
    H265,
    Vp9,
    Av1,
}

impl VideoCodecPreference {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Vp9 => "vp9",
            Self::Av1 => "av1",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "automatic" => Some(Self::Automatic),
            "h264" => Some(Self::H264),
            "h265" => Some(Self::H265),
            "vp9" => Some(Self::Vp9),
            "av1" => Some(Self::Av1),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoContainer {
    #[default]
    Automatic,
    Mp4,
    Mkv,
    Webm,
}

impl VideoContainer {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::Webm => "webm",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "automatic" => Some(Self::Automatic),
            "mp4" => Some(Self::Mp4),
            "mkv" => Some(Self::Mkv),
            "webm" => Some(Self::Webm),
            _ => None,
        }
    }
}

impl VideoQuality {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Best => "best",
            Self::P2160 => "2160p",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
            Self::P360 => "360p",
            Self::Lowest => "lowest",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "best" => Some(Self::Best),
            "2160p" => Some(Self::P2160),
            "1440p" => Some(Self::P1440),
            "1080p" => Some(Self::P1080),
            "720p" => Some(Self::P720),
            "480p" => Some(Self::P480),
            "360p" => Some(Self::P360),
            "lowest" => Some(Self::Lowest),
            _ => None,
        }
    }

    pub fn from_ui_label(value: &str) -> Option<Self> {
        match value {
            "Best" => Some(Self::Best),
            "2160p / 4K" => Some(Self::P2160),
            "1440p" => Some(Self::P1440),
            "1080p" => Some(Self::P1080),
            "720p" => Some(Self::P720),
            "480p" => Some(Self::P480),
            "360p" => Some(Self::P360),
            "Lowest" => Some(Self::Lowest),
            _ => None,
        }
    }

    pub fn height(self) -> Option<u32> {
        match self {
            Self::P2160 => Some(2160),
            Self::P1440 => Some(1440),
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
            Self::P360 => Some(360),
            Self::Best | Self::Lowest => None,
        }
    }

    pub fn yt_dlp_format(self) -> &'static str {
        match self {
            Self::Best => "bv*+ba/b",
            Self::P2160 => "bestvideo[height<=2160]+bestaudio/best[height<=2160]",
            Self::P1440 => "bestvideo[height<=1440]+bestaudio/best[height<=1440]",
            Self::P1080 => "bestvideo[height<=1080]+bestaudio/best[height<=1080]",
            Self::P720 => "bestvideo[height<=720]+bestaudio/best[height<=720]",
            Self::P480 => "bestvideo[height<=480]+bestaudio/best[height<=480]",
            Self::P360 => "bestvideo[height<=360]+bestaudio/best[height<=360]",
            Self::Lowest => "worstvideo+worstaudio/worst",
        }
    }

    /// Selects a video stream without an audio stream, preserving the requested height cap.
    pub fn yt_dlp_video_only_format(self) -> &'static str {
        match self {
            Self::Best => "bestvideo",
            Self::P2160 => "bestvideo[height<=2160]",
            Self::P1440 => "bestvideo[height<=1440]",
            Self::P1080 => "bestvideo[height<=1080]",
            Self::P720 => "bestvideo[height<=720]",
            Self::P480 => "bestvideo[height<=480]",
            Self::P360 => "bestvideo[height<=360]",
            Self::Lowest => "worstvideo",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Best => "Best",
            Self::P2160 => "2160p / 4K",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
            Self::P480 => "480p",
            Self::P360 => "360p",
            Self::Lowest => "Lowest",
        }
    }
}

/// Defaults shown in the New download form. Per-job choices remain persisted on each queue row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileCollisionPolicy {
    #[default]
    Preserve,
    Replace,
    SeparateCopy,
}

impl FileCollisionPolicy {
    pub fn as_database_value(self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::Replace => "replace",
            Self::SeparateCopy => "separate_copy",
        }
    }

    pub fn from_database_value(value: &str) -> Option<Self> {
        match value {
            "preserve" => Some(Self::Preserve),
            "replace" => Some(Self::Replace),
            "separate_copy" => Some(Self::SeparateCopy),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DownloadPresets {
    /// Queue priority for new jobs. Legacy presets use normal priority.
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub split_chapters: bool,
    #[serde(default)]
    pub embed_metadata: bool,
    #[serde(default)]
    pub embed_thumbnail: bool,
    #[serde(default)]
    pub embed_subtitles: bool,
    #[serde(default)]
    pub range_start_seconds: Option<f64>,
    #[serde(default)]
    pub range_end_seconds: Option<f64>,
    #[serde(default)]
    pub video_codec: VideoCodecPreference,
    #[serde(default)]
    pub video_container: VideoContainer,
    #[serde(default)]
    pub collision_policy: FileCollisionPolicy,
    pub mode: DownloadMode,
    pub audio_format: AudioFormat,
    pub audio_quality: AudioQuality,
    pub video_quality: VideoQuality,
    #[serde(default)]
    pub video_fallback_policy: VideoFallbackPolicy,
    pub download_speed_limit_bytes_per_second: u64,
}

/// A user-named snapshot of the New Download controls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NamedDownloadPreset {
    pub name: String,
    pub presets: DownloadPresets,
    pub subtitle_languages: String,
    pub subtitle_format: SubtitleFormat,
    pub include_auto_subtitles: bool,
    pub download_directory: String,
    /// Legacy presets inherit the current global organization preference.
    #[serde(default)]
    pub organize_media_folders: Option<bool>,
    #[serde(default)]
    pub group_downloads_by_site: Option<bool>,
    #[serde(default = "default_filename_template")]
    pub filename_template: String,
}

pub const MAX_SAVED_DOWNLOAD_PRESETS: usize = 32;

pub const DEFAULT_FILENAME_TEMPLATE: &str = "{title} [{id}]";

/// Validate an optional media interval in seconds. An omitted start means zero
/// and an omitted end means the end of the media.
pub fn validate_time_range(start: Option<f64>, end: Option<f64>) -> Result<(), String> {
    for value in [start, end].into_iter().flatten() {
        if !value.is_finite() || !(0.0..=31_536_000.0).contains(&value) {
            return Err(
                "Time range values must be finite seconds between zero and one year.".to_owned()
            );
        }
        if (value > 0.0 && (value * 1000.0).round() == 0.0)
            || (value * 1000.0 - (value * 1000.0).round()).abs() > 0.00001
        {
            return Err("Time range values can have at most three decimal places.".to_owned());
        }
    }
    if let Some(end) = end
        && (end * 1000.0).round() <= (start.unwrap_or(0.0) * 1000.0).round()
    {
        return Err("The end time must be greater than the start time.".to_owned());
    }
    Ok(())
}

/// yt-dlp accepts decimal seconds without exponent notation.
pub fn time_range_seconds(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let formatted = format!("{value:.3}");
    formatted.trim_end_matches('0').trim_end_matches('.').to_owned()
}
fn default_filename_template() -> String {
    DEFAULT_FILENAME_TEMPLATE.to_owned()
}
const MAX_FILENAME_TEMPLATE_CHARS: usize = 160;

/// Validate the small output-template language exposed to users. It intentionally accepts no
/// yt-dlp syntax directly. Path separators are allowed only between safe relative components.
pub fn normalize_filename_template(value: &str) -> Result<String, String> {
    let template = value.trim().replace('\\', "/");
    if template.is_empty() {
        return Err("Enter an output template.".to_owned());
    }
    if template.chars().count() > MAX_FILENAME_TEMPLATE_CHARS {
        return Err(format!(
            "Output templates can contain at most {MAX_FILENAME_TEMPLATE_CHARS} characters."
        ));
    }

    if template.chars().any(|character| {
        character.is_control() || matches!(character, ':' | '*' | '?' | '"' | '<' | '>' | '|' | '%')
    }) {
        return Err("Use safe relative folder and filename characters; raw yt-dlp expressions are not allowed.".to_owned());
    }

    if template.starts_with('/') || template.ends_with('/') || template.contains("//") {
        return Err(
            "Use relative folder names with one separator between each component.".to_owned()
        );
    }
    for component in template.split('/') {
        let trimmed = component.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
            return Err("Folder and filename components cannot be empty, '.' or '..'.".to_owned());
        }
        if component.ends_with('.') || component.ends_with(' ') {
            return Err(
                "Folder and filename components cannot end with a period or space.".to_owned()
            );
        }
        // Windows reserves these names even when followed by an extension.
        let stem = component.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.as_bytes()[3], b'1'..=b'9'));
        if reserved {
            return Err(
                "Folder and filename components cannot use Windows device names.".to_owned()
            );
        }
    }

    let mut has_variable = false;
    let filename_component = template.rsplit('/').next().unwrap_or_default();
    let has_filename_stem = [
        "title",
        "creator",
        "channel",
        "playlist",
        "playlist_index",
        "upload_date",
        "year",
        "id",
        "resolution",
    ]
    .iter()
    .any(|variable| filename_component.contains(&format!("{{{variable}}}")));
    let mut remaining = template.as_str();
    while let Some(open) = remaining.find('{') {
        let literal_prefix = &remaining[..open];
        if literal_prefix.contains('}') {
            return Err("A closing brace has no matching output variable.".to_owned());
        }
        remaining = &remaining[open + 1..];
        let Some(close) = remaining.find('}') else {
            return Err("An output variable is missing its closing brace.".to_owned());
        };
        let variable = &remaining[..close];
        if !matches!(
            variable,
            "title"
                | "creator"
                | "channel"
                | "playlist"
                | "playlist_index"
                | "upload_date"
                | "year"
                | "id"
                | "resolution"
                | "ext"
        ) {
            return Err(format!("Unsupported output variable: {{{variable}}}."));
        }
        if variable == "ext" {
            if !remaining[close + 1..].is_empty() {
                return Err("The {ext} variable must be the final output text.".to_owned());
            }
            if !literal_prefix.ends_with('.') {
                return Err(
                    "Place a period immediately before the final {ext} variable.".to_owned()
                );
            }
        }
        has_variable = true;
        remaining = &remaining[close + 1..];
    }
    if remaining.contains('}') {
        return Err("A closing brace has no matching filename variable.".to_owned());
    }
    if !has_variable || !has_filename_stem {
        return Err("Add an output variable other than {ext}, such as {title}.".to_owned());
    }
    Ok(template)
}

/// Convert validated user placeholders to documented yt-dlp output-template fields.
pub fn yt_dlp_output_template(value: &str) -> Result<String, String> {
    yt_dlp_output_template_with_playlist_folder(value, true)
}

/// Subscription jobs can already have a resolved source folder. In that case
/// disable this prefix to avoid nesting the playlist name twice.
pub fn yt_dlp_output_template_with_playlist_folder(
    value: &str,
    separate_playlist_folder: bool,
) -> Result<String, String> {
    yt_dlp_output_template_with_number(value, separate_playlist_folder, None)
}

/// Override only the output filename's playlist index. The source index used
/// by yt-dlp for selecting the actual entry remains unchanged.
pub fn yt_dlp_output_template_with_number(
    value: &str,
    separate_playlist_folder: bool,
    output_playlist_index: Option<u32>,
) -> Result<String, String> {
    if output_playlist_index.is_some_and(|index| !(1..=999_999).contains(&index)) {
        return Err("Output playlist index must be between 1 and 999999.".into());
    }
    let template = normalize_filename_template(value)?;
    let mut output = String::with_capacity(template.len() + 40);
    let mut remaining = template.as_str();
    let mut has_extension = false;
    while let Some(open) = remaining.find('{') {
        output.push_str(&remaining[..open]);
        let token_start = open + 1;
        let close =
            remaining[token_start..].find('}').expect("normalization checks closing braces")
                + token_start;
        let variable = &remaining[token_start..close];
        if variable == "playlist_index"
            && let Some(index) = output_playlist_index
        {
            output.push_str(&index.to_string());
            remaining = &remaining[close + 1..];
            continue;
        }
        let field = match variable {
            "title" => "title",
            "creator" => "uploader",
            "channel" => "channel",
            "playlist" => "playlist_title",
            "playlist_index" => "playlist_index",
            "upload_date" => "upload_date",
            "year" => {
                output.push_str("%(upload_date>%Y)s");
                remaining = &remaining[close + 1..];
                continue;
            }
            "id" => "id",
            "resolution" => "resolution",
            "ext" => {
                has_extension = true;
                "ext"
            }
            _ => unreachable!("normalization validates filename variables"),
        };
        output.push_str("%(");
        output.push_str(field);
        output.push_str(")s");
        remaining = &remaining[close + 1..];
    }
    output.push_str(remaining);
    if !has_extension {
        output.push_str(".%(ext)s");
    }
    // Insert custom numbering in the filename, even with the default template.
    if let Some(index) = output_playlist_index && !template.contains("{playlist_index}") {
        let filename_start = output.rfind('/').map_or(0, |position| position + 1);
        output.insert_str(filename_start, &format!("{index} - "));
    }
    Ok(if separate_playlist_folder { format!("%(playlist_title|.)s/{output}") } else { output })
}

/// Keeps preset labels compact and safe to show in the native UI.
pub fn normalize_saved_download_preset_name(value: &str) -> Option<String> {
    let name = value.trim();
    let length = name.chars().count();
    if length == 0 || length > 40 || name.chars().any(char::is_control) {
        return None;
    }
    Some(name.to_owned())
}

impl DownloadPresets {
    pub fn from_database_values(
        mode: Option<&str>,
        audio_format: Option<&str>,
        audio_quality: Option<&str>,
        video_quality: Option<&str>,
        download_speed_limit: Option<&str>,
    ) -> Self {
        Self {
            priority: 0,
            split_chapters: false,
            embed_metadata: false,
            embed_thumbnail: false,
            embed_subtitles: false,
            range_start_seconds: None,
            range_end_seconds: None,
            video_codec: VideoCodecPreference::default(),
            video_container: VideoContainer::default(),
            collision_policy: FileCollisionPolicy::default(),
            mode: mode.and_then(DownloadMode::from_database_value).unwrap_or_default(),
            audio_format: audio_format
                .and_then(AudioFormat::from_database_value)
                .unwrap_or_default(),
            audio_quality: audio_quality
                .and_then(AudioQuality::from_database_value)
                .unwrap_or_default(),
            video_quality: video_quality
                .and_then(VideoQuality::from_database_value)
                .unwrap_or_default(),
            video_fallback_policy: VideoFallbackPolicy::default(),
            download_speed_limit_bytes_per_second: download_speed_limit_from_database(
                download_speed_limit,
            ),
        }
    }

    pub fn from_ui_values(
        audio_only: bool,
        video_only: bool,
        audio_format: &str,
        audio_quality: &str,
        video_quality: &str,
    ) -> Self {
        Self {
            priority: 0,
            split_chapters: false,
            embed_metadata: false,
            embed_thumbnail: false,
            embed_subtitles: false,
            range_start_seconds: None,
            range_end_seconds: None,
            video_codec: VideoCodecPreference::default(),
            video_container: VideoContainer::default(),
            collision_policy: FileCollisionPolicy::default(),
            mode: if audio_only {
                DownloadMode::AudioOnly
            } else if video_only {
                DownloadMode::VideoOnly
            } else {
                DownloadMode::Video
            },
            audio_format: AudioFormat::from_database_value(audio_format).unwrap_or_default(),
            audio_quality: AudioQuality::from_database_value(audio_quality).unwrap_or_default(),
            video_quality: VideoQuality::from_ui_label(video_quality).unwrap_or_default(),
            video_fallback_policy: VideoFallbackPolicy::default(),
            download_speed_limit_bytes_per_second: 0,
        }
    }

    pub fn database_values(self) -> [(&'static str, String); 5] {
        [
            ("new_download_mode", self.mode.as_database_value().to_owned()),
            ("new_download_audio_format", self.audio_format.as_database_value().to_owned()),
            ("new_download_audio_quality", self.audio_quality.as_database_value().to_owned()),
            ("new_download_video_quality", self.video_quality.as_database_value().to_owned()),
            (
                "new_download_speed_limit_bytes_per_second",
                self.download_speed_limit_bytes_per_second.to_string(),
            ),
        ]
    }

    pub fn with_download_speed_limit_label(mut self, label: &str) -> Self {
        self.download_speed_limit_bytes_per_second = download_speed_limit_from_label(label);
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaMetadata {
    pub id: String,
    pub title: String,
    pub webpage_url: String,
    pub source: String,
    #[serde(default)]
    pub creator: Option<String>,
    #[serde(default)]
    pub upload_date: Option<String>,
    pub duration_seconds: Option<f64>,
    /// Best size reported for the selected media, without summing individual formats.
    #[serde(default)]
    pub estimated_size_bytes: Option<u64>,
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub chapters: Vec<MediaChapter>,
    pub format_count: usize,
    #[serde(default)]
    pub formats: Vec<MediaFormatOption>,
    pub is_playlist: bool,
    pub playlist_count: Option<usize>,
    #[serde(default)]
    pub playlist_entries: Vec<PlaylistEntry>,
    #[serde(default)]
    pub subscription_entries: Vec<PlaylistMediaEntry>,
    #[serde(default)]
    pub manual_subtitle_languages: Vec<String>,
    #[serde(default)]
    pub automatic_subtitle_languages: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaChapter {
    pub start_time: f64,
    pub title: String,
}

/// Safe, displayable metadata for one yt-dlp format. Stream URLs and request details are omitted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaFormatOption {
    pub id: String,
    pub extension: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub size_bytes: Option<u64>,
    pub size_is_estimate: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
}

impl MediaFormatOption {
    pub fn supports_mode(&self, mode: DownloadMode) -> bool {
        let has_video = self.video_codec.is_some();
        let has_audio = self.audio_codec.is_some();
        match mode {
            DownloadMode::Video => has_video && has_audio,
            DownloadMode::VideoOnly => has_video && !has_audio,
            DownloadMode::AudioOnly => has_audio && !has_video,
            DownloadMode::SubtitlesOnly => false,
            DownloadMode::MetadataOnly => false,
            DownloadMode::ThumbnailOnly => false,
        }
    }

    pub fn choice_label(&self) -> String {
        let extension = if self.extension.is_empty() { "unknown" } else { &self.extension };
        let resolution = match (self.width, self.height) {
            (Some(width), Some(height)) => format!("{width}×{height}"),
            (_, Some(height)) => format!("{height}p"),
            _ => "resolution unknown".to_owned(),
        };
        let streams = match (self.video_codec.is_some(), self.audio_codec.is_some()) {
            (true, true) => "video + audio",
            (true, false) => "video only",
            (false, true) => "audio only",
            (false, false) => "no media streams",
        };
        let codecs = match (&self.video_codec, &self.audio_codec) {
            (Some(video), Some(audio)) => {
                format!("{} + {}", compact_codec(video), compact_codec(audio))
            }
            (Some(video), None) => compact_codec(video),
            (None, Some(audio)) => compact_codec(audio),
            (None, None) => "codec unknown".to_owned(),
        };
        let fps = self.fps.map(|fps| format!(" · {fps} fps")).unwrap_or_default();
        let size = self.size_bytes.map_or_else(String::new, |bytes| {
            format!(
                " · {}{}",
                if self.size_is_estimate { "≈" } else { "" },
                format_bytes(Some(bytes))
            )
        });
        format!(
            "{} · {} · {} · {} · {}{fps}{size}",
            self.id, extension, resolution, streams, codecs
        )
    }
}

/// Plan automatic video selection using the inspected stream inventory. Unknown inventories
/// retain yt-dlp's original selector. A strict request selects exactly the requested height.
/// The fallback never exceeds the requested height unless LowerThenBest is enabled.
pub fn plan_video_quality(
    quality: VideoQuality,
    policy: VideoFallbackPolicy,
    mode: DownloadMode,
    formats: &[MediaFormatOption],
) -> VideoQualityPlan {
    let video_only = mode == DownloadMode::VideoOnly;
    let original = || VideoQualityPlan {
        selector: if video_only {
            quality.yt_dlp_video_only_format().to_owned()
        } else {
            quality.yt_dlp_format().to_owned()
        },
        explanation: None,
    };
    if !matches!(mode, DownloadMode::Video | DownloadMode::VideoOnly) {
        return original();
    }
    let Some(requested) = quality.height() else { return original() };
    let has_audio_only =
        formats.iter().any(|format| format.audio_codec.is_some() && format.video_codec.is_none());
    let heights = formats
        .iter()
        .filter(|format| {
            format.video_codec.is_some()
                && if video_only {
                    format.audio_codec.is_none()
                } else {
                    format.audio_codec.is_some() || has_audio_only
                }
        })
        .filter_map(|format| format.height.filter(|height| *height > 0));
    let heights: Vec<u32> = heights.collect();
    let selector = |height: u32| {
        if video_only {
            format!("bestvideo[height={height}]")
        } else {
            format!("bestvideo[height={height}]+bestaudio/best[height={height}]")
        }
    };
    if policy == VideoFallbackPolicy::Strict {
        return VideoQualityPlan { selector: selector(requested), explanation: None };
    }
    if heights.contains(&requested) {
        return VideoQualityPlan { selector: selector(requested), explanation: None };
    }
    if heights.is_empty() {
        return original();
    }
    if let Some(height) = heights.iter().copied().filter(|height| *height < requested).max() {
        return VideoQualityPlan {
            selector: selector(height),
            explanation: Some(format!(
                "{requested}p is unavailable. Using the best compatible lower resolution, {height}p."
            )),
        };
    }
    if policy == VideoFallbackPolicy::LowerThenBest && !heights.is_empty() {
        let best = if video_only { "bestvideo" } else { "bv*+ba/b" };
        return VideoQualityPlan {
            selector: best.to_owned(),
            explanation: Some(format!(
                "No compatible resolution at or below {requested}p is available. Using the best available format."
            )),
        };
    }
    // Keep an exact selector when no compatible lower stream is known. This also
    // lets yt-dlp resolve formats whose height was absent from the inspection.
    VideoQualityPlan { selector: selector(requested), explanation: None }
}

pub fn format_is_available(
    formats: &[MediaFormatOption],
    format_id: &str,
    mode: DownloadMode,
) -> bool {
    formats.iter().any(|format| format.id == format_id && format.supports_mode(mode))
}

fn compact_codec(value: &str) -> String {
    let compact = value.chars().take(18).collect::<String>();
    if compact.len() < value.len() { format!("{compact}…") } else { compact }
}

pub fn is_safe_format_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
        })
}

fn parse_media_format(value: &serde_json::Value) -> Option<MediaFormatOption> {
    let id = text(value, "format_id")?;
    if !is_safe_format_id(&id) {
        return None;
    }
    let codec = |field: &str| {
        text(value, field)
            .filter(|codec| !codec.trim().is_empty() && !codec.eq_ignore_ascii_case("none"))
            .map(|codec| {
                codec.chars().filter(|character| !character.is_control()).take(64).collect()
            })
    };
    let size_bytes = value
        .get("filesize")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| value.get("filesize_approx").and_then(serde_json::Value::as_u64));
    let size_is_estimate =
        value.get("filesize").and_then(serde_json::Value::as_u64).is_none() && size_bytes.is_some();
    Some(MediaFormatOption {
        id,
        extension: text(value, "ext")
            .map(|extension| extension.to_ascii_lowercase())
            .filter(|extension| {
                !extension.is_empty()
                    && extension.len() <= 16
                    && extension.chars().all(|character| character.is_ascii_alphanumeric())
            })
            .unwrap_or_default(),
        width: value
            .get("width")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        height: value
            .get("height")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        fps: value
            .get("fps")
            .and_then(serde_json::Value::as_f64)
            .filter(|fps| fps.is_finite() && (0.0..=1000.0).contains(fps)),
        size_bytes,
        size_is_estimate,
        video_codec: codec("vcodec"),
        audio_codec: codec("acodec"),
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaylistEntry {
    pub playlist_index: Option<i64>,
    pub title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaylistMediaEntry {
    pub media_id: Option<String>,
    pub media_url: String,
    pub playlist_index: Option<i64>,
    pub title: String,
    pub available: bool,
}

impl MediaMetadata {
    pub fn from_yt_dlp_json_for_playlist_item(
        value: &serde_json::Value,
        submitted_url: &str,
        selected_playlist_index: Option<i64>,
    ) -> Self {
        let entries = value.get("entries").and_then(serde_json::Value::as_array);
        let selected_entry = selected_playlist_index.and_then(|selected_index| {
            entries.and_then(|items| {
                items.iter().find(|entry| playlist_index(entry) == Some(selected_index))
            })
        });
        let first_entry =
            selected_entry.or_else(|| entries.and_then(|items| items.first())).unwrap_or(value);
        let is_playlist = entries.is_some();
        let playlist_entries = entries.map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter(|entry| entry.is_object())
                .map(|entry| PlaylistEntry {
                    playlist_index: playlist_index(entry),
                    title: text(entry, "title")
                        .unwrap_or_else(|| "Untitled playlist item".to_owned()),
                })
                .collect()
        });
        let subscription_entries = entries.map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter(|entry| entry.is_object())
                .map(|entry| {
                    let media_url = ["webpage_url", "original_url", "url"]
                        .into_iter()
                        .filter_map(|field| text(entry, field))
                        .find(|candidate| is_http_url(candidate))
                        .unwrap_or_default();
                    let explicitly_unavailable =
                        text(entry, "availability").is_some_and(|availability| {
                            matches!(
                                availability.to_ascii_lowercase().as_str(),
                                "unavailable" | "private" | "needs_auth" | "premium_only"
                            )
                        });
                    PlaylistMediaEntry {
                        media_id: text(entry, "id"),
                        media_url: media_url.clone(),
                        playlist_index: playlist_index(entry),
                        title: text(entry, "title")
                            .unwrap_or_else(|| "Untitled playlist item".to_owned()),
                        available: !media_url.is_empty() && !explicitly_unavailable,
                    }
                })
                .collect()
        });
        let title = if selected_playlist_index.is_some() {
            text(first_entry, "title").or_else(|| text(value, "title"))
        } else {
            text(value, "title").or_else(|| text(first_entry, "title"))
        };

        let description_source = if selected_playlist_index.is_some() {
            text(first_entry, "description").or_else(|| text(value, "description"))
        } else if is_playlist {
            text(value, "description").or_else(|| text(first_entry, "description"))
        } else {
            text(first_entry, "description").or_else(|| text(value, "description"))
        };
        let creator_source = first_text(first_entry, &["channel", "uploader", "creator"])
            .or_else(|| first_text(value, &["channel", "uploader", "creator"]));
        let upload_date_source = first_text(first_entry, &["upload_date", "release_date"])
            .or_else(|| first_text(value, &["upload_date", "release_date"]));

        Self {
            id: text(first_entry, "id").unwrap_or_default(),
            title: title.unwrap_or_else(|| "Untitled media".to_owned()),
            webpage_url: text(first_entry, "webpage_url")
                .or_else(|| text(value, "webpage_url"))
                .unwrap_or_else(|| submitted_url.to_owned()),
            source: selected_playlist_index
                .and_then(|_| first_text(first_entry, &["extractor_key", "extractor"]))
                .or_else(|| text(value, "extractor_key"))
                .or_else(|| text(value, "extractor"))
                .unwrap_or_else(|| "Supported site".to_owned()),
            creator: creator_source.and_then(|value| clean_display_text(&value, 100)),
            upload_date: upload_date_source.and_then(|value| clean_upload_date(&value)),
            duration_seconds: first_entry.get("duration").and_then(serde_json::Value::as_f64),
            estimated_size_bytes: if is_playlist { selected_entry } else { Some(value) }
                .and_then(reported_media_size),
            thumbnail: text(first_entry, "thumbnail"),
            description: description_source.and_then(|value| clean_display_text(&value, 420)),
            chapters: parse_media_chapters(first_entry),
            format_count: first_entry
                .get("formats")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len),
            formats: first_entry
                .get("formats")
                .and_then(serde_json::Value::as_array)
                .map(|formats| formats.iter().take(100).filter_map(parse_media_format).collect())
                .unwrap_or_default(),
            is_playlist,
            playlist_count: entries.map(Vec::len),
            playlist_entries,
            subscription_entries,
            manual_subtitle_languages: subtitle_languages(first_entry, "subtitles"),
            automatic_subtitle_languages: subtitle_languages(first_entry, "automatic_captions"),
        }
    }
}

fn reported_media_size(value: &serde_json::Value) -> Option<u64> {
    ["filesize", "filesize_approx"].into_iter().find_map(|field| {
        value.get(field).and_then(serde_json::Value::as_u64).filter(|size| *size > 0)
    })
}

/// Returns the normalized hostname for an HTTP(S) URL, excluding scheme and port.
///
/// Default behavior for a matching website. None of these actions starts a download
/// without an explicit queue action from the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadIntent {
    /// Review individual media and open the picker for detected playlists.
    #[default]
    Automatic,
    Review,
    Audio,
    Video,
    PlaylistPicker,
    /// Save the URL to the inbox for later review.
    QueueOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadIntentRule {
    /// Canonical hostname, without a scheme, port, path or wildcard.
    pub host: String,
    #[serde(default)]
    pub include_subdomains: bool,
    pub intent: DownloadIntent,
}

pub const MAX_DOWNLOAD_INTENT_RULES: usize = 64;

pub fn default_download_intent_rules() -> Vec<DownloadIntentRule> {
    vec![DownloadIntentRule {
        host: "music.youtube.com".to_owned(),
        include_subdomains: false,
        intent: DownloadIntent::Audio,
    }]
}

/// Accept a hostname or an HTTP(S) URL, retaining only its canonical host.
pub fn normalize_download_intent_rules(
    rules: Vec<DownloadIntentRule>,
) -> Result<Vec<DownloadIntentRule>, String> {
    if rules.len() > MAX_DOWNLOAD_INTENT_RULES {
        return Err(format!("Use at most {MAX_DOWNLOAD_INTENT_RULES} website rules."));
    }
    let mut normalized: Vec<DownloadIntentRule> = Vec::new();
    for mut rule in rules {
        let value = rule.host.trim();
        if value.is_empty() || value.len() > 2048 {
            return Err("Enter a valid website hostname.".into());
        }
        let candidate =
            if value.contains("://") { value.to_owned() } else { format!("https://{value}") };
        let url = url::Url::parse(&candidate).map_err(|_| "Enter a valid website hostname.")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("Use an HTTP or HTTPS website without embedded credentials.".into());
        }
        let host = url
            .host_str()
            .ok_or("Enter a valid website hostname.")?
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if host.is_empty() || host.contains('*') || host.len() > 253 {
            return Err("Enter a valid website hostname.".into());
        }
        if normalized.iter().any(|existing| existing.host == host) {
            return Err(format!("A rule already exists for {host}."));
        }
        rule.host = host;
        normalized.push(rule);
    }
    Ok(normalized)
}

/// Resolve the most specific matching host. Playlist detection is supplied by yt-dlp,
/// so arbitrary URL query parameters never force a playlist action.
pub fn resolve_download_intent(
    url: &str,
    rules: &[DownloadIntentRule],
    is_playlist: Option<bool>,
) -> DownloadIntent {
    let host = normalized_host_key(url).map(|host| host.trim_end_matches('.').to_ascii_lowercase());
    let rule = host.as_deref().and_then(|host| {
        rules
            .iter()
            .filter(|rule| {
                host == rule.host
                    || (rule.include_subdomains
                        && host
                            .strip_suffix(&rule.host)
                            .is_some_and(|prefix| prefix.ends_with('.')))
            })
            .max_by_key(|rule| rule.host.len())
    });
    match rule.map_or(DownloadIntent::Automatic, |rule| rule.intent) {
        DownloadIntent::Automatic if is_playlist == Some(true) => DownloadIntent::PlaylistPicker,
        DownloadIntent::Automatic => DownloadIntent::Review,
        intent => intent,
    }
}

/// `url::Url` canonicalizes domain names (including case and IDNs) and host strings. Keeping only
/// the host lets downloads from HTTP and HTTPS, or different ports on the same host, share a site
/// concurrency bucket.
pub fn normalized_host_key(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str().map(str::to_owned)
}

fn is_http_url(value: &str) -> bool {
    normalized_host_key(value).is_some()
}

fn subtitle_languages(value: &serde_json::Value, field: &str) -> Vec<String> {
    let mut languages = value
        .get(field)
        .and_then(serde_json::Value::as_object)
        .map(|subtitles| subtitles.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    languages.sort_unstable();
    languages
}

fn playlist_index(value: &serde_json::Value) -> Option<i64> {
    value.get("playlist_index").and_then(serde_json::Value::as_i64).filter(|index| *index > 0)
}

#[derive(Clone, Debug)]
pub struct DownloadRecord {
    /// Maximum concurrent jobs in this playlist batch. None uses global limits only.
    pub playlist_concurrency_limit: Option<usize>,
    /// Optional per-host concurrency cap captured by a queue rule.
    pub queue_rule_host_limit: Option<usize>,
    pub split_chapters: bool,
    /// Verified chapter output files, in playback order.
    pub chapter_paths: Vec<String>,
    /// Local post-download verification result, independent of download completion.
    pub verification_summary: Option<String>,
    pub embed_metadata: bool,
    pub embed_thumbnail: bool,
    pub embed_subtitles: bool,
    pub notes: String,
    pub tags: String,
    pub range_start_seconds: Option<f64>,
    pub range_end_seconds: Option<f64>,
    pub video_codec: VideoCodecPreference,
    pub video_container: VideoContainer,
    pub collision_policy: FileCollisionPolicy,
    pub id: String,
    /// Stable extractor-scoped media identity when analysis supplies one.
    pub media_id: Option<String>,
    pub url: String,
    /// Persisted queue position; equal ranks are resolved by SQLite rowid.
    pub queue_order: i64,
    /// A value of 1 runs ahead of normal priority (0) items.
    pub priority: i32,
    pub playlist_index: Option<i64>,
    /// Optional filename number, independent of the source playlist index.
    pub output_playlist_index: Option<u32>,
    /// Shared durable identifier for entries queued from the same playlist selection.
    pub playlist_group_id: Option<String>,
    /// Playlist title shown in queue controls for this selection group.
    pub playlist_group_title: Option<String>,
    pub download_mode: DownloadMode,
    pub subtitle_languages: String,
    pub subtitle_format: SubtitleFormat,
    pub include_auto_subtitles: bool,
    pub audio_format: AudioFormat,
    pub audio_quality: AudioQuality,
    pub video_quality: VideoQuality,
    pub video_fallback_policy: VideoFallbackPolicy,
    /// Media-specific yt-dlp format ID; never stores its signed stream URL.
    pub selected_format_id: Option<String>,
    /// Maximum transfer rate captured when the queue item was added; zero means unlimited.
    pub download_speed_limit_bytes_per_second: u64,
    /// Destination directory captured when this queue item was added.
    pub download_directory: String,
    /// Validated filename pattern captured when this queue item was added.
    pub filename_template: String,
    /// Captured when queued so retries use the same folder layout.
    pub separate_playlist_folder: bool,
    pub title: String,
    pub source: String,
    pub status: String,
    pub progress: f32,
    pub downloaded_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_second: Option<f64>,
    pub eta_seconds: Option<u64>,
    pub output_path: Option<String>,
    pub error: Option<String>,
    /// Number of automatic retries already scheduled for transient failures.
    pub retry_attempts: u32,
    /// Unix timestamp when a scheduled automatic retry becomes eligible.
    pub next_retry_at: Option<i64>,
    /// Unix timestamp when a one-time scheduled download becomes eligible.
    /// Present only while the scheduled item is waiting or paused before its run time.
    pub scheduled_at: Option<i64>,
    /// Repeat cadence in seconds; the next run is queued only after a successful scheduled run.
    pub schedule_repeat_interval_seconds: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Normalize comma-separated tags for display and search.
pub fn normalize_download_annotations(notes: &str, tags: &str) -> Result<(String, String), String> {
    let notes = notes.trim().replace("\r\n", "\n");
    if notes.chars().count() > 4000
        || notes.chars().any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err("Notes can contain up to 4,000 characters and line breaks.".into());
    }
    let mut normalized: Vec<String> = Vec::new();
    for tag in tags.split(',').map(str::trim).filter(|tag| !tag.is_empty()) {
        if tag.chars().count() > 40 || tag.chars().any(char::is_control) {
            return Err("Tags can contain up to 40 visible characters each.".into());
        }
        if !normalized.iter().any(|existing| existing.to_lowercase() == tag.to_lowercase()) {
            normalized.push(tag.to_owned());
        }
        if normalized.len() > 20 {
            return Err("Use up to 20 tags.".into());
        }
    }
    Ok((notes, normalized.join(", ")))
}

impl DownloadRecord {
    pub fn queued(id: String, url: String, created_at: i64) -> Self {
        Self {
            playlist_concurrency_limit: None,
            queue_rule_host_limit: None,
            split_chapters: false,
            chapter_paths: Vec::new(),
            verification_summary: None,
            embed_metadata: false,
            embed_thumbnail: false,
            embed_subtitles: false,
            notes: String::new(),
            tags: String::new(),
            range_start_seconds: None,
            range_end_seconds: None,
            video_codec: VideoCodecPreference::default(),
            video_container: VideoContainer::default(),
            collision_policy: FileCollisionPolicy::default(),
            id,
            media_id: None,
            url,
            queue_order: 0,
            priority: 0,
            playlist_index: None,
            output_playlist_index: None,
            playlist_group_id: None,
            playlist_group_title: None,
            download_mode: DownloadMode::Video,
            subtitle_languages: "en".to_owned(),
            subtitle_format: SubtitleFormat::Vtt,
            include_auto_subtitles: false,
            audio_format: AudioFormat::Original,
            audio_quality: AudioQuality::Best,
            video_quality: VideoQuality::Best,
            video_fallback_policy: VideoFallbackPolicy::default(),
            selected_format_id: None,
            download_speed_limit_bytes_per_second: 0,
            download_directory: String::new(),
            filename_template: DEFAULT_FILENAME_TEMPLATE.to_owned(),
            separate_playlist_folder: true,
            title: "Waiting for media details".to_owned(),
            source: String::new(),
            status: "Queued".to_owned(),
            progress: 0.0,
            downloaded_bytes: None,
            total_bytes: None,
            speed_bytes_per_second: None,
            eta_seconds: None,
            output_path: None,
            error: None,
            retry_attempts: 0,
            next_retry_at: None,
            scheduled_at: None,
            schedule_repeat_interval_seconds: None,
            created_at,
            updated_at: created_at,
        }
    }
}

fn text(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(serde_json::Value::as_str).map(str::to_owned)
}

fn first_text(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| text(value, key).filter(|value| !value.trim().is_empty()))
}

fn clean_display_text(value: &str, maximum_characters: usize) -> Option<String> {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    let mut characters = normalized.chars();
    let mut display = characters.by_ref().take(maximum_characters).collect::<String>();
    if characters.next().is_some() {
        display.push('…');
    }
    Some(display)
}

fn clean_upload_date(value: &str) -> Option<String> {
    let digits = value.chars().filter(char::is_ascii_digit).collect::<String>();
    if digits.len() == 8
        && let Ok(date) = chrono::NaiveDate::parse_from_str(&digits, "%Y%m%d")
    {
        Some(date.format("%Y-%m-%d").to_string())
    } else {
        clean_display_text(value, 24)
    }
}

fn parse_media_chapters(value: &serde_json::Value) -> Vec<MediaChapter> {
    value
        .get("chapters")
        .and_then(serde_json::Value::as_array)
        .map(|chapters| {
            chapters
                .iter()
                .enumerate()
                .take(100)
                .filter_map(|(index, chapter)| {
                    let start_time = chapter
                        .get("start_time")
                        .and_then(serde_json::Value::as_f64)
                        .filter(|time| time.is_finite() && *time >= 0.0)?;
                    let title = chapter
                        .get("title")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|title| clean_display_text(title, 80))
                        .unwrap_or_else(|| format!("Chapter {}", index + 1));
                    Some(MediaChapter { start_time, title })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn format_bytes(bytes: Option<u64>) -> String {
    let Some(bytes) = bytes else {
        return "Size not reported".to_owned();
    };
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

pub fn format_duration(seconds: Option<f64>) -> String {
    let Some(seconds) = seconds.filter(|value| value.is_finite() && *value >= 0.0) else {
        return "Duration unavailable".to_owned();
    };
    let seconds = seconds as u64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_host_key_uses_http_host_and_ignores_scheme_and_port() {
        assert_eq!(
            normalized_host_key("https://Example.COM:8443/watch"),
            Some("example.com".into())
        );
        assert_eq!(normalized_host_key("http://example.com:80/media"), Some("example.com".into()));
        assert_eq!(normalized_host_key("https://example.com/media"), Some("example.com".into()));
    }

    #[test]
    fn normalized_host_key_rejects_invalid_urls_and_non_http_schemes() {
        for value in ["", "not a URL", "https://", "file:///C:/media.mp4"] {
            assert_eq!(normalized_host_key(value), None, "unexpected host for {value:?}");
        }
    }

    #[test]
    fn metadata_parser_handles_single_item_and_playlist_json() {
        let single: serde_json::Value = serde_json::from_str(
            r#"{"id":"x1","title":"A clip","webpage_url":"https://example.test/x1","extractor_key":"Example","duration":61,"formats":[{},{}]}"#,
        )
        .unwrap();
        let parsed = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &single,
            "https://example.test/x1",
            None,
        );
        assert_eq!(parsed.title, "A clip");
        assert_eq!(parsed.source, "Example");
        assert_eq!(parsed.format_count, 2);
        assert!(!parsed.is_playlist);

        let playlist: serde_json::Value = serde_json::from_str(
            r#"{"title":"Playlist","entries":[{"id":"x1","title":"First"},{"id":"x2","title":"Second"}]}"#,
        )
        .unwrap();
        let parsed = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &playlist,
            "https://example.test/list",
            None,
        );
        assert!(parsed.is_playlist);
        assert_eq!(parsed.playlist_count, Some(2));
        assert_eq!(parsed.title, "Playlist");
        assert_eq!(parsed.playlist_entries.len(), 2);
        assert_eq!(parsed.playlist_entries[0].playlist_index, None);
    }

    #[test]
    fn metadata_size_uses_only_reported_item_size() {
        let parse = |value: serde_json::Value, index| {
            MediaMetadata::from_yt_dlp_json_for_playlist_item(&value, "https://example.test", index)
                .estimated_size_bytes
        };
        assert_eq!(
            parse(serde_json::json!({"filesize": 123, "filesize_approx": 456}), None),
            Some(123)
        );
        assert_eq!(
            parse(serde_json::json!({"filesize": 0, "filesize_approx": 456}), None),
            Some(456)
        );
        assert_eq!(
            parse(serde_json::json!({"filesize": -1, "formats": [{"filesize": 123}]}), None),
            None
        );
        let playlist = serde_json::json!({"filesize": 999, "entries": [
            {"playlist_index": 1, "filesize": 123}, {"playlist_index": 2, "filesize_approx": 456}
        ]});
        assert_eq!(parse(playlist.clone(), None), None);
        assert_eq!(parse(playlist, Some(2)), Some(456));
    }

    #[test]
    fn format_parser_keeps_display_metadata_and_discards_signed_urls() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"id":"format-sample","title":"Formats","formats":[{"format_id":"137","ext":"mp4","width":1920,"height":1080,"fps":30,"filesize_approx":12000000,"vcodec":"avc1.640028","acodec":"none","url":"https://cdn.example.test/media?token=secret-signed-token"},{"format_id":"140","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","filesize":4000000,"url":"https://cdn.example.test/audio?token=another-secret"},{"format_id":"bad/id","ext":"mp4","vcodec":"avc1","acodec":"none"}]}"#,
        )
        .unwrap();
        let parsed = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &value,
            "https://example.test/watch",
            None,
        );

        assert_eq!(parsed.format_count, 3);
        assert_eq!(parsed.formats.len(), 2);
        assert_eq!(parsed.formats[0].id, "137");
        assert!(parsed.formats[0].size_is_estimate);
        assert!(parsed.formats[0].supports_mode(DownloadMode::VideoOnly));
        assert!(!parsed.formats[0].supports_mode(DownloadMode::Video));
        assert!(parsed.formats[1].supports_mode(DownloadMode::AudioOnly));
        assert!(!parsed.formats[1].supports_mode(DownloadMode::VideoOnly));
        let serialized = serde_json::to_string(&parsed.formats).unwrap();
        assert!(!serialized.contains("cdn.example.test"));
        assert!(!serialized.contains("signed-token"));
        assert!(!serialized.contains("another-secret"));
    }

    #[test]
    fn format_id_validation_rejects_argument_syntax() {
        for valid in ["137", "dash-1", "format_audio.2"] {
            assert!(is_safe_format_id(valid), "expected {valid:?} to be safe");
        }
        assert!(is_safe_format_id(&"a".repeat(128)));
        for invalid in ["", "-", "137/140", "137+best", "--exec", "a b", "x\n--format"] {
            assert!(!is_safe_format_id(invalid), "expected {invalid:?} to be rejected");
        }
        assert!(!is_safe_format_id(&"a".repeat(129)));
    }

    #[test]
    fn exact_format_must_still_exist_and_match_the_download_mode() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"id":"format-sample","formats":[{"format_id":"video-1","vcodec":"avc1","acodec":"none"},{"format_id":"audio-1","vcodec":"none","acodec":"opus"}]}"#,
        )
        .unwrap();
        let metadata = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &value,
            "https://example.test/watch",
            None,
        );
        assert!(format_is_available(&metadata.formats, "video-1", DownloadMode::VideoOnly));
        assert!(!format_is_available(&metadata.formats, "video-1", DownloadMode::Video));
        assert!(!format_is_available(&metadata.formats, "retired-id", DownloadMode::VideoOnly));
        assert!(!format_is_available(&metadata.formats, "audio-1", DownloadMode::VideoOnly));
    }

    #[test]
    fn metadata_parser_reports_manual_and_automatic_subtitle_languages() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{"id":"captions","title":"Caption sample","subtitles":{"fr":[{"ext":"vtt"}],"en":[{"ext":"srt"}]},"automatic_captions":{"es":[{"ext":"vtt"}],"en":[{"ext":"vtt"}]}}"#,
        )
        .unwrap();

        let metadata = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &value,
            "https://example.test/captions",
            None,
        );
        assert_eq!(metadata.manual_subtitle_languages, ["en", "fr"]);
        assert_eq!(metadata.automatic_subtitle_languages, ["en", "es"]);

        let without_captions: serde_json::Value =
            serde_json::from_str(r#"{"id":"no-captions","title":"No captions"}"#).unwrap();
        let metadata = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &without_captions,
            "https://example.test/no-captions",
            None,
        );
        assert!(metadata.manual_subtitle_languages.is_empty());
        assert!(metadata.automatic_subtitle_languages.is_empty());
    }

    #[test]
    fn subtitle_choices_have_stable_database_values() {
        assert_eq!(
            DownloadMode::from_database_value("subtitles"),
            Some(DownloadMode::SubtitlesOnly)
        );
        assert_eq!(SubtitleFormat::from_database_value("srt"), Some(SubtitleFormat::Srt));
        assert_eq!(SubtitleFormat::from_database_value("vtt"), Some(SubtitleFormat::Vtt));
        assert_eq!(SubtitleFormat::from_database_value("ass"), None);
    }

    #[test]
    fn subtitle_language_selection_accepts_codes_and_rejects_ambiguous_input() {
        assert_eq!(normalize_subtitle_languages("en, fr-CA"), Some("en,fr-CA".to_owned()));
        assert_eq!(normalize_subtitle_languages("all"), Some("all".to_owned()));
        assert!(normalize_subtitle_languages("all,en").is_none());
        assert!(normalize_subtitle_languages("en,en").is_none());
        assert!(normalize_subtitle_languages("en;--exec").is_none());
        assert!(subtitle_languages_available("EN,fr", &["en".to_owned(), "fr".to_owned()]));
        assert!(!subtitle_languages_available("EN,fr", &["en".to_owned()]));
        assert!(!subtitle_languages_available("fr", &["en".to_owned()]));
        assert!(subtitle_languages_available("all", &["ja".to_owned()]));
    }

    #[test]
    fn playlist_entries_are_selectable_only_with_positive_integer_indexes() {
        let playlist: serde_json::Value = serde_json::from_str(
            r#"{"title":"Playlist","entries":[{"title":"First","playlist_index":1},{"title":"Zero","playlist_index":0},{"title":"String","playlist_index":"3"},{"title":"Missing"},null,{"title":"Sixth","playlist_index":6}]}"#,
        )
        .unwrap();

        let parsed = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &playlist,
            "https://example.test/list",
            None,
        );

        assert_eq!(parsed.playlist_count, Some(6));
        assert_eq!(parsed.playlist_entries.len(), 5);
        assert_eq!(parsed.playlist_entries[0].playlist_index, Some(1));
        assert_eq!(parsed.playlist_entries[1].playlist_index, None);
        assert_eq!(parsed.playlist_entries[2].playlist_index, None);
        assert_eq!(parsed.playlist_entries[3].playlist_index, None);
        assert_eq!(parsed.playlist_entries[4].playlist_index, Some(6));
    }

    #[test]
    fn playlist_subscription_entries_keep_stable_ids_and_only_addressable_urls() {
        let playlist: serde_json::Value = serde_json::from_str(
            r#"{"title":"Playlist","extractor_key":"Example","entries":[{"id":"one","title":"First","playlist_index":1,"webpage_url":"https://example.test/watch/one"},{"id":"two","title":"Unavailable","playlist_index":2,"url":"two","availability":"unavailable"},{"id":"three","title":"Private","playlist_index":3,"webpage_url":"https://example.test/watch/three","availability":"private"}]}"#,
        )
        .unwrap();

        let metadata = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &playlist,
            "https://example.test/list",
            None,
        );

        assert_eq!(metadata.subscription_entries.len(), 3);
        assert_eq!(metadata.subscription_entries[0].media_id.as_deref(), Some("one"));
        assert_eq!(metadata.subscription_entries[0].media_url, "https://example.test/watch/one");
        assert!(metadata.subscription_entries[0].available);
        assert!(!metadata.subscription_entries[1].available);
        assert!(metadata.subscription_entries[1].media_url.is_empty());
        assert!(!metadata.subscription_entries[2].available);
    }

    #[test]
    fn selected_playlist_item_uses_its_title_instead_of_the_playlist_title() {
        let playlist: serde_json::Value = serde_json::from_str(
            r#"{"title":"Playlist","entries":[{"title":"Second item","playlist_index":2}]}"#,
        )
        .unwrap();

        let parsed = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &playlist,
            "https://example.test/list",
            Some(2),
        );

        assert_eq!(parsed.title, "Second item");
    }

    #[test]
    fn selected_playlist_item_uses_its_extractor_when_available() {
        let playlist = serde_json::json!({
            "extractor_key": "PlaylistSite",
            "entries": [
                {"id": "one", "playlist_index": 1, "extractor_key": "OtherSite"},
                {"id": "two", "playlist_index": 2, "extractor_key": "MediaSite"},
                {"id": "three", "playlist_index": 3}
            ]
        });
        let selected = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &playlist,
            "https://example.test/list",
            Some(2),
        );
        assert_eq!(selected.id, "two");
        assert_eq!(selected.source, "MediaSite");
        let fallback = MediaMetadata::from_yt_dlp_json_for_playlist_item(
            &playlist,
            "https://example.test/list",
            Some(3),
        );
        assert_eq!(fallback.source, "PlaylistSite");
    }

    #[test]
    fn duration_and_size_formatting_do_not_invent_values() {
        assert_eq!(format_duration(None), "Duration unavailable");
        assert_eq!(format_duration(Some(3661.0)), "1:01:01");
        assert_eq!(format_bytes(None), "Size not reported");
        assert_eq!(format_bytes(Some(1_500_000)), "1.5 MB");
    }

    #[test]
    fn persisted_audio_choices_have_stable_database_values() {
        for (mode, value) in [
            (DownloadMode::Video, "video"),
            (DownloadMode::VideoOnly, "video_only"),
            (DownloadMode::AudioOnly, "audio"),
            (DownloadMode::SubtitlesOnly, "subtitles"),
        ] {
            assert_eq!(DownloadMode::from_database_value(value), Some(mode));
            assert_eq!(mode.as_database_value(), value);
        }
        for (format, value) in [
            (AudioFormat::Original, "original"),
            (AudioFormat::Mp3, "mp3"),
            (AudioFormat::M4a, "m4a"),
            (AudioFormat::Opus, "opus"),
            (AudioFormat::Aac, "aac"),
            (AudioFormat::Alac, "alac"),
            (AudioFormat::Flac, "flac"),
            (AudioFormat::Vorbis, "vorbis"),
            (AudioFormat::Wav, "wav"),
        ] {
            assert_eq!(AudioFormat::from_database_value(value), Some(format));
            assert_eq!(format.as_database_value(), value);
        }
        assert_eq!(AudioFormat::Mp3.yt_dlp_name(), Some("mp3"));
        assert_eq!(AudioFormat::Original.yt_dlp_name(), None);
        assert_eq!(DownloadMode::from_database_value("other"), None);
        assert!(AudioFormat::Aac.supports_quality_setting());
        assert!(!AudioFormat::Alac.supports_quality_setting());
        assert!(!AudioFormat::Flac.supports_quality_setting());
        assert!(AudioFormat::Vorbis.supports_quality_setting());
    }

    #[test]
    fn audio_quality_has_stable_persistence_and_yt_dlp_values() {
        for (quality, stored, argument) in [
            (AudioQuality::Best, "best", "0"),
            (AudioQuality::K320, "320k", "320K"),
            (AudioQuality::K192, "192k", "192K"),
            (AudioQuality::K128, "128k", "128K"),
        ] {
            assert_eq!(AudioQuality::from_database_value(stored), Some(quality));
            assert_eq!(quality.as_database_value(), stored);
            assert_eq!(quality.yt_dlp_argument(), argument);
        }
        assert_eq!(AudioQuality::from_database_value("256k"), None);
    }

    #[test]
    fn video_quality_has_stable_persistence_and_format_constraints() {
        for (quality, stored, format) in [
            (VideoQuality::Best, "best", "bv*+ba/b"),
            (VideoQuality::P2160, "2160p", "bestvideo[height<=2160]+bestaudio/best[height<=2160]"),
            (VideoQuality::P1440, "1440p", "bestvideo[height<=1440]+bestaudio/best[height<=1440]"),
            (VideoQuality::P1080, "1080p", "bestvideo[height<=1080]+bestaudio/best[height<=1080]"),
            (VideoQuality::P720, "720p", "bestvideo[height<=720]+bestaudio/best[height<=720]"),
            (VideoQuality::P480, "480p", "bestvideo[height<=480]+bestaudio/best[height<=480]"),
            (VideoQuality::P360, "360p", "bestvideo[height<=360]+bestaudio/best[height<=360]"),
            (VideoQuality::Lowest, "lowest", "worstvideo+worstaudio/worst"),
        ] {
            assert_eq!(VideoQuality::from_database_value(stored), Some(quality));
            assert_eq!(VideoQuality::from_ui_label(quality.label()), Some(quality));
            assert_eq!(quality.as_database_value(), stored);
            assert_eq!(quality.yt_dlp_format(), format);
        }
        for (quality, format) in [
            (VideoQuality::Best, "bestvideo"),
            (VideoQuality::P2160, "bestvideo[height<=2160]"),
            (VideoQuality::P1440, "bestvideo[height<=1440]"),
            (VideoQuality::P1080, "bestvideo[height<=1080]"),
            (VideoQuality::P720, "bestvideo[height<=720]"),
            (VideoQuality::P480, "bestvideo[height<=480]"),
            (VideoQuality::P360, "bestvideo[height<=360]"),
            (VideoQuality::Lowest, "worstvideo"),
        ] {
            assert_eq!(quality.yt_dlp_video_only_format(), format);
            assert!(!format.contains("audio"));
            assert!(!format.contains("/"));
        }
        assert_eq!(VideoQuality::from_database_value("8k"), None);
    }

    #[test]
    fn new_download_presets_parse_valid_values_and_fall_back_per_setting() {
        let saved = DownloadPresets::from_database_values(
            Some("video_only"),
            Some("flac"),
            Some("192k"),
            Some("1440p"),
            Some("2000000"),
        );
        assert_eq!(saved.mode, DownloadMode::VideoOnly);
        assert_eq!(saved.audio_format, AudioFormat::Flac);
        assert_eq!(saved.audio_quality, AudioQuality::K192);
        assert_eq!(saved.video_quality, VideoQuality::P1440);
        assert_eq!(saved.download_speed_limit_bytes_per_second, 2_000_000);

        let recovered = DownloadPresets::from_database_values(
            Some("invalid-mode"),
            Some("mp3"),
            Some("invalid-bitrate"),
            Some("720p"),
            Some("5000001"),
        );
        assert_eq!(recovered.mode, DownloadMode::Video);
        assert_eq!(recovered.audio_format, AudioFormat::Mp3);
        assert_eq!(recovered.audio_quality, AudioQuality::Best);
        assert_eq!(recovered.video_quality, VideoQuality::P720);
        assert_eq!(recovered.download_speed_limit_bytes_per_second, 0);
        assert_eq!(DownloadPresets::default(), recovered_default_presets());
    }

    #[test]
    fn new_download_presets_accept_ui_video_labels_and_stable_audio_values() {
        let presets = DownloadPresets::from_ui_values(false, false, "opus", "320k", "2160p / 4K")
            .with_download_speed_limit_label("5 MB/s");
        assert_eq!(presets.mode, DownloadMode::Video);
        assert_eq!(presets.audio_format, AudioFormat::Opus);
        assert_eq!(presets.audio_quality, AudioQuality::K320);
        assert_eq!(presets.video_quality, VideoQuality::P2160);
        assert_eq!(presets.download_speed_limit_bytes_per_second, 5_000_000);
        assert_eq!(
            presets.database_values(),
            [
                ("new_download_mode", "video".to_owned()),
                ("new_download_audio_format", "opus".to_owned()),
                ("new_download_audio_quality", "320k".to_owned()),
                ("new_download_video_quality", "2160p".to_owned()),
                ("new_download_speed_limit_bytes_per_second", "5000000".to_owned()),
            ]
        );
    }

    #[test]
    fn video_only_ui_preset_is_distinct_from_video_with_audio() {
        let presets = DownloadPresets::from_ui_values(false, true, "mp3", "320k", "720p");
        assert_eq!(presets.mode, DownloadMode::VideoOnly);
        assert_eq!(presets.database_values()[0], ("new_download_mode", "video_only".to_owned()));
        assert_eq!(
            DownloadPresets::from_ui_values(false, false, "original", "best", "Best").mode,
            DownloadMode::Video
        );
        assert_eq!(
            DownloadPresets::from_ui_values(true, true, "original", "best", "Best").mode,
            DownloadMode::AudioOnly
        );
    }

    #[test]
    fn download_speed_limits_have_bounded_ui_database_and_engine_values() {
        for (label, bytes_per_second, argument) in [
            ("Unlimited", 0, None),
            ("250 KB/s", 250_000, Some("250000")),
            ("500 KB/s", 500_000, Some("500000")),
            ("1 MB/s", 1_000_000, Some("1000000")),
            ("2 MB/s", 2_000_000, Some("2000000")),
            ("5 MB/s", 5_000_000, Some("5000000")),
            ("10 MB/s", 10_000_000, Some("10000000")),
            ("25 MB/s", 25_000_000, Some("25000000")),
            ("50 MB/s", 50_000_000, Some("50000000")),
        ] {
            assert_eq!(download_speed_limit_from_label(label), bytes_per_second);
            assert_eq!(download_speed_limit_label(bytes_per_second), label);
            assert_eq!(
                download_speed_limit_from_database(Some(&bytes_per_second.to_string())),
                bytes_per_second
            );
            assert_eq!(download_speed_limit_argument(bytes_per_second).as_deref(), argument);
        }
        assert_eq!(download_speed_limit_from_label("100 MB/s"), 0);
        assert_eq!(download_speed_limit_from_database(Some("100000000")), 0);
        assert_eq!(download_speed_limit_from_database(Some("invalid")), 0);
        assert_eq!(normalize_download_speed_limit(u64::MAX), 0);
    }

    fn recovered_default_presets() -> DownloadPresets {
        DownloadPresets::from_database_values(None, None, None, None, None)
    }

    #[test]
    fn filename_templates_map_only_supported_metadata_tokens() {
        assert_eq!(
            yt_dlp_output_template("{creator} - {title} [{id}] ({year})"),
            Ok("%(playlist_title|.)s/%(uploader)s - %(title)s [%(id)s] (%(upload_date>%Y)s).%(ext)s".to_owned())
        );
        assert_eq!(
            yt_dlp_output_template("{title}.{ext}"),
            Ok("%(playlist_title|.)s/%(title)s.%(ext)s".to_owned())
        );
        assert_eq!(
            yt_dlp_output_template(
                "{channel} {playlist} {playlist_index} {upload_date} {resolution}.{ext}"
            ),
            Ok("%(playlist_title|.)s/%(channel)s %(playlist_title)s %(playlist_index)s %(upload_date)s %(resolution)s.%(ext)s".to_owned())
        );
        assert_eq!(
            yt_dlp_output_template(DEFAULT_FILENAME_TEMPLATE),
            Ok("%(playlist_title|.)s/%(title)s [%(id)s].%(ext)s".to_owned())
        );
        assert_eq!(
            yt_dlp_output_template("{creator}/{year}/{title} [{id}]"),
            Ok("%(playlist_title|.)s/%(uploader)s/%(upload_date>%Y)s/%(title)s [%(id)s].%(ext)s"
                .to_owned())
        );
        assert_eq!(
            yt_dlp_output_template("{creator}\\{year}\\{title} [{id}]"),
            Ok("%(playlist_title|.)s/%(uploader)s/%(upload_date>%Y)s/%(title)s [%(id)s].%(ext)s"
                .to_owned())
        );
    }

    #[test]
    fn playlist_folder_can_be_flattened_without_changing_filename_validation() {
        let flat = yt_dlp_output_template_with_playlist_folder("{title} [{id}]", false).unwrap();
        assert_eq!(flat, "%(title)s [%(id)s].%(ext)s");
        assert_eq!(
            yt_dlp_output_template_with_playlist_folder("{title} [{id}]", true).unwrap(),
            format!("%(playlist_title|.)s/{flat}")
        );
        assert!(yt_dlp_output_template_with_playlist_folder("../{title}", false).is_err());
    }

    #[test]
    fn output_playlist_number_changes_only_the_validated_filename_token() {
        assert_eq!(
            yt_dlp_output_template_with_number(
                "{playlist_index} - {title} [{id}]",
                false,
                Some(42)
            )
            .unwrap(),
            "42 - %(title)s [%(id)s].%(ext)s"
        );
        assert_eq!(
            yt_dlp_output_template_with_number("{title}", false, Some(42)).unwrap(),
            "42 - %(title)s.%(ext)s"
        );
        assert!(yt_dlp_output_template_with_number("{playlist_index}", false, Some(0)).is_err());
        assert!(
            yt_dlp_output_template_with_number("{playlist_index}", false, Some(1_000_000)).is_err()
        );
    }

    #[test]
    fn filename_templates_reject_paths_unbalanced_braces_and_raw_expressions() {
        for invalid in [
            "",
            "{creator}/static name",
            "../{title}",
            "folder/../{title}",
            "folder//{title}",
            "/{title}",
            "{title}/",
            "C:/Media/{title}",
            "CON/{title}",
            "media/LPT1.txt/{title}",
            "{title}% (upload_date)s",
            "{unknown}",
            "{title",
            "} {title}",
            "{title}}",
            "static name",
            "{ext} {title}",
            "{title}{ext} suffix",
            "{title}{ext}",
            "{title} {ext}",
            "{ext}",
        ] {
            assert!(normalize_filename_template(invalid).is_err(), "accepted {invalid:?}");
        }
        assert_eq!(
            normalize_filename_template("  {title} [{id}]  "),
            Ok(DEFAULT_FILENAME_TEMPLATE.to_owned())
        );
    }
}

#[cfg(test)]
mod video_fallback_tests {
    use super::*;

    fn video(height: u32, audio: bool) -> MediaFormatOption {
        MediaFormatOption {
            id: height.to_string(),
            extension: "mp4".into(),
            width: None,
            height: Some(height),
            fps: None,
            size_bytes: None,
            size_is_estimate: false,
            video_codec: Some("avc1".into()),
            audio_codec: audio.then(|| "aac".into()),
        }
    }

    #[test]
    fn automatic_video_fallback_respects_requested_height_and_policy() {
        let formats = vec![video(720, true), video(1080, true), video(1440, true)];
        let exact = plan_video_quality(
            VideoQuality::P1080,
            VideoFallbackPolicy::Lower,
            DownloadMode::Video,
            &formats,
        );
        assert!(exact.selector.contains("height=1080"));
        assert!(exact.explanation.is_none());
        let lower = plan_video_quality(
            VideoQuality::P1440,
            VideoFallbackPolicy::Lower,
            DownloadMode::Video,
            &formats[..2],
        );
        assert!(lower.selector.contains("height=1080"));
        assert!(lower.explanation.unwrap().contains("1080p"));
        let strict = plan_video_quality(
            VideoQuality::P1440,
            VideoFallbackPolicy::Strict,
            DownloadMode::Video,
            &formats[..2],
        );
        assert!(strict.selector.contains("height=1440"));
        assert!(strict.explanation.is_none());
        let higher = plan_video_quality(
            VideoQuality::P720,
            VideoFallbackPolicy::LowerThenBest,
            DownloadMode::Video,
            &formats[1..],
        );
        assert_eq!(higher.selector, "bv*+ba/b");
        assert!(higher.explanation.is_some());
        let unknown = plan_video_quality(
            VideoQuality::P720,
            VideoFallbackPolicy::Strict,
            DownloadMode::Video,
            &[],
        );
        assert!(unknown.selector.contains("height=720"));
    }

    #[test]
    fn video_only_fallback_rejects_muxed_formats() {
        let formats = vec![video(1080, true), video(720, false)];
        let plan = plan_video_quality(
            VideoQuality::P1080,
            VideoFallbackPolicy::Lower,
            DownloadMode::VideoOnly,
            &formats,
        );
        assert_eq!(plan.selector, "bestvideo[height=720]");
        assert!(plan.explanation.is_some());
    }
}

#[cfg(test)]
mod download_intent_tests {
    use super::*;

    #[test]
    fn rules_match_only_host_boundaries_and_prefer_specific_rules() {
        let rules = normalize_download_intent_rules(vec![
            DownloadIntentRule {
                host: "https://EXAMPLE.com/path".into(),
                include_subdomains: true,
                intent: DownloadIntent::QueueOnly,
            },
            DownloadIntentRule {
                host: "music.example.com".into(),
                include_subdomains: false,
                intent: DownloadIntent::Audio,
            },
        ])
        .unwrap();
        assert_eq!(
            resolve_download_intent("https://music.example.com/watch", &rules, None),
            DownloadIntent::Audio
        );
        assert_eq!(
            resolve_download_intent("https://other.example.com/watch", &rules, None),
            DownloadIntent::QueueOnly
        );
        assert_eq!(
            resolve_download_intent("https://notexample.com/watch", &rules, None),
            DownloadIntent::Review
        );
        assert_eq!(
            resolve_download_intent("https://example.com.evil.test/watch", &rules, Some(true)),
            DownloadIntent::PlaylistPicker
        );
    }

    #[test]
    fn invalid_and_duplicate_hosts_are_rejected() {
        for host in ["", "file:///a", "https://user:pass@example.com", "*.example.com"] {
            assert!(
                normalize_download_intent_rules(vec![DownloadIntentRule {
                    host: host.into(),
                    include_subdomains: false,
                    intent: DownloadIntent::Review,
                }])
                .is_err()
            );
        }
        let rule = DownloadIntentRule {
            host: "EXAMPLE.com".into(),
            include_subdomains: false,
            intent: DownloadIntent::Video,
        };
        assert!(normalize_download_intent_rules(vec![rule.clone(), rule]).is_err());
    }
}

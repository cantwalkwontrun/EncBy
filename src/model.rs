// Language: en-GB
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

/// Each selection keeps track of which paths can be scanned as folders.
/// Restoring a saved batch always provides an exact list of videos.
#[derive(Clone, Debug)]
pub enum SelectedSources {
    Folders(Vec<PathBuf>),
    Videos(Vec<PathBuf>),
    Mixed {
        folders: Vec<PathBuf>,
        videos: Vec<PathBuf>,
    },
}

impl SelectedSources {
    pub fn groups(&self) -> (&[PathBuf], &[PathBuf]) {
        match self {
            Self::Folders(paths) => (paths, &[]),
            Self::Videos(paths) => (&[], paths),
            Self::Mixed { folders, videos } => (folders, videos),
        }
    }

    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        let (folders, videos) = self.groups();
        folders.iter().chain(videos)
    }

    pub fn sort_and_deduplicate(&mut self) {
        let sort = |paths: &mut Vec<PathBuf>| {
            paths.sort();
            paths.dedup();
        };
        match self {
            Self::Folders(paths) | Self::Videos(paths) => sort(paths),
            Self::Mixed { folders, videos } => {
                sort(folders);
                sort(videos);
            }
        }
    }
}

/// Only encoding choices belong here. Locations and transfer policy remain on
/// Settings so a reusable profile cannot redirect or replace source media.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdvancedEncoding {
    pub video_codec: String,
    pub rate_control: String,
    pub video_bitrate_kbps: u32,
    pub multipass: bool,
    pub audio_mode: String,
    pub audio_bitrate_kbps: u16,
    pub audio_channels: String,
    pub crop_top: u32,
    pub crop_right: u32,
    pub crop_bottom: u32,
    pub crop_left: u32,
    pub denoise: String,
    pub deinterlace: bool,
}
impl Default for AdvancedEncoding {
    fn default() -> Self {
        Self {
            video_codec: "hevc".into(),
            rate_control: "quality".into(),
            video_bitrate_kbps: 2500,
            multipass: false,
            audio_mode: "copy".into(),
            audio_bitrate_kbps: 160,
            audio_channels: "original".into(),
            crop_top: 0,
            crop_right: 0,
            crop_bottom: 0,
            crop_left: 0,
            denoise: "none".into(),
            deinterlace: false,
        }
    }
}
impl AdvancedEncoding {
    pub fn validate(&self) -> std::result::Result<(), String> {
        if !["h264", "hevc", "av1"].contains(&self.video_codec.as_str()) {
            return Err("Choose H.264, HEVC or AV1 video.".into());
        }
        if !["quality", "bitrate"].contains(&self.rate_control.as_str()) {
            return Err("Choose quality or average bitrate control.".into());
        }
        if !(100..=200_000).contains(&self.video_bitrate_kbps) {
            return Err("Video bitrate must be between 100 and 200,000 kbit/s.".into());
        }
        if !["copy", "aac", "opus"].contains(&self.audio_mode.as_str()) {
            return Err("Choose passthrough, AAC or Opus audio.".into());
        }
        if !(32..=512).contains(&self.audio_bitrate_kbps) {
            return Err("Audio bitrate must be between 32 and 512 kbit/s.".into());
        }
        if !["original", "stereo", "mono"].contains(&self.audio_channels.as_str()) {
            return Err("Choose original, stereo or mono audio channels.".into());
        }
        if self.audio_mode == "copy" && self.audio_channels != "original" {
            return Err("Choose AAC or Opus before changing audio channels.".into());
        }
        if !["none", "light", "medium"].contains(&self.denoise.as_str()) {
            return Err("Choose a supported noise reduction setting.".into());
        }
        if [
            self.crop_top,
            self.crop_right,
            self.crop_bottom,
            self.crop_left,
        ]
        .iter()
        .any(|value| *value > 8192 || value % 2 != 0)
        {
            return Err("Crop amounts must be even pixel values from 0 to 8,192. Source dimensions are checked before processing.".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub source: String,
    pub work: String,
    pub output: String,
    #[serde(default = "original_container")]
    pub container: String,
    pub crf: u8,
    pub preset: String,
    #[serde(default = "default_encoder")]
    pub encoder: String,
    #[serde(default = "default_gpu_quality")]
    pub gpu_quality: u8,
    #[serde(default = "default_gpu_preset")]
    pub gpu_preset: String,
    #[serde(default)]
    pub advanced_encoding: AdvancedEncoding,
    // Existing recovery snapshots retain their original output layout.
    #[serde(default = "legacy_output_scope")]
    pub output_scope: String,
    #[serde(default = "default_processing_mode")]
    pub processing_mode: String,
    #[serde(default = "default_concurrent_files")]
    pub max_concurrent_files: u8,
    pub reserve_gib: f64,
    pub max_batch_gib: f64,
    pub min_saving_percent: f64,
    pub move_originals: bool,
    pub replace_originals: bool,
    pub open_when_done: bool,
    #[serde(default)]
    pub include_efficient_codecs: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub omit_auxiliary_data_tracks: bool,
    #[serde(default)]
    pub max_height: u32,
    #[serde(default = "original_frame_rate")]
    pub max_frame_rate: String,
    #[serde(default)]
    pub excluded_paths: Vec<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            source: String::new(),
            work: default_work_location(),
            output: String::new(),
            container: original_container(),
            crf: 20,
            preset: "medium".into(),
            encoder: default_encoder(),
            gpu_quality: default_gpu_quality(),
            gpu_preset: default_gpu_preset(),
            advanced_encoding: AdvancedEncoding::default(),
            output_scope: "source-root".into(),
            processing_mode: default_processing_mode(),
            max_concurrent_files: default_concurrent_files(),
            reserve_gib: 100.0,
            max_batch_gib: 0.0,
            min_saving_percent: 10.0,
            move_originals: true,
            replace_originals: true,
            open_when_done: false,
            include_efficient_codecs: false,
            omit_auxiliary_data_tracks: false,
            max_height: 0,
            max_frame_rate: original_frame_rate(),
            excluded_paths: Vec::new(),
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum VideoProcessing {
    Encode,
    CopyToMatroska,
    SkipEfficient,
}

impl Settings {
    pub(crate) fn video_processing(
        &self,
        codec: &str,
        mp4_input: bool,
        height: u64,
        reduce_frame_rate: bool,
    ) -> VideoProcessing {
        if self.include_efficient_codecs || !matches!(codec, "hevc" | "av1") || reduce_frame_rate {
            return VideoProcessing::Encode;
        }
        if self.container != "mkv" || !mp4_input {
            return VideoProcessing::SkipEfficient;
        }
        let settings = &self.advanced_encoding;
        let resize = self.max_height != 0 && height > u64::from(self.max_height);
        let crop = [
            settings.crop_left,
            settings.crop_right,
            settings.crop_top,
            settings.crop_bottom,
        ]
        .iter()
        .any(|value| *value != 0);
        if resize
            || crop
            || settings.deinterlace
            || settings.denoise != "none"
            || settings.audio_mode != "copy"
            || settings.rate_control == "bitrate"
        {
            VideoProcessing::Encode
        } else {
            VideoProcessing::CopyToMatroska
        }
    }

    pub(crate) fn enables_data_track_omission_for(&self, saved: &Self) -> bool {
        self.omit_auxiliary_data_tracks
            && !saved.omit_auxiliary_data_tracks
            && *self
                == Self {
                    omit_auxiliary_data_tracks: true,
                    ..saved.clone()
                }
    }

    pub fn validate_encoding(&self) -> std::result::Result<(), String> {
        self.advanced_encoding.validate()?;
        if !["cpu", "nvidia", "intel", "amd"].contains(&self.encoder.as_str()) {
            return Err("Choose a supported CPU or GPU encoder.".into());
        }
        if !["legacy", "source-root", "selected-folders"].contains(&self.output_scope.as_str()) {
            return Err("The output folder layout is unsupported.".into());
        }
        if self.advanced_encoding.multipass
            && (self.encoder != "cpu"
                || self.advanced_encoding.video_codec != "h264"
                || self.advanced_encoding.rate_control != "bitrate")
        {
            return Err(
                "Two-pass encoding is available with CPU H.264 and average bitrate only.".into(),
            );
        }
        if self.advanced_encoding.audio_mode == "opus" && self.container == "mp4" {
            return Err("Choose Matroska for Opus audio. MP4 compatibility requires AAC or compatible passthrough audio.".into());
        }
        Ok(())
    }
    /// Call validate_encoding before using this mapping with external tools.
    pub fn encoder_name(&self) -> &'static str {
        match (
            self.encoder.as_str(),
            self.advanced_encoding.video_codec.as_str(),
        ) {
            ("cpu", "h264") => "libx264",
            ("cpu", "av1") => "libaom-av1",
            ("cpu", _) => "libx265",
            ("nvidia", "h264") => "h264_nvenc",
            ("nvidia", "av1") => "av1_nvenc",
            ("nvidia", _) => "hevc_nvenc",
            ("intel", "h264") => "h264_qsv",
            ("intel", "av1") => "av1_qsv",
            ("intel", _) => "hevc_qsv",
            ("amd", "h264") => "h264_amf",
            ("amd", "av1") => "av1_amf",
            ("amd", _) => "hevc_amf",
            _ => "libx265",
        }
    }
}

pub fn default_work_location() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join("Job Storage")))
        .unwrap_or_else(|| std::env::temp_dir().join(crate::APP_NAME))
        .to_string_lossy()
        .into_owned()
}

fn original_container() -> String {
    "original".into()
}
fn default_encoder() -> String {
    "cpu".into()
}
fn legacy_output_scope() -> String {
    "legacy".into()
}
fn default_gpu_quality() -> u8 {
    24
}
fn default_gpu_preset() -> String {
    "p6".into()
}
fn default_processing_mode() -> String {
    "sequential".into()
}
fn default_concurrent_files() -> u8 {
    2
}
fn original_frame_rate() -> String {
    "original".into()
}

pub const FRAME_RATE_OPTIONS: &[(&str, &str)] = &[
    ("original", "Keep Original"),
    ("25", "25 fps Maximum"),
    ("30000/1001", "29.97 fps Maximum"),
    ("30", "30 fps Maximum"),
    ("50", "50 fps Maximum"),
    ("60000/1001", "59.94 fps Maximum"),
    ("60", "60 fps Maximum"),
];
pub fn valid_frame_rate(value: &str) -> bool {
    FRAME_RATE_OPTIONS.iter().any(|(key, _)| *key == value)
}
pub fn frame_rate_label(value: &str) -> &'static str {
    FRAME_RATE_OPTIONS
        .iter()
        .find(|(key, _)| *key == value)
        .map(|(_, label)| *label)
        .unwrap_or("Keep Original")
}
/// FFprobe rates are rational frame counts, not field rates. Never reinterpret
/// 25 interlaced frames as 50 progressive frames or guess an unknown source rate.
pub(crate) fn frame_rate_ratio(value: &str) -> Option<(u64, u64)> {
    let (numerator, denominator) = value.split_once('/').unwrap_or((value, "1"));
    let (numerator, denominator) = (
        numerator.parse::<u64>().ok()?,
        denominator.parse::<u64>().ok()?,
    );
    (numerator > 0
        && denominator > 0
        && numerator <= 1_000_000_000
        && denominator <= 1_000_000_000
        && numerator as f64 / denominator as f64 <= 1000.0)
        .then_some((numerator, denominator))
}
pub(crate) fn source_frame_rate(video: &Value) -> Option<(u64, u64)> {
    ["avg_frame_rate", "r_frame_rate"]
        .iter()
        .find_map(|key| video[*key].as_str().and_then(frame_rate_ratio))
}
pub(crate) fn is_interlaced(video: &Value) -> bool {
    ["tt", "bb", "tb", "bt"].contains(&video["field_order"].as_str().unwrap_or(""))
}
pub(crate) fn frame_rate_reduction(source: f64, cap: &str) -> bool {
    cap != "original"
        && source.is_finite()
        && source > 0.0
        && frame_rate_ratio(cap).is_some_and(|(n, d)| source > n as f64 / d as f64)
}
pub(crate) fn frame_rate_filter(
    video: &Value,
    cap: &str,
) -> std::result::Result<Option<String>, String> {
    if !valid_frame_rate(cap) {
        return Err("Choose a supported maximum frame rate.".into());
    }
    if cap == "original" {
        return Ok(None);
    }
    if is_interlaced(video) {
        return Err("Interlaced video requires individual review before frame-rate conversion; field rate is not progressive frame rate.".into());
    }
    let (source_n, source_d) = source_frame_rate(video)
        .ok_or("The source frame rate is unknown; conversion requires individual review.")?;
    let (cap_n, cap_d) = frame_rate_ratio(cap).ok_or("The selected frame rate is invalid.")?;
    if source_n as u128 * cap_d as u128 <= cap_n as u128 * source_d as u128 {
        return Ok(None);
    }
    Ok(Some(format!("fps=fps={cap}:round=near")))
}
pub(crate) fn validate_frame_rate_output(
    source: &Value,
    output: &Value,
    cap: &str,
) -> std::result::Result<(), String> {
    let reduced = frame_rate_filter(source, cap)?.is_some();
    if !reduced {
        return Ok(());
    }
    let (n, d) = frame_rate_ratio(cap).ok_or("The selected frame rate is invalid.")?;
    let (out_n, out_d) =
        source_frame_rate(output).ok_or("The output frame rate could not be verified.")?;
    let expected = n as f64 / d as f64;
    let actual = out_n as f64 / out_d as f64;
    if (actual - expected).abs() > expected * 0.001 {
        return Err("The output frame rate differs from the selected maximum.".into());
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MediaItem {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub format_name: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub interlaced: bool,
    pub size_bytes: u64,
    pub duration_seconds: f64,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub fps: f64,
    pub audio: String,
    pub colour: String,
    pub status: String,
}

/// Older saved queues have only the filename until their next probe.
pub(crate) fn is_mp4_input(path: &std::path::Path, format_name: &str) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
        && (format_name.is_empty() || format_name.split(',').any(|name| name == "mp4"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunKind {
    #[cfg(test)]
    Preview,
    Sample,
    Library,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchVerificationPhase {
    Started,
    ItemStarted,
    ItemChecked,
    Finished,
}

/// Saved-media validation has its own scope before pending videos can encode.
/// `checked` counts completed decisions, never the item currently being read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchVerificationProgress {
    pub phase: BatchVerificationPhase,
    pub checked: usize,
    pub total: usize,
}

/// A comparison is a read-only viewing source, never a full-sample approval.
/// Cloned viewing workers hold the same temporary-file lease until they finish.
#[derive(Clone, Debug)]
pub struct ComparisonPreview {
    pub original: PathBuf,
    pub compressed: PathBuf,
    pub source_offset_seconds: f64,
    pub duration_seconds: f64,
    pub settings_signature: String,
    original_only: bool,
    _temporary: Option<Arc<TemporaryComparisonFiles>>,
}

#[derive(Debug)]
struct TemporaryComparisonFiles {
    clip: PathBuf,
    folder: PathBuf,
}
impl Drop for TemporaryComparisonFiles {
    fn drop(&mut self) {
        // The estimator creates this exact clip in a unique, ordinary local
        // folder. Never recurse or touch a source, output or other run's files.
        let _ = std::fs::remove_file(&self.clip);
        let _ = std::fs::remove_dir(&self.folder);
    }
}
impl ComparisonPreview {
    pub fn original(original: PathBuf, duration_seconds: f64, settings_signature: String) -> Self {
        Self {
            original,
            compressed: PathBuf::new(),
            source_offset_seconds: 0.0,
            duration_seconds,
            settings_signature,
            original_only: true,
            _temporary: None,
        }
    }
    pub fn is_original(&self) -> bool {
        self.original_only
    }
    pub fn sample(
        original: PathBuf,
        compressed: PathBuf,
        duration_seconds: f64,
        settings_signature: String,
    ) -> Self {
        Self {
            original,
            compressed,
            source_offset_seconds: 0.0,
            duration_seconds,
            settings_signature,
            original_only: false,
            _temporary: None,
        }
    }
    pub(crate) fn temporary(
        original: PathBuf,
        compressed: PathBuf,
        source_offset_seconds: f64,
        duration_seconds: f64,
        settings_signature: String,
    ) -> Self {
        let folder = compressed
            .parent()
            .expect("An estimate clip has a unique run folder")
            .to_path_buf();
        let owned = Arc::new(TemporaryComparisonFiles {
            clip: compressed.clone(),
            folder,
        });
        Self {
            original,
            compressed,
            source_offset_seconds,
            duration_seconds,
            settings_signature,
            original_only: false,
            _temporary: Some(owned),
        }
    }
}

#[derive(Debug)]
pub enum Event {
    Log(String),
    ScanFinished(Vec<MediaItem>),
    SourceDropReady(SelectedSources),
    HealthStage(crate::health::HealthReport),
    HealthFinished(crate::health::HealthReport),
    EstimateReady {
        report: Value,
        preview: ComparisonPreview,
    },
    CleanupFinished(crate::workspace_cleanup::CleanupReport),
    Inventory(Value),
    EngineFinished {
        kind: RunKind,
        exit_code: i32,
        summary: Value,
    },
    SampleRestored {
        summary: Value,
        settings_signature: String,
    },
    SampleRestoreUnavailable(String),
    Progress(Value),
    VideoResult(Value),
    BatchSaved(Box<crate::batch_resume::SavedBatch>),
    SavedBatchesLoaded(std::result::Result<crate::batch_resume::LoadedBatches, String>),
    SavedBatchCleared(String),
    BatchVerification(BatchVerificationProgress),
    BatchVerificationPath(PathBuf),
    ReturnPreviewReady(crate::return_dispatch::Discovery),
    ReturnProgress {
        index: usize,
        total: usize,
        progress: crate::return_outputs::ReturnProgress,
    },
    ReturnFinished(crate::return_dispatch::BatchReport),
    MoveReturns(std::result::Result<crate::backend::move_recovery::Review, String>),
    FramesReady {
        original: PathBuf,
        sample: PathBuf,
    },
    AnalysisProgress(Value),
    AnalysisReady(Value),
    State(String),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn older_serialised_settings_use_safe_encoder_and_processing_defaults() {
        let mut value = serde_json::to_value(Settings::default()).unwrap();
        for key in [
            "encoder",
            "gpu_quality",
            "gpu_preset",
            "processing_mode",
            "max_concurrent_files",
            "max_frame_rate",
            "advanced_encoding",
            "output_scope",
        ] {
            value.as_object_mut().unwrap().remove(key);
        }
        let settings: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(settings.encoder, "cpu");
        assert_eq!(settings.gpu_quality, 24);
        assert_eq!(settings.gpu_preset, "p6");
        assert_eq!(settings.processing_mode, "sequential");
        assert_eq!(settings.max_concurrent_files, 2);
        assert_eq!(settings.max_frame_rate, "original");
        assert_eq!(settings.advanced_encoding, AdvancedEncoding::default());
        assert_eq!(settings.output_scope, "legacy");
        assert_eq!(Settings::default().output_scope, "source-root");
    }
    #[test]
    fn encoding_validation_rejects_unsupported_and_inconsistent_settings() {
        let mut settings = Settings::default();
        assert!(settings.validate_encoding().is_ok());
        settings.advanced_encoding.crop_top = 1;
        assert!(settings.validate_encoding().is_err());
        settings.advanced_encoding.crop_top = 8194;
        assert!(settings.validate_encoding().is_err());
        settings.advanced_encoding.crop_top = 0;
        settings.advanced_encoding.multipass = true;
        assert!(settings.validate_encoding().is_err());
        settings.advanced_encoding.video_codec = "h264".into();
        settings.advanced_encoding.rate_control = "bitrate".into();
        assert!(settings.validate_encoding().is_ok());
        settings.encoder = "intel".into();
        assert!(settings.validate_encoding().is_err());
        settings.advanced_encoding.multipass = false;
        assert!(settings.validate_encoding().is_ok());
        assert_eq!(settings.encoder_name(), "h264_qsv");
        settings.encoder = "amd".into();
        settings.advanced_encoding.video_codec = "av1".into();
        assert_eq!(settings.encoder_name(), "av1_amf");
        settings.container = "mp4".into();
        settings.advanced_encoding.audio_mode = "opus".into();
        assert!(settings.validate_encoding().is_err());
        settings.advanced_encoding.audio_mode = "aac".into();
        settings.advanced_encoding.video_bitrate_kbps = 0;
        assert!(settings.validate_encoding().is_err());
        assert!(
            serde_json::from_value::<AdvancedEncoding>(serde_json::json!({"source":"private"}))
                .is_err()
        );
    }
    #[test]
    fn frame_rate_caps_use_exact_ratios_and_never_increase_lower_rates() {
        let video =
            |rate: &str| serde_json::json!({"avg_frame_rate":rate,"field_order":"progressive"});
        assert_eq!(
            frame_rate_filter(&video("50/1"), "25").unwrap(),
            Some("fps=fps=25:round=near".into())
        );
        assert_eq!(
            frame_rate_filter(&video("60000/1001"), "30000/1001").unwrap(),
            Some("fps=fps=30000/1001:round=near".into())
        );
        for (source, cap) in [
            ("25/1", "25"),
            ("24000/1001", "25"),
            ("30000/1001", "30"),
            ("50/1", "60000/1001"),
            ("60000/1001", "60000/1001"),
        ] {
            assert_eq!(frame_rate_filter(&video(source), cap).unwrap(), None);
        }
        assert_eq!(frame_rate_filter(&video("50/1"), "original").unwrap(), None);
    }
    #[test]
    fn frame_rate_policy_rejects_unknown_invalid_and_interlaced_inputs() {
        for value in [
            "29.97",
            "0",
            "-1",
            "24",
            "1000000000000",
            "30/0",
            "25/1/2",
            "NaN",
        ] {
            assert!(!valid_frame_rate(value));
        }
        for rate in ["0/0", "0/1", "-1/1", "25/0", "1000000001/1", "1/1000000001"] {
            assert!(frame_rate_ratio(rate).is_none());
        }
        assert!(frame_rate_filter(&serde_json::json!({"avg_frame_rate":"0/0"}), "25").is_err());
        assert_eq!(
            source_frame_rate(
                &serde_json::json!({"avg_frame_rate":"0/0","r_frame_rate":"30000/1001"})
            ),
            Some((30000, 1001))
        );
        for field in ["tt", "bb", "tb", "bt"] {
            let video = serde_json::json!({"avg_frame_rate":"25/1","field_order":field});
            assert!(is_interlaced(&video));
            assert!(frame_rate_filter(&video, "25").is_err());
        }
    }
    #[test]
    fn reduced_output_rate_is_verified_without_comparing_discarded_frames() {
        let video =
            |rate: &str| serde_json::json!({"avg_frame_rate":rate,"field_order":"progressive"});
        assert!(validate_frame_rate_output(&video("50/1"), &video("25/1"), "25").is_ok());
        assert!(
            validate_frame_rate_output(&video("60000/1001"), &video("30000/1001"), "30000/1001")
                .is_ok()
        );
        assert!(validate_frame_rate_output(&video("50/1"), &video("30/1"), "25").is_err());
        assert!(validate_frame_rate_output(&video("50/1"), &video("0/0"), "25").is_err());
    }
}

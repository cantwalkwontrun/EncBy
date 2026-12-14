// Language: en-GB
// This module never opens source media for writing. A successful decode is not
// evidence that every piece of a torrent has been downloaded or hash-verified.
use crate::{
    backend::executable,
    model::{Event, MediaItem, Settings},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
    process::CommandExt,
};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;
#[path = "health_compression.rs"]
pub(crate) mod compression;
#[path = "health_frames.rs"]
pub(crate) mod frames;
const REPARSE: u32 = 0x400;
const NO_WINDOW: u32 = 0x08000000;
const CAPTURE_LIMIT: usize = 4 * 1024 * 1024;
const DIAGNOSTIC_LIMIT: usize = 16 * 1024;
pub(crate) const STOPPED: &str = "Stopped";
pub const CLEAN: &str = "Decodes cleanly (torrent completeness unverified)";
pub const DAMAGED: &str = "Damaged or incomplete";
pub const UNCHECKED: &str = "Could not check";
pub const REMUXED: &str = "Remux validated; completeness unverified";
pub const RECOVERY_RECORD_PENDING: &str = "Recovered copy needs its record saved";
pub const SALVAGED: &str = "Salvaged with possible loss";
pub const UNREPAIRABLE: &str = "Unrepairable";
pub const CONTAINER_REPAIR_FAILED: &str = "Container Repair Failed";
pub const SALVAGE_FAILED: &str = "Salvage Failed";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryKind {
    ContainerRepair,
    Salvage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttemptState {
    #[default]
    Unknown,
    NotAttempted,
    Queued,
    InProgress,
    Succeeded,
    Failed,
    Stopped,
}
impl AttemptState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::NotAttempted => "Not Attempted",
            Self::Queued => "Queued",
            Self::InProgress => "In Progress",
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AttemptRecord {
    pub state: AttemptState,
    pub started_unix_seconds: Option<u64>,
    pub finished_unix_seconds: Option<u64>,
    pub details: String,
    /// The last fully validated output from this operation, including an
    /// earlier success if a later attempt fails. This is historical evidence.
    pub validated_output_path: Option<PathBuf>,
    /// A file at the latest attempted destination which did not pass all
    /// checks. Its ownership is unproven and automatic deletion is forbidden.
    pub unverified_output_path: Option<PathBuf>,
}
impl AttemptRecord {
    pub fn not_attempted() -> Self {
        Self {
            state: AttemptState::NotAttempted,
            ..Self::default()
        }
    }
    fn begin(&mut self, details: &str) {
        self.state = AttemptState::InProgress;
        self.started_unix_seconds = Some(now_seconds());
        self.finished_unix_seconds = None;
        self.details = details.into();
        self.unverified_output_path = None;
    }
    fn succeed(&mut self, path: PathBuf, details: &str) {
        self.state = AttemptState::Succeeded;
        self.finished_unix_seconds = Some(now_seconds());
        self.details = details.into();
        self.validated_output_path = Some(path);
        self.unverified_output_path = None;
    }
    fn fail(&mut self, was_stopped: bool, details: &str, output: Option<PathBuf>) {
        self.state = if was_stopped {
            AttemptState::Stopped
        } else {
            AttemptState::Failed
        };
        self.finished_unix_seconds = Some(now_seconds());
        self.details = brief_details(details);
        self.unverified_output_path = output;
    }
}
fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn brief_details(value: &str) -> String {
    let mut text = value.chars().take(360).collect::<String>();
    if value.chars().count() > 360 {
        text.push_str("...");
    }
    text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CoverageKind {
    NoErrorsDetected,
    Error,
    Untested,
    Concealed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoverageSpan {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub kind: CoverageKind,
    #[serde(default)]
    pub approximate: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HealthRow {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub status: String,
    pub details: String,
    pub output_path: Option<PathBuf>,
    pub duration_seconds: f64,
    pub output_duration_seconds: f64,
    pub stream_count: usize,
    pub output_stream_count: usize,
    #[serde(default)]
    pub decoded_seconds: f64,
    /// Timeline evidence, never physical disk sectors. Untested time is explicit.
    #[serde(default)]
    pub coverage: Vec<CoverageSpan>,
    #[serde(default)]
    pub concealed_ranges: Vec<CoverageSpan>,
    #[serde(default, skip_serializing_if = "frames::zero")]
    pub short_gap_candidates: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_repair: Option<frames::FrameRepair>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_repair_note: Option<String>,
    #[serde(default)]
    pub container_repair: AttemptRecord,
    #[serde(default)]
    pub salvage: AttemptRecord,
    #[serde(default)]
    pub recovery_pair: Option<crate::return_outputs::RecordedPair>,
    #[serde(default)]
    pub approved_replacement: Option<PathBuf>,
    #[serde(default)]
    pub original_backup: Option<PathBuf>,
    #[serde(default)]
    pub original_backup_removed: bool,
    /// Assigned by the controller or by loading a trusted job folder. Never
    /// accept a work root supplied by the contents of an imported record.
    #[serde(skip)]
    pub(crate) recovery_work: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recovery_batch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compressed_recovery: Option<compression::CompressedRecovery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) recovery_compression_note: Option<String>,
    #[serde(skip)]
    pub(crate) pending_record_status: Option<String>,
    #[serde(skip)]
    pub(crate) pending_record_pair: Option<crate::return_outputs::RecordedPair>,
}
impl HealthRow {
    fn remember_recovery_work(&mut self, run_folder: &Path, settings: &Settings) {
        if self.output_path.as_deref().and_then(Path::parent) == Some(run_folder) {
            self.recovery_work = Some(PathBuf::from(settings.work.trim()));
        }
    }

    pub(crate) fn recovery_settings<'a>(
        &self,
        current: &'a Settings,
    ) -> std::borrow::Cow<'a, Settings> {
        if let Some(work) = self
            .recovery_work
            .as_ref()
            .filter(|work| work.as_path() != Path::new(current.work.trim()))
        {
            let mut snapshot = current.clone();
            snapshot.work = work.to_string_lossy().into_owned();
            std::borrow::Cow::Owned(snapshot)
        } else {
            std::borrow::Cow::Borrowed(current)
        }
    }
    pub(crate) fn source_missing(&self) -> bool {
        self.details.starts_with("Source missing:")
            || self.details.starts_with("Source location unavailable:")
            || ((self.details.starts_with("Cannot hold the source read-only")
                || self.details.starts_with("Inspect path"))
                && [
                    "(os error 2)",
                    "(os error 3)",
                    "(os error 21)",
                    "(os error 53)",
                    "(os error 64)",
                    "(os error 67)",
                    "(os error 121)",
                    "(os error 1231)",
                    "(os error 1232)",
                ]
                .iter()
                .any(|code| {
                    self.details
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .contains(code)
                }))
    }

    pub(crate) fn recovery_blocked(&self) -> bool {
        self.status == UNCHECKED
            || self.source_missing()
            || [
                "Source is in use:",
                "Source access denied:",
                "Cannot read the source:",
                "The source is empty",
                "Insufficient working-drive space",
                "Cannot hold the source read-only",
                "Inspect path",
                "The source must be",
                "Links, junctions",
                "Create local repair snapshot",
                "Write local repair snapshot",
                "Flush local snapshot",
                "Cannot start",
                "Could not start",
                "The source changed",
                "Read source snapshot",
                "Read source metadata",
                "Verify local snapshot",
            ]
            .iter()
            .any(|prefix| self.details.starts_with(prefix))
    }

    pub(crate) fn can_auto_recover(&self) -> bool {
        self.needs_attention()
            && self.status != STOPPED
            && self.status != RECOVERY_RECORD_PENDING
            && !self.recovery_blocked()
            && self.output_path.is_none()
    }
    pub fn needs_attention(&self) -> bool {
        !matches!(self.status.as_str(), CLEAN | REMUXED | SALVAGED)
    }

    pub(crate) fn reviewed_recovery_pair(
        &self,
        output: &Path,
    ) -> Option<&crate::return_outputs::RecordedPair> {
        if self.approved_replacement.is_some() || self.recovery_compression_note.is_some() {
            return None;
        }
        self.compressed_recovery()
            .map(|receipt| &receipt.pair)
            .or(self.recovery_pair.as_ref())
            .filter(|pair| pair.original_path == self.path && pair.output_path == output)
    }

    fn set_verified_recovery_pair(&mut self, pair: crate::return_outputs::RecordedPair) {
        if self.recovery_pair.as_ref() != Some(&pair) {
            self.compressed_recovery = None;
            self.recovery_compression_note = None;
        }
        self.recovery_pair = Some(pair);
    }
}

struct PreviousOutput {
    path: Option<PathBuf>,
    duration: f64,
    streams: usize,
    concealed: Vec<CoverageSpan>,
    gaps: usize,
    frames: Option<frames::FrameRepair>,
}
impl PreviousOutput {
    fn capture(row: &HealthRow) -> Self {
        Self {
            path: row.output_path.clone(),
            duration: row.output_duration_seconds,
            streams: row.output_stream_count,
            concealed: row.concealed_ranges.clone(),
            gaps: row.short_gap_candidates,
            frames: row.frame_repair.clone(),
        }
    }
    fn restore(self, row: &mut HealthRow) {
        row.output_path = self.path;
        row.output_duration_seconds = self.duration;
        row.output_stream_count = self.streams;
        row.concealed_ranges = self.concealed;
        row.short_gap_candidates = self.gaps;
        row.frame_repair = self.frames;
    }
}
fn attempt_started(tx: &Sender<Event>, path: &Path, kind: RecoveryKind, record: &AttemptRecord) {
    let _=tx.send(Event::Progress(json!({"Event":"HealthAttemptStarted","RecoveryKind":kind,"RecoveryState":record.state,"File":path,"StartedUnixSeconds":record.started_unix_seconds})));
}
fn attempt_finished(tx: &Sender<Event>, row: &HealthRow, kind: RecoveryKind) {
    let record = match kind {
        RecoveryKind::ContainerRepair => &row.container_repair,
        RecoveryKind::Salvage => &row.salvage,
    };
    let _=tx.send(Event::Progress(json!({"Event":"HealthAttemptFinished","RecoveryKind":kind,"RecoveryState":record.state,"File":row.path,"Row":row})));
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HealthReport {
    pub language: String,
    pub operation: String,
    pub rows: Vec<HealthRow>,
    /// Older replacements with retained backups, independent of the current queue.
    #[serde(skip)]
    pub(crate) retained_backup_rows: Vec<HealthRow>,
    pub report_path: PathBuf,
    pub stopped: bool,
    #[serde(default)]
    pub completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_warning: Option<String>,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        path: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
    fn GetDriveTypeW(path: *const u16) -> u32;
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
}
fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}
fn error(context: &str, e: impl std::fmt::Display) -> String {
    format!("{context}: {e}")
}
fn command(name: &str) -> Command {
    let mut c = Command::new(executable(name));
    c.creation_flags(NO_WINDOW);
    c
}
/// Executable paths may be package-manager shims. Stopping only the shim leaves
/// FFmpeg alive with inherited pipes, so terminate this held child's tree before
/// waiting. The native Windows helper is resolved without consulting PATH.
pub(crate) fn stop_child(child: &mut Child) -> Result<()> {
    let mut directory = vec![0u16; 32768];
    let length =
        unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    let tree_result = if length == 0 || length >= directory.len() {
        Err(error(
            "Locate Windows process-tree stop helper",
            std::io::Error::last_os_error(),
        ))
    } else {
        let executable =
            PathBuf::from(std::ffi::OsString::from_wide(&directory[..length])).join("taskkill.exe");
        let mut helper = Command::new(executable);
        helper.creation_flags(NO_WINDOW);
        helper
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null());
        match helper.output() {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(format!(
                "Stop media process tree (exit {}): {} {}",
                output.status,
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(e) => Err(error("Start Windows process-tree stop helper", e)),
        }
    };
    // Retain the Child handle and wait even if the system helper fails. Callers
    // also join both pipe readers before releasing their busy state.
    if tree_result.is_err() {
        let _ = child.kill();
    }
    child
        .wait()
        .map_err(|e| error("Wait for stopped media tool", e))?;
    tree_result
}
fn stopped(cancelled: &AtomicBool) -> bool {
    cancelled.load(Ordering::SeqCst)
}
fn check_cancel(cancelled: &AtomicBool) -> Result<()> {
    if stopped(cancelled) {
        Err(STOPPED.into())
    } else {
        Ok(())
    }
}
fn number(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
        .max(0.0)
}
// Matroska usually stores the track end as DURATION rather than a numeric
// stream duration. Ignore malformed tags and metadata on non-decoded tracks.
fn track_end_tag(stream: &Value) -> Option<f64> {
    let mut parts = stream["tags"]["DURATION"].as_str()?.split(':');
    let hours = parts.next()?.parse::<u32>().ok()?;
    let minutes = parts.next()?.parse::<u32>().ok()?;
    let seconds = parts.next()?.parse::<f64>().ok()?;
    (parts.next().is_none() && minutes < 60 && (0.0..60.0).contains(&seconds))
        .then_some(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds)
}
#[derive(Clone, Copy)]
struct DecodeTiming {
    expected: f64,
    uncertain: bool,
}
impl DecodeTiming {
    fn note(self) -> &'static str {
        if self.uncertain {
            " The full picture and sound duration could not be verified from the track timings."
        } else {
            ""
        }
    }
}
fn decode_timing(probe: &Value) -> DecodeTiming {
    let format = number(&probe["format"]["duration"]);
    let origin = number(&probe["format"]["start_time"]);
    let mut end = 0.0_f64;
    let mut other_tracks = false;
    let mut missing = false;
    for stream in probe["streams"].as_array().into_iter().flatten() {
        if !(stream["codec_type"] == "audio"
            || (stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1))
        {
            other_tracks = true;
            continue;
        }
        let length = number(&stream["duration"]);
        let endpoint = if length > 0.0 {
            length + (number(&stream["start_time"]) - origin).max(0.0)
        } else {
            track_end_tag(stream).unwrap_or(0.0) - origin
        };
        if endpoint > 0.0 && endpoint.is_finite() {
            end = end.max(endpoint);
        } else {
            missing = true;
        }
    }
    // Only A/V is decoded. A subtitle or timecode can outlast both streams.
    // With incomplete track timing use the known A/V lower bound in that case.
    let uncertain = missing || end == 0.0;
    if uncertain && !other_tracks {
        end = end.max(format);
    }
    DecodeTiming {
        expected: end,
        uncertain,
    }
}
fn duration(probe: &Value) -> f64 {
    decode_timing(probe).expected
}
fn stream_count(probe: &Value) -> usize {
    probe["streams"].as_array().map_or(0, Vec::len)
}
fn stream_signature(probe: &Value) -> Vec<(String, String)> {
    probe["streams"]
        .as_array()
        .map(|streams| {
            streams
                .iter()
                .map(|s| {
                    (
                        s["codec_type"].as_str().unwrap_or("").to_owned(),
                        s["codec_name"].as_str().unwrap_or("").to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}
fn duration_tolerance(seconds: f64) -> f64 {
    (seconds * 0.01).clamp(0.5, 2.0)
}
fn has_video(probe: &Value) -> bool {
    probe["streams"].as_array().is_some_and(|s| {
        s.iter()
            .any(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
    })
}
fn root(path: &Path) -> PathBuf {
    let mut root = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Prefix(_) | Component::RootDir => root.push(part.as_os_str()),
            _ => break,
        }
    }
    root
}
fn ordinary_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|p| matches!(p, Component::ParentDir | Component::CurDir))
    {
        return Err("Choose an absolute ordinary path without parent-directory components.".into());
    }
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(m) if m.file_attributes() & REPARSE != 0 => return Err(
                "Links, junctions and other reparse points are not supported for integrity work."
                    .into(),
            ),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(error("Inspect path", e)),
        }
    }
    Ok(())
}
struct HealthRunFolder {
    path: PathBuf,
    _pins: Vec<File>,
    _active: File,
}
impl std::ops::Deref for HealthRunFolder {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}
fn run_folder(settings: &Settings) -> Result<HealthRunFolder> {
    let work = PathBuf::from(settings.work.trim());
    ordinary_path(&work)?;
    if unsafe { GetDriveTypeW(wide(root(&work).as_os_str()).as_ptr()) } != 3 {
        return Err(
            "Integrity reports and repair copies require a local fixed working drive.".into(),
        );
    }
    fs::create_dir_all(&work).map_err(|e| error("Create working folder", e))?;
    let parent = work.join("health-runs");
    ordinary_path(&parent)?;
    fs::create_dir_all(&parent).map_err(|e| error("Create integrity report folder", e))?;
    let name = format!(
        "{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id()
    );
    let folder = parent.join(name);
    fs::create_dir(&folder).map_err(|e| error("Create integrity run", e))?;
    ordinary_path(&folder)?;
    let pins = pin_health_directories(&folder, false)?;
    // A live run is never eligible for exit cleanup, even during final report
    // publication. Windows also releases this marker after a process crash.
    let active = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(0x0400_0000 | 0x0020_0000)
        .open(folder.join("active.lock"))
        .map_err(|e| error("Protect active integrity run", e))?;
    Ok(HealthRunFolder {
        path: folder,
        _pins: pins,
        _active: active,
    })
}
fn reserve(settings: &Settings) -> Result<u64> {
    if !settings.reserve_gib.is_finite()
        || settings.reserve_gib < 0.0
        || settings.reserve_gib > (u64::MAX as f64 / 1073741824.0)
    {
        return Err("The working-drive reserve must be a finite non-negative size.".into());
    }
    Ok((settings.reserve_gib * 1073741824.0).ceil() as u64)
}
fn free_bytes(path: &Path) -> Result<u64> {
    let (mut available, mut total, mut free) = (0, 0, 0);
    if unsafe {
        GetDiskFreeSpaceExW(
            wide(path.as_os_str()).as_ptr(),
            &mut available,
            &mut total,
            &mut free,
        )
    } == 0
    {
        Err(error(
            "Read working-drive free space",
            std::io::Error::last_os_error(),
        ))
    } else {
        Ok(available)
    }
}
fn require_space(path: &Path, required: u64) -> Result<()> {
    let available = free_bytes(path)?;
    if available < required {
        Err(format!(
            "Insufficient working-drive space: {available} bytes available; {required} bytes required including the reserve. No original was changed."
        ))
    } else {
        Ok(())
    }
}
fn source_guard(path: &Path) -> Result<(File, fs::Metadata)> {
    ordinary_path(path)?;
    let guard=OpenOptions::new().read(true).share_mode(1).open(path)
        .map_err(|e|{
            let context=match e.raw_os_error(){
                Some(2|3)=>"Source missing: locate the original or reconnect its drive/share, then rescan before retrying",
                Some(21|53|64|67|121|1231|1232)=>"Source location unavailable: reconnect the drive or share, then recheck",
                Some(32|33)=>"Source is in use: pause the download or close the application writing to it, then retry",
                Some(5)=>"Source access denied: check this file and folder's read permissions, then retry",
                _=>"Cannot read the source: check its location and access, then retry",
            };error(context,e)
        })?;
    let metadata = guard
        .metadata()
        .map_err(|e| error("Read source metadata", e))?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err("The source must be an ordinary file.".into());
    }
    if metadata.len() == 0 {
        return Err("The source is empty; no video data is available.".into());
    }
    Ok((guard, metadata))
}
fn unchanged(guard: &File, before: &fs::Metadata) -> Result<()> {
    let after = guard.metadata().map_err(|e| error("Recheck source", e))?;
    if after.len() != before.len() || after.last_write_time() != before.last_write_time() {
        return Err("The source changed during the operation; its result cannot be trusted. Pause the download and retry.".into());
    }
    Ok(())
}

struct Capture {
    code: i32,
    stdout: Vec<u8>,
    diagnostics: String,
    stdout_truncated: bool,
    seconds: f64,
    frames: u64,
    timeline: DecodeTimeline,
}
#[derive(Clone, Copy)]
struct BatchEstimate {
    completed_seconds: f64,
    total_seconds: f64,
}
#[derive(Clone, Copy)]
struct Progress<'a> {
    tx: &'a Sender<Event>,
    operation: &'a str,
    path: &'a Path,
    index: usize,
    count: usize,
    expected: f64,
    batch: Option<BatchEstimate>,
    operation_only: bool,
}
fn progress(
    p: &Progress<'_>,
    seconds: f64,
    elapsed: f64,
    file_estimator: &mut crate::eta::Estimator,
    batch_estimator: &mut crate::eta::Estimator,
) {
    progress_for_context(
        p,
        seconds,
        elapsed,
        file_estimator,
        batch_estimator,
        crate::cpu_budget::revision(),
    );
}
fn progress_for_context(
    p: &Progress<'_>,
    seconds: f64,
    elapsed: f64,
    file_estimator: &mut crate::eta::Estimator,
    batch_estimator: &mut crate::eta::Estimator,
    context: u64,
) {
    let fraction = if p.expected > 0.0 {
        (seconds / p.expected).clamp(0.0, 0.999)
    } else {
        0.0
    };
    let file_eta = file_estimator.update_for_context(context, elapsed, seconds, p.expected);
    if p.operation_only {
        // Recovery is a sequence of copy, hash, remux/encode and validation
        // operations with unlike units. A current operation cannot represent
        // whole-file recovery or completion of the entire recovery queue.
        let _=p.tx.send(Event::Progress(json!({"Event":"HealthProgress","ProgressVersion":2,"CpuBudgetRevision":context,
            "Phase":"Recovery","Operation":p.operation,"ProgressStep":p.operation,"File":p.path,
            "Done":seconds,"Total":p.expected,"ActiveElapsedSeconds":elapsed,
            "PhasePercent":if p.expected>0.0 {Some(fraction*100.0)}else{None},
            "PhaseSecondsRemaining":file_eta.as_ref().map(|e|e.seconds.ceil() as i64),
            "PhaseEtaLowerSeconds":file_eta.as_ref().map(|e|e.lower_seconds),"PhaseEtaUpperSeconds":file_eta.as_ref().map(|e|e.upper_seconds),
            "FilePercent":null,"FileSecondsRemaining":null,"FileEtaLowerSeconds":null,"FileEtaUpperSeconds":null,
            "BatchPercent":null,"BatchSecondsRemaining":null,"BatchEtaLowerSeconds":null,"BatchEtaUpperSeconds":null,
            "UnknownRemainingPhases":["Recovery validation and publication"],"TotalFiles":p.count,"CompletedFiles":p.index,"ActiveFiles":1})));
        return;
    }
    let mut overall = (p.index as f64 + fraction) / p.count.max(1) as f64;
    let mut batch_eta = None;
    if let Some(batch) = p.batch {
        let completed =
            (batch.completed_seconds + seconds.min(p.expected)).clamp(0.0, batch.total_seconds);
        overall = completed / batch.total_seconds;
        // Later videos can decode much more slowly than early ones. Estimate the
        // remaining duration from this phase's measured rate instead of letting
        // fast completed files dominate the remaining batch.
        batch_eta = batch_estimator.update_for_context(
            context,
            elapsed,
            seconds,
            batch.total_seconds - batch.completed_seconds,
        );
    }
    let _=p.tx.send(Event::Progress(json!({"Event":"HealthProgress","Operation":p.operation,"File":p.path,
        "Percent":fraction*100.0,"BatchPercent":overall*100.0,"FileSecondsRemaining":file_eta.as_ref().map(|e|e.seconds.ceil() as i64),
        "BatchSecondsRemaining":batch_eta.as_ref().map(|e|e.seconds.ceil() as i64),
        "FileEtaLowerSeconds":file_eta.as_ref().map(|e|e.lower_seconds.ceil() as i64),"FileEtaUpperSeconds":file_eta.as_ref().map(|e|e.upper_seconds.ceil() as i64),
        "BatchEtaLowerSeconds":batch_eta.as_ref().map(|e|e.lower_seconds.ceil() as i64),"BatchEtaUpperSeconds":batch_eta.as_ref().map(|e|e.upper_seconds.ceil() as i64),
        "EtaConfidence":batch_eta.as_ref().or(file_eta.as_ref()).map(|e|e.confidence),
        "FileIndex":p.index+1,"FileCount":p.count,"ExpectedUnits":p.expected,"CompletedUnits":seconds})));
}
fn drain_stdout(mut pipe: impl Read, progress_seconds: Arc<AtomicU64>) -> (Vec<u8>, bool) {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    let mut line = Vec::new();
    loop {
        let count = match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let take = (CAPTURE_LIMIT - captured.len()).min(count);
        captured.extend_from_slice(&chunk[..take]);
        if take < count {
            truncated = true;
        }
        for &byte in &chunk[..count] {
            if byte == b'\n' {
                if let Ok(text) = std::str::from_utf8(&line)
                    && let Some(value) = text
                        .trim()
                        .strip_prefix("out_time_us=")
                        .and_then(|v| v.parse::<u64>().ok())
                {
                    progress_seconds.fetch_max(value, Ordering::Relaxed);
                }
                line.clear();
            } else if line.len() < 4096 {
                line.push(byte);
            }
        }
    }
    (captured, truncated)
}
const MAX_CONCEALED_GAP: f64 = 2.0;
const MAX_CONCEALED_TOTAL: f64 = 10.0;
const MAX_GAPS: usize = 128;
#[derive(Clone, Debug, Default)]
struct FrameTimeline {
    previous_end: Option<f64>,
    gaps: Vec<(f64, f64)>,
    frames: u64,
    invalid: bool,
}
impl FrameTimeline {
    fn observe(&mut self, start: f64, length: f64) {
        if !start.is_finite() || !length.is_finite() || start < 0.0 || length <= 0.0 {
            self.invalid = true;
            return;
        }
        if let Some(end) = self.previous_end {
            if start + 0.1 < end - length {
                self.invalid = true;
            }
            // Minor clock rounding and normal audio packet boundaries are not
            // missing content. Only positive, measurable internal gaps count.
            if start - end > 0.002_f64.max(length * 0.5) {
                if self.gaps.len() < MAX_GAPS {
                    self.gaps.push((end, start));
                } else {
                    self.invalid = true;
                }
            }
        }
        self.previous_end = Some(self.previous_end.unwrap_or(0.0).max(start + length));
        self.frames += 1;
    }
}
#[derive(Clone, Debug, Default)]
struct DecodeTimeline {
    video: FrameTimeline,
    audio: FrameTimeline,
    video_frame_seconds: f64,
    interpolation: frames::Timeline,
}
fn diagnostic_number(line: &str, name: &str) -> Option<f64> {
    line.split_once(name)?
        .1
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}
fn analyse_diagnostic(line: &str, timeline: &mut DecodeTimeline) {
    if line.contains("showinfo@mf_repair") {
        timeline
            .interpolation
            .read_frame(line, timeline.video_frame_seconds);
        return;
    }
    if line.contains("ashowinfo") {
        if let (Some(start), Some(samples), Some(rate)) = (
            diagnostic_number(line, "pts_time:"),
            diagnostic_number(line, "nb_samples:"),
            diagnostic_number(line, "rate:"),
        ) {
            timeline.audio.observe(start, samples / rate);
        }
    } else if line.contains("showinfo")
        && line.contains("pts_time:")
        && let Some(start) = diagnostic_number(line, "pts_time:")
    {
        if let Some(end) = timeline.video.previous_end {
            let step = (start - end + timeline.video_frame_seconds) / timeline.video_frame_seconds;
            if !step.is_finite() || step < 0.5 || (step - step.round()).abs() > 0.15 {
                timeline.video.invalid = true;
            }
        }
        timeline.video.observe(start, timeline.video_frame_seconds);
    }
}
fn audit_diagnostic(
    line: &[u8],
    timeline: &mut DecodeTimeline,
    tail: &mut Vec<u8>,
    frame_audit: bool,
) {
    let text = String::from_utf8_lossy(line);
    analyse_diagnostic(&text, timeline);
    if !frame_audit {
        return;
    }
    // FFmpeg may put a component prefix before the severity. Stop at the
    // severity, never search a filename or arbitrary stream metadata for it.
    let prefix = text.trim_start();
    let level = prefix
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'))
        .filter(|(component, _)| component.contains(" @ "))
        .map_or(prefix, |(_, message)| message.trim_start());
    if ["[warning]", "[error]", "[fatal]", "[panic]"]
        .iter()
        .any(|tag| level.starts_with(tag))
    {
        tail.extend_from_slice(line);
        tail.push(b'\n');
    }
}
fn drain_stderr(
    mut pipe: impl Read,
    video_frame_seconds: f64,
    frame_audit: bool,
) -> (String, DecodeTimeline) {
    let mut tail = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut omitted = false;
    let mut line = Vec::new();
    let mut timeline = DecodeTimeline {
        video_frame_seconds,
        ..Default::default()
    };
    loop {
        let count = match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if !frame_audit {
            tail.extend_from_slice(&chunk[..count]);
        }
        for &byte in &chunk[..count] {
            if byte == b'\n' {
                audit_diagnostic(&line, &mut timeline, &mut tail, frame_audit);
                line.clear();
            } else if line.len() < 16384 {
                line.push(byte);
            }
        }
        if tail.len() > DIAGNOSTIC_LIMIT {
            tail.drain(..tail.len() - DIAGNOSTIC_LIMIT);
            omitted = true;
        }
    }
    if !line.is_empty() {
        audit_diagnostic(&line, &mut timeline, &mut tail, frame_audit);
        if tail.len() > DIAGNOSTIC_LIMIT {
            tail.drain(..tail.len() - DIAGNOSTIC_LIMIT);
            omitted = true;
        }
    }
    (
        format!(
            "{}{}",
            if omitted {
                "[Earlier diagnostics omitted]\n"
            } else {
                ""
            },
            String::from_utf8_lossy(&tail)
        )
        .trim()
        .to_string(),
        timeline,
    )
}
fn run_tool(
    cmd: Command,
    cancelled: &AtomicBool,
    p: Option<&Progress<'_>>,
    disk: Option<(&Path, u64)>,
    probe_only: bool,
) -> Result<Capture> {
    run_tool_with_timeline(cmd, cancelled, p, disk, probe_only, 0.0, false)
}
// Health jobs can be cancelled, but cannot be paused by the UI. The clock
// belongs to this invocation only. Ignore large unsampled gaps (system sleep).
const MEDIA_IDLE: Duration = Duration::from_secs(300);
const PIPE_IDLE: Duration = Duration::from_secs(30);
#[repr(C)]
#[derive(Default)]
struct JobAccounting {
    user: u64,
    kernel: u64,
    period_times: [u64; 2],
    process_counts: [u32; 4],
    io_counts: [u64; 3],
    bytes_read: u64,
    bytes_written: u64,
    other_bytes: u64,
}
fn job_activity(job: &crate::media_engine::ProcessGuard) -> Option<(u64, u64)> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryInformationJobObject(
            job: isize,
            class: u32,
            information: *mut std::ffi::c_void,
            size: u32,
            returned: *mut u32,
        ) -> i32;
    }
    let mut stats = JobAccounting::default();
    // SAFETY: the guard owns the job for this call. Class 8 takes a writable
    // JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION of exactly this size.
    let ok = unsafe {
        QueryInformationJobObject(
            job.0,
            8,
            (&mut stats as *mut JobAccounting).cast(),
            std::mem::size_of::<JobAccounting>() as u32,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then(|| {
        (
            stats.user.saturating_add(stats.kernel),
            stats.bytes_read.saturating_add(stats.bytes_written),
        )
    })
}
#[derive(Default)]
struct ActivityClock {
    idle: Duration,
    last: Duration,
    media_us: u64,
    activity: Option<(u64, u64)>,
    draining: bool,
}
impl ActivityClock {
    fn observe(
        &mut self,
        now: Duration,
        media_us: u64,
        activity: Option<(u64, u64)>,
        draining: bool,
    ) -> Duration {
        let interval = now.saturating_sub(self.last);
        self.last = now;
        // Progress chatter alone (unchanged timestamps emitted every 500ms)
        // must not keep a stalled job alive. Compare cumulative CPU and I/O
        // against the last *meaningful* sample so slow work still counts.
        let productive = activity.is_some_and(|(cpu, bytes)| {
            self.activity.is_none_or(|(old_cpu, old_bytes)| {
                cpu.saturating_sub(old_cpu) >= 1_000_000
                    || bytes.saturating_sub(old_bytes) >= 512 * 1024
            })
        });
        if media_us > self.media_us
            || productive
            || draining != self.draining
            || interval > Duration::from_secs(5)
        {
            self.idle = Duration::ZERO;
            self.activity = activity;
            self.media_us = media_us;
            self.draining = draining;
        } else {
            self.idle += interval;
        }
        self.idle
    }
}
struct ToolLimits {
    media_idle: Duration,
    pipe_idle: Duration,
    probe_only: bool,
}
fn run_tool_with_timeline(
    cmd: Command,
    cancelled: &AtomicBool,
    p: Option<&Progress<'_>>,
    disk: Option<(&Path, u64)>,
    probe_only: bool,
    video_frame_seconds: f64,
    frame_audit: bool,
) -> Result<Capture> {
    run_guarded(
        cmd,
        cancelled,
        p,
        disk,
        ToolLimits {
            media_idle: MEDIA_IDLE,
            pipe_idle: PIPE_IDLE,
            probe_only,
        },
        video_frame_seconds,
        frame_audit,
    )
}
fn run_guarded(
    mut cmd: Command,
    cancelled: &AtomicBool,
    p: Option<&Progress<'_>>,
    disk: Option<(&Path, u64)>,
    limits: ToolLimits,
    video_frame_seconds: f64,
    frame_audit: bool,
) -> Result<Capture> {
    check_cancel(cancelled)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, process_guard) = crate::media_engine::spawn_managed(&mut cmd)?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Media tool has no standard output")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Media tool has no diagnostic output")?;
    let seconds = Arc::new(AtomicU64::new(0));
    let reader_seconds = Arc::clone(&seconds);
    let out_thread = thread::spawn(move || drain_stdout(stdout, reader_seconds));
    let err_thread = thread::spawn(move || drain_stderr(stderr, video_frame_seconds, frame_audit));
    let started = Instant::now();
    let mut last_emit = Instant::now();
    let mut clock = ActivityClock::default();
    let mut file_estimator = crate::eta::Estimator::default();
    let mut batch_estimator = crate::eta::Estimator::default();
    let mut parent_status = None;
    let status = loop {
        if stopped(cancelled) {
            break Err(STOPPED.to_string());
        }
        if limits.probe_only && started.elapsed() > Duration::from_secs(90) {
            break Err("Metadata inspection timed out after 90 seconds.".into());
        }
        if last_emit.elapsed() >= Duration::from_millis(250) {
            let draining = parent_status.is_some();
            let idle = clock.observe(
                started.elapsed(),
                seconds.load(Ordering::Relaxed),
                job_activity(&process_guard),
                draining,
            );
            if draining && idle >= limits.pipe_idle {
                break Err("The media tool exited but its output streams stayed open without activity. The job was stopped.".into());
            }
            if idle >= limits.media_idle {
                break Err(format!(
                    "The media tool stopped responding for {} seconds. Check that the file and drive are accessible before retrying.",
                    limits.media_idle.as_secs()
                ));
            }
            if let Some(p) = p {
                progress(
                    p,
                    seconds.load(Ordering::Relaxed) as f64 / 1_000_000.0,
                    started.elapsed().as_secs_f64(),
                    &mut file_estimator,
                    &mut batch_estimator,
                );
            }
            if let Some((path, reserve)) = disk
                && let Err(e) = require_space(path, reserve.saturating_add(16 * 1024 * 1024))
            {
                break Err(e);
            }
            last_emit = Instant::now();
        }
        if parent_status.is_none() {
            match child.try_wait() {
                Ok(status) => parent_status = status,
                Err(e) => break Err(error("Wait for media tool", e)),
            }
        }
        if let Some(status) = parent_status {
            if !status.success() {
                process_guard.terminate();
                break Ok(status);
            }
            // A launcher can exit before its media-tool child closes inherited
            // pipes. Keep cancellation, timeout, ETA and reserve checks active.
            if out_thread.is_finished() && err_thread.is_finished() {
                break Ok(status);
            }
        }
        thread::sleep(Duration::from_millis(50));
    };
    if status.is_err() {
        process_guard.terminate();
        let _ = child.kill();
    }
    // A blocked pipe reader must never turn cancellation into an unbounded join.
    // Readers only own their pipe and private buffers, never source files.
    let cleanup = Instant::now();
    while !out_thread.is_finished()
        || !err_thread.is_finished()
        || (status.is_err() && matches!(child.try_wait(), Ok(None)))
    {
        if cleanup.elapsed() >= Duration::from_secs(5) {
            return Err(status.err().unwrap_or_else(|| {
                "The media tool exited without closing its output streams.".into()
            }));
        }
        thread::sleep(Duration::from_millis(20));
    }
    let status = status?;
    let (stdout, stdout_truncated) = out_thread
        .join()
        .map_err(|_| "Media output reader failed".to_string())?;
    let (diagnostics, timeline) = err_thread
        .join()
        .map_err(|_| "Media diagnostic reader failed".to_string())?;
    let frames = String::from_utf8_lossy(&stdout)
        .lines()
        .filter_map(|line| {
            line.strip_prefix("frame=")
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .max()
        .unwrap_or(0);
    Ok(Capture {
        code: status.code().unwrap_or(-1),
        stdout,
        diagnostics,
        stdout_truncated,
        seconds: seconds.load(Ordering::Relaxed) as f64 / 1_000_000.0,
        frames,
        timeline,
    })
}
enum InspectionFailure {
    Inconclusive(String),
    Media(String),
}
impl InspectionFailure {
    fn message(self) -> String {
        match self {
            Self::Inconclusive(s) | Self::Media(s) => s,
        }
    }
}
pub(crate) fn inspect(path: &Path, cancelled: &AtomicBool) -> Result<(Value, String)> {
    inspect_for_scan(path, cancelled).map_err(InspectionFailure::message)
}
fn inspection_interrupted(code: i32, diagnostics: &str) -> bool {
    // Negative AVERROR codes can also represent damaged streams.
    let message = diagnostics.to_ascii_lowercase();
    (code != 0 && (message.trim().is_empty() || (0xc0000000..0xe0000000).contains(&(code as u32))))
        || [
            "permission denied",
            "access is denied",
            "no such file or directory",
            "input/output error",
            "device is not ready",
            "sharing violation",
            "cannot allocate memory",
            "out of memory",
            "network path was not found",
            "being used by another process",
            "no space left on device",
        ]
        .iter()
        .any(|e| message.contains(e))
}
#[test]
fn scan_does_not_blame_media_for_tool_failures() {
    assert!(inspection_interrupted(-1073741819, ""));
    assert!(inspection_interrupted(1, "Access is denied"));
    assert!(inspection_interrupted(1, ""));
    assert!(!inspection_interrupted(
        -1094995529,
        "delta bit allocation strategy reserved"
    ));
    assert!(!inspection_interrupted(
        1,
        "Invalid data found when processing input"
    ));
    assert!(!inspection_interrupted(0, ""));
}
fn inspect_for_scan(
    path: &Path,
    cancelled: &AtomicBool,
) -> std::result::Result<(Value, String), InspectionFailure> {
    let mut cmd = command("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-show_format",
        "-show_streams",
        "-of",
        "json",
    ])
    .arg(path);
    let result =
        run_tool(cmd, cancelled, None, None, true).map_err(InspectionFailure::Inconclusive)?;
    if result.stdout_truncated {
        return Err(InspectionFailure::Inconclusive(
            "Metadata exceeded the bounded inspection limit.".into(),
        ));
    }
    if inspection_interrupted(result.code, &result.diagnostics) {
        return Err(InspectionFailure::Inconclusive(format!(
            "The metadata tool could not complete its check (exit {}). {}",
            result.code, result.diagnostics
        )));
    }
    if result.code != 0 {
        return Err(InspectionFailure::Media(format!(
            "Metadata could not be read (exit {}): {}",
            result.code, result.diagnostics
        )));
    }
    let parsed: Value = serde_json::from_slice(&result.stdout)
        .map_err(|e| InspectionFailure::Inconclusive(error("Read media metadata", e)))?;
    if !has_video(&parsed) {
        return Err(InspectionFailure::Media(
            "No playable video stream was found. The file may be incomplete or unsupported.".into(),
        ));
    }
    Ok((parsed, result.diagnostics))
}
fn decode(path: &Path, cancelled: &AtomicBool, p: &Progress<'_>) -> Result<Capture> {
    decode_with_frames(path, cancelled, p, None)
}
fn decode_with_frames(
    path: &Path,
    cancelled: &AtomicBool,
    p: &Progress<'_>,
    format: Option<&frames::PictureFormat>,
) -> Result<Capture> {
    let mut cmd = command("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-v",
        if format.is_some() {
            "level+info"
        } else {
            "error"
        },
        "-xerror",
        "-protocol_whitelist",
        "file,pipe",
        "-err_detect",
        "explode",
    ]);
    if format.is_some() {
        cmd.arg("-noautorotate");
    }
    cmd.arg("-i").arg(path).args([
        "-map",
        "0:v?",
        "-map",
        "0:a?",
        "-sn",
        "-dn",
        "-abort_on",
        "empty_output+empty_output_stream",
    ]);
    if format.is_some() {
        cmd.args([
            "-vf",
            "settb=AVTB,showinfo@mf_repair=checksum=0",
            "-fps_mode:v",
            "passthrough",
        ]);
    }
    // The null output checks decoding only. Disable metadata copying so a
    // stale container tag cannot be mistaken for a decode failure.
    cmd.args([
        "-map_metadata",
        "-1",
        "-map_metadata:s",
        "-1",
        "-progress",
        "pipe:1",
        "-f",
        "null",
        "NUL",
    ]);
    run_tool_with_timeline(
        cmd,
        cancelled,
        Some(p),
        None,
        false,
        format.map_or(0.0, |format| 1.0 / format.fps),
        format.is_some(),
    )
}
fn decode_problem(decoded: &Capture, diagnostics: &str, expected: f64) -> Option<String> {
    let mut reasons = Vec::new();
    if decoded.code != 0 {
        reasons.push(format!(
            "The decoder stopped with exit code {}.",
            decoded.code
        ));
    }
    if decoded.frames == 0 {
        reasons.push("No video frames were decoded.".into());
    }
    if expected > 0.0 && decoded.seconds + duration_tolerance(expected) < expected {
        reasons.push(format!("Decoding ended at {:.3} seconds. Expected {expected:.3} seconds of picture and sound. The remaining time could not be verified.",decoded.seconds));
    }
    if !diagnostics.is_empty() {
        reasons.push(format!("Metadata check: {diagnostics}"));
    }
    if !decoded.diagnostics.is_empty() {
        reasons.push(format!("Decoder report: {}", decoded.diagnostics));
    }
    (!reasons.is_empty()).then(|| reasons.join(" "))
}
fn coverage(expected: f64, decoded: f64, failed: bool) -> Vec<CoverageSpan> {
    let end = expected.max(decoded).max(0.0);
    if !end.is_finite() || end <= 0.0 {
        return Vec::new();
    }
    let checked = decoded.max(0.0).min(end);
    let boundary = if failed { 0.0 } else { checked };
    let mut spans = Vec::new();
    if boundary > 0.0 {
        spans.push(CoverageSpan {
            start_seconds: 0.0,
            end_seconds: boundary,
            kind: CoverageKind::NoErrorsDetected,
            approximate: false,
        });
    }
    let untested_start = if failed {
        // out_time is mux progress, not the timestamp of a failing packet in
        // each input stream. Do not invent an exact error point or mark the
        // earlier prefix green when its error location is unknown.
        let error_end = checked.max(1.0).min(end);
        spans.push(CoverageSpan {
            start_seconds: boundary,
            end_seconds: error_end,
            kind: CoverageKind::Error,
            approximate: true,
        });
        error_end
    } else {
        checked
    };
    if untested_start < end {
        spans.push(CoverageSpan {
            start_seconds: untested_start,
            end_seconds: end,
            kind: CoverageKind::Untested,
            approximate: false,
        });
    }
    spans
}
fn text_line(value: impl AsRef<str>) -> String {
    value.as_ref().replace('\0', "�").replace('\r', "")
}
fn report_path_is_safe(report: &HealthReport) -> Result<()> {
    ordinary_path(&report.report_path)?;
    if report.report_path.file_name() != Some(OsStr::new("Video integrity report.txt"))
        || !report
            .report_path
            .components()
            .any(|part| part.as_os_str() == "health-runs")
    {
        return Err("Integrity reports must remain inside their local health-runs folder.".into());
    }
    Ok(())
}
fn format_report_row(row: &HealthRow, index: usize, excluded_paths: &[String]) -> String {
    let mut text = format!(
        "{}. {}\r\nStatus: {}\r\nOriginal: retained unchanged\r\nOriginal bytes: {}\r\nOriginal reported duration: {:.3} seconds\r\nOriginal stream count: {}\r\n",
        index + 1,
        text_line(row.path.to_string_lossy()),
        text_line(&row.status),
        row.size_bytes,
        row.duration_seconds,
        row.stream_count
    );
    let normalised = row.path.to_string_lossy().replace('/', "\\");
    if let Some(status) = &row.pending_record_status {
        text.push_str(&format!(
            "Validated recovery status: {}\r\n",
            text_line(status)
        ));
    }
    if let Some(pair) = &row.pending_record_pair
        && let Ok(encoded) = serde_json::to_string(pair)
    {
        text.push_str(&format!("Pending verified pair: {encoded}\r\n"));
    }
    let avoided = excluded_paths
        .iter()
        .any(|p| p.replace('/', "\\").eq_ignore_ascii_case(&normalised));
    text.push_str(if avoided {"Compression decision: avoid this original\r\n"} else {"Compression decision: not excluded by this report (other compression checks still apply)\r\n"});
    text.push_str(&format_attempt("Container Repair", &row.container_repair));
    text.push_str(&format_attempt("Salvage", &row.salvage));
    if let Some(output) = &row.output_path {
        text.push_str(&format!("Last recorded validated output: {}\r\nValidated output reported duration: {:.3} seconds\r\nValidated output stream count: {}\r\n",text_line(output.to_string_lossy()),row.output_duration_seconds,row.output_stream_count));
    }
    if let Some(receipt) = row.compressed_recovery() {
        text.push_str(&format!(
            "Validated compressed copy: {}\r\nCompressed copy bytes: {}\r\n",
            text_line(receipt.pair.output_path.to_string_lossy()),
            receipt.pair.output_length
        ));
    }
    if let Some(note) = &row.recovery_compression_note {
        text.push_str(&format!(
            "Compression of recovered copy: {}\r\n",
            text_line(note)
        ));
    }
    text.push_str(&format!(
        "Measured decode coverage: {:.3} seconds\r\n",
        row.decoded_seconds
    ));
    for span in &row.coverage {
        text.push_str(&format!(
            "Decode coverage {:.3} to {:.3} seconds: {:?}{}\r\n",
            span.start_seconds,
            span.end_seconds,
            span.kind,
            if span.approximate {
                " (approximate location)"
            } else {
                ""
            }
        ));
    }
    for span in &row.concealed_ranges {
        text.push_str(&format!("Concealed internal timestamp gap: {:.3} to {:.3} seconds (synthetic picture or silence, original content not recovered)\r\n",span.start_seconds,span.end_seconds));
    }
    if row.short_gap_candidates > 0 {
        text.push_str(&format!(
            "Short picture gaps detected: {}\r\n",
            row.short_gap_candidates
        ));
    }
    if let Some(repair) = &row.frame_repair {
        for gap in &repair.gaps {
            text.push_str(&format!("AI-generated picture: {:.3} to {:.3} seconds, {} synthetic frame(s), RIFE v4.6\r\n",gap.start_seconds,gap.end_seconds,gap.frames));
        }
    }
    if let Some(note) = &row.frame_repair_note {
        text.push_str(&format!("Short video gap repair: {}\r\n", text_line(note)));
    }
    text.push_str(&format!(
        "Details: {}\r\n\r\n",
        text_line(&row.details).replace('\n', "\r\n")
    ));
    text
}
fn format_attempt(label: &str, record: &AttemptRecord) -> String {
    let mut text = format!("{label} attempt: {}\r\n", record.state.label());
    if record.state == AttemptState::Unknown {
        text.push_str(
            "Attempt history was not recorded; this does not prove that no attempt ran.\r\n",
        );
    }
    if let Some(started) = record.started_unix_seconds {
        text.push_str(&format!(
            "{label} started: {started} seconds since the Unix epoch (UTC)\r\n"
        ));
    }
    if let Some(finished) = record.finished_unix_seconds {
        text.push_str(&format!(
            "{label} finished: {finished} seconds since the Unix epoch (UTC)\r\n"
        ));
    }
    if !record.details.is_empty() {
        text.push_str(&format!(
            "{label} summary: {}\r\n",
            text_line(&record.details).replace('\n', "\r\n")
        ));
    }
    if let Some(output) = &record.validated_output_path {
        text.push_str(&format!(
            "{label} validated output{}: {}\r\n",
            if record.state == AttemptState::Succeeded {
                ""
            } else {
                " retained from an earlier success"
            },
            text_line(output.to_string_lossy())
        ));
    }
    if let Some(output) = &record.unverified_output_path {
        text.push_str(&format!("{label} unverified attempted destination retained: {}\r\nThis file has not passed all checks and is not approved for use; ownership is unproven.\r\n",text_line(output.to_string_lossy())));
    }
    text
}
fn append_latest_row(report: &HealthReport, excluded_paths: &[String]) -> Result<()> {
    report_path_is_safe(report)?;
    if let Some(row) = report.rows.last() {
        let mut writer = OpenOptions::new()
            .append(true)
            .open(&report.report_path)
            .map_err(|e| error("Open incremental integrity report", e))?;
        writer
            .write_all(format_report_row(row, report.rows.len() - 1, excluded_paths).as_bytes())
            .and_then(|_| writer.sync_all())
            .map_err(|e| error("Append integrity result", e))?;
    }
    Ok(())
}
pub fn save_report(report: &HealthReport, excluded_paths: &[String]) -> Result<()> {
    report_path_is_safe(report)?;
    let mut text = format!(
        "Language: en-GB\r\nEncBy : video integrity and repair report\r\nOperation: {}\r\nCompleted: {}\r\nStopped: {}\r\nCreated/updated: {} seconds since the Unix epoch (UTC)\r\n\r\n",
        report.operation,
        report.completed,
        report.stopped,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    );
    if let Some(warning) = &report.recovery_warning {
        text.push_str(&format!(
            "Saved recovery records: {}\r\n\r\n",
            text_line(warning)
        ));
    }
    text.push_str("Completed: false means the report is partial, still running or interrupted; it must not be treated as a completed scan or repair run.\r\n");
    text.push_str("Container repair and salvage histories are independent. Failed describes only the named operation, not every recovery option. Not Attempted means that this recorded operation has not started; Unknown means no reliable attempt history was recorded. A previous validated output remains recorded if a later attempt fails.\r\n");
    text.push_str("Scope: metadata plus software decoding of readable video and audio streams. A failed or stopped decode leaves the remaining timeline untested, not proven missing. Coverage is a media timeline, not physical disk sectors. Error locations are approximate.\r\nA clean decode does not verify torrent completeness, authenticity or the presence of every expected scene.\r\nOnly the torrent client can verify expected torrent pieces against its metadata. Force a recheck and download missing pieces where possible. Matching the expected byte size does not verify the bytes or their hashes.\r\nRepair and salvage create separate local Matroska copies, never change an original and cannot recreate missing bytes. A playable salvage can omit damaged or missing sections. Concealment uses synthetic picture or silence only for bounded internal gaps; it never pads an unverified tail.\r\nAll streams are requested; incompatible tracks cause the operation to fail rather than being silently discarded.\r\n\r\n");
    for (index, row) in report.rows.iter().enumerate() {
        text.push_str(&format_report_row(row, index, excluded_paths));
    }
    // An interrupted publication must not reserve the next attempt's name.
    // Only the temporary file created by this call is eligible for cleanup.
    static REPORT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let id = REPORT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = report.report_path.with_file_name(format!(
        "Video integrity report-{}-{stamp}-{id}.txt.new",
        std::process::id()
    ));
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| error("Prepare integrity report", e))?;
    let mut temporary = Temporary::owned(path, &writer)?;
    writer
        .write_all(text.as_bytes())
        .and_then(|_| writer.sync_all())
        .map_err(|e| error("Save integrity report", e))?;
    temporary.refresh(&writer)?;
    drop(writer);
    let publication_pin = OpenOptions::new()
        .read(true)
        .share_mode(1 | 4)
        .open(&temporary.path)
        .map_err(|e| error("Hold completed integrity report", e))?;
    temporary.refresh(&publication_pin)?;
    if unsafe {
        MoveFileExW(
            wide(temporary.path.as_os_str()).as_ptr(),
            wide(report.report_path.as_os_str()).as_ptr(),
            0x1 | 0x8,
        )
    } == 0
    {
        return Err(error(
            "Publish integrity report",
            std::io::Error::last_os_error(),
        ));
    }
    temporary.disarm();
    Ok(())
}
fn report(folder: &Path, operation: &str) -> HealthReport {
    HealthReport {
        language: "en-GB".into(),
        operation: operation.into(),
        report_path: folder.join("Video integrity report.txt"),
        ..Default::default()
    }
}
fn scan_one(
    mut row: HealthRow,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    index: usize,
    count: usize,
    batch: Option<BatchEstimate>,
) -> HealthRow {
    let result = (|| -> Result<()> {
        check_cancel(cancelled)?;
        let (guard, before) = source_guard(&row.path)?;
        row.size_bytes = before.len();
        let (metadata, probe_diagnostics) = match inspect_for_scan(&row.path, cancelled) {
            Ok(value) => value,
            Err(InspectionFailure::Media(e)) => {
                row.status = DAMAGED.into();
                return Err(e);
            }
            Err(InspectionFailure::Inconclusive(e)) => {
                row.status = UNCHECKED.into();
                return Err(format!(
                    "Inspection incomplete. Retry the integrity scan. {e}"
                ));
            }
        };
        let timing = decode_timing(&metadata);
        row.duration_seconds = timing.expected;
        row.stream_count = stream_count(&metadata);
        let p = Progress {
            tx,
            operation: "Checking video integrity",
            path: &row.path,
            index,
            count,
            expected: row.duration_seconds,
            batch,
            operation_only: false,
        };
        let format = frames::PictureFormat::inspect(&metadata);
        let decoded = decode_with_frames(&row.path, cancelled, &p, format.as_ref())?;
        unchanged(&guard, &before)?;
        if inspection_interrupted(decoded.code, &decoded.diagnostics) {
            row.status = UNCHECKED.into();
            return Err(format!(
                "Decoder check interrupted (exit {}). Check file access and retry. {}",
                decoded.code, decoded.diagnostics
            ));
        }
        row.decoded_seconds = decoded.seconds;
        row.short_gap_candidates = frames::candidate_count(&decoded);
        let partial = matches!(
            row.path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .as_deref(),
            Some("part" | "!qb" | "partial" | "crdownload" | "tmp")
        );
        let problem = decode_problem(&decoded, &probe_diagnostics, timing.expected);
        row.coverage = coverage(
            row.duration_seconds,
            decoded.seconds,
            decoded.code != 0 || !decoded.diagnostics.is_empty(),
        );
        if partial || problem.is_some() {
            row.status = DAMAGED.into();
            row.details = problem.unwrap_or_default();
            if partial {
                row.details.push_str(" The filename has a partial-download suffix. It remains incomplete/suspect even when its readable streams decode cleanly.");
            }
        } else {
            row.status = CLEAN.into();
            row.details="All readable video and audio streams decoded without reported errors. Torrent pieces and missing scenes are not verified. The original was held read-only throughout this check.".into();
        }
        row.details.push_str(timing.note());
        Ok(())
    })();
    if let Err(e) = result {
        if stopped(cancelled) {
            row.status = STOPPED.into();
        } else if row.status.is_empty() {
            row.status = UNCHECKED.into();
        }
        row.details = e;
        if row.coverage.is_empty() {
            row.coverage = coverage(row.duration_seconds, 0.0, false);
        }
    }
    row
}

/// A full decode is deliberately separate from the quick directory inventory.
/// Its only output is a local report; source media is held read-only.
const FULL_SCAN_OPERATION: &str = "Full video integrity scan";
const DISCOVERY_FAILURE_OPERATION: &str = "Video discovery did not complete";
const REPAIR_OPERATION: &str = "Separate local video repair copies";
const SALVAGE_OPERATION: &str = "Separate salvage repair copies";
const CONCEAL_OPERATION: &str = "Separate salvage repair copies with bounded concealment";
pub(crate) const AUTOMATIC_RECOVERY_OPERATION: &str = "Automatic video recovery";
pub const RECHECK_OPERATION: &str = "Rechecked unavailable originals";
pub const LOCATED_SCAN_OPERATION: &str = "Located source scan";

pub fn scan(
    settings: &Settings,
    items: Vec<MediaItem>,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthReport> {
    scan_for(settings, items, FULL_SCAN_OPERATION, tx, cancelled)
}

pub fn scan_for(
    settings: &Settings,
    items: Vec<MediaItem>,
    operation: &str,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthReport> {
    let folder = run_folder(settings)?;
    let mut report = report(&folder, operation);
    save_report(&report, &settings.excluded_paths)?;
    let count = items.len();
    let mut completed_seconds = 0.0;
    let known_duration = items
        .iter()
        .all(|item| item.duration_seconds > 0.0 && item.duration_seconds.is_finite());
    let total_seconds = items.iter().map(|item| item.duration_seconds).sum::<f64>();
    for (index, item) in items.into_iter().enumerate() {
        let planned_duration = item.duration_seconds;
        let row = HealthRow {
            path: item.path,
            size_bytes: item.size_bytes,
            duration_seconds: item.duration_seconds,
            container_repair: AttemptRecord::not_attempted(),
            salvage: AttemptRecord::not_attempted(),
            recovery_work: Some(PathBuf::from(settings.work.trim())),
            ..Default::default()
        };
        if stopped(cancelled) {
            report.stopped = true;
            report.rows.push(HealthRow {
                status: STOPPED.into(),
                details: "Not checked because the operation was stopped.".into(),
                ..row
            });
            continue;
        }
        let _ = tx.send(Event::State(format!(
            "Checking full video integrity: {} of {count}",
            index + 1
        )));
        let batch = (known_duration && total_seconds > 0.0).then_some(BatchEstimate {
            completed_seconds,
            total_seconds,
        });
        report
            .rows
            .push(scan_one(row, tx, cancelled, index, count, batch));
        completed_seconds += planned_duration;
        report.stopped |= stopped(cancelled);
        append_latest_row(&report, &settings.excluded_paths)?;
    }
    report.stopped |= stopped(cancelled);
    report.completed = !report.stopped;
    save_report(&report, &settings.excluded_paths)?;
    let _ = tx.send(Event::Log(format!(
        "Integrity report: {}",
        report.report_path.display()
    )));
    Ok(report)
}

/// Records an interrupted/failed discovery before any per-video decode began.
/// The directory row is informational; repair still refuses non-file sources.
pub fn discovery_failure(
    settings: &Settings,
    message: &str,
    was_stopped: bool,
) -> Result<HealthReport> {
    let folder = run_folder(settings)?;
    let mut report = report(&folder, DISCOVERY_FAILURE_OPERATION);
    report.stopped = was_stopped;
    report.rows.push(HealthRow{path:PathBuf::from(settings.source.trim()),status:if was_stopped {STOPPED} else {UNCHECKED}.into(),
        details:format!("Directory discovery did not complete: {message}\nNo full video integrity result is available. Originals were not changed."),container_repair:AttemptRecord::not_attempted(),salvage:AttemptRecord::not_attempted(),..Default::default()});
    save_report(&report, &settings.excluded_paths)?;
    Ok(report)
}

fn pin_health_directories(path: &Path, create_missing: bool) -> Result<Vec<File>> {
    ordinary_path(path)?;
    if path.file_name().is_none() {
        return Err("Integrity cleanup requires a folder below a drive root.".into());
    }
    let mut ancestors = path.ancestors().collect::<Vec<_>>();
    ancestors.reverse();
    let mut pins = Vec::new();
    for ancestor in ancestors {
        let open = || {
            OpenOptions::new()
                .access_mode(1)
                .share_mode(3)
                .custom_flags(0x0200_0000 | 0x0020_0000)
                .open(ancestor)
        };
        let file = match open() {
            Ok(file) => file,
            Err(e) if create_missing && e.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(ancestor) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(error("Create integrity archive folder", e)),
                }
                open().map_err(|e| error("Protect integrity archive folder", e))?
            }
            Err(e) => return Err(error("Protect integrity cleanup folder", e)),
        };
        let metadata = file
            .metadata()
            .map_err(|e| error("Inspect protected integrity folder", e))?;
        if !metadata.is_dir() || metadata.file_attributes() & REPARSE != 0 {
            return Err("Integrity cleanup cannot follow links or junctions.".into());
        }
        pins.push(file);
    }
    Ok(pins)
}
fn cleanup_directory(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .access_mode(0x0001_0000)
        .share_mode(3)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(path)
        .map_err(|e| error("Protect integrity run for cleanup", e))?;
    let metadata = file
        .metadata()
        .map_err(|e| error("Inspect integrity cleanup directory", e))?;
    if !metadata.is_dir() || metadata.file_attributes() & REPARSE != 0 {
        return Err("The integrity cleanup item is not an ordinary directory.".into());
    }
    Ok(file)
}
fn delete_exact_handle(file: &File) -> Result<()> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            file: isize,
            class: u32,
            information: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    let delete = 1u8;
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            4,
            (&delete as *const u8).cast(),
            1,
        )
    } == 0
    {
        return Err(error(
            "Remove verified integrity run artifact",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}
fn health_entries(folder: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(folder)
        .map_err(|e| error("Read integrity run contents", e))?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .map_err(|e| error("Read integrity run entry", e))
        })
        .collect()
}
fn recognised_health_run(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(time, pid)| {
            !time.is_empty()
                && time.len() <= 40
                && !pid.is_empty()
                && pid.len() <= 10
                && time.bytes().all(|c| c.is_ascii_digit())
                && pid.bytes().all(|c| c.is_ascii_digit())
        })
}
fn terminal_health_header(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text.lines();
    if lines.next() != Some("Language: en-GB")
        || !matches!(
            lines.next(),
            Some(
                "EncBy : video integrity and repair report"
                    | "Media Foundry : video integrity and repair report"
                    | "Video Compression : video integrity and repair report"
            )
        )
    {
        return false;
    }
    if !matches!(
        lines
            .next()
            .and_then(|line| line.strip_prefix("Operation: ")),
        Some(
            FULL_SCAN_OPERATION
                | DISCOVERY_FAILURE_OPERATION
                | REPAIR_OPERATION
                | SALVAGE_OPERATION
                | CONCEAL_OPERATION
                | RECHECK_OPERATION
                | LOCATED_SCAN_OPERATION
                | AUTOMATIC_RECOVERY_OPERATION
                | frames::OPERATION
        )
    ) {
        return false;
    }
    let completed = lines.next();
    let stopped = lines.next();
    if !matches!(completed, Some("Completed: true" | "Completed: false"))
        || !matches!(stopped, Some("Stopped: true" | "Stopped: false"))
    {
        return false;
    }
    if completed != Some("Completed: true") && stopped != Some("Stopped: true") {
        return false;
    }
    let Some(created) = lines
        .next()
        .and_then(|line| line.strip_prefix("Created/updated: "))
        .and_then(|line| line.strip_suffix(" seconds since the Unix epoch (UTC)"))
    else {
        return false;
    };
    !created.is_empty() && created.bytes().all(|c| c.is_ascii_digit()) && lines.next() == Some("")
}
fn archive_health_report(
    input: &File,
    bytes: &[u8],
    target: &Path,
    cancelled: &AtomicBool,
) -> Result<File> {
    check_cancel(cancelled)?;
    ordinary_path(target)?;
    // Existing archives are immutable. A collision is accepted only when the
    // entire already-saved report agrees with the protected source bytes.
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(1)
        .open(target)
    {
        Ok(mut writer) => {
            let mut owned = Temporary::owned(target.into(), &writer)?;
            writer
                .write_all(bytes)
                .and_then(|_| writer.sync_all())
                .map_err(|e| error("Archive integrity report", e))?;
            owned.refresh(&writer)?;
            drop(writer);
            let readback = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .custom_flags(0x0020_0000)
                .open(target)
                .map_err(|e| error("Protect archived integrity report", e))?;
            owned.refresh(&readback)?;
            owned.disarm();
            drop(readback);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(error("Create archived integrity report", e)),
    }
    let mut archived = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(0x0020_0000)
        .open(target)
        .map_err(|e| error("Verify archived integrity report", e))?;
    let metadata = archived
        .metadata()
        .map_err(|e| error("Read archived report metadata", e))?;
    if !metadata.is_file()
        || metadata.file_attributes() & REPARSE != 0
        || metadata.len() != bytes.len() as u64
    {
        return Err(
            "The integrity archive differs from the completed report; the run was retained.".into(),
        );
    }
    let mut block = [0u8; 65536];
    let mut position = 0;
    while position < bytes.len() {
        check_cancel(cancelled)?;
        let count = block.len().min(bytes.len() - position);
        archived
            .read_exact(&mut block[..count])
            .map_err(|e| error("Read back archived integrity report", e))?;
        if block[..count] != bytes[position..position + count] {
            return Err(
                "The integrity archive failed byte-for-byte verification; the run was retained."
                    .into(),
            );
        }
        position += count;
    }
    // Reading the held source once more is unnecessary: its open handle denies
    // both writes and deletion throughout archive publication and verification.
    if input
        .metadata()
        .map_err(|e| error("Recheck original integrity report", e))?
        .len()
        != bytes.len() as u64
    {
        return Err("The integrity report changed; cleanup was refused.".into());
    }
    Ok(archived)
}
fn clean_health_run(
    folder: &Path,
    archive_root: &Path,
    cancelled: &AtomicBool,
) -> Result<(u64, u64)> {
    check_cancel(cancelled)?;
    let directory = cleanup_directory(folder)?;
    let entries = health_entries(folder)?;
    if entries.is_empty() {
        delete_exact_handle(&directory)?;
        return Ok((0, 0));
    }
    let report = folder.join("Video integrity report.txt");
    if entries.len() != 1 || entries[0] != report {
        return Err("Recovery media, active work or unrecognised contents were retained; only completed report-only runs can be cleared.".into());
    }
    let mut source = OpenOptions::new()
        .access_mode(0x8001_0000)
        .share_mode(1)
        .custom_flags(0x0020_0000)
        .open(&report)
        .map_err(|e| error("Protect completed integrity report", e))?;
    let receipt = TemporaryIdentity::read(&source)?;
    if receipt.bytes > 64 * 1024 * 1024 {
        return Err(
            "The integrity report exceeds the bounded cleanup size; the run was retained.".into(),
        );
    }
    let mut bytes = Vec::new();
    source
        .read_to_end(&mut bytes)
        .map_err(|e| error("Read completed integrity report", e))?;
    if !terminal_health_header(&bytes) {
        return Err(
            "The integrity report is incomplete or unrecognised; the run was retained.".into(),
        );
    }
    let target_folder = archive_root.join(
        folder
            .file_name()
            .ok_or("The integrity run has no directory name")?,
    );
    let _archive_pins = pin_health_directories(&target_folder, true)?;
    let _archive = archive_health_report(
        &source,
        &bytes,
        &target_folder.join("Video integrity report.txt"),
        cancelled,
    )?;
    check_cancel(cancelled)?;
    if TemporaryIdentity::read(&source)? != receipt {
        return Err("The integrity report identity changed; the run was retained.".into());
    }
    delete_exact_handle(&source)?;
    drop(source);
    // The handle applies to this exact directory. Windows refuses deletion if
    // another process added anything after the earlier contents check.
    let _ = delete_exact_handle(&directory);
    Ok((1, receipt.bytes))
}

/// Exit-only retirement of terminal report-only integrity runs. Recovery media,
/// partial work and unknown contents are never moved or removed. The UI must
/// no longer be using report paths when this helper is called.
pub fn cleanup_finished_runs(
    work: &Path,
    cancelled: &AtomicBool,
) -> Result<crate::workspace_cleanup::CleanupReport> {
    check_cancel(cancelled)?;
    ordinary_path(work)?;
    if !work.exists() || !work.join("health-runs").exists() {
        return Ok(crate::workspace_cleanup::CleanupReport::default());
    }
    cleanup_finished_runs_to(
        work,
        &crate::backend::reports_folder()?.join("integrity"),
        cancelled,
    )
}
fn cleanup_finished_runs_to(
    work: &Path,
    archive: &Path,
    cancelled: &AtomicBool,
) -> Result<crate::workspace_cleanup::CleanupReport> {
    check_cancel(cancelled)?;
    ordinary_path(work)?;
    let mut result = crate::workspace_cleanup::CleanupReport::default();
    if !work.exists() {
        return Ok(result);
    }
    let _work_pins = pin_health_directories(work, false)?;
    let parent = work.join("health-runs");
    if !parent.exists() {
        return Ok(result);
    }
    if unsafe { GetDriveTypeW(wide(root(work).as_os_str()).as_ptr()) } != 3 {
        return Err("Integrity cleanup requires local fixed storage.".into());
    }
    let parent_pins = pin_health_directories(&parent, false)?;
    ordinary_path(archive)?;
    if unsafe { GetDriveTypeW(wide(root(archive).as_os_str()).as_ptr()) } != 3 {
        return Err("Integrity report history requires local fixed storage.".into());
    }
    let archive_key = archive
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let parent_key = parent
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    if archive_key == parent_key
        || archive_key.starts_with(&(parent_key.clone() + "\\"))
        || parent_key.starts_with(&(archive_key + "\\"))
    {
        return Err(
            "Integrity report history must remain outside temporary integrity runs.".into(),
        );
    }
    for folder in health_entries(&parent)? {
        check_cancel(cancelled)?;
        let attempt = if recognised_health_run(&folder) {
            clean_health_run(&folder, archive, cancelled)
        } else {
            Err("Unrecognised integrity directory was retained.".into())
        };
        match attempt {
            Ok((removed, bytes)) => {
                result.removed_files += removed;
                result.freed_bytes = result.freed_bytes.saturating_add(bytes);
            }
            Err(reason) => result
                .retained
                .push(format!("{}: {reason}", folder.display())),
        }
    }
    drop(parent_pins);
    if health_entries(&parent).is_ok_and(|entries| entries.is_empty())
        && let Ok(directory) = cleanup_directory(&parent)
    {
        let _ = delete_exact_handle(&directory);
    }
    Ok(result)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TemporaryIdentity {
    file_id: [u32; 3],
    created: [u32; 2],
    bytes: u64,
    modified: u64,
}
impl TemporaryIdentity {
    fn read(file: &File) -> Result<Self> {
        #[repr(C)]
        #[derive(Default)]
        struct Information {
            attributes: u32,
            created: [u32; 2],
            access: [u32; 2],
            write: [u32; 2],
            volume: u32,
            size_high: u32,
            size_low: u32,
            links: u32,
            index_high: u32,
            index_low: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetFileInformationByHandle(file: isize, information: *mut std::ffi::c_void) -> i32;
        }
        let metadata = file
            .metadata()
            .map_err(|e| error("Read temporary identity", e))?;
        if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
            return Err("The temporary item is not an ordinary file.".into());
        }
        let mut info = Information::default();
        if unsafe {
            GetFileInformationByHandle(
                file.as_raw_handle() as isize,
                (&mut info as *mut Information).cast(),
            )
        } == 0
            || (info.index_high == 0 && info.index_low == 0)
        {
            return Err(
                "A stable temporary-file identity is unavailable; automatic deletion was refused."
                    .into(),
            );
        }
        Ok(Self {
            file_id: [info.volume, info.index_high, info.index_low],
            created: info.created,
            bytes: metadata.len(),
            modified: metadata.last_write_time(),
        })
    }
}
struct Temporary {
    path: PathBuf,
    identity: Option<TemporaryIdentity>,
}
impl Temporary {
    /// Only create_new-owned handles are eligible. FFmpeg-created paths have no
    /// equivalent receipt and must never use this automatic deletion guard.
    fn owned(path: PathBuf, file: &File) -> Result<Self> {
        Ok(Self {
            path,
            identity: Some(TemporaryIdentity::read(file)?),
        })
    }
    fn refresh(&mut self, file: &File) -> Result<()> {
        let identity = TemporaryIdentity::read(file)?;
        if self
            .identity
            .as_ref()
            .is_some_and(|old| old.file_id != identity.file_id || old.created != identity.created)
        {
            return Err("The temporary identity changed; automatic deletion was refused.".into());
        }
        self.identity = Some(identity);
        Ok(())
    }
    fn disarm(&mut self) {
        self.identity = None;
    }
    fn remove_owned(&self) -> Result<()> {
        let Some(expected) = &self.identity else {
            return Ok(());
        };
        ordinary_path(&self.path)?;
        // Deny concurrent writes and deletion while comparing the receipt and
        // mark this exact object for deletion, never a newly resolved pathname.
        let file = OpenOptions::new()
            .access_mode(0x8001_0000)
            .share_mode(1)
            .custom_flags(0x0020_0000)
            .open(&self.path)
            .map_err(|e| error("Lock owned temporary for cleanup", e))?;
        if TemporaryIdentity::read(&file)? != *expected {
            return Err("The temporary changed and was retained for review.".into());
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                file: isize,
                class: u32,
                information: *const std::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        let delete = 1u8;
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as isize,
                4,
                (&delete as *const u8).cast(),
                1,
            )
        } == 0
        {
            return Err(error(
                "Remove owned temporary",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = self.remove_owned();
    }
}
fn snapshot(
    guard: &mut File,
    path: &Path,
    bytes: u64,
    cancelled: &AtomicBool,
    reserve: u64,
    p: Option<&Progress<'_>>,
) -> Result<(Temporary, File)> {
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| error("Create local repair snapshot", e))?;
    let mut cleanup = Temporary::owned(path.into(), &writer)?;
    guard
        .seek(SeekFrom::Start(0))
        .map_err(|e| error("Read source snapshot", e))?;
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut copied = 0u64;
    let mut checked_bytes = 0u64;
    let mut last_emit = Instant::now();
    let started = Instant::now();
    let mut file_estimator = crate::eta::Estimator::default();
    let mut batch_estimator = crate::eta::Estimator::default();
    loop {
        check_cancel(cancelled)?;
        if copied.saturating_sub(checked_bytes) >= 16 * 1024 * 1024 {
            require_space(
                path.parent().ok_or("Snapshot has no parent")?,
                reserve.saturating_add(16 * 1024 * 1024),
            )?;
            checked_bytes = copied;
        }
        if last_emit.elapsed() >= Duration::from_millis(250) {
            if let Some(p) = p {
                progress(
                    p,
                    copied as f64,
                    started.elapsed().as_secs_f64(),
                    &mut file_estimator,
                    &mut batch_estimator,
                );
            }
            last_emit = Instant::now();
        }
        let read = guard
            .read(&mut buffer)
            .map_err(|e| error("Read source snapshot", e))?;
        if read == 0 {
            break;
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|e| error("Write local repair snapshot", e))?;
        copied = copied.saturating_add(read as u64);
    }
    if copied != bytes {
        return Err(
            "The source size changed while taking a snapshot; repair was abandoned.".into(),
        );
    }
    writer
        .sync_all()
        .map_err(|e| error("Flush local snapshot", e))?;
    cleanup.refresh(&writer)?;
    drop(writer);
    let (mut readback, _) = source_guard(path)?;
    cleanup.refresh(&readback)?;
    guard
        .seek(SeekFrom::Start(0))
        .map_err(|e| error("Re-read source for verification", e))?;
    let mut second = vec![0u8; 1024 * 1024];
    let mut verified = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now();
    let mut file_estimator = crate::eta::Estimator::default();
    let mut batch_estimator = crate::eta::Estimator::default();
    loop {
        check_cancel(cancelled)?;
        let first = guard
            .read(&mut buffer)
            .map_err(|e| error("Verify source bytes", e))?;
        if first == 0 {
            let mut extra = [0u8; 1];
            if readback
                .read(&mut extra)
                .map_err(|e| error("Verify snapshot length", e))?
                != 0
            {
                return Err("The local snapshot is longer than its source.".into());
            }
            break;
        }
        readback
            .read_exact(&mut second[..first])
            .map_err(|e| error("Verify snapshot bytes", e))?;
        if buffer[..first] != second[..first] {
            return Err("The local snapshot failed byte-for-byte readback verification.".into());
        }
        verified += first as u64;
        if last_emit.elapsed() >= Duration::from_millis(250) {
            if let Some(p) = p {
                let verification = Progress {
                    operation: "Verifying local repair snapshot",
                    ..*p
                };
                progress(
                    &verification,
                    verified as f64,
                    started.elapsed().as_secs_f64(),
                    &mut file_estimator,
                    &mut batch_estimator,
                );
            }
            last_emit = Instant::now();
        }
    }
    Ok((cleanup, readback))
}
const RECOVERY_RECORD_LIMIT: u64 = 1024 * 1024;

fn recovery_record_path(output: &Path) -> PathBuf {
    output.with_extension("recovery-en-GB.json")
}

fn save_recovery_record(row: &HealthRow) -> Result<()> {
    let pair = row
        .recovery_pair
        .as_ref()
        .ok_or("This result has no validated recovery pair.")?;
    let bytes = serde_json::to_vec(&json!({"Language":"en-GB","Version":1,"Row":row}))
        .map_err(|e| error("Format recovery record", e))?;
    crate::preferences::save_document_bytes(
        &recovery_record_path(&pair.output_path),
        &bytes,
        RECOVERY_RECORD_LIMIT,
        |_| Ok(()),
    )
}

fn record_new_recovery(row: &mut HealthRow, tx: &Sender<Event>) {
    if let Err(error) = save_recovery_record(row) {
        row.pending_record_pair = row.recovery_pair.take();
        row.pending_record_status = Some(std::mem::replace(
            &mut row.status,
            RECOVERY_RECORD_PENDING.into(),
        ));
        let note = format!(
            "The recovered copy passed validation, but its record could not be saved. Choose Retry Saving Recovery Record before replacing the original. {error}"
        );
        let _ = tx.send(Event::Log(note.clone()));
        row.details = format!("{note}\n{}", row.details);
    }
}

fn restore_recorded_status(row: &mut HealthRow) {
    if row.status == RECOVERY_RECORD_PENDING {
        row.status = match row.pending_record_status.take().as_deref() {
            Some(REMUXED) => REMUXED,
            _ => SALVAGED,
        }
        .into();
    }
}

fn legacy_recovery_rows(folder: &Path, cancelled: &AtomicBool) -> Result<Vec<HealthRow>> {
    let path = folder.join("Video integrity report.txt");
    let Some(bytes) = crate::preferences::read_document_bytes(&path, 64 * 1024 * 1024)? else {
        return Ok(Vec::new());
    };
    let text = String::from_utf8_lossy(&bytes);
    if !text.starts_with("Language: en-GB") {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        check_cancel(cancelled)?;
        let Some((number, source)) = line.split_once(". ") else {
            continue;
        };
        if number.parse::<usize>().is_err()
            || !Path::new(source).is_absolute()
            || !lines
                .peek()
                .is_some_and(|line| line.starts_with("Status: "))
        {
            continue;
        }
        let status = lines
            .next()
            .unwrap_or_default()
            .trim_start_matches("Status: ");
        let mut row = HealthRow {
            path: source.into(),
            status: status.into(),
            ..Default::default()
        };
        while let Some(line) = lines.peek().copied() {
            check_cancel(cancelled)?;
            if line.is_empty() || line.starts_with("Details: ") {
                break;
            }
            lines.next();
            if let Some(output) = line.strip_prefix("Last recorded validated output: ") {
                let output = PathBuf::from(output);
                if output.parent() == Some(folder)
                    && output
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"))
                {
                    row.output_path = Some(output);
                }
            } else if let Some(status @ (REMUXED | SALVAGED)) =
                line.strip_prefix("Validated recovery status: ")
            {
                row.pending_record_status = Some(status.into());
            } else if let Some(encoded) = line.strip_prefix("Pending verified pair: ") {
                row.pending_record_pair = serde_json::from_str(encoded).ok();
            } else if let Some(bytes) = line.strip_prefix("Original bytes: ") {
                row.size_bytes = bytes.parse().unwrap_or(0);
            } else if let Some(value) = line.strip_prefix("Original reported duration: ") {
                row.duration_seconds = value.trim_end_matches(" seconds").parse().unwrap_or(0.0);
            } else if let Some(value) = line.strip_prefix("Validated output reported duration: ") {
                row.output_duration_seconds =
                    value.trim_end_matches(" seconds").parse().unwrap_or(0.0);
            }
        }
        if row.output_path.is_some() {
            row.details = "An older report recorded this copy. Compare the files and approve a fresh validation before replacing.".into();
            rows.push(row);
        }
    }
    Ok(rows)
}

#[derive(Default)]
struct RecoveryReadIssues {
    count: usize,
    first: String,
}
impl RecoveryReadIssues {
    fn record(&mut self, path: &Path, reason: impl std::fmt::Display) {
        if self.count == 0 {
            self.first = format!("{} ({reason})", path.display());
        }
        self.count += 1;
    }
    fn summary(self) -> Option<String> {
        (self.count != 0).then(|| format!(
            "Saved recovery history is incomplete. {} {} could not be fully checked. First issue: {}",
            self.count, if self.count == 1 { "entry" } else { "entries" }, self.first
        ))
    }
}

fn read_recovery_record(path: &Path) -> Result<Option<HealthRow>> {
    let Some(bytes) = crate::preferences::read_document_bytes(path, RECOVERY_RECORD_LIMIT)? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "Invalid recovery record.")?;
    if value["Language"] != "en-GB" || value["Version"] != 1 {
        return Err("Unsupported recovery record.".into());
    }
    let row: HealthRow =
        serde_json::from_value(value["Row"].clone()).map_err(|_| "Invalid recovery result.")?;
    if !row.recovery_pair.as_ref().is_some_and(|pair| {
        pair.original_path == row.path
            && row.output_path.as_ref() == Some(&pair.output_path)
            && recovery_record_path(&pair.output_path) == path
    }) {
        return Err("The recorded paths do not match the recovery copy.".into());
    }
    Ok(Some(row))
}

fn collect_recovery_run(
    folder: &Path,
    rows: &mut std::collections::BTreeMap<(String, String), HealthRow>,
    issues: &mut RecoveryReadIssues,
    cancelled: &AtomicBool,
) -> Result<()> {
    let Some(_pins) = crate::preferences::pin_directories(folder, false)? else {
        return Ok(());
    };
    match legacy_recovery_rows(folder, cancelled) {
        Ok(legacy) => {
            for row in legacy {
                if let Some(output) = &row.output_path {
                    let key = (
                        crate::queue_selection::key(&row.path),
                        crate::queue_selection::key(output),
                    );
                    rows.entry(key).or_insert(row);
                }
            }
        }
        Err(reason) => {
            check_cancel(cancelled)?;
            issues.record(&folder.join("Video integrity report.txt"), reason);
        }
    }
    for (index, entry) in fs::read_dir(folder)
        .map_err(|e| error("Read recovered outputs", e))?
        .enumerate()
    {
        check_cancel(cancelled)?;
        if index == 20_000 {
            issues.record(folder, "Saved recovery entry limit reached.");
            break;
        }
        match entry {
            Ok(entry)
                if entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".recovery-en-GB.json") =>
            {
                let path = entry.path();
                match read_recovery_record(&path) {
                    Ok(Some(row)) => {
                        // A matching legacy text entry and its JSON file represent one copy.
                        if let Some(output) = &row.output_path {
                            let key = (
                                crate::queue_selection::key(&row.path),
                                crate::queue_selection::key(output),
                            );
                            rows.insert(key, row);
                        }
                    }
                    Ok(None) => {}
                    Err(reason) => issues.record(&path, reason),
                }
            }
            Ok(_) => {}
            Err(reason) => issues.record(folder, reason),
        }
    }
    Ok(())
}

fn possible_approval_pairs(
    row: &HealthRow,
) -> impl Iterator<Item = &crate::return_outputs::RecordedPair> {
    [
        row.recorded_compressed_recovery().map(|copy| &copy.pair),
        row.recovery_pair.as_ref(),
    ]
    .into_iter()
    .flatten()
}

fn mark_original_backup_removed(row: &mut HealthRow) {
    row.original_backup = None;
    row.original_backup_removed = true;
    row.details
        .push_str("\nOriginal backup removed after verifying the replacement.");
}

fn reconcile_approved_recovery(
    root: &Path,
    row: &mut HealthRow,
    cancelled: &AtomicBool,
) -> Result<()> {
    let resolved = row.approved_replacement.is_some();
    if resolved && (row.original_backup_removed || row.original_backup.is_none()) {
        return Ok(());
    }
    let Some(raw) = row.recovery_pair.as_ref() else {
        return Ok(());
    };
    let mut approval = None;
    for pair in possible_approval_pairs(row) {
        if row
            .approved_replacement
            .as_ref()
            .is_some_and(|target| target != &pair.target_path)
        {
            continue;
        }
        let Some(original) =
            crate::return_outputs::verified_approved_original(root, pair, resolved, cancelled)?
        else {
            continue;
        };
        approval = Some((pair, original));
        break;
    }
    let Some((pair, original)) = approval else {
        return Ok(());
    };
    let record = recovery_record_path(&raw.output_path);
    let _lease = crate::workspace_cleanup::recovery_workspace_lock(
        raw.output_path
            .parent()
            .ok_or("The recovery copy has no containing folder.")?,
    )?;
    let mut latest =
        read_recovery_record(&record)?.ok_or("The recovery summary is unavailable.")?;
    let still_matches = latest.recovery_pair.as_ref() == Some(raw)
        && (raw == pair
            || latest
                .recorded_compressed_recovery()
                .is_some_and(|copy| &copy.pair == pair))
        && latest
            .approved_replacement
            .as_ref()
            .is_none_or(|target| target == &pair.target_path);
    if !still_matches {
        return Err("The recovery result changed while its approval was being checked.".into());
    }
    latest.approved_replacement = Some(pair.target_path.clone());
    match original {
        crate::return_outputs::ApprovedOriginal::Backup(path) => {
            latest.original_backup = Some(path);
            latest.original_backup_removed = false;
        }
        crate::return_outputs::ApprovedOriginal::Removed => {
            if !latest.original_backup_removed {
                mark_original_backup_removed(&mut latest);
            }
        }
    }
    latest.recovery_compression_note = None;
    latest.recovery_work = row.recovery_work.clone();
    *row = latest;
    save_recovery_record(row)
}

/// Called under the recovery lease before changing a row from an older window.
/// A crash may have left the only link to the published file in its receipt.
fn check_unapproved_record(root: &Path, row: &HealthRow) -> Result<()> {
    if !fs::symlink_metadata(root).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        for pair in possible_approval_pairs(row) {
            if crate::return_outputs::reviewed_replacement_complete(root, pair)? {
                return Err("This replacement has already finished. Reopen saved recoveries to see the result.".into());
            }
        }
    }
    Ok(())
}

pub(crate) fn load_recovery_records(
    settings: &Settings,
    cancelled: &AtomicBool,
) -> Result<HealthReport> {
    check_cancel(cancelled)?;
    let root = Path::new(settings.work.trim()).join("health-runs");
    if !root.is_absolute() {
        return Err("Choose your local job storage to find saved recoveries.".into());
    }
    let mut report = HealthReport {
        language: "en-GB".into(),
        operation: "Saved video recoveries".into(),
        completed: true,
        ..Default::default()
    };
    let Some(_pins) = crate::preferences::pin_directories(&root, false)? else {
        return Ok(report);
    };
    let mut rows = std::collections::BTreeMap::new();
    let mut folders = Vec::new();
    let mut issues = RecoveryReadIssues::default();
    for (index, entry) in fs::read_dir(&root)
        .map_err(|e| error("Read saved recovery runs", e))?
        .enumerate()
    {
        check_cancel(cancelled)?;
        if index == 10_000 {
            issues.record(&root, "Saved recovery folder limit reached.");
            break;
        }
        match entry {
            Ok(folder) => match folder.file_type() {
                Ok(kind)
                    if kind.is_dir()
                        && !kind.is_symlink()
                        && folder.file_name() != "approved-returns" =>
                {
                    folders.push(folder.path())
                }
                Ok(_) => {}
                Err(reason) => issues.record(&folder.path(), reason),
            },
            Err(reason) => issues.record(&root, reason),
        }
    }
    folders.sort();
    for folder in folders {
        check_cancel(cancelled)?;
        if let Err(reason) = collect_recovery_run(&folder, &mut rows, &mut issues, cancelled) {
            check_cancel(cancelled)?;
            issues.record(&folder, reason);
        }
    }
    check_cancel(cancelled)?;
    let profile = crate::backend::sample_expected_settings(settings)
        .ok()
        .map(|(_, hash)| hash);
    let receipts = root.join("approved-returns");
    let check_approvals = !fs::symlink_metadata(&receipts)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    let mut latest = std::collections::BTreeMap::<String, HealthRow>::new();
    for mut row in rows.into_values() {
        check_cancel(cancelled)?;
        row.recovery_work = Some(PathBuf::from(settings.work.trim()));
        if check_approvals
            && let Err(reason) = reconcile_approved_recovery(&receipts, &mut row, cancelled)
        {
            check_cancel(cancelled)?;
            issues.record(&row.path, &reason);
            if row.approved_replacement.is_none() {
                row.recovery_compression_note =
                    Some(format!("A saved replacement needs review. {reason}"));
            }
        }
        if row.approved_replacement.is_none()
            && row.recovery_compression_note.is_none()
            && let Some(receipt) = row.recorded_compressed_recovery()
            && profile.as_deref() == Some(receipt.settings_hash.as_str())
            && let Err(reason) = compression::check_requested_container(settings, &receipt.pair)
        {
            row.recovery_compression_note = Some(reason);
        }
        let key = crate::queue_selection::key(&row.path);
        // Run folders sort chronologically. Legacy text is only a fallback when
        // this source has no durable recovery record. Keep prior backup receipts
        // accessible without submitting an original twice to a bulk action.
        if row.recovery_pair.is_none()
            && row.status != RECOVERY_RECORD_PENDING
            && latest
                .get(&key)
                .is_some_and(|prior| prior.recovery_pair.is_some())
        {
            continue;
        }
        if let Some(prior) = latest.insert(key, row)
            && prior.approved_replacement.is_some()
            && prior.original_backup.is_some()
            && !prior.original_backup_removed
        {
            report.retained_backup_rows.push(prior);
        }
    }
    report.rows = latest.into_values().collect();
    report.recovery_warning = issues.summary();
    Ok(report)
}

pub(crate) fn still_verified(row: &HealthRow, cancelled: &AtomicBool) -> bool {
    let Some(pair) = &row.recovery_pair else {
        return false;
    };
    if row.path != pair.original_path
        || row.output_path.as_ref() != Some(&pair.output_path)
        || row.approved_replacement.is_some()
    {
        return false;
    }
    let check = || -> Result<bool> {
        let _original_pins = crate::backend::sample_pin_directories(
            pair.original_path
                .parent()
                .ok_or("Original has no parent.")?,
        )?;
        let _copy_pins = crate::backend::sample_pin_directories(
            pair.output_path
                .parent()
                .ok_or("Recovered copy has no parent.")?,
        )?;
        let (mut original, original_meta) = source_guard(&pair.original_path)?;
        let (mut output, output_meta) = source_guard(&pair.output_path)?;
        if original_meta.len() != pair.original_length || output_meta.len() != pair.output_length {
            return Ok(false);
        }
        let checked = verified_recovery_pair(
            &row.path,
            &pair.output_path,
            &mut original,
            original_meta.len(),
            &mut output,
            output_meta.len(),
            cancelled,
        )?;
        Ok(checked == *pair)
    };
    check().unwrap_or(false)
}

fn recovery_output_root(settings: &Settings, output: &Path) -> Result<PathBuf> {
    let root = Path::new(settings.work.trim()).join("health-runs");
    if !output
        .parent()
        .and_then(Path::parent)
        .is_some_and(|folder| crate::backend::sample_path_equal(folder, &root).unwrap_or(false))
    {
        return Err("Choose the job storage where this recovery copy was created.".into());
    }
    Ok(root)
}

fn require_pending_pair(
    row: &HealthRow,
    verified: &crate::return_outputs::RecordedPair,
) -> Result<()> {
    let expected = row.pending_record_pair.as_ref().ok_or(
        "This interrupted recovery has no saved file hashes. Run recovery again before replacing the original.",
    )?;
    if expected != verified {
        return Err("The original or recovered copy has changed since recovery. Check both files and run recovery again.".into());
    }
    Ok(())
}

pub(crate) fn validate_legacy_recovery(
    settings: &Settings,
    mut row: HealthRow,
    output: &Path,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthRow> {
    recovery_output_root(&row.recovery_settings(settings), output)?;
    let _lease = crate::workspace_cleanup::recovery_workspace_lock(
        output
            .parent()
            .ok_or("The copy has no containing folder.")?,
    )?;
    if read_recovery_record(&recovery_record_path(output))?.is_some() {
        return Err("This copy already has a newer recovery record. Reopen saved recoveries to review its current result.".into());
    }
    let _source_pins = crate::backend::sample_pin_directories(
        row.path
            .parent()
            .ok_or("The original has no parent folder.")?,
    )?;
    let (mut source, source_meta) = source_guard(&row.path)?;
    let (mut copy, copy_meta) = source_guard(output)?;
    let (metadata, diagnostics) = inspect(output, cancelled)?;
    let seconds = duration(&metadata);
    let progress = Progress {
        tx,
        operation: "Validating recovered copy",
        path: output,
        index: 0,
        count: 1,
        expected: seconds,
        batch: None,
        operation_only: true,
    };
    let decoded = decode(output, cancelled, &progress)?;
    if let Some(reason) = decode_problem(&decoded, &diagnostics, seconds) {
        return Err(format!(
            "The recovered copy cannot replace the original. {reason}"
        ));
    }
    row.output_duration_seconds = seconds;
    row.output_stream_count = stream_count(&metadata);
    let verified = verified_recovery_pair(
        &row.path,
        output,
        &mut source,
        source_meta.len(),
        &mut copy,
        copy_meta.len(),
        cancelled,
    )?;
    if row.status == RECOVERY_RECORD_PENDING || row.pending_record_pair.is_some() {
        require_pending_pair(&row, &verified)?;
    }
    row.pending_record_pair = None;
    row.size_bytes = source_meta.len();
    row.set_verified_recovery_pair(verified);
    row.output_path = Some(output.to_owned());
    restore_recorded_status(&mut row);
    row.details = "The current recovered copy passed a fresh full decode. Review it and compare it with the original before approving replacement.".into();
    row.details.push_str(decode_timing(&metadata).note());
    save_recovery_record(&row)?;
    Ok(row)
}

pub(crate) fn approve_recovered_video(
    settings: &Settings,
    mut row: HealthRow,
    output: &Path,
    remove_backup: bool,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthRow> {
    let settings = row.recovery_settings(settings);
    let root = recovery_output_root(&settings, output)?;
    let _root_pins = crate::backend::sample_pin_directories(&root)?;
    if let Some(receipt) = row
        .recorded_compressed_recovery()
        .filter(|receipt| receipt.pair.output_path == output)
    {
        if crate::backend::sample_expected_settings(&settings)
            .is_ok_and(|(_, hash)| hash == receipt.settings_hash)
        {
            compression::check_requested_container(&settings, &receipt.pair)?;
        } else if receipt.needs_container_evidence() {
            let saved = row
                .recovery_batch
                .as_deref()
                .and_then(|id| crate::batch_resume::saved(id).ok())
                .filter(|batch| {
                    crate::backend::sample_expected_settings(&batch.settings)
                        .is_ok_and(|(_, hash)| hash == receipt.settings_hash)
                });
            let Some(batch) = saved else {
                return Err("This older copy changes the original file type and its requested container cannot be confirmed. Choose Compress Recovered Copies again before replacement. The existing copy is available to open.".into());
            };
            compression::check_requested_container(&batch.settings, &receipt.pair)?;
        }
    }
    let pair = row
        .reviewed_recovery_pair(output)
        .ok_or("Validate this recovered copy before approving replacement.")?;
    let input = row
        .recovery_pair
        .as_ref()
        .ok_or("The recovery copy has no saved record.")?;
    recovery_output_root(&settings, &input.output_path)?;
    let _lease = crate::workspace_cleanup::recovery_workspace_lock(
        input
            .output_path
            .parent()
            .ok_or("The recovery copy has no containing folder.")?,
    )?;
    let latest = read_recovery_record(&recovery_record_path(&input.output_path))?
        .ok_or("Reopen saved recoveries and validate the copy before replacement.")?;
    if latest.reviewed_recovery_pair(output) != Some(pair) {
        return Err("The recovery result changed after review. Reopen the latest result before replacing the original.".into());
    }
    let receipts = root.join("approved-returns");
    check_unapproved_record(&receipts, &latest)?;
    let _pins = crate::preferences::pin_directories(&receipts, true)?
        .ok_or("Replacement receipt storage is unavailable.")?;
    let batch_approval = match row
        .compressed_recovery()
        .filter(|receipt| receipt.pair == *pair)
    {
        Some(receipt) => crate::batch_resume::recovery::Approval::prepare(
            row.recovery_batch.as_deref(),
            &settings,
            pair,
            &receipt.settings_hash,
            &row.path,
        )?,
        None => None,
    };
    let mut phase = None;
    let result = crate::return_outputs::approve_recovery(pair, &receipts, cancelled, |progress| {
        use crate::return_outputs::ReturnPhase;
        if phase == Some(progress.phase) {
            return;
        }
        phase = Some(progress.phase);
        let label = match progress.phase {
            ReturnPhase::CheckingOriginal => "Checking the recorded original",
            ReturnPhase::CheckingOutput => "Checking the recorded recovered copy",
            ReturnPhase::Copying => "Copying the recovered video to its destination",
            ReturnPhase::CheckingReturned => "Verifying the replacement at its destination",
            ReturnPhase::RemovingOriginal => "Securing the original",
            ReturnPhase::RemovingOutput => "Finishing replacement",
            ReturnPhase::Complete => "Reviewed replacement verified",
        };
        let _ = tx.send(Event::State(label.into()));
    })?;
    let removal = remove_backup.then(|| {
        let backup = result
            .original_backup
            .as_deref()
            .ok_or("The original backup is unavailable.")?;
        discard_original_backup(&receipts, pair, backup, tx, cancelled)
    });
    row.approved_replacement = Some(result.target_path);
    row.original_backup = result.original_backup;
    row.details = format!(
        "Reviewed replacement published and verified. {}
{}",
        result.warnings.join(" "),
        row.details
    );
    match removal {
        Some(Ok(())) => mark_original_backup_removed(&mut row),
        Some(Err(error)) => {
            let warning =
                format!("Replacement verified. Original backup removal needs attention. {error}");
            let _ = tx.send(Event::Log(warning.clone()));
            row.details.push_str(&format!("\n{warning}"));
        }
        None => {}
    }
    if let Err(error) = save_recovery_record(&row) {
        let warning = format!(
            "The replacement is verified. The recovery summary could not be updated. Return record: {}. {error}",
            result.receipt_path.display()
        );
        let _ = tx.send(Event::Log(warning.clone()));
        row.details.push_str(&format!("\n{warning}"));
    }
    if let Some(approval) = batch_approval
        && let Err(error) = approval.finish(tx)
    {
        let note =
            format!("The saved batch will check this replacement receipt when reopened. {error}");
        let _ = tx.send(Event::Log(note.clone()));
        row.details.push_str(&format!("\n{note}"));
    }
    Ok(row)
}

fn discard_original_backup(
    receipts: &Path,
    pair: &crate::return_outputs::RecordedPair,
    backup: &Path,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<()> {
    let mut phase = None;
    crate::return_outputs::remove_approved_backup(receipts, pair, backup, cancelled, |progress| {
        use crate::return_outputs::ReturnPhase;
        if phase != Some(progress.phase) {
            phase = Some(progress.phase);
            let label = match progress.phase {
                ReturnPhase::CheckingReturned => {
                    "Verifying the replacement before removing the backup"
                }
                ReturnPhase::CheckingOriginal => "Checking the recorded original backup",
                ReturnPhase::RemovingOriginal => "Removing the original backup",
                _ => return,
            };
            let _ = tx.send(Event::State(label.into()));
        }
    })
}

pub(crate) fn remove_recovery_original_backup(
    settings: &Settings,
    row: HealthRow,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthRow> {
    let raw = row
        .recovery_pair
        .as_ref()
        .ok_or("The recovery copy has no saved record.")?;
    let backup = row
        .original_backup
        .as_deref()
        .ok_or("No original backup is recorded.")?;
    let target = row
        .approved_replacement
        .as_ref()
        .ok_or("Approve the replacement before removing its original backup.")?;
    let root = recovery_output_root(&row.recovery_settings(settings), &raw.output_path)?;
    let folder = raw
        .output_path
        .parent()
        .ok_or("The recovery copy has no containing folder.")?;
    let _lease = crate::workspace_cleanup::recovery_workspace_lock(folder)?;
    let mut latest = read_recovery_record(&recovery_record_path(&raw.output_path))?
        .ok_or("Reopen saved recoveries before removing the original backup.")?;
    if latest.recovery_pair.as_ref() != Some(raw)
        || latest.approved_replacement.as_ref() != Some(target)
    {
        return Err(
            "The replacement record changed. Reopen saved recoveries before removing the backup."
                .into(),
        );
    }
    latest.recovery_work = row.recovery_work;
    if latest.original_backup_removed {
        return Ok(latest);
    }
    if latest.original_backup.as_deref() != Some(backup) {
        return Err("The original backup record changed. Reopen saved recoveries.".into());
    }
    let receipts = root.join("approved-returns");
    let mut match_found = None;
    for pair in possible_approval_pairs(&latest) {
        if &pair.target_path == target
            && crate::return_outputs::reviewed_replacement_complete(&receipts, pair)?
        {
            match_found = Some(pair);
            break;
        }
    }
    let pair = match_found.ok_or("This backup has no completed replacement receipt.")?;
    discard_original_backup(&receipts, pair, backup, tx, cancelled)?;
    mark_original_backup_removed(&mut latest);
    if let Err(error) = save_recovery_record(&latest) {
        let warning = format!(
            "The original backup was removed. Reopen saved recoveries to refresh the summary. {error}"
        );
        let _ = tx.send(Event::Log(warning.clone()));
        latest.details.push_str(&format!("\n{warning}"));
    }
    Ok(latest)
}

fn verified_recovery_pair(
    original: &Path,
    output: &Path,
    source: &mut File,
    original_length: u64,
    copy: &mut File,
    output_length: u64,
    cancelled: &AtomicBool,
) -> Result<crate::return_outputs::RecordedPair> {
    source
        .seek(SeekFrom::Start(0))
        .map_err(|e| error("Rewind protected original for hashing", e))?;
    copy.seek(SeekFrom::Start(0))
        .map_err(|e| error("Rewind protected recovered copy for hashing", e))?;
    Ok(crate::return_outputs::RecordedPair {
        audio_repair_stream: None,
        original_path: original.to_owned(),
        original_length,
        original_sha256: crate::backend::hash_reader(source, cancelled, |_| {})?,
        output_path: output.to_owned(),
        output_length,
        output_sha256: crate::backend::hash_reader(copy, cancelled, |_| {})?,
        target_path: original.with_extension("mkv"),
    })
}

fn repair_one(
    mut row: HealthRow,
    folder: &Path,
    reserve: u64,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    index: usize,
    count: usize,
) -> HealthRow {
    if stopped(cancelled) {
        row.status = STOPPED.into();
        row.details="Container repair not attempted because the operation was stopped. Original retained unchanged.".into();
        return row;
    }
    let previous = PreviousOutput::capture(&row);
    let mut attempted_output = None;
    row.container_repair
        .begin("Preparing a verified local snapshot for container repair.");
    attempt_started(
        tx,
        &row.path,
        RecoveryKind::ContainerRepair,
        &row.container_repair,
    );
    row.output_path = None;
    row.output_duration_seconds = 0.0;
    row.output_stream_count = 0;
    row.concealed_ranges.clear();
    row.frame_repair = None;
    row.frame_repair_note = None;
    let result = (|| -> Result<()> {
        check_cancel(cancelled)?;
        let (mut guard, before) = source_guard(&row.path)?;
        row.size_bytes = before.len();
        require_space(
            folder,
            reserve.saturating_add(
                before
                    .len()
                    .checked_mul(3)
                    .ok_or("The source size is too large for a safe space estimate")?,
            ),
        )?;
        let extension = row.path.extension().unwrap_or_else(|| OsStr::new("video"));
        let staging = folder.join(format!(
            "{:05}-source.{}",
            index + 1,
            extension.to_string_lossy()
        ));
        let _ = tx.send(Event::State(format!(
            "Taking and verifying local repair snapshot: {} of {count}",
            index + 1
        )));
        let p = Progress {
            tx,
            operation: "Copying original to local repair snapshot",
            path: &row.path,
            index,
            count,
            expected: before.len() as f64,
            batch: None,
            operation_only: true,
        };
        let (snapshot, _snapshot_pin) = snapshot(
            &mut guard,
            &staging,
            before.len(),
            cancelled,
            reserve,
            Some(&p),
        )?;
        unchanged(&guard, &before)?;
        let (metadata, probe_diagnostics) = inspect(&snapshot.path, cancelled)?;
        row.duration_seconds = duration(&metadata);
        row.stream_count = stream_count(&metadata);
        let stem = row
            .path
            .file_stem()
            .unwrap_or_else(|| OsStr::new("video"))
            .to_string_lossy();
        // The original basename is visible in the repair copy. A separate unique
        // run directory and -n make it impossible to replace the original here.
        let output = folder.join(format!(
            "{:05}-{} - repair copy.mkv",
            index + 1,
            stem.chars().take(100).collect::<String>()
        ));
        if output.exists() {
            return Err(
                "The repair-copy destination already exists; nothing was overwritten.".into(),
            );
        }
        attempted_output = Some(output.clone());
        row.container_repair.details =
            "Remuxing readable packets into a separate container.".into();
        let p = Progress {
            tx,
            operation: "Creating separate repair copy",
            path: &row.path,
            index,
            count,
            expected: row.duration_seconds,
            batch: None,
            operation_only: true,
        };
        let mut cmd = command("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "warning",
            "-n",
            "-protocol_whitelist",
            "file,pipe",
            "-fflags",
            "+genpts+discardcorrupt",
            "-err_detect",
            "ignore_err",
            "-i",
        ])
        .arg(&snapshot.path)
        .args([
            "-map",
            "0",
            "-map_metadata",
            "0",
            "-map_chapters",
            "0",
            "-c",
            "copy",
            "-avoid_negative_ts",
            "make_zero",
            "-progress",
            "pipe:1",
            "-f",
            "matroska",
        ])
        .arg(&output);
        let remux = run_tool(cmd, cancelled, Some(&p), Some((folder, reserve)), false)?;
        if remux.code != 0 {
            return Err(format!(
                "Matroska remux failed (exit {}); no tracks were deliberately dropped. {}",
                remux.code, remux.diagnostics
            ));
        }
        if !output.is_file()
            || fs::metadata(&output)
                .map_err(|e| error("Read repair copy", e))?
                .len()
                == 0
        {
            return Err("The repair attempt produced no playable output.".into());
        }
        let (mut output_guard, output_meta) =
            source_guard(&output).map_err(|e| format!("Cannot protect the recovered copy: {e}"))?;
        let (out_probe, out_diagnostics) = inspect(&output, cancelled)?;
        row.output_duration_seconds = duration(&out_probe);
        row.output_stream_count = stream_count(&out_probe);
        if row.output_stream_count != row.stream_count {
            return Err(format!(
                "Repair output changed the stream count ({} to {}); the copy was rejected.",
                row.stream_count, row.output_stream_count
            ));
        }
        if stream_signature(&out_probe) != stream_signature(&metadata) {
            return Err("Repair output changed stream types or codecs; the copy was rejected rather than silently dropping or converting a track.".into());
        }
        row.container_repair.details = "Validating the separate container repair output.".into();
        let p = Progress {
            tx,
            operation: "Validating repair copy",
            path: &row.path,
            index,
            count,
            expected: row.output_duration_seconds,
            batch: None,
            operation_only: true,
        };
        let format = frames::PictureFormat::inspect(&out_probe);
        let validated = decode_with_frames(&output, cancelled, &p, format.as_ref())?;
        row.short_gap_candidates = frames::candidate_count(&validated);
        if let Some(reason) =
            decode_problem(&validated, &out_diagnostics, row.output_duration_seconds)
        {
            return Err(format!("The repair copy failed validation. {reason}"));
        }
        unchanged(&guard, &before)?;
        check_cancel(cancelled)?;
        row.set_verified_recovery_pair(verified_recovery_pair(
            &row.path,
            &output,
            &mut guard,
            before.len(),
            &mut output_guard,
            output_meta.len(),
            cancelled,
        )?);
        let output_timing = decode_timing(&out_probe);
        let lost_duration = !output_timing.uncertain
            && row.duration_seconds > 0.0
            && row.output_duration_seconds + duration_tolerance(row.duration_seconds)
                < row.duration_seconds;
        let suspected_damage = row.status != CLEAN
            || !probe_diagnostics.is_empty()
            || !remux.diagnostics.is_empty()
            || lost_duration;
        row.status = if suspected_damage { SALVAGED } else { REMUXED }.into();
        row.details = format!(
            "A separate local Matroska copy passed full video/audio decoding and retained {} streams. Original retained unchanged. Snapshot verified byte-for-byte. Missing bytes were not recovered. Reported duration: {:.3} to {:.3} seconds. {}{}{}",
            row.stream_count,
            row.duration_seconds,
            row.output_duration_seconds,
            if output_timing.uncertain {
                output_timing.note()
            } else if lost_duration {
                "The output is shorter. Some sections may be missing. "
            } else {
                "Matching duration does not prove missing sections were recovered. "
            },
            probe_diagnostics,
            if remux.diagnostics.is_empty() {
                String::new()
            } else {
                format!("\nRemux diagnostics: {}", remux.diagnostics)
            }
        );
        row.container_repair.succeed(output.clone(),"Container repair output passed full decoding and track validation. Original retained; original content completeness remains unverified.");
        row.output_path = Some(output);
        record_new_recovery(&mut row, tx);
        Ok(())
    })();
    if let Err(e) = result {
        let was_stopped = stopped(cancelled);
        let summary = format!("{} {e}", row.container_repair.details);
        row.container_repair.fail(
            was_stopped,
            &summary,
            attempted_output.filter(|p| p.is_file()),
        );
        previous.restore(&mut row);
        row.status = if was_stopped {
            STOPPED
        } else {
            CONTAINER_REPAIR_FAILED
        }
        .into();
        row.details = format!(
            "{e}\nContainer repair {}. Salvage is a separate operation and this result does not establish that salvage will fail. The original was not changed. Any unverified tool-created output was retained for review, not deleted. A previously validated output, if recorded, remains available. Torrent clients may be able to re-download missing pieces; container repair cannot recreate them.",
            if was_stopped { "was stopped" } else { "failed" }
        );
    }
    row
}

/// Repairs use a verified local snapshot and produce a separately named copy.
/// Neither a successful remux nor its full decode proves torrent completeness.
pub fn repair(
    settings: &Settings,
    rows: Vec<HealthRow>,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthReport> {
    let folder = run_folder(settings)?;
    let reserve = reserve(settings)?;
    let mut report = report(&folder, REPAIR_OPERATION);
    save_report(&report, &settings.excluded_paths)?;
    let count = rows.len();
    for (index, row) in rows.into_iter().enumerate() {
        if stopped(cancelled) {
            report.stopped = true;
            let row = HealthRow {
                status: STOPPED.into(),
                details: "Repair not attempted because the operation was stopped. Original retained unchanged.".into(),
                ..row
            };
            attempt_finished(tx, &row, RecoveryKind::ContainerRepair);
            report.rows.push(row);
            continue;
        }
        let mut row = repair_one(row, &folder, reserve, tx, cancelled, index, count);
        row.remember_recovery_work(&folder, settings);
        report.rows.push(row);
        report.stopped |= stopped(cancelled);
        append_latest_row(&report, &settings.excluded_paths)?;
        if let Some(row) = report.rows.last() {
            attempt_finished(tx, row, RecoveryKind::ContainerRepair);
        }
    }
    report.stopped |= stopped(cancelled);
    report.completed = !report.stopped;
    save_report(&report, &settings.excluded_paths)?;
    let _ = tx.send(Event::Log(format!(
        "Repair report: {}",
        report.report_path.display()
    )));
    Ok(report)
}

fn rate(value: &Value) -> f64 {
    let Some(text) = value.as_str() else {
        return 0.0;
    };
    let result = if let Some((a, b)) = text.split_once('/') {
        a.parse::<f64>().unwrap_or(0.0) / b.parse::<f64>().unwrap_or(0.0)
    } else {
        text.parse().unwrap_or(0.0)
    };
    if result.is_finite() && result > 0.0 {
        result
    } else {
        0.0
    }
}
fn concealment_rate(metadata: &Value) -> Result<(f64, bool)> {
    let streams = metadata["streams"]
        .as_array()
        .ok_or("No stream metadata is available for concealment.")?;
    let videos: Vec<_> = streams
        .iter()
        .filter(|s| s["codec_type"] == "video")
        .collect();
    let audio_count = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .count();
    if videos.len() != 1 || audio_count > 1 || videos[0]["disposition"]["attached_pic"] == 1 {
        return Err("Short-gap concealment requires one video stream and at most one audio stream. Use salvage without gap filling for other track layouts.".into());
    }
    let nominal = rate(&videos[0]["r_frame_rate"]);
    let average = rate(&videos[0]["avg_frame_rate"]);
    // Missing frames lower the measured average; the decoded audit below must
    // establish a constant cadence between valid frames before using nominal.
    if !(1.0..=240.0).contains(&nominal) || average <= 0.0 || average > nominal * 1.01 {
        return Err("Short-gap concealment requires a reliable constant frame rate. Variable or unknown frame rates must use salvage without gap filling.".into());
    }
    Ok((nominal, audio_count == 1))
}
fn confirmed_gaps(timeline: &DecodeTimeline, audio: bool) -> Result<Vec<CoverageSpan>> {
    if timeline.video.invalid
        || timeline.video.frames < 2
        || (audio && (timeline.audio.invalid || timeline.audio.frames < 2))
    {
        return Err("Decoded timestamps could not establish bounded internal gaps. No synthetic frames, silence or tail padding were added.".into());
    }
    let gaps: Vec<_> = timeline
        .video
        .gaps
        .iter()
        .chain(if audio {
            timeline.audio.gaps.iter()
        } else {
            [].iter()
        })
        .copied()
        .collect();
    let total: f64 = gaps.iter().map(|(start, end)| end - start).sum();
    if gaps
        .iter()
        .any(|(start, end)| end - start > MAX_CONCEALED_GAP)
        || total > MAX_CONCEALED_TOTAL
    {
        return Err(format!(
            "Concealment refused: an internal decoded gap exceeds {MAX_CONCEALED_GAP:.0} seconds or combined gaps exceed {MAX_CONCEALED_TOTAL:.0} seconds. Use salvage without gap filling or recover the original data."
        ));
    }
    Ok(gaps
        .into_iter()
        .map(|(start, end)| CoverageSpan {
            start_seconds: start,
            end_seconds: end,
            kind: CoverageKind::Concealed,
            approximate: true,
        })
        .collect())
}

struct SalvagePosition {
    index: usize,
    count: usize,
}
fn salvage_one(
    mut row: HealthRow,
    conceal: bool,
    folder: &Path,
    reserve: u64,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    spec: SalvagePosition,
) -> HealthRow {
    let SalvagePosition { index, count } = spec;
    if stopped(cancelled) {
        row.status = STOPPED.into();
        row.details =
            "Salvage not attempted because the operation was stopped. Original retained unchanged."
                .into();
        return row;
    }
    let previous = PreviousOutput::capture(&row);
    let mut attempted_output = None;
    row.salvage.begin(if conceal {
        "Preparing salvage with an audit of bounded internal gaps."
    } else {
        "Preparing salvage of readable picture and sound."
    });
    attempt_started(tx, &row.path, RecoveryKind::Salvage, &row.salvage);
    row.output_path = None;
    row.output_duration_seconds = 0.0;
    row.output_stream_count = 0;
    row.concealed_ranges.clear();
    row.frame_repair = None;
    row.frame_repair_note = None;
    let result = (|| -> Result<()> {
        check_cancel(cancelled)?;
        let (mut guard, before) = source_guard(&row.path)?;
        row.size_bytes = before.len();
        require_space(
            folder,
            reserve.saturating_add(
                before
                    .len()
                    .checked_mul(3)
                    .ok_or("The source is too large for a safe space estimate")?,
            ),
        )?;
        let staging = folder.join(format!(
            "{:05}-salvage-source.{}",
            index + 1,
            row.path
                .extension()
                .unwrap_or_else(|| OsStr::new("video"))
                .to_string_lossy()
        ));
        let p = Progress {
            tx,
            operation: "Copying original to local salvage snapshot",
            path: &row.path,
            index,
            count,
            expected: before.len() as f64,
            batch: None,
            operation_only: true,
        };
        let (snapshot, _snapshot_pin) = snapshot(
            &mut guard,
            &staging,
            before.len(),
            cancelled,
            reserve,
            Some(&p),
        )?;
        unchanged(&guard, &before)?;
        let (metadata, _) = inspect(&snapshot.path, cancelled)?;
        row.duration_seconds = duration(&metadata);
        row.stream_count = stream_count(&metadata);
        let mut filters = None;
        if conceal {
            row.salvage.details =
                "Auditing decoded timestamps before bounded internal-gap concealment.".into();
            let (fps, audio) = concealment_rate(&metadata)?;
            let p = Progress {
                tx,
                operation: "Auditing decoded video timestamps before short-gap concealment",
                path: &row.path,
                index,
                count,
                expected: row.duration_seconds,
                batch: None,
                operation_only: true,
            };
            let mut cmd = command("ffmpeg");
            cmd.args([
                "-hide_banner",
                "-nostdin",
                "-nostats",
                "-v",
                "info",
                "-protocol_whitelist",
                "file,pipe",
                "-fflags",
                "+genpts+discardcorrupt",
                "-err_detect",
                "ignore_err",
                "-i",
            ])
            .arg(&snapshot.path)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-vf",
                "showinfo",
                "-sn",
                "-dn",
                "-progress",
                "pipe:1",
                "-f",
                "null",
                "NUL",
            ]);
            let audit =
                run_tool_with_timeline(cmd, cancelled, Some(&p), None, false, 1.0 / fps, false)?;
            if audit.code != 0 || audit.frames == 0 {
                return Err("The decoded-timestamp audit did not complete successfully. No gap filling was attempted; salvage without gap filling remains available.".into());
            }
            let mut timeline = audit.timeline;
            if audio {
                // FFmpeg's audio/video logging can interleave fragments within
                // a line. Separate passes ensure a video prefix can never be
                // mistaken for an audio timestamp (or vice versa).
                let p = Progress {
                    operation: "Auditing decoded audio timestamps before short-gap concealment",
                    ..p
                };
                let mut cmd = command("ffmpeg");
                cmd.args([
                    "-hide_banner",
                    "-nostdin",
                    "-nostats",
                    "-v",
                    "info",
                    "-protocol_whitelist",
                    "file,pipe",
                    "-fflags",
                    "+genpts+discardcorrupt",
                    "-err_detect",
                    "ignore_err",
                    "-i",
                ])
                .arg(&snapshot.path)
                .args([
                    "-map",
                    "0:a:0",
                    "-vn",
                    "-af",
                    "ashowinfo",
                    "-sn",
                    "-dn",
                    "-progress",
                    "pipe:1",
                    "-f",
                    "null",
                    "NUL",
                ]);
                let audit =
                    run_tool_with_timeline(cmd, cancelled, Some(&p), None, false, 0.0, false)?;
                if audit.code != 0 {
                    return Err("The audio timestamp audit did not complete; short-gap concealment was refused.".into());
                }
                timeline.audio = audit.timeline.audio;
            }
            row.concealed_ranges = confirmed_gaps(&timeline, audio)?;
            let video_end = timeline
                .video
                .previous_end
                .ok_or("No verified final video-frame boundary is available.")?;
            let audio_end = if audio {
                Some(
                    timeline
                        .audio
                        .previous_end
                        .ok_or("No verified final audio-sample boundary is available.")?,
                )
            } else {
                None
            };
            filters = Some((fps, video_end, audio_end));
        }
        let stem = row
            .path
            .file_stem()
            .unwrap_or_else(|| OsStr::new("video"))
            .to_string_lossy();
        let output = folder.join(format!(
            "{:05}-{} - salvage copy.mkv",
            index + 1,
            stem.chars().take(100).collect::<String>()
        ));
        if output.exists() {
            return Err("The salvage destination already exists; nothing was overwritten.".into());
        }
        attempted_output = Some(output.clone());
        row.salvage.details =
            "Re-encoding readable picture and sound into a separate output.".into();
        let p = Progress {
            tx,
            operation: if conceal {
                "Salvaging with bounded internal-gap concealment"
            } else {
                "Salvaging readable picture and sound"
            },
            path: &row.path,
            index,
            count,
            expected: row.duration_seconds,
            batch: None,
            operation_only: true,
        };
        let mut cmd = command("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "warning",
            "-n",
            "-protocol_whitelist",
            "file,pipe",
            "-fflags",
            "+genpts+discardcorrupt",
            "-err_detect",
            "ignore_err",
            "-i",
        ])
        .arg(&snapshot.path)
        .args([
            "-map",
            "0",
            "-map_metadata",
            "0",
            "-map_chapters",
            "0",
            "-c",
            "copy",
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "18",
            "-c:a",
            "flac",
            "-fps_mode:v",
            "passthrough",
        ]);
        if let Some((fps, video_end, audio_end)) = filters {
            // A damaged container can attach a very long duration to its final
            // frame. Bound both sides of rate conversion to decoded evidence;
            // the reported container end is never used as a padding target.
            cmd.args(["-vf",&format!("trim=end={video_end:.9},fps=fps={fps:.8}:round=near:eof_action=pass,trim=end={video_end:.9}")]);
            if let Some(audio_end) = audio_end {
                cmd.args(["-af",&format!("atrim=end={audio_end:.9},aresample=async=1:min_hard_comp=0.001:max_soft_comp=0,atrim=end={audio_end:.9}")]);
            }
        }
        cmd.args([
            "-avoid_negative_ts",
            "make_zero",
            "-progress",
            "pipe:1",
            "-f",
            "matroska",
        ])
        .arg(&output);
        let encoded = run_tool(cmd, cancelled, Some(&p), Some((folder, reserve)), false)?;
        if encoded.code != 0 {
            return Err(format!(
                "Salvage encoding failed (exit {}): {}",
                encoded.code, encoded.diagnostics
            ));
        }
        let (mut output_guard, output_meta) =
            source_guard(&output).map_err(|e| format!("Cannot protect the recovered copy: {e}"))?;
        let (out_probe, out_diagnostics) = inspect(&output, cancelled)?;
        row.output_duration_seconds = duration(&out_probe);
        row.output_stream_count = stream_count(&out_probe);
        let source_types: Vec<_> = stream_signature(&metadata)
            .into_iter()
            .map(|(kind, _)| kind)
            .collect();
        let output_types: Vec<_> = stream_signature(&out_probe)
            .into_iter()
            .map(|(kind, _)| kind)
            .collect();
        if source_types != output_types {
            return Err("The salvage changed the track layout; the output was rejected rather than silently dropping a track.".into());
        }
        row.salvage.details = "Validating the separate salvage output.".into();
        let p = Progress {
            tx,
            operation: "Validating separate salvage copy",
            path: &row.path,
            index,
            count,
            expected: row.output_duration_seconds,
            batch: None,
            operation_only: true,
        };
        let format = frames::PictureFormat::inspect(&out_probe);
        let verified = decode_with_frames(&output, cancelled, &p, format.as_ref())?;
        row.short_gap_candidates = frames::candidate_count(&verified);
        if let Some(reason) =
            decode_problem(&verified, &out_diagnostics, row.output_duration_seconds)
        {
            return Err(format!("The salvage copy failed validation. {reason}"));
        }
        unchanged(&guard, &before)?;
        check_cancel(cancelled)?;
        row.set_verified_recovery_pair(verified_recovery_pair(
            &row.path,
            &output,
            &mut guard,
            before.len(),
            &mut output_guard,
            output_meta.len(),
            cancelled,
        )?);
        row.status = SALVAGED.into();
        row.details = format!(
            "A separate salvage copy passed full decoding. Original retained unchanged; snapshot verified byte-for-byte. Video was re-encoded at high quality and audio to FLAC; supported other tracks were copied. Damaged content may have been omitted or concealed by the decoder. {} Reported duration: {:.3} to {:.3} seconds. A decodable output, matching duration or matching byte size does not recover missing content or verify torrent hashes. {}",
            if conceal {
                format!(
                    "{} bounded internal timestamp gaps were eligible for repeated frames or silence; no unverified tail was padded.",
                    row.concealed_ranges.len()
                )
            } else {
                "No timestamp-gap filling or tail padding was requested.".into()
            },
            row.duration_seconds,
            row.output_duration_seconds,
            encoded.diagnostics
        );
        row.details.push_str(decode_timing(&out_probe).note());
        row.salvage.succeed(output.clone(),if conceal {"Salvage output passed full decoding and track validation after bounded internal-gap concealment. Missing original content remains unrecovered."} else {"Salvage output passed full decoding and track validation. No timestamp-gap filling was requested; missing original content remains unrecovered."});
        row.output_path = Some(output);
        record_new_recovery(&mut row, tx);
        Ok(())
    })();
    if let Err(e) = result {
        let was_stopped = stopped(cancelled);
        let summary = format!("{} {e}", row.salvage.details);
        row.salvage.fail(
            was_stopped,
            &summary,
            attempted_output.filter(|p| p.is_file()),
        );
        previous.restore(&mut row);
        row.status = if was_stopped { STOPPED } else { SALVAGE_FAILED }.into();
        row.details = format!(
            "{e}\nSalvage {}. The original was not changed. Any unverified tool-created output was retained for review, not deleted. A previously validated output, if recorded, remains available. Missing original bytes can only be recovered from a valid source.",
            if was_stopped { "was stopped" } else { "failed" }
        );
    }
    row
}

/// Salvage re-encodes readable media to a separately validated local copy.
/// Concealment is optional and refuses large, unknown or unbounded gaps.
pub fn salvage(
    settings: &Settings,
    rows: Vec<HealthRow>,
    conceal_short_gaps: bool,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthReport> {
    let folder = run_folder(settings)?;
    let reserve = reserve(settings)?;
    let mut report = report(
        &folder,
        if conceal_short_gaps {
            CONCEAL_OPERATION
        } else {
            SALVAGE_OPERATION
        },
    );
    save_report(&report, &settings.excluded_paths)?;
    let count = rows.len();
    for (index, row) in rows.into_iter().enumerate() {
        if stopped(cancelled) {
            report.stopped = true;
            let row = HealthRow {
                status: STOPPED.into(),
                details: "Salvage not attempted because the operation was stopped. Original retained unchanged.".into(),
                ..row
            };
            attempt_finished(tx, &row, RecoveryKind::Salvage);
            report.rows.push(row);
            continue;
        }
        let mut row = salvage_one(
            row,
            conceal_short_gaps,
            &folder,
            reserve,
            tx,
            cancelled,
            SalvagePosition { index, count },
        );
        row.remember_recovery_work(&folder, settings);
        report.rows.push(row);
        report.stopped |= stopped(cancelled);
        append_latest_row(&report, &settings.excluded_paths)?;
        if let Some(row) = report.rows.last() {
            attempt_finished(tx, row, RecoveryKind::Salvage);
        }
    }
    report.stopped |= stopped(cancelled);
    report.completed = !report.stopped;
    save_report(&report, &settings.excluded_paths)?;
    let _ = tx.send(Event::Log(format!(
        "Salvage report: {}",
        report.report_path.display()
    )));
    Ok(report)
}

/// Exercises only generated fixtures below an explicitly supplied local test
/// directory. It never reads the selected media library or starts the GUI.
pub fn self_test() -> Result<Value> {
    let root = PathBuf::from(
        std::env::var_os("VIDEO_COMPRESSION_HEALTH_TEST_ROOT").ok_or(
            "Set VIDEO_COMPRESSION_HEALTH_TEST_ROOT to a dedicated absolute local test folder",
        )?,
    );
    ordinary_path(&root)?;
    if unsafe { GetDriveTypeW(wide(super::health::root(&root).as_os_str()).as_ptr()) } != 3 {
        return Err("The health test directory must be on a local fixed drive.".into());
    }
    fs::create_dir_all(&root).map_err(|e| error("Create health test folder", e))?;
    let fixtures = root.join(format!(
        "fixtures-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir(&fixtures).map_err(|e| error("Create health fixtures", e))?;
    let clean = fixtures.join("clean.mkv");
    let bad = fixtures.join("missing-moov.mp4");
    let truncated = fixtures.join("truncated.mkv");
    let partial = fixtures.join("pending.mkv.!qB");
    let cancelled = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut generator = command("ffmpeg");
    generator
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=12",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "6",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "18",
            "-g",
            "12",
            "-c:a",
            "flac",
            "-cluster_time_limit",
            "1000",
            "-f",
            "matroska",
        ])
        .arg(&clean);
    let generated = run_tool(generator, &cancelled, None, None, false)?;
    if generated.code != 0 {
        return Err(format!(
            "Generate synthetic health fixture: {}",
            generated.diagnostics
        ));
    }
    let clean_bytes = fs::read(&clean).map_err(|e| error("Read health fixture", e))?;
    fs::write(&truncated, &clean_bytes[..clean_bytes.len() * 3 / 4])
        .map_err(|e| error("Write truncated health fixture", e))?;
    fs::write(&partial, &clean_bytes).map_err(|e| error("Write partial-suffix fixture", e))?;
    // ftyp plus an mdat payload without a moov index is deliberately unreadable.
    fs::write(
        &bad,
        b"\0\0\0\x18ftypisom\0\0\0\0isomiso2\0\0\0\x10mdatmissing!",
    )
    .map_err(|e| error("Write incomplete MP4 fixture", e))?;
    let settings = Settings {
        source: fixtures.to_string_lossy().into_owned(),
        work: root.join("work").to_string_lossy().into_owned(),
        reserve_gib: 0.0,
        ..Default::default()
    };
    let paths = [
        clean.clone(),
        bad.clone(),
        truncated.clone(),
        partial.clone(),
    ];
    let original_bytes = paths
        .iter()
        .map(fs::read)
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| error("Snapshot test originals", e))?;
    let items = paths
        .iter()
        .map(|path| MediaItem {
            path: path.clone(),
            size_bytes: fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            ..Default::default()
        })
        .collect();
    let scanned = scan(&settings, items, &tx, &cancelled)?;
    let mut checks = Vec::new();
    let mut check = |name: &str, pass: bool| -> Result<()> {
        checks.push(json!({"Check":name,"Passed":pass}));
        if pass {
            Ok(())
        } else {
            Err(format!("Health self-test failed: {name}"))
        }
    };
    check(
        "Clean video and audio decode",
        scanned.rows[0].status == CLEAN && scanned.completed && !scanned.stopped,
    )?;
    check(
        "Missing MP4 index flagged",
        scanned.rows[1].status == DAMAGED,
    )?;
    check(
        "Truncated Matroska flagged",
        scanned.rows[2].needs_attention(),
    )?;
    check(
        "Partial-download suffix remains suspect",
        scanned.rows[3].needs_attention(),
    )?;
    check(
        "Fresh scans explicitly record both recovery operations as not attempted",
        scanned.rows.iter().all(|row| {
            row.container_repair.state == AttemptState::NotAttempted
                && row.salvage.state == AttemptState::NotAttempted
                && row.container_repair.started_unix_seconds.is_none()
                && row.salvage.started_unix_seconds.is_none()
        }),
    )?;
    check(
        "Clean coverage contains no untested tail",
        scanned.rows[0]
            .coverage
            .iter()
            .any(|span| span.kind == CoverageKind::NoErrorsDetected)
            && scanned.rows[0].decoded_seconds > 5.0,
    )?;
    check(
        "Failed decoding never marks an untested tail clean",
        scanned.rows[2].coverage.iter().all(|span| {
            span.kind != CoverageKind::NoErrorsDetected
                || span.end_seconds <= scanned.rows[2].decoded_seconds
        }),
    )?;
    let repaired = repair(
        &settings,
        vec![scanned.rows[2].clone(), scanned.rows[1].clone()],
        &tx,
        &cancelled,
    )?;
    check(
        "Truncated Matroska salvaged conservatively",
        repaired.completed
            && !repaired.stopped
            && repaired.rows[0].status == SALVAGED
            && repaired.rows[0]
                .output_path
                .as_ref()
                .is_some_and(|p| p.is_file()),
    )?;
    check(
        "Failed container repair leaves salvage explicitly not attempted",
        repaired.rows[1].status == CONTAINER_REPAIR_FAILED
            && repaired.rows[1].output_path.is_none()
            && repaired.rows[1].container_repair.state == AttemptState::Failed
            && repaired.rows[1]
                .container_repair
                .started_unix_seconds
                .is_some()
            && repaired.rows[1]
                .container_repair
                .finished_unix_seconds
                .is_some()
            && repaired.rows[1].salvage.state == AttemptState::NotAttempted,
    )?;
    let failed_sequence = salvage(
        &settings,
        vec![repaired.rows[1].clone()],
        false,
        &tx,
        &cancelled,
    )?;
    check(
        "A later salvage attempt retains the independent failed container repair history",
        failed_sequence.rows[0].status == SALVAGE_FAILED
            && failed_sequence.rows[0].container_repair == repaired.rows[1].container_repair
            && failed_sequence.rows[0].salvage.state == AttemptState::Failed
            && failed_sequence.rows[0]
                .salvage
                .started_unix_seconds
                .is_some()
            && failed_sequence.rows[0]
                .salvage
                .finished_unix_seconds
                .is_some(),
    )?;
    check(
        "Every source byte retained",
        paths
            .iter()
            .zip(&original_bytes)
            .all(|(path, bytes)| fs::read(path).is_ok_and(|read| read == *bytes)),
    )?;
    let text = fs::read_to_string(&repaired.report_path)
        .map_err(|e| error("Read health test report", e))?;
    check(
        "UTF-8 report records independent attempt states and en-GB",
        text.starts_with("Language: en-GB")
            && text.contains(SALVAGED)
            && text.contains(CONTAINER_REPAIR_FAILED)
            && text.contains("Container Repair attempt: Failed")
            && text.contains("Salvage attempt: Not Attempted")
            && text.contains("Missing bytes"),
    )?;
    let salvaged = salvage(
        &settings,
        vec![scanned.rows[0].clone()],
        false,
        &tx,
        &cancelled,
    )?;
    check(
        "Separate re-encoded salvage validates all tracks",
        salvaged.rows[0].status == SALVAGED
            && salvaged.rows[0].output_stream_count == scanned.rows[0].stream_count
            && salvaged.rows[0]
                .output_path
                .as_ref()
                .is_some_and(|p| p.is_file()),
    )?;
    // Corrupt only owned generated packet payloads, leaving the MP4 index and
    // later keyframes intact. This distinguishes a failed remux from a viable
    // tolerant decode/re-encode instead of testing salvage on clean input only.
    let packet_source = fixtures.join("packet-source.mp4");
    let packet_damaged = fixtures.join("packet-damaged.mp4");
    let mut generator = command("ffmpeg");
    generator
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "8",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "18",
            "-g",
            "24",
            "-keyint_min",
            "24",
            "-sc_threshold",
            "0",
            "-bf",
            "0",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-movflags",
            "+faststart",
        ])
        .arg(&packet_source);
    let generated = run_tool(generator, &cancelled, None, None, false)?;
    if generated.code != 0 {
        return Err(format!(
            "Generate indexed packet fixture: {}",
            generated.diagnostics
        ));
    }
    let packet_source_bytes =
        fs::read(&packet_source).map_err(|e| error("Read indexed packet fixture", e))?;
    let mut probe = command("ffprobe");
    probe
        .args([
            "-v",
            "error",
            "-show_packets",
            "-show_entries",
            "packet=stream_index,pts_time,pos,size,flags",
            "-of",
            "json",
        ])
        .arg(&packet_source);
    let packet_map = run_tool(probe, &cancelled, None, None, true)?;
    if packet_map.code != 0 || packet_map.stdout_truncated {
        return Err("The generated packet map was unavailable or exceeded its bound.".into());
    }
    let packet_map: Value = serde_json::from_slice(&packet_map.stdout)
        .map_err(|e| error("Read generated packet map", e))?;
    let packets = packet_map["packets"]
        .as_array()
        .ok_or("The generated packet map has no packets")?;
    let packet_time = |packet: &Value| {
        packet["pts_time"]
            .as_str()
            .and_then(|text| text.parse::<f64>().ok())
            .unwrap_or(-1.0)
    };
    let video = packets
        .iter()
        .find(|packet| {
            packet["stream_index"] == 0
                && (2.2..2.7).contains(&packet_time(packet))
                && !packet["flags"].as_str().unwrap_or("").contains('K')
        })
        .ok_or("No generated video packet was suitable for the bounded mutation")?;
    let audio = packets
        .iter()
        .find(|packet| packet["stream_index"] == 1 && (2.4..2.6).contains(&packet_time(packet)))
        .ok_or("No generated audio packet was suitable for the bounded mutation")?;
    check(
        "Generated corrupt-packet fixture retains later intact video keyframes",
        packets.iter().any(|packet| {
            packet["stream_index"] == 0
                && packet_time(packet) > 3.0
                && packet["flags"].as_str().unwrap_or("").contains('K')
        }),
    )?;
    let mut damaged_bytes = packet_source_bytes.clone();
    for (packet, is_video) in [(video, true), (audio, false)] {
        let start = packet["pos"]
            .as_str()
            .and_then(|text| text.parse::<usize>().ok())
            .ok_or("Invalid generated packet offset")?;
        let size = packet["size"]
            .as_str()
            .and_then(|text| text.parse::<usize>().ok())
            .ok_or("Invalid generated packet size")?;
        let end = start
            .checked_add(size)
            .ok_or("The generated packet extent overflowed")?;
        if start == 0 || size <= 8 || end > damaged_bytes.len() {
            return Err("The generated packet extent is outside its owned fixture.".into());
        }
        if is_video {
            damaged_bytes[start..start + 4].fill(0);
        } else {
            damaged_bytes[start..end].fill(0xff);
        }
    }
    fs::write(&packet_damaged, &damaged_bytes)
        .map_err(|e| error("Write bounded corrupt-packet fixture", e))?;
    let packet_scan = scan(
        &settings,
        vec![MediaItem {
            path: packet_damaged.clone(),
            size_bytes: damaged_bytes.len() as u64,
            ..Default::default()
        }],
        &tx,
        &cancelled,
    )?;
    check(
        "Corrupt H264 and AAC packets fail strict original decoding",
        packet_scan.rows[0].status == DAMAGED,
    )?;
    let packet_repair = repair(&settings, packet_scan.rows.clone(), &tx, &cancelled)?;
    check(
        "Container repair fails validation without claiming salvage was attempted",
        packet_repair.rows[0].status == CONTAINER_REPAIR_FAILED
            && packet_repair.rows[0].container_repair.state == AttemptState::Failed
            && packet_repair.rows[0]
                .container_repair
                .unverified_output_path
                .as_ref()
                .is_some_and(|path| path.is_file())
            && packet_repair.rows[0].salvage.state == AttemptState::NotAttempted,
    )?;
    let packet_salvage = salvage(
        &settings,
        packet_repair.rows.clone(),
        false,
        &tx,
        &cancelled,
    )?;
    check(
        "Salvage after failed container repair validates readable picture and sound beyond corruption",
        packet_salvage.rows[0].status == SALVAGED
            && packet_salvage.rows[0].salvage.state == AttemptState::Succeeded
            && packet_salvage.rows[0].container_repair == packet_repair.rows[0].container_repair
            && packet_salvage.rows[0].output_duration_seconds > 7.5
            && packet_salvage.rows[0].output_stream_count == 2
            && packet_salvage.rows[0].output_path
                == packet_salvage.rows[0].salvage.validated_output_path,
    )?;
    check(
        "Failed repair and successful salvage preserve every indexed source byte",
        fs::read(&packet_source).is_ok_and(|bytes| bytes == packet_source_bytes)
            && fs::read(&packet_damaged).is_ok_and(|bytes| bytes == damaged_bytes),
    )?;
    let mut gap_rows = Vec::new();
    for (name, filter) in [
        ("bounded-gap.mkv", "select=not(between(t\\,2\\,2.8))"),
        ("large-gap.mkv", "select=not(between(t\\,1\\,4.2))"),
    ] {
        let path = fixtures.join(name);
        let mut cmd = command("ffmpeg");
        cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-n", "-i"])
            .arg(&clean)
            .args([
                "-vf",
                filter,
                "-fps_mode:v",
                "passthrough",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "copy",
            ])
            .arg(&path);
        let generated = run_tool(cmd, &cancelled, None, None, false)?;
        if generated.code != 0 {
            return Err(format!(
                "Generate timestamp-gap fixture: {}",
                generated.diagnostics
            ));
        }
        gap_rows.push(HealthRow {
            path,
            status: DAMAGED.into(),
            ..Default::default()
        });
    }
    let false_tail = fixtures.join("inaccurate-tail-duration.mkv");
    let mut false_tail_bytes = clean_bytes.clone();
    let duration_offset = false_tail_bytes[..false_tail_bytes.len().min(4096)]
        .windows(3)
        .position(|part| part == [0x44, 0x89, 0x88])
        .ok_or("Generated Matroska fixture has no bounded eight-byte duration field")?
        + 3;
    false_tail_bytes[duration_offset..duration_offset + 8]
        .copy_from_slice(&3_600_000.0_f64.to_be_bytes());
    fs::write(&false_tail, &false_tail_bytes)
        .map_err(|e| error("Create inaccurate duration fixture", e))?;
    let (tail_probe, _) = inspect(&false_tail, &cancelled)?;
    gap_rows.push(HealthRow {
        path: false_tail,
        status: DAMAGED.into(),
        ..Default::default()
    });
    let gaps = salvage(&settings, gap_rows, true, &tx, &cancelled)?;
    check(
        "Bounded internal gap concealment produces a validated separate output",
        gaps.rows[0].status == SALVAGED
            && !gaps.rows[0].concealed_ranges.is_empty()
            && gaps.rows[0]
                .output_path
                .as_ref()
                .is_some_and(|p| p.is_file()),
    )?;
    check(
        "Large timestamp gaps refuse concealment without padding",
        gaps.rows[1].status == SALVAGE_FAILED
            && gaps.rows[1].salvage.state == AttemptState::Failed
            && gaps.rows[1].output_path.is_none()
            && gaps.rows[1].details.contains("Concealment refused"),
    )?;
    check(
        "Inaccurate reported tail is never padded to container duration",
        gaps.rows[2].status == SALVAGED
            && number(&tail_probe["format"]["duration"]) > 1000.0
            && gaps.rows[2].output_duration_seconds < 10.0,
    )?;
    check(
        "Salvage retains every original source byte",
        paths
            .iter()
            .zip(&original_bytes)
            .all(|(path, bytes)| fs::read(path).is_ok_and(|read| read == *bytes)),
    )?;
    let mut merged = repaired.clone();
    merged.rows[0].details.push_str("\nTest avoid decision");
    save_report(
        &merged,
        &[merged.rows[0].path.to_string_lossy().into_owned()],
    )?;
    let text = fs::read_to_string(&merged.report_path)
        .map_err(|e| error("Read updated health report", e))?;
    check(
        "Avoid decision saved in report",
        text.contains("Compression decision: avoid this original"),
    )?;
    let collision = fixtures.join("do-not-overwrite.bin");
    fs::write(&collision, b"preserve me").map_err(|e| error("Create collision test", e))?;
    let (mut source, _) = source_guard(&clean)?;
    check(
        "Existing snapshot destination preserved",
        snapshot(
            &mut source,
            &collision,
            clean_bytes.len() as u64,
            &cancelled,
            0,
            None,
        )
        .is_err()
            && fs::read(&collision).is_ok_and(|v| v == b"preserve me"),
    )?;
    drop(source);
    let mut writer = OpenOptions::new()
        .write(true)
        .open(&clean)
        .map_err(|e| error("Open synthetic active-download fixture", e))?;
    check("Active writer is refused", source_guard(&clean).is_err())?;
    writer.flush().map_err(|e| error("Flush test writer", e))?;
    drop(writer);
    let mut insufficient = settings.clone();
    insufficient.reserve_gib = (free_bytes(&root)? as f64 / 1073741824.0) + 1.0;
    let refused = repair(
        &insufficient,
        vec![scanned.rows[2].clone()],
        &tx,
        &cancelled,
    )?;
    check(
        "Working reserve enforced before repair",
        refused.rows[0].status == CONTAINER_REPAIR_FAILED
            && refused.rows[0].container_repair.state == AttemptState::Failed
            && refused.rows[0]
                .details
                .contains("Insufficient working-drive space"),
    )?;
    let previous_output = salvaged.rows[0].output_path.clone();
    let previous_salvage = salvaged.rows[0].salvage.clone();
    let after_failed_repair = repair(
        &insufficient,
        vec![salvaged.rows[0].clone()],
        &tx,
        &cancelled,
    )?;
    check(
        "Failed container repair preserves the validated salvage output and independent salvage history",
        after_failed_repair.rows[0].container_repair.state == AttemptState::Failed
            && after_failed_repair.rows[0].salvage == previous_salvage
            && after_failed_repair.rows[0].output_path == previous_output
            && previous_output.as_ref().is_some_and(|p| p.is_file()),
    )?;
    let after_failed_salvage = salvage(
        &insufficient,
        vec![after_failed_repair.rows[0].clone()],
        false,
        &tx,
        &cancelled,
    )?;
    check(
        "A later failed salvage retains its earlier validated output",
        after_failed_salvage.rows[0].salvage.state == AttemptState::Failed
            && after_failed_salvage.rows[0].salvage.validated_output_path == previous_output
            && after_failed_salvage.rows[0].output_path == previous_output
            && after_failed_salvage.rows[0].container_repair
                == after_failed_repair.rows[0].container_repair
            && after_failed_salvage.rows[0].output_duration_seconds
                == salvaged.rows[0].output_duration_seconds
            && after_failed_salvage.rows[0].output_stream_count
                == salvaged.rows[0].output_stream_count,
    )?;
    cancelled.store(true, Ordering::SeqCst);
    let stopped_report = repair(&settings, vec![scanned.rows[2].clone()], &tx, &cancelled)?;
    check(
        "Stopped operation saves partial report",
        stopped_report.stopped
            && !stopped_report.completed
            && stopped_report.rows[0].status == STOPPED
            && stopped_report.report_path.is_file(),
    )?;
    check(
        "Cancellation before a container repair leaves both operations not attempted",
        stopped_report.rows[0].container_repair == scanned.rows[2].container_repair
            && stopped_report.rows[0].salvage == scanned.rows[2].salvage,
    )?;
    let stopped_salvage = salvage(
        &settings,
        vec![
            scanned.rows[0].clone(),
            after_failed_salvage.rows[0].clone(),
        ],
        false,
        &tx,
        &cancelled,
    )?;
    check(
        "Cancellation before salvage preserves fresh and existing attempt history",
        stopped_salvage.rows[0].salvage.state == AttemptState::NotAttempted
            && stopped_salvage.rows[0]
                .salvage
                .started_unix_seconds
                .is_none()
            && stopped_salvage.rows[1].salvage == after_failed_salvage.rows[0].salvage
            && stopped_salvage.rows[1].container_repair
                == after_failed_salvage.rows[0].container_repair
            && stopped_salvage.rows[1].output_path == previous_output,
    )?;
    let mut legacy = serde_json::to_value(&scanned.rows[0])
        .map_err(|e| error("Serialise legacy row fixture", e))?;
    let object = legacy
        .as_object_mut()
        .ok_or("Legacy row fixture is not an object")?;
    object.remove("container_repair");
    object.remove("salvage");
    let legacy: HealthRow =
        serde_json::from_value(legacy).map_err(|e| error("Read legacy row fixture", e))?;
    check(
        "Legacy missing attempt history is unknown rather than not attempted",
        legacy.container_repair.state == AttemptState::Unknown
            && legacy.salvage.state == AttemptState::Unknown,
    )?;
    let events = rx
        .try_iter()
        .filter_map(|event| {
            if let Event::Progress(value) = event {
                Some(value)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    check(
        "Per-row recovery events distinguish started attempts and final unchanged cancelled rows",
        events.iter().any(|event| {
            event["Event"] == "HealthAttemptStarted"
                && event["RecoveryKind"] == "ContainerRepair"
                && event["RecoveryState"] == "InProgress"
        }) && events.iter().any(|event| {
            event["Event"] == "HealthAttemptStarted"
                && event["RecoveryKind"] == "Salvage"
                && event["RecoveryState"] == "InProgress"
        }) && events.iter().any(|event| {
            event["Event"] == "HealthAttemptFinished"
                && event["RecoveryState"] == "NotAttempted"
                && event["Row"]["salvage"]["started_unix_seconds"].is_null()
        }),
    )?;
    let discovery = discovery_failure(
        &settings,
        "Synthetic directory discovery interruption",
        true,
    )?;
    check(
        "Interrupted discovery produces a report",
        discovery.stopped
            && !discovery.completed
            && fs::read_to_string(&discovery.report_path).is_ok_and(|text| {
                text.contains("Synthetic directory discovery interruption")
                    && text.contains("Completed: false")
            }),
    )?;
    let cleanup_work = root.join("cleanup-work");
    let cleanup_archive = root.join("cleanup-reports");
    let seed_report = |name: &str, completed: bool, was_stopped: bool| -> Result<PathBuf> {
        let folder = cleanup_work.join("health-runs").join(name);
        fs::create_dir_all(&folder).map_err(|e| error("Create generated cleanup run", e))?;
        let mut report = report(&folder, "Full video integrity scan");
        report.completed = completed;
        report.stopped = was_stopped;
        report.rows.push(HealthRow {
            details: "Generated report preservation: 日本語, café, colour.".into(),
            ..scanned.rows[0].clone()
        });
        save_report(&report, &[])?;
        Ok(folder)
    };
    let completed_run = seed_report("101-1", true, false)?;
    let stopped_run = seed_report("102-1", false, true)?;
    let pending_run = seed_report("103-1", false, false)?;
    let media_run = seed_report("104-1", true, false)?;
    let unknown_run = seed_report("105-1", true, false)?;
    let collision_run = seed_report("106-1", true, false)?;
    let completed_bytes = fs::read(completed_run.join("Video integrity report.txt"))
        .map_err(|e| error("Read completed cleanup fixture", e))?;
    let stopped_bytes = fs::read(stopped_run.join("Video integrity report.txt"))
        .map_err(|e| error("Read stopped cleanup fixture", e))?;
    fs::write(
        media_run.join("validated-copy.mkv"),
        b"generated validated output receipt",
    )
    .map_err(|e| error("Write generated recovery output", e))?;
    fs::write(
        media_run.join("unverified-copy.mkv"),
        b"generated unverified output receipt",
    )
    .map_err(|e| error("Write generated recovery output", e))?;
    fs::write(
        unknown_run.join("unknown.bin"),
        b"preserve unknown contents",
    )
    .map_err(|e| error("Write unknown cleanup fixture", e))?;
    let collision_archive = cleanup_archive.join("106-1");
    fs::create_dir_all(&collision_archive)
        .map_err(|e| error("Create archive collision fixture", e))?;
    fs::write(
        collision_archive.join("Video integrity report.txt"),
        b"different archive must remain",
    )
    .map_err(|e| error("Write archive collision fixture", e))?;
    let active_settings = Settings {
        work: cleanup_work.to_string_lossy().into_owned(),
        ..settings.clone()
    };
    let active_run = run_folder(&active_settings)?;
    let active_path = active_run.path.clone();
    let mut active_report = report(&active_run, "Full video integrity scan");
    active_report.completed = true;
    save_report(&active_report, &[])?;
    let cleanup_cancelled = AtomicBool::new(true);
    check(
        "Cancelled exit cleanup leaves reports in place",
        cleanup_finished_runs_to(&cleanup_work, &cleanup_archive, &cleanup_cancelled).is_err()
            && completed_run.join("Video integrity report.txt").is_file()
            && !cleanup_archive.join("101-1").exists(),
    )?;
    cleanup_cancelled.store(false, Ordering::SeqCst);
    let cleaned = cleanup_finished_runs_to(&cleanup_work, &cleanup_archive, &cleanup_cancelled)?;
    check(
        "Exit cleanup archives completed and stopped reports without changing en-GB bytes",
        cleaned.removed_files == 2
            && !completed_run.exists()
            && !stopped_run.exists()
            && fs::read(
                cleanup_archive
                    .join("101-1")
                    .join("Video integrity report.txt"),
            )
            .is_ok_and(|bytes| bytes == completed_bytes)
            && fs::read(
                cleanup_archive
                    .join("102-1")
                    .join("Video integrity report.txt"),
            )
            .is_ok_and(|bytes| bytes == stopped_bytes),
    )?;
    check(
        "Exit cleanup preserves validated and unverified recovery media",
        fs::read(media_run.join("validated-copy.mkv"))
            .is_ok_and(|bytes| bytes == b"generated validated output receipt")
            && fs::read(media_run.join("unverified-copy.mkv"))
                .is_ok_and(|bytes| bytes == b"generated unverified output receipt")
            && media_run.join("Video integrity report.txt").is_file(),
    )?;
    check(
        "Exit cleanup preserves pending and unknown run contents",
        pending_run.join("Video integrity report.txt").is_file()
            && unknown_run.join("Video integrity report.txt").is_file()
            && fs::read(unknown_run.join("unknown.bin"))
                .is_ok_and(|bytes| bytes == b"preserve unknown contents"),
    )?;
    check(
        "Exit cleanup preserves active runs and refuses archive mismatches",
        active_path.join("active.lock").is_file()
            && active_report.report_path.is_file()
            && collision_run.join("Video integrity report.txt").is_file()
            && fs::read(collision_archive.join("Video integrity report.txt"))
                .is_ok_and(|bytes| bytes == b"different archive must remain"),
    )?;
    drop(active_run);
    let after_active =
        cleanup_finished_runs_to(&cleanup_work, &cleanup_archive, &cleanup_cancelled)?;
    check(
        "Exit cleanup resumes safely after active run ends",
        after_active.removed_files == 1
            && !active_path.exists()
            && cleanup_archive
                .join(
                    active_path
                        .file_name()
                        .ok_or("Generated active run has no name")?,
                )
                .join("Video integrity report.txt")
                .is_file(),
    )?;
    let live_cancel = Arc::new(AtomicBool::new(false));
    let request = Arc::clone(&live_cancel);
    let canceller = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        request.store(true, Ordering::SeqCst);
    });
    let mut live = command("ffmpeg");
    live.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-re",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=12",
        "-t",
        "30",
        "-f",
        "null",
        "NUL",
    ]);
    let started = Instant::now();
    let live_result = run_tool(live, &live_cancel, None, None, false);
    let _ = canceller.join();
    check(
        "Active media child stops and is waited for",
        live_result.is_err_and(|e| e == STOPPED) && started.elapsed() < Duration::from_secs(5),
    )?;
    let cancelled = AtomicBool::new(false);
    let saved = load_recovery_records(&settings, &cancelled)?;
    let row = saved
        .rows
        .iter()
        .find(|row| row.path == packet_damaged && row.recovery_pair.is_some())
        .ok_or("The validated recovery copy could not be reopened from job storage")?;
    check(
        "Saved recovery reopens with verified source and output",
        still_verified(row, &cancelled),
    )?;
    let settings = Settings {
        container: "mp4".into(),
        min_saving_percent: 0.0,
        crf: 38,
        preset: "veryfast".into(),
        include_efficient_codecs: true,
        ..settings
    };
    let originals = [packet_damaged.clone(), truncated.clone()];
    let generated_bytes = originals
        .iter()
        .map(fs::read)
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|failure| error("Read generated originals before compression", failure))?;
    let mut controller = crate::backend::Controller::new();
    let items = originals
        .iter()
        .map(|path| MediaItem {
            path: path.clone(),
            ..Default::default()
        })
        .collect();
    controller.start_review_and_fix(settings.clone(), items)?;
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut compressed = None;
    loop {
        for event in controller.poll() {
            match event {
                Event::HealthFinished(report) => compressed = Some(report),
                Event::Failed(reason) => return Err(reason),
                _ => {}
            }
        }
        if !controller.is_busy() {
            break;
        }
        if Instant::now() >= deadline {
            controller.stop()?;
            return Err(
                "The generated recovery compression did not finish within the test budget.".into(),
            );
        }
        thread::sleep(Duration::from_millis(15));
    }
    let mut compressed = compressed.ok_or("The generated batch produced no recovery report.")?;
    for original in &originals {
        let row = compressed
            .rows
            .iter()
            .find(|row| &row.path == original)
            .ok_or("A selected original is missing from the recovery report.")?;
        let receipt = row.compressed_recovery().ok_or_else(|| {
            row.recovery_compression_note
                .clone()
                .unwrap_or_else(|| "A selected recovery produced no compression receipt.".into())
        })?;
        let (metadata, diagnostics) = inspect(&receipt.pair.output_path, &cancelled)?;
        check(
            "Selected recovery copy uses MP4 and the CPU HEVC profile",
            diagnostics.is_empty()
                && receipt
                    .pair
                    .output_path
                    .extension()
                    .is_some_and(|ext| ext == "mp4")
                && metadata["format"]["format_name"]
                    .as_str()
                    .is_some_and(|names| names.split(',').any(|name| name == "mp4"))
                && metadata["streams"].as_array().is_some_and(|streams| {
                    streams.iter().any(|stream| {
                        stream["codec_type"] == "video" && stream["codec_name"] == "hevc"
                    })
                }),
        )?;
    }
    check(
        "Compression retains both source files unchanged and produces two reviewable copies",
        compressed.completed
            && compressed.rows.len() == 2
            && originals
                .iter()
                .zip(&generated_bytes)
                .all(|(path, bytes)| fs::read(path).is_ok_and(|read| &read == bytes)),
    )?;
    let recorded_outputs: Vec<_> = compressed
        .rows
        .iter()
        .map(|row| row.compressed_recovery().unwrap().pair.output_path.clone())
        .collect();
    compression::compress_recoveries(&settings, &mut compressed, &tx, &cancelled);
    check(
        "The same settings reuse both verified compressed copies",
        compressed
            .rows
            .iter()
            .zip(&recorded_outputs)
            .all(|(row, output)| {
                row.compressed_recovery()
                    .is_some_and(|receipt| &receipt.pair.output_path == output)
            }),
    )?;
    let saved = load_recovery_records(&settings, &cancelled)?;
    check(
        "Both compressed results are available after reopening job storage",
        saved
            .rows
            .iter()
            .filter(|row| originals.contains(&row.path) && row.compressed_recovery().is_some())
            .count()
            == 2,
    )?;
    let row = saved
        .rows
        .iter()
        .find(|row| row.path == packet_damaged)
        .ok_or("The selected recovery could not be reopened.")?;
    let copy = row
        .compressed_recovery()
        .ok_or("The generated compression result is missing.")?
        .pair
        .output_path
        .clone();
    let original_bytes = fs::read(&row.path).map_err(|e| error("Read generated original", e))?;
    let mut retry = HealthReport {
        rows: vec![row.clone()],
        ..Default::default()
    };
    let demanding = Settings {
        container: "mkv".into(),
        min_saving_percent: 99.9,
        ..settings.clone()
    };
    compression::compress_recoveries(&demanding, &mut retry, &tx, &cancelled);
    let mut retried =
        read_recovery_record(&recovery_record_path(row.output_path.as_ref().unwrap()))?
            .ok_or("The failed recovery compression lost its record.")?;
    check(
        "Failed changed profile keeps the earlier MP4 accessible and blocks replacement after restart",
        retried
            .recovery_compression_note
            .as_ref()
            .is_some_and(|note| note.to_lowercase().contains("saving"))
            && retried.compressed_recovery().is_none()
            && retried.reviewed_recovery_pair(&copy).is_none()
            && retried
                .recorded_compressed_recovery()
                .is_some_and(|receipt| {
                    receipt.pair.output_path == copy
                        && receipt.profile_label().contains("MP4 · HEVC · CRF 38")
                })
            && approve_recovered_video(&settings, row.clone(), &copy, false, &tx, &cancelled)
                .is_err()
            && validate_legacy_recovery(
                &settings,
                row.clone(),
                row.output_path.as_ref().unwrap(),
                &tx,
                &cancelled,
            )
            .is_err()
            && fs::read(&row.path).is_ok_and(|bytes| bytes == original_bytes),
    )?;
    retry.rows = vec![retried];
    compression::compress_recoveries(&settings, &mut retry, &tx, &cancelled);
    retried = retry.rows.remove(0);
    check(
        "Retrying the earlier settings reuses the verified matching output",
        retried
            .compressed_recovery()
            .is_some_and(|receipt| receipt.pair.output_path == copy)
            && retried.recovery_compression_note.is_none(),
    )?;
    let different_work = Settings {
        work: root
            .join("other-current-storage")
            .to_string_lossy()
            .into_owned(),
        ..settings.clone()
    };
    let approved =
        approve_recovered_video(&different_work, row.clone(), &copy, false, &tx, &cancelled)?;
    check(
        "A reopened recovery uses its original job storage after settings change and retains the original backup",
        approved
            .original_backup
            .as_ref()
            .and_then(|backup| fs::read(backup).ok())
            .as_ref()
            == Some(&original_bytes)
            && approved
                .approved_replacement
                .as_ref()
                .zip(fs::read(&copy).ok())
                .is_some_and(|(target, expected)| {
                    target.extension().is_some_and(|ext| ext == "mp4")
                        && fs::read(target).is_ok_and(|returned| returned == expected)
                }),
    )?;
    let reopened = load_recovery_records(&settings, &cancelled)?;
    check(
        "Completed replacement and its backup reopen after approval",
        reopened.rows.iter().any(|row| {
            row.path == approved.path
                && row.approved_replacement == approved.approved_replacement
                && row.original_backup == approved.original_backup
        }),
    )?;
    // Restore exactly the summary bytes available if the process exited
    // after the return committed, before it could save the approved row.
    save_recovery_record(row)?;
    let mut stale = HealthReport {
        rows: vec![row.clone()],
        ..Default::default()
    };
    compression::compress_recoveries(&demanding, &mut stale, &tx, &cancelled);
    check(
        "A stale second window cannot overwrite a committed approval with a new compression attempt",
        stale.rows[0]
            .recovery_compression_note
            .as_deref()
            .is_some_and(|note| note.contains("already finished"))
            && approve_recovered_video(&settings, row.clone(), &copy, false, &tx, &cancelled)
                .is_err(),
    )?;
    let resumed = load_recovery_records(&settings, &cancelled)?;
    let persisted = read_recovery_record(&recovery_record_path(row.output_path.as_ref().unwrap()))?
        .ok_or("The reconstructed approval was not saved.")?;
    check(
        "A completed replacement survives a crash before the recovery summary is saved",
        resumed.rows.iter().any(|restored| {
            restored.path == row.path
                && restored.approved_replacement == approved.approved_replacement
                && restored.original_backup == approved.original_backup
        }) && persisted.approved_replacement == approved.approved_replacement
            && persisted.original_backup == approved.original_backup
            && persisted.reviewed_recovery_pair(&copy).is_none(),
    )?;
    let removed =
        remove_recovery_original_backup(&different_work, approved.clone(), &tx, &cancelled)?;
    check(
        "Removing a previously retained original backup preserves the verified replacement",
        removed.original_backup_removed
            && removed.original_backup.is_none()
            && approved
                .original_backup
                .as_ref()
                .is_some_and(|path| !path.exists())
            && removed
                .approved_replacement
                .as_ref()
                .zip(fs::read(&copy).ok())
                .is_some_and(|(target, expected)| {
                    fs::read(target).is_ok_and(|bytes| bytes == expected)
                }),
    )?;
    // A crash can leave the previous health summary after backup removal.
    save_recovery_record(&approved)?;
    let restored = load_recovery_records(&settings, &cancelled)?;
    check(
        "Reopening a saved approval records the backup removal without resurrecting its old path",
        restored.rows.iter().any(|row| {
            row.path == approved.path
                && row.original_backup_removed
                && row.original_backup.is_none()
                && row.approved_replacement == approved.approved_replacement
        }),
    )?;
    let original_mp4 = fixtures.join("recovered-800p.mp4");
    let mut generate = command("ffmpeg");
    generate
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x800:rate=12",
            "-t",
            "1",
            "-c:v",
            "libx265",
            "-crf",
            "8",
            "-preset",
            "ultrafast",
            "-x265-params",
            "pools=2:frame-threads=1",
            "-tag:v",
            "hvc1",
        ])
        .arg(&original_mp4);
    if run_tool(generate, &cancelled, None, None, false)?.code != 0 {
        return Err("Could not generate the MP4 recovery fixture.".into());
    }
    let source_hash = crate::backend::hash_reader(
        &mut File::open(&original_mp4).map_err(|e| error("Read generated MP4", e))?,
        &cancelled,
        |_| {},
    )?;
    let seeded = HealthRow {
        path: original_mp4.clone(),
        status: DAMAGED.into(),
        ..Default::default()
    };
    let mut recovered = repair(&settings, vec![seeded], &tx, &cancelled)?;
    let keep = Settings {
        container: "original".into(),
        max_height: 0,
        include_efficient_codecs: false,
        ..settings.clone()
    };
    compression::compress_recoveries(&keep, &mut recovered, &tx, &cancelled);
    let keep_copy = recovered.rows[0].compressed_recovery().ok_or_else(|| {
        format!(
            "Keep Original recovery failed: {:?}",
            recovered.rows[0].recovery_compression_note
        )
    })?;
    let probe = inspect(&keep_copy.pair.output_path, &cancelled)?.0;
    check(
        "Keep Original produces MP4 from a repaired MP4 using a verified MKV intermediate",
        keep_copy.pair.target_path == original_mp4
            && probe["format"]["format_name"]
                .as_str()
                .is_some_and(|list| list.split(',').any(|name| name == "mp4"))
            && probe["streams"][0]["height"] == 800,
    )?;
    let resized = Settings {
        container: "mkv".into(),
        max_height: 720,
        ..keep
    };
    compression::compress_recoveries(&resized, &mut recovered, &tx, &cancelled);
    let scaled = recovered.rows[0].compressed_recovery().ok_or_else(|| {
        format!(
            "720p recovery failed: {:?}",
            recovered.rows[0].recovery_compression_note
        )
    })?;
    let probe = inspect(&scaled.pair.output_path, &cancelled)?.0;
    check(
        "Recovered HEVC MP4 observes the 720p limit and leaves the original bytes intact",
        scaled.pair.target_path == original_mp4.with_extension("mkv")
            && probe["streams"][0]["height"] == 720
            && source_hash
                == crate::backend::hash_reader(
                    &mut File::open(&original_mp4).map_err(|e| error("Read generated MP4", e))?,
                    &cancelled,
                    |_| {},
                )?,
    )?;
    let resized_output = scaled.pair.output_path.clone();
    let resized_target = scaled.pair.target_path.clone();
    let committed = approve_recovered_video(
        &resized,
        recovered.rows.remove(0),
        &resized_output,
        true,
        &tx,
        &cancelled,
    )?;
    check(
        "Approval with backup removal keeps the verified replacement and local recovery copy",
        committed.original_backup_removed
            && committed.original_backup.is_none()
            && committed.approved_replacement == Some(resized_target.clone())
            && fs::read(&resized_target)
                .ok()
                .zip(fs::read(&resized_output).ok())
                .is_some_and(|(target, saved)| target == saved),
    )?;
    Ok(
        json!({"Language":"en-GB","Checks":checks,"Passed":true,"ReportPath":repaired.report_path,"TestRoot":root}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inconclusive_scans_do_not_admit_automatic_repair() {
        let mut row = HealthRow {
            status: UNCHECKED.into(),
            details: "Inspection incomplete. Retry the integrity scan.".into(),
            ..Default::default()
        };
        assert!(row.recovery_blocked() && !row.can_auto_recover());
        row.status = DAMAGED.into();
        row.details = "Decoder reported damaged pictures".into();
        assert!(row.can_auto_recover());
    }
    #[test]
    fn saved_recoveries_keep_historical_backups_separate_and_failed_records_retryable() {
        let work = std::env::temp_dir().join(format!(
            "mf-recovery-identity-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = work.join("health-runs");
        let source = work.join("source.wmv");
        let mut saved = Vec::new();
        for run in ["100-1", "200-1", "300-1"] {
            let folder = root.join(run);
            fs::create_dir_all(&folder).unwrap();
            let output = folder.join("copy.mkv");
            let pair = crate::return_outputs::RecordedPair {
                audio_repair_stream: None,
                original_path: source.clone(),
                original_length: 10,
                original_sha256: "A".repeat(64),
                output_path: output.clone(),
                output_length: 5,
                output_sha256: "B".repeat(64),
                target_path: source.with_extension("mkv"),
            };
            let row = HealthRow {
                path: source.clone(),
                output_path: Some(output),
                recovery_pair: Some(pair),
                approved_replacement: (run != "300-1").then(|| source.with_extension("mkv")),
                original_backup: (run == "100-1").then(|| work.join("retained.backup")),
                original_backup_removed: run == "200-1",
                ..Default::default()
            };
            save_recovery_record(&row).unwrap();
            saved.push(row);
        }
        let settings = Settings {
            work: work.display().to_string(),
            ..Default::default()
        };
        let report = load_recovery_records(&settings, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].output_path, saved[2].output_path);
        assert_eq!(report.retained_backup_rows.len(), 1);
        assert_eq!(
            report.retained_backup_rows[0].original_backup,
            saved[0].original_backup
        );
        let latest = saved.pop().unwrap();
        let path = recovery_record_path(latest.output_path.as_ref().unwrap());
        let block = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        for status in [REMUXED, SALVAGED] {
            let mut pending = latest.clone();
            pending.status = status.into();
            record_new_recovery(&mut pending, &tx);
            assert_eq!(pending.status, RECOVERY_RECORD_PENDING);
            assert!(pending.recovery_pair.is_none());
            assert!(
                pending
                    .reviewed_recovery_pair(pending.output_path.as_ref().unwrap())
                    .is_none()
            );
            assert!(!pending.can_auto_recover());
            let mut report = super::report(&root.join("300-1"), REPAIR_OPERATION);
            report.rows.push(pending);
            save_report(&report, &[]).unwrap();
            // Only the text report is readable while the sidecar remains locked.
            let loaded = load_recovery_records(&settings, &AtomicBool::new(false)).unwrap();
            let mut reloaded = loaded.rows.into_iter().next().unwrap();
            assert_eq!(reloaded.status, RECOVERY_RECORD_PENDING);
            let mut pair = latest.recovery_pair.clone().unwrap();
            require_pending_pair(&reloaded, &pair).unwrap();
            pair.original_sha256.push('0');
            assert!(require_pending_pair(&reloaded, &pair).is_err());
            pair.original_sha256.pop();
            pair.output_length += 1;
            assert!(require_pending_pair(&reloaded, &pair).is_err());
            assert_eq!(reloaded.output_path, latest.output_path);
            assert_eq!(loaded.retained_backup_rows.len(), 1);
            restore_recorded_status(&mut reloaded);
            assert_eq!(reloaded.status, status);
        }
        drop(block);
        fs::remove_file(path).unwrap();
        fs::remove_file(root.join("300-1").join("Video integrity report.txt")).unwrap();
        for row in saved {
            let output = row.output_path.unwrap();
            fs::remove_file(recovery_record_path(&output)).unwrap();
        }
        for run in ["100-1", "200-1", "300-1"] {
            fs::remove_dir(root.join(run)).unwrap();
        }
        fs::remove_dir(root).unwrap();
        fs::remove_dir(work).unwrap();
    }
    #[test]
    fn recovery_operations_never_promote_copy_or_validation_percent_into_overall_progress() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut tracker = crate::work_progress::Tracker::default();
        for (operation, done, expected) in [
            ("Copying recovery snapshot", 1000.0, 1000.0),
            ("Creating separate repair copy", 0.0, 100.0),
            ("Validating repair copy", 25.0, 100.0),
        ] {
            let p = Progress {
                tx: &tx,
                operation,
                path: Path::new("generated-recovery-input"),
                index: 0,
                count: 1,
                expected,
                batch: None,
                operation_only: true,
            };
            let (mut file, mut batch) = (
                crate::eta::Estimator::default(),
                crate::eta::Estimator::default(),
            );
            progress_for_context(&p, done, 20.0, &mut file, &mut batch, 0);
            let Event::Progress(value) = rx.try_recv().unwrap() else {
                panic!("Expected synthetic recovery progress.")
            };
            assert_eq!(value["ProgressVersion"], 2);
            assert_eq!(value["ProgressStep"], operation);
            for field in [
                "FilePercent",
                "BatchPercent",
                "FileSecondsRemaining",
                "BatchSecondsRemaining",
            ] {
                assert!(value[field].is_null(), "Recovery {field} was invented.");
            }
            let snapshot = tracker.update(&value, 0, 20.0);
            assert!(snapshot.file_percent.is_none() && snapshot.batch_percent.is_none());
            assert!(snapshot.file_eta.is_none() && snapshot.batch_eta.is_none());
            assert_eq!(
                snapshot.stage_percent,
                Some(if done >= expected {
                    99.9
                } else {
                    done / expected * 100.0
                })
            );
        }
    }
    #[test]
    fn recovery_with_unknown_duration_reports_indeterminate_operation_progress() {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = Progress {
            tx: &tx,
            operation: "Validating generated recovery copy",
            path: Path::new("generated-recovery-input"),
            index: 1,
            count: 2,
            expected: 0.0,
            batch: None,
            operation_only: true,
        };
        let (mut file, mut batch) = (
            crate::eta::Estimator::default(),
            crate::eta::Estimator::default(),
        );
        progress_for_context(&p, 50.0, 20.0, &mut file, &mut batch, 0);
        let Event::Progress(value) = rx.try_recv().unwrap() else {
            panic!("Expected synthetic recovery progress.")
        };
        assert!(value["PhasePercent"].is_null() && value["PhaseSecondsRemaining"].is_null());
        assert_eq!(value["CompletedFiles"], 1);
        assert_eq!(value["TotalFiles"], 2);
        assert_eq!(value["ActiveElapsedSeconds"], 20.0);
    }
    #[test]
    fn cpu_budget_revision_relearns_file_and_batch_decode_estimates() {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = Progress {
            tx: &tx,
            operation: "Checking generated decode",
            path: Path::new("generated-input"),
            index: 0,
            count: 4,
            expected: 1000.0,
            batch: Some(BatchEstimate {
                completed_seconds: 0.0,
                total_seconds: 4000.0,
            }),
            operation_only: false,
        };
        let (mut file, mut batch) = (
            crate::eta::Estimator::default(),
            crate::eta::Estimator::default(),
        );
        let latest = || {
            rx.try_iter()
                .filter_map(|event| {
                    if let Event::Progress(value) = event {
                        Some(value)
                    } else {
                        None
                    }
                })
                .last()
                .unwrap()
        };
        for elapsed in 0..=30 {
            progress_for_context(
                &p,
                elapsed as f64 * 4.0,
                elapsed as f64,
                &mut file,
                &mut batch,
                0,
            );
        }
        assert!(latest()["FileSecondsRemaining"].as_i64().is_some());
        progress_for_context(&p, 121.0, 31.0, &mut file, &mut batch, 1);
        let changed = latest();
        for field in [
            "FileSecondsRemaining",
            "BatchSecondsRemaining",
            "FileEtaLowerSeconds",
            "FileEtaUpperSeconds",
            "BatchEtaLowerSeconds",
            "BatchEtaUpperSeconds",
        ] {
            assert!(
                changed[field].is_null(),
                "Old {field} survived the changed CPU budget."
            );
        }
        for elapsed in 32..=45 {
            progress_for_context(
                &p,
                90.0 + elapsed as f64,
                elapsed as f64,
                &mut file,
                &mut batch,
                1,
            );
            assert!(latest()["BatchSecondsRemaining"].is_null());
        }
        progress_for_context(&p, 136.0, 46.0, &mut file, &mut batch, 1);
        let fresh = latest();
        assert_eq!(fresh["FileSecondsRemaining"], 864);
        assert_eq!(fresh["BatchSecondsRemaining"], 3864);
    }
    #[test]
    fn cleanup_accepts_only_recognised_terminal_integrity_reports() {
        let header = "Language: en-GB\r\nVideo Compression : video integrity and repair report\r\nOperation: Full video integrity scan\r\nCompleted: true\r\nStopped: false\r\nCreated/updated: 123 seconds since the Unix epoch (UTC)\r\n\r\nGenerated report body.\r\n";
        assert!(terminal_health_header(header.as_bytes()));
        assert!(terminal_health_header(
            header.replace("Video Compression :", "EncBy :").as_bytes()
        ));
        assert!(terminal_health_header(
            header
                .replace("Video Compression :", "Media Foundry :")
                .as_bytes()
        ));
        for operation in [
            RECHECK_OPERATION,
            LOCATED_SCAN_OPERATION,
            AUTOMATIC_RECOVERY_OPERATION,
        ] {
            let current = header.replace(FULL_SCAN_OPERATION, operation);
            assert!(terminal_health_header(current.as_bytes()), "{operation}");
            assert!(
                !terminal_health_header(
                    current
                        .replace("Completed: true", "Completed: false")
                        .as_bytes()
                ),
                "{operation}"
            );
        }
        assert!(terminal_health_header(
            header
                .replace(
                    "Completed: true\r\nStopped: false",
                    "Completed: false\r\nStopped: true"
                )
                .as_bytes()
        ));
        assert!(!terminal_health_header(
            header
                .replace("Completed: true", "Completed: false")
                .as_bytes()
        ));
        assert!(!terminal_health_header(
            header
                .replace("Full video integrity scan", "Unrecognised operation")
                .as_bytes()
        ));
        assert!(!terminal_health_header(
            header
                .replace("Language: en-GB", "Language: unknown")
                .as_bytes()
        ));
        assert!(recognised_health_run(Path::new("123456789-123")));
        assert!(!recognised_health_run(Path::new("personal-folder")));
        assert!(!recognised_health_run(Path::new("123-1-extra")));
    }
    #[test]
    fn completed_report_cleanup_verifies_archives_and_preserves_mismatches() {
        let allowed = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("health-cleanup-tests");
        let root = allowed.join(format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let work = root.join("work");
        let archive = root.join("archive");
        let folder = work.join("health-runs").join("123-1");
        fs::create_dir_all(&folder).unwrap();
        let mut report = report(&folder, "Full video integrity scan");
        report.completed = true;
        save_report(&report, &[]).unwrap();
        let original = fs::read(&report.report_path).unwrap();
        let target = archive.join("123-1");
        fs::create_dir_all(&target).unwrap();
        let target_report = target.join("Video integrity report.txt");
        fs::write(&target_report, b"unrelated archive").unwrap();
        let cancelled = AtomicBool::new(false);
        let result = cleanup_finished_runs_to(&work, &archive, &cancelled).unwrap();
        assert_eq!(result.removed_files, 0);
        assert_eq!(fs::read(&report.report_path).unwrap(), original);
        assert_eq!(fs::read(&target_report).unwrap(), b"unrelated archive");
        assert_eq!(result.retained.len(), 1);
        fs::write(&target_report, &original).unwrap();
        let result = cleanup_finished_runs_to(&work, &archive, &cancelled).unwrap();
        assert_eq!(result.removed_files, 1);
        assert!(!folder.exists());
        assert!(!work.join("health-runs").exists());
        assert_eq!(fs::read(&target_report).unwrap(), original);
        let mut expected = Vec::new();
        for (index, operation) in [
            RECHECK_OPERATION,
            LOCATED_SCAN_OPERATION,
            AUTOMATIC_RECOVERY_OPERATION,
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("200-{index}");
            let folder = work.join("health-runs").join(&name);
            fs::create_dir_all(&folder).unwrap();
            let mut current = super::report(&folder, operation);
            current.completed = true;
            save_report(&current, &[]).unwrap();
            expected.push((
                archive.join(name).join("Video integrity report.txt"),
                fs::read(&current.report_path).unwrap(),
            ));
        }
        assert_eq!(
            cleanup_finished_runs_to(&work, &archive, &cancelled)
                .unwrap()
                .removed_files,
            3
        );
        for (target, bytes) in expected {
            assert_eq!(fs::read(target).unwrap(), bytes);
        }
        assert!(!work.join("health-runs").exists());
        let root = root.canonicalize().unwrap();
        assert!(root.starts_with(allowed.canonicalize().unwrap()));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unreadable_recoveries_preserve_verified_copies_and_report_partial_results() {
        let work = std::env::temp_dir().join(format!(
            "encby-recovery-read-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let run = work.join("health-runs/100-1");
        let other = work.join("health-runs/200-1");
        let busy_folder = work.join("health-runs/300-1");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::create_dir(&busy_folder).unwrap();
        let settings = Settings {
            work: work.display().to_string(),
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let source = work.join("generated-original.wmv");
        let output = run.join("generated-recovered.mkv");
        fs::write(&source, b"generated original").unwrap();
        fs::write(&output, b"generated copy").unwrap();
        let (mut a, original_meta) = source_guard(&source).unwrap();
        let (mut b, output_meta) = source_guard(&output).unwrap();
        let pair = verified_recovery_pair(
            &source,
            &output,
            &mut a,
            original_meta.len(),
            &mut b,
            output_meta.len(),
            &cancel,
        )
        .unwrap();
        drop((a, b));
        let row = HealthRow {
            path: source.clone(),
            output_path: Some(output.clone()),
            recovery_pair: Some(pair),
            status: REMUXED.into(),
            ..Default::default()
        };
        save_recovery_record(&row).unwrap();
        let malformed = run.join("malformed.recovery-en-GB.json");
        fs::write(&malformed, b"invalid json").unwrap();
        let oversized = other.join("oversized.recovery-en-GB.json");
        File::create(&oversized)
            .unwrap()
            .set_len(RECOVERY_RECORD_LIMIT + 1)
            .unwrap();
        let locked = other.join("locked.recovery-en-GB.json");
        let busy = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();
        let folder_lock = OpenOptions::new()
            .access_mode(1)
            .share_mode(0)
            .custom_flags(0x0200_0000)
            .open(&busy_folder)
            .unwrap();
        let loaded = load_recovery_records(&settings, &cancel).unwrap();
        assert_eq!(loaded.rows.len(), 1);
        assert_eq!(loaded.rows[0].path, source);
        assert!(still_verified(&loaded.rows[0], &cancel));
        assert!(
            loaded
                .recovery_warning
                .as_deref()
                .unwrap()
                .contains("4 entries")
        );
        let mut controller = crate::backend::Controller::new();
        let avoid = Settings {
            excluded_paths: vec![source.display().to_string()],
            ..settings.clone()
        };
        controller
            .start_review_and_fix(
                avoid,
                vec![MediaItem {
                    path: source.clone(),
                    ..Default::default()
                }],
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        while controller.is_busy() {
            events.extend(controller.poll());
            assert!(Instant::now() < deadline, "Review & Fix did not finish");
            thread::sleep(Duration::from_millis(2));
        }
        events.extend(controller.poll());
        let result = events
            .iter()
            .find_map(|event| {
                if let Event::HealthFinished(report) = event {
                    Some(report)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(result.rows[0].recovery_pair, row.recovery_pair);
        assert!(
            result.report_path.as_os_str().is_empty(),
            "Reusing the saved copy should not generate another scan or repair run"
        );
        assert!(
            result.rows[0]
                .recovery_compression_note
                .as_deref()
                .unwrap()
                .contains("avoid list")
        );
        assert_eq!(result.recovery_warning, loaded.recovery_warning);
        assert!(events.iter().any(|event| matches!(event, Event::Log(line) if Some(line) == result.recovery_warning.as_ref())));
        assert_eq!(
            load_recovery_records(&settings, &AtomicBool::new(true)).unwrap_err(),
            STOPPED
        );
        drop((busy, folder_lock));
        for bad in [malformed, oversized, locked] {
            fs::remove_file(bad).unwrap();
        }
        assert!(
            load_recovery_records(&settings, &cancel)
                .unwrap()
                .recovery_warning
                .is_none()
        );
        for file in [source, recovery_record_path(&output), output] {
            fs::remove_file(file).unwrap();
        }
        for folder in [run, other, busy_folder, work.join("health-runs"), work] {
            fs::remove_dir(folder).unwrap();
        }
    }
    #[test]
    fn missing_legacy_attempt_records_remain_unknown_while_fresh_records_are_explicit() {
        let mut value = serde_json::to_value(HealthRow::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("container_repair");
        object.remove("salvage");
        let row: HealthRow = serde_json::from_value(value).unwrap();
        assert_eq!(row.container_repair.state, AttemptState::Unknown);
        assert_eq!(row.salvage.state, AttemptState::Unknown);
        assert_eq!(
            AttemptRecord::not_attempted().state,
            AttemptState::NotAttempted
        );
        let text = format_report_row(&row, 0, &[]);
        assert!(text.contains("Container Repair attempt: Unknown"));
        assert!(text.contains("Salvage attempt: Unknown"));
        assert!(text.contains("does not prove that no attempt ran"));
    }
    #[test]
    fn independent_attempt_failure_and_stop_retain_previous_validated_output() {
        let mut row = HealthRow {
            container_repair: AttemptRecord::not_attempted(),
            salvage: AttemptRecord::not_attempted(),
            ..Default::default()
        };
        row.salvage.begin("Decoding readable media");
        row.salvage
            .succeed(PathBuf::from("generated-validated.mkv"), "Fully decoded");
        let salvage = row.salvage.clone();
        row.container_repair.begin("Preparing container repair");
        row.container_repair.fail(
            false,
            "Container repair failed validation",
            Some(PathBuf::from("generated-unverified.mkv")),
        );
        assert_eq!(row.container_repair.state, AttemptState::Failed);
        assert_eq!(row.salvage, salvage);
        row.salvage.begin("Retrying salvage");
        assert_eq!(
            row.salvage.validated_output_path,
            salvage.validated_output_path
        );
        row.salvage.fail(true, "Stopped while validating", None);
        assert_eq!(row.salvage.state, AttemptState::Stopped);
        assert!(row.salvage.started_unix_seconds.is_some());
        assert!(row.salvage.finished_unix_seconds.is_some());
        assert_eq!(
            row.salvage.validated_output_path,
            salvage.validated_output_path
        );
        let text = format_report_row(&row, 0, &[]);
        assert!(text.contains("Container Repair attempt: Failed"));
        assert!(text.contains("Salvage attempt: Stopped"));
        assert!(text.contains("validated output retained from an earlier success"));
        assert!(text.contains("unverified attempted destination retained"));
    }
    #[test]
    fn cancellation_before_start_preserves_attempt_history_and_existing_output() {
        let (tx, rx) = std::sync::mpsc::channel();
        let cancelled = AtomicBool::new(true);
        let mut row = HealthRow {
            container_repair: AttemptRecord::not_attempted(),
            salvage: AttemptRecord::not_attempted(),
            output_path: Some(PathBuf::from("generated-validated.mkv")),
            output_duration_seconds: 6.0,
            output_stream_count: 2,
            ..Default::default()
        };
        row.salvage.begin("Decoding readable media");
        row.salvage
            .succeed(row.output_path.clone().unwrap(), "Fully decoded");
        let original = row.clone();
        let repaired = repair_one(row, Path::new("."), 0, &tx, &cancelled, 0, 1);
        assert_eq!(repaired.container_repair, original.container_repair);
        assert_eq!(repaired.salvage, original.salvage);
        assert_eq!(repaired.output_path, original.output_path);
        let salvaged = salvage_one(
            repaired,
            false,
            Path::new("."),
            0,
            &tx,
            &cancelled,
            SalvagePosition { index: 0, count: 1 },
        );
        assert_eq!(salvaged.container_repair, original.container_repair);
        assert_eq!(salvaged.salvage, original.salvage);
        assert_eq!(salvaged.output_path, original.output_path);
        assert_eq!(salvaged.output_duration_seconds, 6.0);
        assert_eq!(salvaged.output_stream_count, 2);
        assert!(rx.try_iter().next().is_none());
    }
    #[test]
    fn cancelled_recovery_reports_each_unattempted_video_to_the_queue() {
        let allowed = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("health-test-fixtures");
        fs::create_dir_all(&allowed).unwrap();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let work = allowed.join(format!("cancelled-recovery-{}-{nonce}", std::process::id()));
        fs::create_dir(&work).unwrap();
        let settings = Settings {
            work: work.display().to_string(),
            reserve_gib: 0.0,
            ..Default::default()
        };
        let row = HealthRow {
            path: work.join("generated.mkv"),
            container_repair: AttemptRecord::not_attempted(),
            salvage: AttemptRecord::not_attempted(),
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let cancelled = AtomicBool::new(true);
        for (kind, report) in [
            (
                "ContainerRepair",
                repair(&settings, vec![row.clone()], &tx, &cancelled).unwrap(),
            ),
            (
                "Salvage",
                salvage(&settings, vec![row.clone()], false, &tx, &cancelled).unwrap(),
            ),
        ] {
            assert!(report.stopped && !report.completed);
            assert_eq!(report.rows[0].status, STOPPED);
            let Event::Progress(event) = rx.try_recv().unwrap() else {
                panic!("Expected final recovery status");
            };
            assert_eq!(event["Event"], "HealthAttemptFinished");
            assert_eq!(event["RecoveryKind"], kind);
            assert_eq!(event["RecoveryState"], "NotAttempted");
            assert!(matches!(rx.try_recv(), Ok(Event::Log(_))));
            assert!(
                fs::read_to_string(report.report_path)
                    .unwrap()
                    .contains("not attempted because")
            );
        }
        assert!(rx.try_recv().is_err());
        let resolved = work.canonicalize().unwrap();
        assert_eq!(resolved.parent().unwrap(), allowed.canonicalize().unwrap());
        fs::remove_dir_all(resolved).unwrap();
    }

    #[test]
    fn failed_output_restore_keeps_prior_validated_metadata_and_concealment() {
        let mut row = HealthRow {
            output_path: Some(PathBuf::from("generated-validated.mkv")),
            output_duration_seconds: 12.0,
            output_stream_count: 2,
            concealed_ranges: vec![CoverageSpan {
                start_seconds: 2.0,
                end_seconds: 2.5,
                kind: CoverageKind::Concealed,
                approximate: true,
            }],
            ..Default::default()
        };
        let previous = PreviousOutput::capture(&row);
        row.output_path = None;
        row.output_duration_seconds = 0.0;
        row.output_stream_count = 0;
        row.concealed_ranges.clear();
        previous.restore(&mut row);
        assert_eq!(
            row.output_path,
            Some(PathBuf::from("generated-validated.mkv"))
        );
        assert_eq!(row.output_duration_seconds, 12.0);
        assert_eq!(row.output_stream_count, 2);
        assert_eq!(row.concealed_ranges.len(), 1);
        assert_eq!(row.concealed_ranges[0].kind, CoverageKind::Concealed);
    }
    #[test]
    #[ignore = "Child fixture invoked by the managed health process test"]
    #[allow(
        clippy::zombie_processes,
        reason = "the managed descendant must outlive this test launcher"
    )]
    fn inherited_pipe_fixture() {
        match std::env::var("VIDEO_COMPRESSION_HEALTH_PIPE_FIXTURE").as_deref() {
            Ok("launcher") => {
                let mut cmd = Command::new(std::env::current_exe().unwrap());
                cmd.creation_flags(NO_WINDOW);
                cmd.args([
                    "--ignored",
                    "--exact",
                    "health::tests::inherited_pipe_fixture",
                    "--nocapture",
                ])
                .env("VIDEO_COMPRESSION_HEALTH_PIPE_FIXTURE", "descendant")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
                let _child = cmd.spawn().unwrap();
            }
            Ok("descendant") => {
                println!("out_time_us=1000000");
                std::io::stdout().flush().unwrap();
                thread::sleep(Duration::from_secs(30));
            }
            _ => panic!("This helper requires its explicit generated-test mode"),
        }
    }
    #[test]
    fn guarded_tool_times_out_silent_jobs_and_idle_inherited_pipes() {
        for (mode, message) in [
            ("descendant", "stopped responding"),
            ("launcher", "stayed open"),
        ] {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.creation_flags(NO_WINDOW)
                .args([
                    "--ignored",
                    "--exact",
                    "health::tests::inherited_pipe_fixture",
                    "--nocapture",
                ])
                .env("VIDEO_COMPRESSION_HEALTH_PIPE_FIXTURE", mode);
            let started = Instant::now();
            let limits = ToolLimits {
                media_idle: Duration::from_secs(2),
                pipe_idle: Duration::from_millis(750),
                probe_only: false,
            };
            let result = run_guarded(cmd, &AtomicBool::new(false), None, None, limits, 0.0, false);
            assert!(result.is_err_and(|err| err.contains(message)));
            assert!(started.elapsed() < Duration::from_secs(9));
        }
    }
    #[test]
    fn watchdog_counts_accumulated_work_and_excludes_sleep() {
        let mut clock = ActivityClock::default();
        for i in 0..900 {
            let signal = if i < 300 {
                (i * 10_000, 0)
            } else {
                (3_000_000, (i - 300) * 5_000)
            };
            assert!(clock.observe(Duration::from_secs(i), 0, Some(signal), false) < MEDIA_IDLE);
        }
        assert_eq!(
            clock.observe(Duration::from_secs(3600), 0, None, false),
            Duration::ZERO
        );
        assert_eq!(
            clock.observe(Duration::from_secs(3601), 1, None, false),
            Duration::ZERO
        );
        for i in 1..=300 {
            assert_eq!(
                clock.observe(Duration::from_secs(3601 + i), 1, None, false),
                Duration::from_secs(i)
            );
        }
    }
    #[test]
    fn managed_job_exposes_accounting_while_running() {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.creation_flags(NO_WINDOW)
            .args([
                "--ignored",
                "--exact",
                "health::tests::inherited_pipe_fixture",
                "--nocapture",
            ])
            .env("VIDEO_COMPRESSION_HEALTH_PIPE_FIXTURE", "descendant")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (mut child, guard) = crate::media_engine::spawn_managed(&mut cmd).unwrap();
        let sample = job_activity(&guard);
        guard.terminate();
        let _ = child.wait();
        assert!(sample.is_some());
    }
    #[test]
    fn managed_health_process_remains_cancellable_after_launcher_exit() {
        let cancel = Arc::new(AtomicBool::new(false));
        let request = Arc::clone(&cancel);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1000));
            request.store(true, Ordering::SeqCst);
        });
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.creation_flags(NO_WINDOW);
        cmd.args([
            "--ignored",
            "--exact",
            "health::tests::inherited_pipe_fixture",
            "--nocapture",
        ])
        .env("VIDEO_COMPRESSION_HEALTH_PIPE_FIXTURE", "launcher");
        let started = Instant::now();
        let result = run_tool(cmd, &cancel, None, None, false);
        canceller.join().unwrap();
        assert!(result.is_err_and(|e| e == STOPPED));
        assert!(started.elapsed() < Duration::from_secs(8));
    }
    #[test]
    fn temporary_cleanup_preserves_replacements_and_external_changes() {
        let allowed = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("health-temporary-tests");
        let root = allowed.join(format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("owned.bin");
        let moved = root.join("moved.bin");
        let create = |path: &Path| {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
                .unwrap();
            file.write_all(b"owned data").unwrap();
            file.sync_all().unwrap();
            let mut guard = Temporary::owned(path.into(), &file).unwrap();
            drop(file);
            let file = File::open(path).unwrap();
            guard.refresh(&file).unwrap();
            guard
        };
        let guard = create(&path);
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, b"foreign replacement").unwrap();
        drop(guard);
        assert_eq!(fs::read(&path).unwrap(), b"foreign replacement");
        assert!(moved.is_file());
        let modified = root.join("modified.bin");
        let guard = create(&modified);
        fs::write(&modified, b"external changed content").unwrap();
        drop(guard);
        assert!(modified.is_file());
        let removable = root.join("removable.bin");
        let guard = create(&removable);
        drop(guard);
        assert!(!removable.exists());
        let root = root.canonicalize().unwrap();
        assert!(root.starts_with(allowed.canonicalize().unwrap()));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn failed_decode_coverage_keeps_remaining_time_untested() {
        let map = coverage(2219.968, 121.455, true);
        assert!(
            map.iter()
                .any(|span| span.kind == CoverageKind::Error && span.approximate)
        );
        assert!(
            !map.iter()
                .any(|span| span.kind == CoverageKind::NoErrorsDetected)
        );
        let untested = map
            .iter()
            .find(|span| span.kind == CoverageKind::Untested)
            .unwrap();
        assert_eq!(untested.start_seconds, 121.455);
        assert_eq!(untested.end_seconds, 2219.968);
        assert!(coverage(0.0, 0.0, true).is_empty());
        assert_eq!(coverage(60.0, 0.0, false)[0].kind, CoverageKind::Untested);
    }
    #[test]
    fn decoded_timestamp_audit_bounds_concealment_and_rejects_unknown_cadence() {
        let mut timeline = DecodeTimeline {
            video_frame_seconds: 0.04,
            ..Default::default()
        };
        for time in [0.0, 0.04, 0.08, 0.6, 0.64] {
            analyse_diagnostic(
                &format!("[Parsed_showinfo_0] n:1 pts_time:{time} duration_time:0.04"),
                &mut timeline,
            );
        }
        let gaps = confirmed_gaps(&timeline, false).unwrap();
        assert_eq!(gaps.len(), 1);
        assert!((gaps[0].end_seconds - 0.6).abs() < 0.001);
        timeline.video.gaps.push((1.0, 4.0));
        assert!(confirmed_gaps(&timeline, false).is_err());
        timeline.video.gaps.clear();
        timeline.video.invalid = true;
        assert!(confirmed_gaps(&timeline, false).is_err());
        assert!(confirmed_gaps(&DecodeTimeline::default(), false).is_err());
        let mut variable = DecodeTimeline {
            video_frame_seconds: 0.04,
            ..Default::default()
        };
        for time in [0.0, 0.05, 0.09] {
            analyse_diagnostic(
                &format!("[Parsed_showinfo_0] pts_time:{time}"),
                &mut variable,
            );
        }
        assert!(confirmed_gaps(&variable, false).is_err());
    }
    #[test]
    fn concealment_rejects_multitrack_and_unreliable_metadata() {
        let video = json!({"codec_type":"video","r_frame_rate":"25/1","avg_frame_rate":"24/1"});
        assert!(concealment_rate(&json!({"streams":[video.clone()]})).is_ok());
        assert!(
            concealment_rate(
                &json!({"streams":[video.clone(),{"codec_type":"audio"},{"codec_type":"audio"}]})
            )
            .is_err()
        );
        assert!(concealment_rate(&json!({"streams":[{"codec_type":"video","r_frame_rate":"0/0","avg_frame_rate":"0/0"}]})).is_err());
    }
    #[test]
    fn frame_audit_uses_severity_prefix_and_captures_partial_last_line() {
        let text = b"[info] Input from 'file [error] [warning].mkv'\r\n[parser @ 0123] [info] title [fatal]\n[ac3 @ 0123] [warning] clipping\n[error] last packet";
        let (tail, _) = drain_stderr(&text[..], 0.0, true);
        assert_eq!(tail, "[ac3 @ 0123] [warning] clipping\n[error] last packet");
        let (tail, _) = drain_stderr(&b"plain diagnostic"[..], 0.0, false);
        assert_eq!(tail, "plain diagnostic");
    }
    #[test]
    fn repair_and_salvage_check_only_decoded_track_lengths_and_give_reasons() {
        let probe = json!({"format":{"duration":"70"},"streams":[
            {"codec_type":"video","duration":"60"},
            {"codec_type":"audio","tags":{"DURATION":"00:01:00.000000000"}},
            {"codec_type":"subtitle","duration":"70"},
            {"codec_type":"data","duration":"80"},
            {"codec_type":"video","duration":99,"disposition":{"attached_pic":1}}
        ]});
        let timing = decode_timing(&probe);
        assert!(!timing.uncertain);
        assert_eq!(timing.expected, 60.0);
        let mut decoded = Capture {
            code: 0,
            stdout: vec![],
            diagnostics: String::new(),
            stdout_truncated: false,
            seconds: 60.0,
            frames: 24,
            timeline: Default::default(),
        };
        assert!(decode_problem(&decoded, "", timing.expected).is_none());
        decoded.seconds = 50.0;
        let reason = decode_problem(&decoded, "", timing.expected).unwrap();
        assert!(reason.contains("50.000") && reason.contains("60.000") && !reason.contains("exit"));
        decoded.seconds = 60.0;
        decoded.frames = 0;
        assert!(
            decode_problem(&decoded, "", timing.expected)
                .unwrap()
                .contains("No video frames")
        );
        let unknown = decode_timing(&json!({"format":{"duration":70},"streams":[
            {"codec_type":"video","tags":{"DURATION":"invalid"}},{"codec_type":"subtitle","duration":70}]}));
        assert_eq!(unknown.expected, 0.0);
        assert!(unknown.note().contains("could not be verified"));
        assert_eq!(
            duration(&json!({"format":{"duration":70},"streams":[{"codec_type":"video"}]})),
            70.0
        );
    }
    #[test]
    fn metadata_and_report_labels_are_conservative() {
        let probe = json!({"format":{"duration":"3.2"},"streams":[{"codec_type":"video","duration":"3.4"},{"codec_type":"audio"}]});
        assert!(has_video(&probe));
        assert_eq!(duration(&probe), 3.4);
        assert_eq!(stream_count(&probe), 2);
        assert!(CLEAN.contains("unverified"));
        assert!(SALVAGED.contains("possible loss"));
    }
    #[test]
    fn progress_capture_is_bounded_and_keeps_last_timestamp() {
        let mut input = vec![b'x'; CAPTURE_LIMIT + 4096];
        input.extend_from_slice(b"\nout_time_us=4200000\n");
        let seconds = Arc::new(AtomicU64::new(0));
        let (data, truncated) = drain_stdout(input.as_slice(), Arc::clone(&seconds));
        assert_eq!(data.len(), CAPTURE_LIMIT);
        assert!(truncated);
        assert_eq!(seconds.load(Ordering::Relaxed), 4_200_000);
    }
    #[test]
    fn failed_report_publication_can_be_retried_without_removing_unknown_files() {
        let allowed = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("health-report-tests");
        let root = allowed.join(format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let folder = root.join("health-runs").join("generated");
        fs::create_dir_all(&folder).unwrap();
        let mut report = report(&folder, "Generated report regression");
        save_report(&report, &[]).unwrap();
        let previous = fs::read(&report.report_path).unwrap();
        let stale = report.report_path.with_extension("txt.new");
        fs::write(&stale, b"unrelated interrupted temporary file").unwrap();
        let guard = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&report.report_path)
            .unwrap();
        report.completed = true;
        assert!(save_report(&report, &[]).is_err());
        assert_eq!(fs::read(&report.report_path).unwrap(), previous);
        // The failed attempt removes its own unique temporary, preserving the
        // older unowned name. Retrying succeeds after the real obstacle clears.
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
        drop(guard);
        save_report(&report, &[]).unwrap();
        assert!(
            fs::read_to_string(&report.report_path)
                .unwrap()
                .contains("Completed: true")
        );
        assert_eq!(
            fs::read(&stale).unwrap(),
            b"unrelated interrupted temporary file"
        );
        let root = root.canonicalize().unwrap();
        assert!(root.starts_with(allowed.canonicalize().unwrap()));
        fs::remove_dir_all(root).unwrap();
    }
}

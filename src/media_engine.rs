// Language: en-GB
//! Native, non-destructive media operations. Originals are never modified.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, String>;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackInfo {
    pub index: u32,
    pub kind: String,
    pub codec: String,
    pub language: String,
    pub title: String,
    pub default: bool,
    pub forced: bool,
    pub channels: Option<u32>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub tracks: Vec<TrackInfo>,
    #[serde(default)]
    pub video_streams: Vec<Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubtitleInput {
    pub path: PathBuf,
    pub language: String,
    pub title: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubtitleTrackRef {
    Existing(u32),
    Added(usize),
}
#[derive(Clone, Debug)]
pub struct ExtractedSubtitle {
    pub text: String,
    pub is_ass: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodeConfig {
    pub encoder: String,
    pub quality: u8,
    pub preset: String,
    pub max_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_frame_rate: Option<String>,
    #[serde(default, skip_serializing_if = "advanced_is_default")]
    pub advanced: crate::model::AdvancedEncoding,
}
fn advanced_is_default(value: &crate::model::AdvancedEncoding) -> bool {
    *value == Default::default()
}
impl Default for EncodeConfig {
    fn default() -> Self {
        Self {
            encoder: "libx265".into(),
            quality: 23,
            preset: "medium".into(),
            max_height: None,
            max_frame_rate: None,
            advanced: Default::default(),
        }
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct CutRange {
    pub start: f64,
    pub end: f64,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub enum AudioFormat {
    Flac,
    Wav,
    Mp3,
    Aac,
    Opus,
    Copy,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Operation {
    Tracks {
        streams: Vec<u32>,
        subtitles: Vec<SubtitleInput>,
        subtitle_order: Vec<SubtitleTrackRef>,
        burn_subtitle: Option<PathBuf>,
        encode: Option<EncodeConfig>,
    },
    ExtractAudio {
        stream_index: u32,
        format: AudioFormat,
        bitrate_kbps: u32,
    },
    Merge {
        encode: Option<EncodeConfig>,
    },
    Trim {
        remove: Vec<CutRange>,
        encode: EncodeConfig,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SidecarOutput {
    pub source: PathBuf,
    pub output: PathBuf,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobSpec {
    pub inputs: Vec<PathBuf>,
    /// Snapshot of every media, subtitle and sidecar dependency approved when
    /// this operation was queued, in job_read_dependencies order.
    /// Empty snapshots remain supported for trusted internal callers.
    #[serde(default)]
    pub approved_inputs: Vec<InputStamp>,
    pub output: PathBuf,
    pub work_root: PathBuf,
    pub reserve_bytes: u64,
    pub sidecars: Vec<SidecarOutput>,
    pub operation: Operation,
}
#[derive(Clone, Debug)]
pub struct SourceCheckProgress {
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub reused: bool,
}
#[derive(Clone, Debug)]
pub enum MediaEvent {
    JobStarted {
        index: usize,
        total: usize,
    },
    Progress {
        index: usize,
        total: usize,
        fraction: f32,
        eta_seconds: Option<f64>,
        eta_lower_seconds: Option<f64>,
        eta_upper_seconds: Option<f64>,
        eta_confidence: Option<&'static str>,
        stage: String,
        source_check: Option<SourceCheckProgress>,
    },
    JobComplete {
        index: usize,
        output: PathBuf,
        bytes: u64,
    },
    TrackCopyVerified {
        index: usize,
        pair: crate::return_outputs::RecordedPair,
    },
    JobFailed {
        index: usize,
        message: String,
    },
    QueueFailed {
        message: String,
    },
    Finished {
        completed: usize,
        failed: usize,
        stopped: bool,
    },
}
#[derive(Default)]
struct Control {
    stop: AtomicBool,
    pause: AtomicBool,
    reserve: AtomicU64,
}
#[derive(Default)]
pub struct Controller {
    control: Arc<Control>,
    receiver: Option<Receiver<MediaEvent>>,
    busy: Arc<AtomicBool>,
    pending_events: bool,
    outcome: QueueOutcome,
}
#[derive(Default)]
struct QueueOutcome {
    active: Option<usize>,
    completed: usize,
    failed: usize,
    finished: bool,
}
struct QueueBusy(Arc<AtomicBool>);
impl Drop for QueueBusy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn run_media_queue(
    jobs: Vec<JobSpec>,
    sender: Sender<MediaEvent>,
    control: Arc<Control>,
    busy: Arc<AtomicBool>,
    mut process: impl FnMut(
        &JobSpec,
        usize,
        usize,
        &Sender<MediaEvent>,
        &Control,
        &mut VerifiedInputs,
    ) -> Result<u64>,
) {
    let _busy = QueueBusy(busy);
    let total = jobs.len();
    let (mut completed, mut failed) = (0, 0);
    let mut verified = VerifiedInputs::new(&jobs);
    for (index, job) in jobs.into_iter().enumerate() {
        if wait_control(&control).is_err() {
            break;
        }
        let _ = sender.send(MediaEvent::JobStarted { index, total });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dependencies = job_read_dependencies(&job);
            let result = process(&job, index, total, &sender, &control, &mut verified);
            verified.release(&dependencies);
            result
        }));
        match result {
            Ok(Ok(bytes)) => {
                completed += 1;
                let _ = sender.send(MediaEvent::JobComplete {
                    index,
                    output: job.output.clone(),
                    bytes,
                });
            }
            Ok(Err(message)) => {
                if !control.stop.load(Ordering::Acquire) {
                    failed += 1;
                    let _ = sender.send(MediaEvent::JobFailed { index, message });
                }
            }
            Err(_) => {
                failed += 1;
                let _ = sender.send(MediaEvent::JobFailed { index,
                    message: "The media worker stopped unexpectedly while processing this item. Remaining work was stopped; review the output before retrying.".into() });
                let _ = sender.send(MediaEvent::QueueFailed {
                    message: "The media queue stopped after an unexpected worker failure. Review the failed item before retrying remaining work.".into() });
                control.stop.store(true, Ordering::Release);
                break;
            }
        }
        if control.stop.load(Ordering::Acquire) {
            break;
        }
    }
    drop(verified);
    let _ = sender.send(MediaEvent::Finished {
        completed,
        failed,
        stopped: control.stop.load(Ordering::Acquire),
    });
}

impl Controller {
    pub fn start(&mut self, jobs: Vec<JobSpec>) -> Result<()> {
        self.start_with_spawn(jobs, |work| {
            thread::Builder::new()
                .name("media-queue".into())
                .spawn(work)
        })
    }
    fn start_with_spawn(
        &mut self,
        jobs: Vec<JobSpec>,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<thread::JoinHandle<()>>,
    ) -> Result<()> {
        if self.is_busy() {
            return Err("A media queue is already running.".into());
        }
        if jobs.is_empty() {
            return Err("Add at least one item to the queue.".into());
        }
        let mut targets = HashSet::new();
        for job in &jobs {
            validate_job_shape(job)?;
            for output in std::iter::once(&job.output).chain(job.sidecars.iter().map(|s| &s.output))
            {
                if !targets.insert(lexical_target_key(output)) {
                    return Err("Two queued outputs have the same destination.".into());
                }
            }
        }
        let control = Arc::new(Control::default());
        let busy = Arc::new(AtomicBool::new(true));
        let worker_control = control.clone();
        let worker_busy = busy.clone();
        let (sender, receiver) = mpsc::channel();
        // Publish admission state only after the OS accepted the worker. A
        // failed spawn drops its queued jobs and approvals without changing UI state.
        spawn(Box::new(move || {
            run_media_queue(jobs, sender, worker_control, worker_busy, process_job)
        }))
        .map_err(|error| format!("The media queue worker could not be started: {error}"))?;
        self.control = control;
        self.busy = busy;
        self.receiver = Some(receiver);
        self.pending_events = true;
        self.outcome = QueueOutcome::default();
        Ok(())
    }
    pub fn poll(&mut self) -> Vec<MediaEvent> {
        let mut events = Vec::new();
        let drain = |events: &mut Vec<_>| {
            let Some(receiver) = &self.receiver else {
                return false;
            };
            loop {
                match receiver.try_recv() {
                    Ok(event) => events.push(event),
                    Err(mpsc::TryRecvError::Empty) => return false,
                    Err(mpsc::TryRecvError::Disconnected) => return true,
                }
            }
        };
        let mut disconnected = drain(&mut events);
        if !self.busy.load(Ordering::Acquire) {
            // The worker sends final results before releasing busy. It can
            // finish after the first drain, so observe idle before draining
            // once more and admitting another queue or queue mutations.
            disconnected |= drain(&mut events);
        }
        for event in &events {
            match event {
                MediaEvent::JobStarted { index, .. } => self.outcome.active = Some(*index),
                MediaEvent::JobComplete { .. } => {
                    self.outcome.completed += 1;
                    self.outcome.active = None;
                }
                MediaEvent::JobFailed { .. } => {
                    self.outcome.failed += 1;
                    self.outcome.active = None;
                }
                MediaEvent::Finished {
                    completed, failed, ..
                } => {
                    self.outcome.completed = *completed;
                    self.outcome.failed = *failed;
                    self.outcome.active = None;
                    self.outcome.finished = true;
                }
                _ => {}
            }
        }
        if disconnected && self.pending_events && !self.outcome.finished {
            let message = "The media queue worker stopped unexpectedly. Remaining work was stopped; review the queue before retrying.".to_owned();
            if let Some(index) = self.outcome.active.take() {
                self.outcome.failed += 1;
                events.push(MediaEvent::JobFailed {
                    index,
                    message: message.clone(),
                });
            }
            events.push(MediaEvent::QueueFailed { message });
            self.control.stop.store(true, Ordering::Release);
            self.busy.store(false, Ordering::Release);
            self.outcome.finished = true;
            events.push(MediaEvent::Finished {
                completed: self.outcome.completed,
                failed: self.outcome.failed,
                stopped: true,
            });
        }
        if self.outcome.finished && !self.busy.load(Ordering::Acquire) {
            self.pending_events = false;
        }
        events
    }
    pub fn pause(&self) {
        self.control.pause.store(true, Ordering::Release);
    }
    pub fn resume(&self) {
        self.control.pause.store(false, Ordering::Release);
    }
    pub fn stop(&self) {
        self.control.stop.store(true, Ordering::Release);
        self.control.pause.store(false, Ordering::Release);
    }
    pub fn is_busy(&self) -> bool {
        self.pending_events || self.busy.load(Ordering::Acquire)
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}

fn command(name: &str) -> Command {
    let mut result = Command::new(crate::backend::executable(name));
    // Media tools accept local files only. Restrict nested demuxer protocols as
    // well; an ordinary local filename does not establish its actual format.
    if matches!(name, "ffmpeg" | "ffprobe") {
        result.args(["-protocol_whitelist", "file,pipe"]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        result.creation_flags(0x08000000);
    }
    result
}
#[cfg(windows)]
pub(crate) struct ProcessGuard(pub(crate) isize);
#[cfg(windows)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CloseHandle(handle: isize) -> i32;
        }
        unsafe {
            CloseHandle(self.0);
        }
    }
}
#[cfg(not(windows))]
pub(crate) struct ProcessGuard(i32);
#[cfg(unix)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}
impl ProcessGuard {
    pub(crate) fn terminate(&self) {
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn TerminateJobObject(job: isize, code: u32) -> i32;
            }
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn kill(pid: i32, signal: i32) -> i32;
            }
            unsafe {
                kill(-self.0, 9);
            }
        }
    }
}
#[cfg(windows)]
pub(crate) fn spawn_managed(cmd: &mut Command) -> Result<(Child, ProcessGuard)> {
    spawn_managed_with_budget(cmd, true)
}
#[cfg(windows)]
pub(crate) fn spawn_unbudgeted(cmd: &mut Command) -> Result<(Child, ProcessGuard)> {
    spawn_managed_with_budget(cmd, false)
}
#[cfg(windows)]
fn spawn_managed_with_budget(cmd: &mut Command, budgeted: bool) -> Result<(Child, ProcessGuard)> {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    #[repr(C)]
    #[derive(Default)]
    struct Basic {
        process_time: i64,
        job_time: i64,
        flags: u32,
        min_ws: usize,
        max_ws: usize,
        processes: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Limits {
        basic: Basic,
        io: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process: usize,
        peak_job: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const std::ffi::c_void, name: *const u16) -> isize;
        fn SetInformationJobObject(
            job: isize,
            class: u32,
            information: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: *mut std::ffi::c_void) -> i32;
    }
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle == 0 {
        return Err("The media process safety guard could not be created.".into());
    }
    let guard = ProcessGuard(handle);
    let limits = Limits {
        basic: Basic {
            flags: 0x2000,
            ..Basic::default()
        },
        ..Limits::default()
    };
    if unsafe {
        SetInformationJobObject(
            handle,
            9,
            (&limits as *const Limits).cast(),
            std::mem::size_of::<Limits>() as u32,
        )
    } == 0
    {
        return Err("The media process safety guard could not be configured.".into());
    }
    // Assignment precedes execution, including a package-manager shim's children.
    cmd.creation_flags(0x08000000 | 0x4);
    let mut child = cmd
        .spawn()
        .map_err(|_| "The media tool could not be started. Check Install & Setup.")?;
    // A common parent job provides an aggregate CPU budget. The existing
    // private child job still owns cancellation and kill-on-close cleanup.
    if budgeted && let Err(error) = crate::cpu_budget::assign(&child) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    if unsafe { AssignProcessToJobObject(handle, child.as_raw_handle() as isize) } == 0
        || unsafe { NtResumeProcess(child.as_raw_handle()) } < 0
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err("The media tool could not be started inside its safety guard.".into());
    }
    Ok((child, guard))
}
#[cfg(not(windows))]
pub(crate) fn spawn_managed(cmd: &mut Command) -> Result<(Child, ProcessGuard)> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd
        .spawn()
        .map_err(|_| "The media tool could not be started. Check Install & Setup.")?;
    let id = child.id() as i32;
    Ok((child, ProcessGuard(id)))
}
#[cfg(not(windows))]
pub(crate) fn spawn_unbudgeted(cmd: &mut Command) -> Result<(Child, ProcessGuard)> {
    spawn_managed(cmd)
}
fn stamp() -> String {
    format!(
        "{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id()
    )
}
fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.0)
}
fn ratio(value: &str) -> f64 {
    value
        .split_once('/')
        .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?))
        .filter(|x| x.is_finite())
        .unwrap_or(0.0)
}
fn ordinary(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err("Choose an absolute media path.".into());
    }
    for ancestor in path.ancestors().filter(|x| x.exists()) {
        let metadata =
            fs::symlink_metadata(ancestor).map_err(|_| "Cannot inspect a selected path.")?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return Err("Links and junctions are not supported for media jobs.".into());
            }
        }
        if metadata.file_type().is_symlink() {
            return Err("Links are not supported for media jobs.".into());
        }
    }
    Ok(())
}
fn path_key(path: &Path) -> Result<String> {
    let parent = path
        .parent()
        .ok_or("Choose an output below a drive root.")?;
    let parent = if parent.exists() {
        fs::canonicalize(parent).map_err(|_| "Cannot inspect the output folder.")?
    } else {
        parent.to_path_buf()
    };
    let key = parent
        .join(path.file_name().ok_or("Choose an output name.")?)
        .to_string_lossy()
        .into_owned();
    // Conservative case folding avoids collisions on Windows, macOS and SMB shares.
    Ok(key.to_lowercase())
}
pub fn probe(path: &Path) -> Result<MediaInfo> {
    probe_cancellable(path, &AtomicBool::new(false))
}
pub(crate) fn probe_cancellable(path: &Path, cancel: &AtomicBool) -> Result<MediaInfo> {
    if cancel.load(Ordering::Acquire) {
        return Err("Media analysis stopped.".into());
    }
    ordinary(path)?;
    if !path.is_file() {
        return Err("The selected media is unavailable.".into());
    }
    let mut cmd = command("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_streams",
        "-show_format",
        "-of",
        "json",
    ])
    .arg(path);
    let output = capture(cmd, cancel, Duration::from_secs(45), 32 * 1024 * 1024)?;
    let value: Value =
        serde_json::from_slice(&output).map_err(|_| "The media analysis response was invalid.")?;
    let streams = value["streams"]
        .as_array()
        .ok_or("No media streams were discovered.")?;
    let mut tracks = Vec::new();
    let (mut width, mut height, mut fps, mut stream_duration) = (0, 0, 0.0, 0.0f64);
    for stream in streams {
        let kind = stream["codec_type"].as_str().unwrap_or("");
        if kind == "video"
            && width == 0
            && stream["disposition"]["attached_pic"].as_u64().unwrap_or(0) == 0
        {
            width = stream["width"].as_u64().unwrap_or(0) as u32;
            height = stream["height"].as_u64().unwrap_or(0) as u32;
            fps = crate::model::source_frame_rate(stream)
                .map(|(n, d)| n as f64 / d as f64)
                .unwrap_or(0.0);
        }
        stream_duration = stream_duration.max(number(&stream["duration"]));
        tracks.push(TrackInfo {
            index: stream["index"].as_u64().unwrap_or(0) as u32,
            kind: kind.into(),
            codec: stream["codec_name"].as_str().unwrap_or("unknown").into(),
            language: stream["tags"]["language"].as_str().unwrap_or("und").into(),
            title: stream["tags"]["title"].as_str().unwrap_or("").into(),
            default: stream["disposition"]["default"].as_u64().unwrap_or(0) != 0,
            forced: stream["disposition"]["forced"].as_u64().unwrap_or(0) != 0,
            channels: stream["channels"].as_u64().map(|n| n as u32),
        });
    }
    let indices: Vec<u32> = tracks
        .iter()
        .filter(|t| matches!(t.kind.as_str(), "video" | "audio" | "subtitle"))
        .map(|t| t.index)
        .collect();
    let duration = selected_span(&value, &indices)?
        .unwrap_or_else(|| number(&value["format"]["duration"]).max(stream_duration));
    if !duration.is_finite() || duration <= 0.0 {
        return Err("A finite media duration is required for this operation.".into());
    }
    Ok(MediaInfo {
        path: path.to_path_buf(),
        duration,
        width,
        height,
        fps,
        tracks,
        video_streams: streams
            .iter()
            .filter(|stream| {
                stream["codec_type"] == "video"
                    && stream["disposition"]["attached_pic"].as_u64().unwrap_or(0) == 0
            })
            .cloned()
            .collect(),
    })
}
/// Extracts editable text off the UI thread. ASS styles stay intact; bitmap
/// streams are explicitly rejected because converting those requires OCR.
pub fn extract_text_subtitle(
    input: &Path,
    stream_index: u32,
    cancel: &AtomicBool,
) -> Result<ExtractedSubtitle> {
    let info = probe_cancellable(input, cancel)?;
    let track = info
        .tracks
        .iter()
        .find(|t| t.index == stream_index && t.kind == "subtitle")
        .ok_or("Choose a discovered subtitle track.")?;
    let is_ass = matches!(track.codec.as_str(), "ass" | "ssa");
    if !is_ass
        && !matches!(
            track.codec.as_str(),
            "subrip" | "srt" | "webvtt" | "mov_text" | "text"
        )
    {
        return Err("This is a bitmap subtitle track. OCR is needed before its text can be edited or styled.".into());
    }
    let format = if is_ass { "ass" } else { "srt" };
    let mut cmd = command("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-i"])
        .arg(input)
        .args([
            "-map",
            &format!("0:{stream_index}"),
            "-c:s",
            format,
            "-f",
            format,
            "pipe:1",
        ]);
    if cancel.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Subtitle extraction stopped.".into());
    }
    let bytes = capture(cmd, cancel, Duration::from_secs(45), 16 * 1024 * 1024)?;
    let text =
        String::from_utf8(bytes).map_err(|_| "The exported subtitle was not valid UTF-8 text.")?;
    if text.trim().is_empty() {
        return Err("The selected subtitle track contains no editable cues.".into());
    }
    Ok(ExtractedSubtitle { text, is_ass })
}
pub fn discover(path: &Path) -> Result<Vec<PathBuf>> {
    discover_cancellable(path, &AtomicBool::new(false))
}
pub(crate) fn discover_cancellable(path: &Path, cancel: &AtomicBool) -> Result<Vec<PathBuf>> {
    discover_with_warnings(path, cancel, |_, _| {})
}
pub(crate) fn discover_with_warnings(
    path: &Path,
    cancel: &AtomicBool,
    mut skipped: impl FnMut(&Path, String),
) -> Result<Vec<PathBuf>> {
    if cancel.load(Ordering::Acquire) {
        return Err("Source discovery stopped.".into());
    }
    ordinary(path)?;
    if path.is_file() {
        return if crate::backend::has_video_extension(path) {
            Ok(vec![path.to_path_buf()])
        } else {
            Err("Choose a supported video or source folder.".into())
        };
    }
    if !path.is_dir() {
        return Err("The source folder is unavailable.".into());
    }
    let mut pending = vec![path.to_path_buf()];
    let mut found = Vec::new();
    while let Some(folder) = pending.pop() {
        if cancel.load(Ordering::Acquire) {
            return Err("Source discovery stopped.".into());
        }
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if folder == path => {
                return Err(format!("Cannot read {}. {error}", folder.display()));
            }
            Err(error) => {
                skipped(&folder, error.to_string());
                continue;
            }
        };
        for entry in entries {
            if cancel.load(Ordering::Acquire) {
                return Err("Source discovery stopped.".into());
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    skipped(&folder, error.to_string());
                    continue;
                }
            };
            let item = entry.path();
            if let Err(reason) = ordinary(&item) {
                skipped(&item, reason);
                continue;
            }
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) => {
                    skipped(&item, error.to_string());
                    continue;
                }
            };
            if kind.is_dir() {
                pending.push(item);
            } else if kind.is_file() && crate::backend::has_video_extension(&item) {
                found.push(item);
            }
        }
    }
    found.sort_by_key(|x| x.to_string_lossy().to_lowercase());
    Ok(found)
}
pub(crate) fn validate_job(job: &JobSpec) -> Result<()> {
    validate_job_inner(job, true)
}
pub(crate) fn validate_job_shape(job: &JobSpec) -> Result<()> {
    validate_job_inner(job, false)
}
fn lexical_target_key(path: &Path) -> String {
    let value = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        value.replace('/', "\\").to_ascii_lowercase()
    } else {
        value
    }
}
fn validate_job_inner(job: &JobSpec, inspect_files: bool) -> Result<()> {
    if job.inputs.is_empty() {
        return Err("Choose source media for this queue item.".into());
    }
    for input in &job.inputs {
        if !input.is_absolute() {
            return Err("Choose an absolute media path.".into());
        }
        if inspect_files {
            ordinary(input)?;
        }
        if inspect_files && !input.is_file() {
            return Err("A queue source is unavailable.".into());
        }
    }
    if !job.approved_inputs.is_empty() {
        let dependencies = job_read_dependencies(job);
        if job.approved_inputs.len() != dependencies.len()
            || job
                .approved_inputs
                .iter()
                .zip(&dependencies)
                .any(|(stamp, path)| stamp.path != *path)
        {
            return Err(
                "The queued source approval is incomplete. Scan and review the source again."
                    .into(),
            );
        }
        if inspect_files {
            recheck_input_stamps(&job.approved_inputs)?;
        }
        if job
            .approved_inputs
            .iter()
            .any(|stamp| !stamp.sha256.as_deref().is_some_and(valid_sha256))
        {
            return Err("Prepare the queue again to approve the complete source contents before processing.".into());
        }
    }
    if !job.output.is_absolute() || !job.work_root.is_absolute() {
        return Err("Choose absolute output and job storage locations.".into());
    }
    if inspect_files {
        ordinary(&job.output)?;
        ordinary(&job.work_root)?;
    }
    if inspect_files && fs::symlink_metadata(&job.output).is_ok() {
        return Err(
            "An output already exists. Choose another destination; outputs are never overwritten."
                .into(),
        );
    }
    let mut targets = HashSet::from([if inspect_files {
        path_key(&job.output)?
    } else {
        lexical_target_key(&job.output)
    }]);
    for sidecar in &job.sidecars {
        if !sidecar.source.is_absolute() || !sidecar.output.is_absolute() {
            return Err("Choose absolute subtitle locations.".into());
        }
        if inspect_files {
            ordinary(&sidecar.source)?;
            ordinary(&sidecar.output)?;
        }
        if inspect_files && !sidecar.source.is_file() {
            return Err("A subtitle to save alongside the media is unavailable.".into());
        }
        if inspect_files && fs::symlink_metadata(&sidecar.output).is_ok() {
            return Err("A subtitle output already exists. Choose another destination; subtitles are never overwritten.".into());
        }
        if !targets.insert(if inspect_files {
            path_key(&sidecar.output)?
        } else {
            lexical_target_key(&sidecar.output)
        }) {
            return Err("Two outputs have the same destination.".into());
        }
    }
    if job.output.extension().is_none() {
        return Err("Choose an output container or audio format.".into());
    }
    if !matches!(job.operation, Operation::Merge { .. }) && job.inputs.len() != 1 {
        return Err("This operation accepts one source per queue item.".into());
    }
    if let Operation::Tracks {
        streams,
        subtitles,
        subtitle_order,
        burn_subtitle,
        encode,
    } = &job.operation
    {
        if streams.is_empty() && subtitles.is_empty() {
            return Err("Keep at least one track.".into());
        }
        let mut unique = HashSet::new();
        if streams.iter().any(|x| !unique.insert(*x)) {
            return Err("A track cannot be selected more than once.".into());
        }
        let mut subtitle_keys = HashSet::new();
        for key in subtitle_order {
            if !subtitle_keys.insert(key)
                || match key {
                    SubtitleTrackRef::Existing(index) => !streams.contains(index),
                    SubtitleTrackRef::Added(index) => *index >= subtitles.len(),
                }
            {
                return Err(
                    "The subtitle output order contains a duplicate or unavailable track.".into(),
                );
            }
        }
        for subtitle in subtitles {
            if !subtitle.path.is_absolute() {
                return Err("Choose an absolute subtitle location.".into());
            }
            if inspect_files {
                ordinary(&subtitle.path)?;
            }
            if inspect_files && !subtitle.path.is_file() {
                return Err("An added subtitle is unavailable.".into());
            }
        }
        if let Some(path) = burn_subtitle {
            if !path.is_absolute() {
                return Err("Choose an absolute subtitle location.".into());
            }
            if inspect_files {
                ordinary(path)?;
            }
            if inspect_files && !path.is_file() {
                return Err("The subtitle to burn in is unavailable.".into());
            }
            if encode.is_none() {
                return Err("Burning subtitles requires video encoding.".into());
            }
        }
    }
    if let Operation::Trim { remove, .. } = &job.operation
        && (remove.is_empty() || remove.len() > 4)
    {
        return Err("Choose between one and four removal ranges.".into());
    }
    Ok(())
}
fn wait_control(control: &Control) -> Result<()> {
    while control.pause.load(Ordering::Acquire) && !control.stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(80));
    }
    if control.stop.load(Ordering::Acquire) {
        Err("Stopped; the original media has been preserved.".into())
    } else {
        Ok(())
    }
}
struct WorkArea {
    root: PathBuf,
    output: PathBuf,
}
impl WorkArea {
    fn new(work_root: &Path, output: &Path) -> Result<Self> {
        ordinary(work_root)?;
        fs::create_dir_all(work_root).map_err(|_| "Job storage cannot be created.")?;
        ordinary(work_root)?;
        let root = work_root.join(format!("media-work-{}", stamp()));
        fs::create_dir(&root).map_err(|_| "Temporary media storage cannot be created.")?;
        let extension = output
            .extension()
            .and_then(|x| x.to_str())
            .ok_or("The output format is invalid.")?;
        let temporary = root.join(format!("result.{extension}"));
        Ok(Self {
            root,
            output: temporary,
        })
    }
    fn subtitle(&self, path: &Path, index: usize) -> Result<PathBuf> {
        ordinary(path)?;
        let extension = path
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("ass")
            .to_ascii_lowercase();
        if !matches!(extension.as_str(), "ass" | "ssa" | "srt" | "vtt") {
            return Err("Import a supported text subtitle for rendering. Bitmap subtitles need OCR before text styling is possible.".into());
        }
        let name = format!("subtitle-{index}.{extension}");
        let prepared = self.root.join(name);
        fs::copy(path, &prepared).map_err(|_| "The subtitle could not be prepared for preview.")?;
        Ok(prepared)
    }
}
impl Drop for WorkArea {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn helper_current_dir(work: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        fn drive_root(path: &Path) -> Option<PathBuf> {
            match path.components().next() {
                Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
                    std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => {
                        Some(PathBuf::from(format!("{}:\\", drive as char)))
                    }
                    _ => None,
                },
                _ => None,
            }
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDriveTypeW(root: *const u16) -> u32;
        }
        let candidates = std::iter::once(work.to_path_buf())
            .chain(std::env::var_os("SystemRoot").map(PathBuf::from))
            .chain(std::env::current_exe().ok());
        for root in candidates.filter_map(|path| drive_root(&path)) {
            let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
            if matches!(unsafe { GetDriveTypeW(wide.as_ptr()) }, 2 | 3 | 6)
                && root.is_dir()
                && ordinary(&root).is_ok()
            {
                return Ok(root);
            }
        }
        Err("A local helper working directory is unavailable. No source was changed.".into())
    }
    #[cfg(not(windows))]
    {
        Ok(work.to_path_buf())
    }
}
fn ffmpeg(work: &WorkArea) -> Result<Command> {
    let mut cmd = command("ffmpeg");
    cmd.current_dir(helper_current_dir(&work.root)?).args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-progress",
        "pipe:1",
        "-stats_period",
        "0.25",
    ]);
    Ok(cmd)
}
pub(crate) fn validate_encode_config(config: &EncodeConfig) -> Result<()> {
    if config
        .max_frame_rate
        .as_deref()
        .is_some_and(|rate| !crate::model::valid_frame_rate(rate))
    {
        return Err("Choose a supported frame rate.".into());
    }
    if config
        .max_height
        .is_some_and(|height| !(144..=8640).contains(&height))
    {
        return Err("The maximum video height is unsupported.".into());
    }
    crate::backend::encoder_arguments(
        &config.encoder,
        config.quality,
        &config.preset,
        &config.advanced,
        None,
    )?;
    crate::backend::audio_encoder_arguments(&config.advanced)?;
    Ok(())
}
pub(crate) fn verify_encoder_configuration(
    video_arguments: &[String],
    audio_arguments: &[String],
    background_threads: Option<usize>,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut cmd = command("ffmpeg");
    crate::backend::sample_input_thread_arguments(&mut cmd, background_threads);
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:r=2:d=0.5",
    ]);
    if !audio_arguments.is_empty() {
        cmd.args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"]);
    }
    cmd.args(video_arguments).args(audio_arguments).args([
        "-frames:v:0",
        "1",
        "-t",
        "0.5",
        "-f",
        "null",
        "-",
    ]);
    capture(cmd,cancel,Duration::from_secs(45),64*1024).map(|_|()).map_err(|error|format!("The selected encoder configuration failed its short encode check. Media was retained. {error}"))
}
fn encode_args(cmd: &mut Command, config: &EncodeConfig) -> Result<()> {
    validate_encode_config(config)?;
    cmd.args(crate::backend::encoder_arguments(
        &config.encoder,
        config.quality,
        &config.preset,
        &config.advanced,
        None,
    )?);
    Ok(())
}
fn execute_encoding(
    cmd: Command,
    config: Option<&EncodeConfig>,
    video_map: &str,
    spec: CommandStage<'_>,
) -> Result<()> {
    let CommandStage {
        storage,
        duration,
        base,
        weight,
        index,
        total,
        sender,
        control,
        stage,
    } = spec;
    if !config.is_some_and(|config| config.advanced.multipass) {
        return execute(
            cmd,
            CommandStage {
                storage,
                duration,
                base,
                weight,
                index,
                total,
                sender,
                control,
                stage,
            },
        );
    }
    let folder = storage
        .as_ref()
        .ok_or("Two-pass encoding requires owned job storage.")?;
    let _pass_directories = crate::backend::sample_pin_directories(folder)?;
    let pass =
        crate::backend::verbatim_codec_path(&folder.join(format!("video-pass-{}", stamp())))?;
    let original = cmd
        .get_args()
        .map(|arg| arg.to_os_string())
        .collect::<Vec<_>>();
    let output = original
        .last()
        .ok_or("The encoded output is unavailable.")?;
    let make = |args: Vec<std::ffi::OsString>| {
        let mut next = Command::new(cmd.get_program());
        if let Some(cwd) = cmd.get_current_dir() {
            next.current_dir(cwd);
        }
        next.args(args);
        next
    };
    let analysis = first_pass_arguments(&original, pass.as_os_str(), video_map)?;
    execute(
        make(analysis),
        CommandStage {
            storage: storage.clone(),
            duration,
            base,
            weight: weight * 0.45,
            index,
            total,
            sender,
            control,
            stage: "Analysing Two-Pass Video",
        },
    )?;
    let mut final_args = original[..original.len() - 1].to_vec();
    final_args.extend([
        "-pass:v:0".into(),
        "2".into(),
        "-passlogfile:v:0".into(),
        pass.into_os_string(),
        output.clone(),
    ]);
    execute(
        make(final_args),
        CommandStage {
            storage,
            duration,
            base: base + weight * 0.45,
            weight: weight * 0.55,
            index,
            total,
            sender,
            control,
            stage,
        },
    )
}

fn first_pass_arguments(
    original: &[std::ffi::OsString],
    pass: &std::ffi::OsStr,
    video_map: &str,
) -> Result<Vec<std::ffi::OsString>> {
    if original.is_empty() {
        return Err("The encoded output is unavailable.".into());
    }
    let mut analysis = Vec::new();
    let mut position = 0;
    while position + 1 < original.len() {
        if original[position] == "-map" {
            if position + 2 >= original.len() {
                return Err("A selected track mapping is incomplete.".into());
            }
            position += 2;
            continue;
        }
        analysis.push(original[position].clone());
        position += 1;
    }
    analysis.extend([
        "-map".into(),
        video_map.into(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-pass:v:0".into(),
        "1".into(),
        "-passlogfile:v:0".into(),
        pass.to_owned(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ]);
    Ok(analysis)
}

/// Track review must validate and filter the kept picture, not an unrelated
/// first source video. Cover-art streams stay copy-only to avoid encoding art.
fn selected_encoding_source(source: &MediaInfo, streams: &[u32]) -> Result<MediaInfo> {
    let selected = source
        .tracks
        .iter()
        .filter(|track| track.kind == "video" && streams.contains(&track.index))
        .collect::<Vec<_>>();
    let [track] = selected.as_slice() else {
        return Err("Encoding requires exactly one kept picture track. In Tracks, keep the main picture and uncheck other video or cover-art tracks, or disable encoding to copy multiple tracks.".into());
    };
    let video=source.video_streams.iter().find(|video|video["index"].as_u64()==Some(track.index as u64)).ok_or("The kept video track is cover art or has no usable picture metadata. Keep an ordinary picture track before encoding.")?;
    let mut result = source.clone();
    result.video_streams = vec![video.clone()];
    result.width = video["width"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or("The kept picture width is unavailable.")?;
    result.height = video["height"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or("The kept picture height is unavailable.")?;
    result.fps = crate::model::source_frame_rate(video)
        .map(|(n, d)| n as f64 / d as f64)
        .ok_or("The kept picture frame rate is unavailable.")?;
    Ok(result)
}

fn frame_filter(config: &EncodeConfig, source: &MediaInfo) -> Result<Option<String>> {
    let Some(cap) = config
        .max_frame_rate
        .as_deref()
        .filter(|cap| *cap != "original")
    else {
        return Ok(None);
    };
    if source.video_streams.len() != 1 {
        return Err("Frame-rate conversion requires one video stream; review multiple-video sources separately.".into());
    }
    let mut video = source.video_streams[0].clone();
    if config.advanced.deinterlace {
        video["field_order"] = serde_json::json!("progressive");
    }
    crate::model::frame_rate_filter(&video, cap)
}
fn video_filters(config: &EncodeConfig, source: &MediaInfo) -> Result<Vec<String>> {
    let video = source
        .video_streams
        .first()
        .ok_or("A video stream is required for picture filtering.")?;
    crate::backend::advanced_video_filters(
        &config.advanced,
        video,
        config.max_height.unwrap_or(0),
        config.max_frame_rate.as_deref().unwrap_or("original"),
    )
}
fn filtered_dimensions(config: &EncodeConfig, source: &MediaInfo) -> Result<(u32, u32)> {
    let width = source
        .width
        .checked_sub(config.advanced.crop_left + config.advanced.crop_right)
        .filter(|width| *width >= 2)
        .ok_or("Crop removes the video width.")?;
    let height = source
        .height
        .checked_sub(config.advanced.crop_top + config.advanced.crop_bottom)
        .filter(|height| *height >= 2)
        .ok_or("Crop removes the video height.")?;
    if let Some(limit) = config.max_height.filter(|limit| *limit < height) {
        Ok((
            ((width as f64 * limit as f64 / height as f64) / 2.0)
                .round()
                .max(1.0) as u32
                * 2,
            limit,
        ))
    } else {
        Ok((width, height))
    }
}

fn validate_encoded_merge_aspect(video: &Value) -> Result<()> {
    let square = video["sample_aspect_ratio"]
        .as_str()
        .and_then(|value| {
            let (numerator, denominator) = value.split_once(':')?;
            let numerator = numerator.parse::<u64>().ok()?;
            let denominator = denominator.parse::<u64>().ok()?;
            Some(numerator > 0 && denominator > 0 && numerator == denominator)
        })
        .unwrap_or(false);
    if !square {
        return Err("Encoded merging requires known square pixels. This source has non-square or unknown pixel aspect ratio; review it separately to avoid distorting the picture. Compatible direct merging retains its original aspect ratio.".into());
    }
    Ok(())
}
/// Validates cached inventory only; safe to call before queue hashing on the UI.
pub(crate) fn validate_encoded_merge_source(source: &MediaInfo) -> Result<()> {
    let [video] = source.video_streams.as_slice() else {
        return Err("Encoded merging requires one ordinary video stream in each source; review complex sources separately.".into());
    };
    validate_encoded_merge_aspect(video)
}

fn merge_frame_rate(config: &EncodeConfig, inputs: &[MediaInfo]) -> Result<Option<String>> {
    let Some(cap) = config
        .max_frame_rate
        .as_deref()
        .filter(|cap| *cap != "original")
    else {
        return Ok(None);
    };
    let mut target =
        crate::model::frame_rate_ratio(cap).ok_or("Choose a supported maximum frame rate.")?;
    for input in inputs {
        frame_filter(config, input)?;
        let rate = crate::model::source_frame_rate(&input.video_streams[0])
            .ok_or("A merge source frame rate is unknown.")?;
        if rate.0 as u128 * (target.1 as u128) < target.0 as u128 * rate.1 as u128 {
            target = rate;
        }
    }
    // All intermediate parts need one cadence. Taking the lowest input rate
    // also prevents an explicit cap from upsampling a lower-rate source.
    Ok(Some(format!("{}/{}", target.0, target.1)))
}
fn set_defaults(cmd: &mut Command, kinds: &[(String, bool)]) {
    let (mut audio, mut subtitle) = (0usize, 0usize);
    for (kind, _) in kinds {
        let (kind_letter, index) = match kind.as_str() {
            "audio" => {
                let n = audio;
                audio += 1;
                ("a", n)
            }
            "subtitle" => {
                let n = subtitle;
                subtitle += 1;
                ("s", n)
            }
            _ => continue,
        };
        // Only change the user's selected default. Absolute disposition values
        // also erase forced, accessibility, commentary and other source flags.
        let disposition = if index == 0 { "+default" } else { "-default" };
        cmd.arg(format!("-disposition:{kind_letter}:{index}"))
            .arg(disposition);
    }
}
// Standalone ASS/SRT exports do not carry container disposition metadata.
// Keep all FFprobe-supported flags, not only the forced flag exposed by the UI.
type SubtitleFlags = BTreeSet<String>;
fn disposition_flags(stream: &Value) -> Result<SubtitleFlags> {
    let flags = stream["disposition"]
        .as_object()
        .ok_or("Track disposition metadata is unavailable.")?;
    let mut enabled = SubtitleFlags::new();
    for (name, value) in flags {
        if !matches!(value.as_u64(), Some(0 | 1))
            || name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        {
            return Err("Track disposition metadata is invalid or unsupported.".into());
        }
        if value.as_u64() == Some(1) {
            enabled.insert(name.clone());
        }
    }
    Ok(enabled)
}
fn subtitle_flags_from_probe(data: &Value) -> Result<BTreeMap<u32, SubtitleFlags>> {
    let streams = data["streams"]
        .as_array()
        .ok_or("Subtitle disposition analysis has no streams.")?;
    let mut result = BTreeMap::new();
    for stream in streams
        .iter()
        .filter(|stream| stream["codec_type"] == "subtitle")
    {
        let index = stream["index"]
            .as_u64()
            .and_then(|index| u32::try_from(index).ok())
            .ok_or("A subtitle stream index is invalid.")?;
        let enabled = disposition_flags(stream)?;
        if result.insert(index, enabled).is_some() {
            return Err("Subtitle disposition analysis contains duplicate streams.".into());
        }
    }
    Ok(result)
}
fn subtitle_flags(input: &Path, cancel: &AtomicBool) -> Result<BTreeMap<u32, SubtitleFlags>> {
    let mut cmd = command("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "stream=index,codec_type:stream_disposition",
        "-of",
        "json",
    ])
    .arg(input);
    let data: Value = serde_json::from_slice(&capture(
        cmd,
        cancel,
        Duration::from_secs(45),
        4 * 1024 * 1024,
    )?)
    .map_err(|_| "Subtitle disposition analysis was invalid.")?;
    subtitle_flags_from_probe(&data)
}
fn selected_subtitle_defaults(
    flags: impl IntoIterator<Item = SubtitleFlags>,
) -> Vec<SubtitleFlags> {
    flags
        .into_iter()
        .enumerate()
        .map(|(index, mut flags)| {
            flags.remove("default");
            if index == 0 {
                flags.insert("default".into());
            }
            flags
        })
        .collect()
}
fn set_trim_defaults(cmd: &mut Command, kinds: &[(String, bool)], subtitles: &[SubtitleFlags]) {
    // Avoid emitting two -disposition:s options: FFmpeg uses the last one,
    // which would discard explicitly restored flags if it were only +default.
    let copied: Vec<_> = kinds
        .iter()
        .filter(|(kind, _)| kind != "subtitle")
        .cloned()
        .collect();
    set_defaults(cmd, &copied);
    for (index, flags) in subtitles.iter().enumerate() {
        let value = if flags.is_empty() {
            "0".into()
        } else {
            flags.iter().cloned().collect::<Vec<_>>().join("+")
        };
        cmd.arg(format!("-disposition:s:{index}")).arg(value);
    }
}
fn validate_trim_subtitle_flags(
    expected: &[SubtitleFlags],
    actual: &BTreeMap<u32, SubtitleFlags>,
) -> Result<()> {
    if expected.len() != actual.len() {
        return Err("Verification found missing or unexpected trimmed subtitle flags. The original media is unchanged.".into());
    }
    for (index, (expected, actual)) in expected.iter().zip(actual.values()).enumerate() {
        if expected != actual {
            return Err(format!(
                "Verification found changed subtitle flags on track {}. The original media is unchanged.",
                index + 1
            ));
        }
    }
    Ok(())
}

fn kept_ranges(remove: &[CutRange], duration: f64) -> Result<Vec<CutRange>> {
    let mut cuts = remove.to_vec();
    cuts.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut previous = 0.0;
    let mut kept = Vec::new();
    for cut in cuts {
        if !cut.start.is_finite()
            || !cut.end.is_finite()
            || cut.start < 0.0
            || cut.end <= cut.start
            || cut.end > duration + 0.001
            || cut.start < previous
        {
            return Err("Removal ranges must be within the video and must not overlap.".into());
        }
        if cut.start > previous + 0.001 {
            kept.push(CutRange {
                start: previous,
                end: cut.start,
            });
        }
        previous = cut.end;
    }
    if previous < duration - 0.001 {
        kept.push(CutRange {
            start: previous,
            end: duration,
        });
    }
    if kept.iter().map(|x| x.end - x.start).sum::<f64>() < 0.05 {
        return Err("The removal ranges would remove the entire video.".into());
    }
    Ok(kept)
}
fn progress(
    sender: &Sender<MediaEvent>,
    index: usize,
    total: usize,
    fraction: f32,
    eta: Option<f64>,
    stage: &str,
) {
    let _ = sender.send(MediaEvent::Progress {
        index,
        total,
        fraction: fraction.clamp(0.0, 1.0),
        eta_seconds: eta,
        eta_lower_seconds: None,
        eta_upper_seconds: None,
        eta_confidence: None,
        stage: stage.into(),
        source_check: None,
    });
}

#[cfg(windows)]
fn suspend(child: &Child, pause: bool) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtSuspendProcess(process: *mut std::ffi::c_void) -> i32;
        fn NtResumeProcess(process: *mut std::ffi::c_void) -> i32;
    }
    let status = unsafe {
        if pause {
            NtSuspendProcess(child.as_raw_handle())
        } else {
            NtResumeProcess(child.as_raw_handle())
        }
    };
    if status >= 0 {
        Ok(())
    } else {
        Err("The media process could not be paused or resumed.".into())
    }
}
#[cfg(unix)]
fn suspend(child: &Child, pause: bool) -> Result<()> {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    #[cfg(target_os = "linux")]
    let signals = (19, 18);
    #[cfg(not(target_os = "linux"))]
    let signals = (17, 19);
    if unsafe {
        kill(
            -(child.id() as i32),
            if pause { signals.0 } else { signals.1 },
        )
    } == 0
    {
        Ok(())
    } else {
        Err("The media process could not be paused or resumed.".into())
    }
}
#[cfg(not(any(windows, unix)))]
fn suspend(_child: &Child, _pause: bool) -> Result<()> {
    Err("Pausing is unavailable on this platform.".into())
}
fn suspend_group(child: &Child, guard: &ProcessGuard, pause: bool) -> Result<()> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Pids {
            assigned: u32,
            listed: u32,
            ids: [usize; 128],
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryInformationJobObject(
                job: isize,
                class: u32,
                information: *mut std::ffi::c_void,
                size: u32,
                returned: *mut u32,
            ) -> i32;
            fn OpenProcess(access: u32, inherit: i32, id: u32) -> isize;
            fn CloseHandle(handle: isize) -> i32;
        }
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtSuspendProcess(process: *mut std::ffi::c_void) -> i32;
            fn NtResumeProcess(process: *mut std::ffi::c_void) -> i32;
        }
        let mut ids = Pids {
            assigned: 0,
            listed: 0,
            ids: [0; 128],
        };
        if unsafe {
            QueryInformationJobObject(
                guard.0,
                3,
                (&mut ids as *mut Pids).cast(),
                std::mem::size_of::<Pids>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return suspend(child, pause);
        }
        if ids.assigned > 128 {
            return Err("The media process group could not be paused safely.".into());
        }
        let mut processes = ids.ids[..ids.listed as usize].to_vec();
        processes.sort_by_key(|id| if *id == child.id() as usize { 0 } else { 1 });
        for id in processes {
            let handle = unsafe { OpenProcess(0x800 | 0x1000, 0, id as u32) };
            if handle == 0 {
                continue;
            }
            let status = unsafe {
                if pause {
                    NtSuspendProcess(handle as *mut _)
                } else {
                    NtResumeProcess(handle as *mut _)
                }
            };
            unsafe {
                CloseHandle(handle);
            }
            if status < 0 {
                return Err("A media subprocess could not be paused or resumed.".into());
            }
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = guard;
        suspend(child, pause)
    }
}
const DIAGNOSTIC_TAIL_LIMIT: usize = 8192;
const TECHNICAL_DETAILS: &str = "\n\nTechnical Details:\n";

fn diagnostic_tail(mut source: impl Read) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match source.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tail.len() + n > DIAGNOSTIC_TAIL_LIMIT {
                    tail.drain(..tail.len() + n - DIAGNOSTIC_TAIL_LIMIT);
                }
                tail.extend_from_slice(&buffer[..n]);
            }
        }
    }
    tail
}

fn media_failure(stage: &str, code: Option<i32>, tail: &[u8]) -> String {
    let raw = String::from_utf8_lossy(tail);
    let lower = raw.to_ascii_lowercase();
    let advice = if lower.contains("non-monotonic dts")
        || lower.contains("non monotonically increasing dts")
    {
        "Audio or video timestamps go backwards. Review synchronisation and try explicit audio re-encoding when passthrough is selected."
    } else if lower.contains("no space left")
        || lower.contains("not enough space")
        || lower.contains("disk full")
    {
        "Storage is full. Free space in job storage and the output location before retrying."
    } else if lower.contains("permission denied") || lower.contains("access is denied") {
        "Access was denied. Check the selected locations and whether another application holds the media open."
    } else if lower.contains("invalid data found")
        || lower.contains("invalid nal")
        || lower.contains("error while decoding")
    {
        "The media contains unreadable or unsupported data. Run an integrity check before retrying."
    } else if lower.contains("unknown encoder")
        || lower.contains("encoder not found")
        || lower.contains("no capable devices")
        || lower.contains("cannot load nvcuda")
    {
        "The selected encoder is unavailable. Check the runtime tools, hardware support and driver, or choose a compatible CPU encoder."
    } else {
        "Review the technical details, selected codecs and container before retrying."
    };
    let exit = code.map_or(String::new(), |value| format!(" (code {value})"));
    let mut message = format!("{stage} failed{exit}. {advice} Original media was retained.");
    if !raw.trim().is_empty() {
        message.push_str(TECHNICAL_DETAILS);
        message.push_str(raw.trim());
    }
    message
}

struct CommandStage<'a> {
    storage: Option<PathBuf>,
    duration: f64,
    base: f32,
    weight: f32,
    index: usize,
    total: usize,
    sender: &'a Sender<MediaEvent>,
    control: &'a Control,
    stage: &'a str,
}
fn execute(mut cmd: Command, spec: CommandStage<'_>) -> Result<()> {
    let CommandStage {
        storage,
        duration,
        base,
        weight,
        index,
        total,
        sender,
        control,
        stage,
    } = spec;
    wait_control(control)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, _process_guard) = spawn_managed(&mut cmd)?;
    let stdout = child
        .stdout
        .take()
        .ok_or("FFmpeg progress was unavailable.")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("FFmpeg diagnostics were unavailable.")?;
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // Retain a bounded local diagnostic tail while continuously draining pipes.
    // The UI discloses raw details only on request.
    let errors = thread::spawn(move || diagnostic_tail(stderr));
    let start = Instant::now();
    let mut space_check = Instant::now();
    let mut paused = false;
    let mut paused_at = None;
    let mut paused_time = Duration::ZERO;
    let mut last_fraction = 0.0;
    let mut completed_seconds = 0.0f64;
    let mut estimator = crate::eta::Estimator::default();
    let mut last_progress = Instant::now();
    let mut parent_status = None;
    let mut failed_status = None;
    progress(sender, index, total, base, None, stage);
    let result: Result<()> = loop {
        if control.stop.load(Ordering::Acquire) {
            if paused {
                let _ = suspend_group(&child, &_process_guard, false);
            }
            _process_guard.terminate();
            let _ = child.kill();
            let _ = child.wait();
            break Err("Stopped; the original media has been preserved.".into());
        }
        if space_check.elapsed() > Duration::from_secs(1) {
            space_check = Instant::now();
            if let Some(storage) = &storage
                && let Err(error) = check_space(storage, 0, control.reserve.load(Ordering::Acquire))
            {
                if paused {
                    let _ = suspend_group(&child, &_process_guard, false);
                }
                _process_guard.terminate();
                let _ = child.kill();
                let _ = child.wait();
                break Err(error);
            }
        }
        let requested = control.pause.load(Ordering::Acquire);
        let resuming = paused && !requested;
        if requested != paused {
            if let Err(error) = suspend_group(&child, &_process_guard, requested) {
                _process_guard.terminate();
                let _ = child.kill();
                let _ = child.wait();
                break Err(error);
            }
            paused = requested;
            if paused {
                paused_at = Some(Instant::now());
                progress(
                    sender,
                    index,
                    total,
                    base + weight * last_fraction,
                    None,
                    "Paused",
                );
            } else if let Some(time) = paused_at.take() {
                paused_time += time.elapsed();
            }
        }
        let previous_fraction = last_fraction;
        for line in rx.try_iter() {
            if let Some(value) = line
                .strip_prefix("out_time_us=")
                .and_then(|x| x.parse::<f64>().ok())
                && value.is_finite()
                && value >= 0.0
            {
                completed_seconds = completed_seconds.max(value / 1_000_000.0);
                last_fraction = (completed_seconds / duration.max(0.001)).clamp(0.0, 0.999) as f32;
            }
        }
        // Emit even while a tool stops reporting timestamps, so an old ETA
        // becomes unknown after a stall rather than staying on screen.
        // Publish first progress and resume immediately, even when the next
        // periodic ETA update is not due yet.
        let first_progress = previous_fraction == 0.0 && last_fraction > 0.0;
        if !paused
            && (resuming || first_progress || last_progress.elapsed() >= Duration::from_millis(250))
        {
            let elapsed = start.elapsed().saturating_sub(paused_time).as_secs_f64();
            let eta = estimator.update_for_context(
                crate::cpu_budget::revision(),
                elapsed,
                completed_seconds,
                duration,
            );
            let _ = sender.send(MediaEvent::Progress {
                index,
                total,
                fraction: (base + weight * last_fraction).clamp(0.0, 1.0),
                eta_seconds: eta.map(|value| value.seconds),
                eta_lower_seconds: eta.map(|value| value.lower_seconds),
                eta_upper_seconds: eta.map(|value| value.upper_seconds),
                eta_confidence: eta.map(|value| value.confidence),
                stage: stage.into(),
                source_check: None,
            });
            last_progress = Instant::now();
        }
        if parent_status.is_none() {
            match child.try_wait() {
                Ok(status) => parent_status = status,
                Err(_) => {
                    _process_guard.terminate();
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("The media process could not be monitored.".into());
                }
            }
        }
        if let Some(status) = parent_status {
            if !status.success() {
                failed_status = Some(status.code());
                _process_guard.terminate();
                break Err(format!(
                    "{stage} failed. The original media is unchanged; review codec and container compatibility."
                ));
            }
            // A launcher can exit before its media-tool descendant. Keep
            // controls and storage checks live until both inherited pipes end.
            if reader.is_finished() && errors.is_finished() {
                break Ok(());
            }
        }
        thread::sleep(Duration::from_millis(80));
    };
    let _ = reader.join();
    let diagnostic = errors.join().unwrap_or_default();
    if let Some(code) = failed_status {
        return Err(media_failure(stage, code, &diagnostic));
    }
    result?;
    progress(sender, index, total, base + weight, None, stage);
    Ok(())
}
fn publish_atomic(temporary: &Path, output: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let old: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
        let new: Vec<u16> = output.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { MoveFileExW(old.as_ptr(), new.as_ptr(), 8) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::hard_link(temporary, output)?;
        let _ = fs::remove_file(temporary);
        Ok(())
    }
}
fn available_bytes(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                path: *const u16,
                available: *mut u64,
                total: *mut u64,
                free: *mut u64,
            ) -> i32;
        }
        let ancestor = path.ancestors().find(|p| p.exists())?;
        let wide: Vec<u16> = ancestor.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut available, mut total, mut free) = (0, 0, 0);
        if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) } != 0
        {
            Some(available)
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}
fn check_space(path: &Path, needed: u64, reserve: u64) -> Result<()> {
    if let Some(available) = available_bytes(path)
        && available < reserve.saturating_add(needed)
    {
        return Err("There is not enough free storage for this item while preserving the configured free-space reserve.".into());
    }
    Ok(())
}
// Cleanup is armed only after create_new succeeds. The held handle is the
// authority for copying, readback, publication and failure cleanup; a pathname
// replacement must never become an output or an item scheduled for deletion.
struct PartialOutput {
    file: fs::File,
    armed: bool,
}
impl PartialOutput {
    fn create(path: &Path) -> std::io::Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options
                .access_mode(0xC001_0000)
                .share_mode(1 | 4)
                .custom_flags(0x0020_0000);
        }
        let file = options.open(path)?;
        Ok(Self { file, armed: true })
    }

    fn publish(&mut self, output: &Path) -> std::io::Result<PublishedOutput> {
        let identity = PublishedIdentity::read(&self.file)?;
        rename_owned_partial(&self.file, output)?;
        self.armed = false;
        Ok(PublishedOutput {
            path: output.to_path_buf(),
            identity,
        })
    }
}
#[cfg(windows)]
fn rename_owned_partial(file: &fs::File, output: &Path) -> std::io::Result<()> {
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    if !output.is_absolute() {
        return Err(std::io::Error::other(
            "The publication target must be absolute.",
        ));
    }
    #[repr(C)]
    struct RenameInformation {
        flags: u32,
        root: isize,
        name_bytes: u32,
        name: [u16; 1],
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
    let name: Vec<u16> = output.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(std::io::Error::other(
            "The publication target contains a NUL character.",
        ));
    }
    let name_bytes = name
        .len()
        .checked_mul(2)
        .and_then(|bytes| u32::try_from(bytes).ok())
        .ok_or_else(|| std::io::Error::other("The publication target is too long."))?;
    let size = std::mem::offset_of!(RenameInformation, name) + name_bytes as usize + 2;
    let buffer_size = u32::try_from(size)
        .map_err(|_| std::io::Error::other("The publication target is too long."))?;
    // Word storage supplies the native structure's alignment. The zero flags
    // mean ReplaceIfExists=false, so a pre-existing destination is preserved.
    let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let information = storage.as_mut_ptr().cast::<RenameInformation>();
    unsafe {
        (*information).name_bytes = name_bytes;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*information).name).cast::<u16>(),
            name.len(),
        );
        if SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            3,
            information.cast(),
            buffer_size,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}
#[cfg(not(windows))]
fn rename_owned_partial(_file: &fs::File, _output: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "Atomic publication from an owned destination handle is unavailable on this platform.",
    ))
}
impl Drop for PartialOutput {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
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
            // Even if its name moved, this is precisely the file created by
            // this operation. An unrelated replacement at that name survives.
            let _ = unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle() as isize,
                    4,
                    (&delete as *const u8).cast(),
                    1,
                )
            };
        }
        // Other platforms retain the temporary until an equivalent ownership-
        // checked handle deletion is available, rather than unlinking a path.
    }
}
fn publish(
    temporary: &Path,
    output: &Path,
    reserve: u64,
    control: &Control,
) -> Result<PublishedOutput> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(temporary)
        .map_err(|_| "The verified output cannot be opened.")?;
    file.sync_all()
        .map_err(|_| "The verified output cannot be saved to storage.")?;
    let bytes = file
        .metadata()
        .map_err(|_| "The output size cannot be checked.")?
        .len();
    drop(file);
    if bytes == 0 {
        return Err("The output is empty; the original media is unchanged.".into());
    }
    let parent = output.parent().ok_or("The output has no parent folder.")?;
    ordinary(parent)?;
    let _directories = crate::backend::OutputDirectories::create(parent)?;
    ordinary(parent)?;
    check_space(parent, 0, reserve)?;
    match publish_owned(temporary, output) {
        Ok(published) => return Ok(published),
        Err(error) => {
            #[cfg(windows)]
            let cross_volume = error.raw_os_error() == Some(17);
            #[cfg(not(windows))]
            let cross_volume = error.raw_os_error() == Some(18);
            if !cross_volume {
                return Err("The output cannot be published safely. It may already exist or the destination may be unavailable.".into());
            }
        }
    }
    check_space(parent, bytes, reserve)?;
    let partial_path = parent.join(format!(".media-publish-{}.partial", stamp()));
    let mut source =
        fs::File::open(temporary).map_err(|_| "The verified result cannot be read.")?;
    let mut partial = PartialOutput::create(&partial_path)
        .map_err(|_| "The destination cannot accept the completed media.")?;
    let mut reader = crate::bulk_io::BulkFile::new(&mut source);
    let mut copy = crate::bulk_io::BulkFile::new(&mut partial.file);
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut written = 0u64;
    loop {
        wait_control(control)?;
        if written.is_multiple_of(32 * 1024 * 1024) {
            check_space(parent, 0, reserve)?;
        }
        let count = reader
            .read(&mut buffer)
            .map_err(|_| "The completed media could not be read completely.")?;
        if count == 0 {
            break;
        }
        copy.write_all(&buffer[..count])
            .map_err(|_| "The destination became full or unavailable.")?;
        written += count as u64;
    }
    copy.sync_all()
        .map_err(|_| "The destination could not save the completed media.")?;
    drop(reader);
    drop(source);
    drop(copy);
    partial
        .file
        .seek(std::io::SeekFrom::Start(0))
        .map_err(|_| "The returned media cannot be read back.")?;
    let mut source =
        fs::File::open(temporary).map_err(|_| "The completed media cannot be verified.")?;
    let mut reader = crate::bulk_io::BulkFile::new(&mut source);
    let mut copy = crate::bulk_io::BulkFile::new(&mut partial.file);
    let mut other = vec![0u8; buffer.len()];
    loop {
        wait_control(control)?;
        let count = reader
            .read(&mut buffer)
            .map_err(|_| "The completed media could not be read for verification.")?;
        if count == 0 {
            let mut extra = [0];
            if copy
                .read(&mut extra)
                .map_err(|_| "The destination could not be verified.")?
                != 0
            {
                return Err(
                    "Destination readback differs; the original media is unchanged.".into(),
                );
            }
            break;
        }
        copy.read_exact(&mut other[..count])
            .map_err(|_| "Destination readback was incomplete; the original media is unchanged.")?;
        if buffer[..count] != other[..count] {
            return Err("Destination readback differs; the original media is unchanged.".into());
        }
    }
    drop(reader);
    drop(copy);
    drop(source);
    wait_control(control)?;
    check_space(parent, 0, reserve)?;
    partial.publish(output).map_err(|_| {
        "The verified destination could not be published without overwriting another item."
            .to_string()
    })
}

fn matching_tracks(first: &MediaInfo, next: &MediaInfo) -> bool {
    first
        .tracks
        .iter()
        .filter(|t| matches!(t.kind.as_str(), "video" | "audio" | "subtitle"))
        .map(|t| (&t.kind, &t.codec, t.channels))
        .eq(next
            .tracks
            .iter()
            .filter(|t| matches!(t.kind.as_str(), "video" | "audio" | "subtitle"))
            .map(|t| (&t.kind, &t.codec, t.channels)))
}
fn copy_signature(input: &Path, cancel: &AtomicBool) -> Result<Value> {
    let mut cmd = command("ffprobe");
    let fields = "stream=index,codec_type,codec_name,profile,width,height,pix_fmt,sample_rate,channels,channel_layout,time_base,extradata_size,extradata_hash:stream_tags=language,title,filename,mimetype:stream_disposition";
    cmd.args([
        "-v",
        "error",
        "-show_data_hash",
        "sha256",
        "-show_entries",
        fields,
        "-of",
        "json",
    ])
    .arg(input);
    let output = capture(cmd, cancel, Duration::from_secs(45), 16 * 1024 * 1024)?;
    serde_json::from_slice(&output).map_err(|_| "Merge compatibility data was invalid.".into())
}
// Attachment packets are not part of a concat timeline. Collect each distinct
// payload directly from its owning input and check it again before publication.
type AttachmentKey = (String, String, String);
fn attachments(data: &Value) -> Result<BTreeMap<AttachmentKey, u64>> {
    let mut found = BTreeMap::new();
    for stream in data["streams"]
        .as_array()
        .ok_or("Missing merge stream information.")?
    {
        if stream["codec_type"] != "attachment" {
            continue;
        }
        let hash = stream["extradata_hash"]
            .as_str()
            .filter(|v| v.starts_with("SHA256:") && v.len() == 71)
            .ok_or("An attachment could not be fingerprinted. The originals are unchanged.")?;
        let tag = |name: &str| stream["tags"][name].as_str().unwrap_or_default().to_owned();
        found.insert(
            (tag("filename"), tag("mimetype"), hash.to_owned()),
            stream["index"]
                .as_u64()
                .ok_or("Missing attachment index.")?,
        );
    }
    Ok(found)
}

fn validate_merge_tracks(first: &Value, next: &Value, encoded: bool) -> Result<()> {
    let streams = first["streams"]
        .as_array()
        .ok_or("Missing initial track details.")?;
    let other = next["streams"]
        .as_array()
        .ok_or("Missing merge track details.")?;
    let keep = |stream: &&Value| !encoded || stream["codec_type"] != "attachment";
    if streams.iter().filter(keep).count() != other.iter().filter(keep).count() {
        return Err("Merge track layouts differ. Align the tracks or use encoded merge for differing attachments.".into());
    }
    for (left, right) in streams.iter().filter(keep).zip(other.iter().filter(keep)) {
        let kind = left["codec_type"].as_str().unwrap_or_default();
        if left["codec_type"] != right["codec_type"] {
            return Err("Merge track order differs. Reorder the tracks before merging.".into());
        }
        if kind == "attachment" {
            continue;
        }
        if matches!(kind, "audio" | "subtitle") {
            let role = |stream: &Value| {
                let mut flags = stream["disposition"].clone();
                if let Some(map) = flags.as_object_mut() {
                    map.remove("default");
                }
                (
                    stream["tags"]["language"]
                        .as_str()
                        .unwrap_or("und")
                        .to_ascii_lowercase(),
                    stream["tags"]["title"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    flags,
                )
            };
            if role(left) != role(right) {
                return Err(format!(
                    "The {kind} track at stream {} has a different language, title or role. Match track order and labels in Media Tools before merging.",
                    right["index"]
                ));
            }
        }
        if kind == "subtitle"
            && ["codec_name", "extradata_size", "extradata_hash"]
                .iter()
                .any(|&key| left[key] != right[key])
        {
            return Err("These videos have different subtitle formats, styles or track details. Match the subtitle tracks before merging.".into());
        }
        if !encoded
            && [
                "codec_name",
                "profile",
                "width",
                "height",
                "pix_fmt",
                "sample_rate",
                "channels",
                "channel_layout",
                "time_base",
                "extradata_size",
                "extradata_hash",
            ]
            .iter()
            .any(|&key| left[key] != right[key])
        {
            return Err(
                "Fast merge found different codec parameters. Choose encoding instead.".into(),
            );
        }
    }
    Ok(())
}

fn merge_preferences(cmd: &mut Command, source: &MediaInfo, signature: &Value) -> Result<()> {
    let streams = signature["streams"]
        .as_array()
        .ok_or("Missing track metadata.")?;
    for (kind, letter) in [("audio", "a"), ("subtitle", "s")] {
        for (n, t) in source.tracks.iter().filter(|t| t.kind == kind).enumerate() {
            // Concat can clear every disposition, including accessibility flags.
            let stream = streams
                .iter()
                .find(|s| s["index"] == t.index && s["codec_type"] == kind)
                .ok_or("Missing merge source track.")?;
            let flags = disposition_flags(stream)?;
            let value = if flags.is_empty() {
                "0".to_owned()
            } else {
                flags.into_iter().collect::<Vec<_>>().join("+")
            };
            cmd.arg(format!("-disposition:{letter}:{n}")).arg(value);
            cmd.arg(format!("-metadata:s:{letter}:{n}"))
                .arg(format!("language={}", t.language));
            cmd.arg(format!("-metadata:s:{letter}:{n}"))
                .arg(format!("title={}", t.title));
        }
    }
    Ok(())
}

fn timeline_data(input: &Path, cancel: &AtomicBool) -> Result<Value> {
    let mut cmd = command("ffprobe");
    cmd.args(["-v","error","-show_entries","stream=index,codec_type,start_time,duration:stream_tags=DURATION:format=start_time,duration","-of","json"]).arg(input);
    serde_json::from_slice(&capture(
        cmd,
        cancel,
        Duration::from_secs(45),
        4 * 1024 * 1024,
    )?)
    .map_err(|_| "Media timestamp analysis was invalid.".into())
}
fn chapter_data(input: &Path, cancel: &AtomicBool) -> Result<Value> {
    let mut cmd = command("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_chapters",
        "-show_format",
        "-of",
        "json",
    ])
    .arg(input);
    serde_json::from_slice(&capture(
        cmd,
        cancel,
        Duration::from_secs(45),
        16 * 1024 * 1024,
    )?)
    .map_err(|_| "Chapter and programme metadata analysis was invalid.".into())
}

pub(crate) fn verify_return_chapters(
    original: &fs::File,
    output: &fs::File,
    cancel: &AtomicBool,
) -> Result<()> {
    use std::io::Seek;
    fn timeline(file: &fs::File, cancel: &AtomicBool) -> Result<crate::chapter_metadata::Timeline> {
        // Use the transaction's protected file, including when it has moved to a backup name.
        let mut input = file
            .try_clone()
            .map_err(|e| format!("Open chapter verification input: {e}"))?;
        input
            .rewind()
            .map_err(|e| format!("Seek chapter verification input: {e}"))?;
        let mut cmd = command("ffprobe");
        cmd.args([
            "-v",
            "error",
            "-protocol_whitelist",
            "fd",
            "-show_chapters",
            "-of",
            "json",
            "fd:",
        ]);
        let bytes = capture_with_budget(
            cmd,
            cancel,
            Duration::from_secs(45),
            16 * 1024 * 1024,
            true,
            Stdio::from(input),
        )?;
        let data: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "The chapter timeline could not be read.")?;
        crate::chapter_metadata::Timeline::for_comparison(&data)
    }
    let expected = timeline(original, cancel)?;
    expected.validate_output(&timeline(output, cancel)?)
}
fn chapter_timeline(
    input: &Path,
    cancel: &AtomicBool,
    source: bool,
) -> Result<(crate::chapter_metadata::Timeline, f64)> {
    let data = chapter_data(input, cancel)?;
    let duration = number(&data["format"]["duration"]);
    if !duration.is_finite() || duration <= 0.0 {
        return Err("A finite container duration is required for chapter preservation.".into());
    }
    let timeline = crate::chapter_metadata::Timeline::from_probe(&data, duration)?;
    if source {
        timeline.validate_source_origin(&data)?;
    }
    Ok((timeline, duration))
}
fn map_chapter_timeline(
    cmd: &mut Command,
    work: &WorkArea,
    timeline: &crate::chapter_metadata::Timeline,
    input_index: usize,
    output: &Path,
) -> Result<()> {
    timeline.validate_container(
        output
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or(""),
    )?;
    let path = work.root.join("programme-metadata.ffmeta");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|_| "Owned programme metadata cannot be created.")?;
    file.write_all(timeline.ffmetadata()?.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| "Owned programme metadata cannot be saved.")?;
    cmd.args(["-protocol_whitelist", "file,pipe", "-f", "ffmetadata", "-i"])
        .arg(path)
        .args([
            "-map_metadata",
            &input_index.to_string(),
            "-map_chapters",
            &input_index.to_string(),
        ]);
    if output
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "mp4" | "m4v" | "mov"
            )
        })
    {
        cmd.args(["-movflags", "+use_metadata_tags"]);
    }
    Ok(())
}
fn timeline_origin(data: &Value) -> f64 {
    data["format"]["start_time"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|t| t.is_finite())
        .unwrap_or_else(|| {
            data["streams"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["start_time"].as_str().and_then(|s| s.parse::<f64>().ok()))
                .filter(|t| t.is_finite())
                .min_by(f64::total_cmp)
                .unwrap_or(0.0)
        })
}
fn selected_duration(input: &Path, indices: &[u32], cancel: &AtomicBool) -> Result<Option<f64>> {
    selected_span(&timeline_data(input, cancel)?, indices)
}
fn selected_span(data: &Value, indices: &[u32]) -> Result<Option<f64>> {
    let mut start = f64::INFINITY;
    let mut end = f64::NEG_INFINITY;
    for stream in data["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| indices.contains(&(s["index"].as_u64().unwrap_or(u64::MAX) as u32)))
    {
        if !matches!(
            stream["codec_type"].as_str().unwrap_or(""),
            "video" | "audio" | "subtitle"
        ) {
            continue;
        }
        let from = stream["start_time"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|t| t.is_finite())
            .unwrap_or(timeline_origin(data));
        let duration = number(&stream["duration"]);
        // Matroska commonly exposes an end timestamp in its DURATION tag rather
        // than stream.duration. Normal streams expose a duration independently.
        let until = if duration > 0.0 {
            from + duration
        } else if let Some(value) = stream["tags"]["DURATION"].as_str() {
            subtitle_seconds(value)?
        } else {
            return Ok(None);
        };
        start = start.min(from);
        end = end.max(until);
    }
    let span = end - start;
    Ok(if span.is_finite() && span > 0.0 {
        Some(span)
    } else {
        None
    })
}
fn concat(work: &WorkArea, parts: &[String]) -> Result<PathBuf> {
    let list = work.root.join("concat.txt");
    let mut writer = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&list)
        .map_err(|_| "The ordered merge list cannot be created.")?;
    writer
        .write_all(b"# Language: en-GB\n")
        .map_err(|_| "The merge list cannot be saved.")?;
    for part in parts {
        // Relative entries are resolved as URLs against the manifest location.
        // An absolute file: entry also works when a parent folder contains '#'.
        let absolute = work.root.join(part);
        let path = absolute
            .to_str()
            .ok_or("A merge input path cannot be represented for FFmpeg.")?;
        if path.contains(['\n', '\r']) {
            return Err(
                "A merge input contains unsupported control characters in its path.".into(),
            );
        }
        writeln!(
            writer,
            "file 'file:{}'",
            path.replace(r"\\?\UNC\", r"\\")
                .trim_start_matches(r"\\?\")
                .replace('\\', "/")
                .replace('\'', "'\\''")
        )
        .map_err(|_| "The merge list cannot be saved.")?;
    }
    writer
        .sync_all()
        .map_err(|_| "The merge list cannot be saved.")?;
    Ok(list)
}
fn verified_track_return(
    job: &JobSpec,
    validated_output: &Path,
    cancelled: &AtomicBool,
) -> Result<Option<crate::return_outputs::RecordedPair>> {
    if !matches!(job.operation, Operation::Tracks { .. }) || !job.sidecars.is_empty() {
        return Ok(None);
    }
    let [original] = job.inputs.as_slice() else {
        return Ok(None);
    };
    let Some(approved) = job
        .approved_inputs
        .first()
        .filter(|stamp| &stamp.path == original)
    else {
        return Ok(None);
    };
    let Some(original_hash) = approved.sha256.as_ref().filter(|hash| valid_sha256(hash)) else {
        return Ok(None);
    };
    let extension = job
        .output
        .extension()
        .ok_or("The verified track copy has no container extension.")?;
    let mut file = fs::File::open(validated_output)
        .map_err(|error| format!("Read verified track copy: {error}"))?;
    let output_length = file
        .metadata()
        .map_err(|error| format!("Read verified track copy size: {error}"))?
        .len();
    let output_sha256 = crate::backend::hash_reader(
        &mut crate::bulk_io::BulkFile::new(&mut file),
        cancelled,
        |_| {},
    )?;
    let pair = crate::return_outputs::RecordedPair {
        audio_repair_stream: None,
        original_path: original.clone(),
        original_length: approved.bytes,
        original_sha256: original_hash.clone(),
        output_path: job.output.clone(),
        output_length,
        output_sha256,
        target_path: original.with_extension(extension),
    };
    crate::return_outputs::preview(&pair, crate::return_outputs::ReturnOptions::default())?;
    Ok(Some(pair))
}

fn process_job(
    job: &JobSpec,
    index: usize,
    total: usize,
    sender: &Sender<MediaEvent>,
    control: &Control,
    verified: &mut VerifiedInputs,
) -> Result<u64> {
    validate_job(job)?;
    verified.acquire(job, control, |check, eta| {
        let _ = sender.send(MediaEvent::Progress {
            index,
            total,
            fraction: 0.0,
            eta_seconds: eta,
            eta_lower_seconds: None,
            eta_upper_seconds: None,
            eta_confidence: None,
            stage: if check.reused {
                "Source Contents Verified From Protected Read".into()
            } else {
                "Verifying Complete Source Contents".into()
            },
            source_check: Some(check),
        });
    })?;
    let input_stamps = capture_input_stamps(&job_read_dependencies(job))?;
    recheck_input_stamps(&job.approved_inputs)?;
    control.reserve.store(job.reserve_bytes, Ordering::Release);
    wait_control(control)?;
    progress(sender, index, total, 0.0, None, "Analysing Media");
    let mut inputs = job
        .inputs
        .iter()
        .map(|p| probe_cancellable(p, &control.stop))
        .collect::<Result<Vec<_>>>()?;
    if let Operation::Tracks {
        streams,
        encode: Some(_),
        ..
    } = &job.operation
    {
        inputs[0] = selected_encoding_source(&inputs[0], streams)?;
    }
    let source = &inputs[0];
    let metadata_inputs = if matches!(
        job.operation,
        Operation::Merge { .. } | Operation::Trim { .. }
    ) {
        job.inputs
            .iter()
            .map(|input| chapter_timeline(input, &control.stop, true))
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };
    let container = job
        .output
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("");
    match &job.operation {
        Operation::Merge { .. } => {
            for (timeline, _) in &metadata_inputs {
                timeline.validate_container(container)?;
            }
        }
        Operation::Trim { remove, .. } => {
            let kept = kept_ranges(remove, source.duration)?
                .iter()
                .map(|range| (range.start, range.end, range.end - range.start))
                .collect::<Vec<_>>();
            metadata_inputs[0]
                .0
                .trimmed(&kept)?
                .validate_container(container)?;
        }
        _ => {}
    }
    let encoding = match &job.operation {
        Operation::Tracks { encode, .. } | Operation::Merge { encode } => encode.as_ref(),
        Operation::Trim { encode, .. } => Some(encode),
        _ => None,
    };
    if let Some(config) = encoding {
        validate_encode_config(config)?;
        let mut checked = HashSet::new();
        for input in &inputs {
            if input.video_streams.len() != 1 {
                return Err("Encoding requires one ordinary video stream; review complex sources separately.".into());
            }
            let video = &input.video_streams[0];
            if matches!(job.operation, Operation::Merge { encode: Some(_) }) {
                validate_encoded_merge_source(input)?;
            }
            if ["smpte2084", "arib-std-b67"]
                .contains(&video["color_transfer"].as_str().unwrap_or(""))
                || video["color_primaries"] == "bt2020"
            {
                return Err(
                    "HDR/wide-gamut video requires a separate preservation workflow.".into(),
                );
            }
            if video["side_data_list"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|side| {
                    let kind = side["side_data_type"]
                        .as_str()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    [
                        "dovi",
                        "dolby",
                        "mastering display",
                        "content light",
                        "hdr",
                        "a53",
                        "closed caption",
                    ]
                    .iter()
                    .any(|term| kind.contains(term))
                        || side["rotation"]
                            .as_f64()
                            .is_some_and(|rotation| rotation != 0.0)
                })
                || video["tags"]["rotate"]
                    .as_str()
                    .and_then(|value| value.parse::<f64>().ok())
                    .is_some_and(|rotation| rotation != 0.0)
            {
                return Err(
                    "HDR, rotation or caption metadata requires individual preservation review."
                        .into(),
                );
            }
            if crate::model::is_interlaced(video) && !config.advanced.deinterlace {
                return Err("Enable deinterlacing before encoding interlaced video.".into());
            }
            if video["closed_captions"] == 1 {
                return Err("Embedded captions require a separate preservation workflow.".into());
            }
            video_filters(config, input)?;
            let arguments = crate::backend::encoder_arguments(
                &config.encoder,
                config.quality,
                &config.preset,
                &config.advanced,
                Some(video["pix_fmt"].as_str().unwrap_or("")),
            )?;
            if checked.insert(arguments.clone()) {
                verify_encoder_configuration(
                    &arguments,
                    &crate::backend::audio_encoder_arguments(&config.advanced)?,
                    None,
                    &control.stop,
                )?;
            }
        }
        if config.advanced.audio_mode == "opus"
            && job
                .output
                .extension()
                .is_some_and(|extension| extension != "mkv")
        {
            return Err("Choose Matroska output for Opus audio compatibility.".into());
        }
    }
    let input_bytes = job
        .inputs
        .iter()
        .filter_map(|p| fs::metadata(p).ok())
        .fold(0u64, |n, m| n.saturating_add(m.len()));
    let multiplier = if matches!(
        job.operation,
        Operation::Trim { .. } | Operation::Merge { encode: Some(_) }
    ) {
        3
    } else {
        2
    };
    check_space(
        &job.work_root,
        input_bytes.saturating_mul(multiplier),
        job.reserve_bytes,
    )?;
    let work = WorkArea::new(&job.work_root, &job.output)?;
    let mut expected_kinds = Vec::new();
    let mut merge_attachments = BTreeMap::new();
    let mp4 = matches!(
        container.to_ascii_lowercase().as_str(),
        "mp4" | "m4v" | "mov"
    );
    let mut expected_duration = source.duration;
    let mut expected_frame_rate = None;
    let mut expected_picture_dimensions = None;
    let mut expected_timeline = None;
    let mut expected_subtitle_flags: Option<Vec<SubtitleFlags>> = None;
    match &job.operation {
        Operation::Tracks {
            streams,
            subtitles,
            subtitle_order,
            burn_subtitle,
            encode,
        } => {
            if subtitles.is_empty()
                && let Some(duration) = selected_duration(&job.inputs[0], streams, &control.stop)?
            {
                expected_duration = duration;
            }
            let mut cmd = ffmpeg(&work)?;
            cmd.arg("-i").arg(&job.inputs[0]);
            for subtitle in subtitles {
                cmd.args(["-protocol_whitelist", "file,pipe", "-i"])
                    .arg(&subtitle.path);
            }
            let expected_refs: Vec<SubtitleTrackRef> = streams
                .iter()
                .filter(|index| {
                    source
                        .tracks
                        .iter()
                        .any(|t| t.index == **index && t.kind == "subtitle")
                })
                .map(|index| SubtitleTrackRef::Existing(*index))
                .chain((0..subtitles.len()).map(SubtitleTrackRef::Added))
                .collect();
            let subtitle_order = if subtitle_order.is_empty() {
                &expected_refs
            } else {
                subtitle_order
            };
            if subtitle_order.len() != expected_refs.len()
                || subtitle_order.iter().collect::<HashSet<_>>()
                    != expected_refs.iter().collect::<HashSet<_>>()
            {
                return Err("The subtitle output order must contain every retained and added subtitle exactly once.".into());
            }
            for stream in streams {
                let track = source
                    .tracks
                    .iter()
                    .find(|t| t.index == *stream)
                    .ok_or("A selected track is absent from this source; review the item.")?;
                if !matches!(
                    track.kind.as_str(),
                    "video" | "audio" | "subtitle" | "attachment"
                ) {
                    return Err("This track type cannot be retained by this tool.".into());
                }
                if track.kind == "subtitle" {
                    continue;
                }
                cmd.args(["-map", &format!("0:{stream}")]);
                expected_kinds.push((track.kind.clone(), track.forced));
            }
            for key in subtitle_order {
                match key {
                    SubtitleTrackRef::Existing(index) => {
                        let track = source
                            .tracks
                            .iter()
                            .find(|t| t.index == *index && t.kind == "subtitle")
                            .ok_or("An ordered subtitle track is absent from this source.")?;
                        cmd.args(["-map", &format!("0:{index}")]);
                        expected_kinds.push(("subtitle".into(), track.forced));
                    }
                    SubtitleTrackRef::Added(index) => {
                        cmd.args(["-map", &format!("{}:s:0", index + 1)]);
                        expected_kinds.push(("subtitle".into(), false));
                    }
                }
            }
            cmd.args(["-map_metadata", "0", "-map_chapters", "0", "-c", "copy"]);
            if let Some(config) = encode {
                encode_args(&mut cmd, config)?;
                cmd.args(crate::backend::audio_encoder_arguments(&config.advanced)?);
                expected_picture_dimensions = Some(filtered_dimensions(config, source)?);
                let mut filters = video_filters(config, source)?;
                if let Some(cap) = config
                    .max_frame_rate
                    .as_deref()
                    .filter(|cap| *cap != "original")
                {
                    let (n, d) = crate::model::frame_rate_ratio(cap)
                        .ok_or("The selected frame rate is invalid.")?;
                    expected_frame_rate = Some(source.fps.min(n as f64 / d as f64));
                }
                if let Some(subtitle) = burn_subtitle {
                    let safe = work.subtitle(subtitle, 999)?;
                    filters.push(crate::subtitle::libass_filter(&safe, None)?);
                }
                if !filters.is_empty() {
                    cmd.arg("-vf").arg(filters.join(","));
                }
            }
            let container = job
                .output
                .extension()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if mp4 {
                // MOV muxers can recreate the omitted timecode track from tags.
                cmd.args(["-write_tmcd", "0"]);
            }
            if mp4 && expected_kinds.iter().any(|t| t.0 == "subtitle") {
                // MP4's selectable subtitles cannot retain ASS style information.
                let styled = source.tracks.iter().any(|t| {
                    streams.contains(&t.index) && matches!(t.codec.as_str(), "ass" | "ssa")
                });
                let added_styled = subtitles.iter().any(|s| {
                    matches!(
                        s.path
                            .extension()
                            .and_then(|x| x.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .as_str(),
                        "ass" | "ssa"
                    )
                });
                if styled || added_styled {
                    return Err("Styled selectable subtitles require MKV, or save them alongside the video. MP4 would discard their appearance.".into());
                }
                cmd.args(["-c:s", "mov_text"]);
            }
            for (target, key) in subtitle_order.iter().enumerate() {
                if container == "mkv"
                    && let SubtitleTrackRef::Existing(index) = key
                    && source
                        .tracks
                        .iter()
                        .any(|t| t.index == *index && t.codec == "mov_text")
                {
                    cmd.arg(format!("-c:s:{target}")).arg("subrip");
                }
                if let SubtitleTrackRef::Added(index) = key {
                    let subtitle = &subtitles[*index];
                    cmd.arg(format!("-metadata:s:s:{target}"))
                        .arg(format!("language={}", subtitle.language));
                    cmd.arg(format!("-metadata:s:s:{target}"))
                        .arg(format!("title={}", subtitle.title));
                }
            }
            set_defaults(&mut cmd, &expected_kinds);
            cmd.arg(&work.output);
            let selected_video_map = source
                .video_streams
                .first()
                .and_then(|video| video["index"].as_u64())
                .map(|index| format!("0:{index}"))
                .unwrap_or_else(|| "0:v:0".into());
            execute_encoding(
                cmd,
                encode.as_ref(),
                &selected_video_map,
                CommandStage {
                    storage: Some(work.root.clone()),
                    duration: expected_duration,
                    base: 0.0,
                    weight: 0.8,
                    index,
                    total,
                    sender,
                    control,
                    stage: "Updating Tracks",
                },
            )?;
        }
        Operation::ExtractAudio {
            stream_index,
            format,
            bitrate_kbps,
        } => {
            if !source
                .tracks
                .iter()
                .any(|t| t.index == *stream_index && t.kind == "audio")
            {
                return Err("Choose an audio track discovered in this source.".into());
            }
            if !(32..=512).contains(bitrate_kbps) {
                return Err("Choose an audio bitrate between 32 and 512 kbit/s.".into());
            }
            if let Some(duration) =
                selected_duration(&job.inputs[0], &[*stream_index], &control.stop)?
            {
                expected_duration = duration;
            }
            let mut cmd = ffmpeg(&work)?;
            cmd.arg("-i").arg(&job.inputs[0]).args([
                "-map",
                &format!("0:{stream_index}"),
                "-vn",
                "-sn",
                "-dn",
            ]);
            let codec = match format {
                AudioFormat::Flac => "flac",
                AudioFormat::Wav => "pcm_s24le",
                AudioFormat::Mp3 => "libmp3lame",
                AudioFormat::Aac => "aac",
                AudioFormat::Opus => "libopus",
                AudioFormat::Copy => "copy",
            };
            cmd.args(["-c:a", codec]);
            if matches!(
                format,
                AudioFormat::Mp3 | AudioFormat::Aac | AudioFormat::Opus
            ) {
                cmd.args(["-b:a", &format!("{bitrate_kbps}k")]);
            }
            cmd.arg(&work.output);
            expected_kinds.push(("audio".into(), false));
            execute(
                cmd,
                CommandStage {
                    storage: Some(work.root.clone()),
                    duration: expected_duration,
                    base: 0.0,
                    weight: 0.8,
                    index,
                    total,
                    sender,
                    control,
                    stage: "Extracting Audio",
                },
            )?;
        }
        Operation::Merge { encode } => {
            if inputs.len() < 2 {
                return Err("Add at least two videos in playback order.".into());
            }
            expected_duration = inputs.iter().map(|i| i.duration).sum();
            let kinds: Vec<_> = source
                .tracks
                .iter()
                .filter(|t| matches!(t.kind.as_str(), "video" | "audio" | "subtitle"))
                .collect();
            expected_kinds = kinds.iter().map(|t| (t.kind.clone(), t.forced)).collect();
            if inputs.iter().any(|next| !matching_tracks(source, next)) && encode.is_none() {
                return Err("Fast merge requires matching track order, codecs and channel layouts. Choose encoding for compatible video and audio tracks.".into());
            }
            let mut first_signature = None;
            for (n, path) in job.inputs.iter().enumerate() {
                wait_control(control)?;
                let signature = copy_signature(path, &control.stop)?;
                if let Some(first) = &first_signature {
                    validate_merge_tracks(first, &signature, encode.is_some())
                        .map_err(|e| format!("Merge input {}. {e}", n + 1))?;
                }
                for (key, id) in attachments(&signature)? {
                    merge_attachments.entry(key).or_insert((n, id));
                }
                if n == 0 {
                    first_signature = Some(signature);
                }
            }
            if mp4 && !merge_attachments.is_empty() {
                return Err("Choose MKV to preserve the attached files.".into());
            }
            expected_kinds.extend(
                merge_attachments
                    .keys()
                    .map(|_| ("attachment".to_owned(), false)),
            );
            let mut parts = Vec::new();
            if let Some(config) = encode {
                let structure: Vec<_> = kinds.iter().map(|t| (&t.kind, t.channels)).collect();
                if inputs.iter().any(|next| {
                    next.tracks
                        .iter()
                        .filter(|t| matches!(t.kind.as_str(), "video" | "audio" | "subtitle"))
                        .map(|t| (&t.kind, t.channels))
                        .collect::<Vec<_>>()
                        != structure
                }) {
                    return Err("Encoded merging requires matching numbers of video, audio and subtitle tracks, with matching audio channel counts.".into());
                }
                if source.width == 0 || source.height == 0 {
                    return Err("Choose video sources for merging.".into());
                }
                let (width, height) = filtered_dimensions(config, source)?;
                expected_picture_dimensions = Some((width, height));
                let mut elapsed = 0.0;
                let capped_rate = merge_frame_rate(config, &inputs)?;
                if let Some(rate) = &capped_rate {
                    expected_frame_rate = Some(ratio(rate));
                }
                for (n, input) in inputs.iter().enumerate() {
                    let name = format!("part-{n}.mkv");
                    let mut cmd = ffmpeg(&work)?;
                    cmd.arg("-i").arg(&job.inputs[n]).args([
                        "-map", "0:v?", "-map", "0:a?", "-map", "0:s?", "-c:s", "copy", "-c:a",
                        "aac", "-b:a", "192k", "-ar", "48000",
                    ]);
                    encode_args(&mut cmd, config)?;
                    cmd.args(crate::backend::audio_encoder_arguments(&config.advanced)?);
                    let cadence = capped_rate
                        .clone()
                        .unwrap_or_else(|| format!("{:.8}", source.fps.max(1.0)));
                    let mut filters = crate::backend::advanced_video_filters(
                        &config.advanced,
                        &input.video_streams[0],
                        0,
                        "original",
                    )?;
                    filters.push(format!(
                        "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=fps={cadence}:round=near"
                    ));
                    cmd.arg("-vf")
                        .arg(filters.join(","))
                        .arg(work.root.join(&name));
                    let weight = (input.duration / expected_duration * 0.65) as f32;
                    execute_encoding(
                        cmd,
                        Some(config),
                        "0:v:0",
                        CommandStage {
                            storage: Some(work.root.clone()),
                            duration: input.duration,
                            base: (elapsed / expected_duration * 0.65) as f32,
                            weight,
                            index,
                            total,
                            sender,
                            control,
                            stage: "Preparing Merge",
                        },
                    )?;
                    elapsed += input.duration;
                    parts.push(name);
                }
            } else {
                wait_control(control)?;
                // Direct source references avoid duplicating a large NAS library in job storage.
                for input in &job.inputs {
                    let canonical =
                        fs::canonicalize(input).map_err(|_| "A merge source is unavailable.")?;
                    parts.push(
                        canonical
                            .into_os_string()
                            .into_string()
                            .map_err(|_| "A merge input path cannot be represented for FFmpeg.")?,
                    );
                }
            }
            let list = concat(&work, &parts)?;
            let mut cmd = ffmpeg(&work)?;
            cmd.args([
                "-f",
                "concat",
                "-safe",
                "0",
                "-protocol_whitelist",
                "file,pipe",
                "-i",
            ])
            .arg(list);
            let mut timelines = metadata_inputs.clone();
            if encode.is_some() {
                for ((_, duration), part) in timelines.iter_mut().zip(&parts) {
                    *duration = chapter_timeline(&work.root.join(part), &control.stop, false)?.1;
                }
            }
            let timeline = crate::chapter_metadata::Timeline::merged(&timelines)?;
            let mut attachment_inputs = BTreeMap::new();
            for &(owner, _) in merge_attachments.values() {
                let next = attachment_inputs.len() + 1;
                attachment_inputs.entry(owner).or_insert_with(|| {
                    cmd.arg("-i").arg(&job.inputs[owner]);
                    next
                });
            }
            map_chapter_timeline(
                &mut cmd,
                &work,
                &timeline,
                1 + attachment_inputs.len(),
                &job.output,
            )?;
            expected_timeline = Some(timeline);
            cmd.args(["-map", "0:v?", "-map", "0:a?", "-map", "0:s?", "-c", "copy"]);
            for &(owner, id) in merge_attachments.values() {
                cmd.arg("-map")
                    .arg(format!("{}:{id}", attachment_inputs[&owner]));
            }
            merge_preferences(
                &mut cmd,
                source,
                first_signature
                    .as_ref()
                    .ok_or("Missing first merge input.")?,
            )?;
            cmd.arg(&work.output);
            let base = if encode.is_some() { 0.65 } else { 0.0 };
            execute(
                cmd,
                CommandStage {
                    storage: Some(work.root.clone()),
                    duration: expected_duration,
                    base,
                    weight: 0.8 - base,
                    index,
                    total,
                    sender,
                    control,
                    stage: "Merging Videos",
                },
            )?;
        }
        Operation::Trim { remove, encode } => {
            let source_subtitle_flags =
                if source.tracks.iter().any(|track| track.kind == "subtitle") {
                    subtitle_flags(&job.inputs[0], &control.stop)?
                } else {
                    BTreeMap::new()
                };
            let kept = kept_ranges(remove, source.duration)?;
            expected_duration = kept.iter().map(|r| r.end - r.start).sum();
            let nonzero_origin =
                timeline_origin(&timeline_data(&job.inputs[0], &control.stop)?).abs() > 0.000001;
            expected_kinds = source
                .tracks
                .iter()
                .filter(|t| matches!(t.kind.as_str(), "video" | "audio" | "attachment"))
                .map(|t| (t.kind.clone(), t.forced))
                .collect();
            let mut retimed_subtitles = Vec::new();
            for (n, track) in source
                .tracks
                .iter()
                .filter(|t| t.kind == "subtitle")
                .enumerate()
            {
                let ass = matches!(track.codec.as_str(), "ass" | "ssa");
                if ass && mp4 {
                    return Err("Choose MKV to preserve styled subtitles during trimming.".into());
                }
                if !ass
                    && !matches!(
                        track.codec.as_str(),
                        "subrip" | "srt" | "webvtt" | "mov_text" | "text"
                    )
                {
                    return Err("Exact trimming cannot safely retime bitmap subtitles. Remove them first, or convert them to editable text subtitles using OCR.".into());
                }
                let extension = if ass { "ass" } else { "srt" };
                let original = work.root.join(format!("original-subtitle-{n}.{extension}"));
                let mut cmd = ffmpeg(&work)?;
                cmd.arg("-i")
                    .arg(&job.inputs[0])
                    .args([
                        "-map",
                        &format!("0:{}", track.index),
                        "-c:s",
                        if ass { "ass" } else { "srt" },
                    ])
                    .arg(&original);
                execute(
                    cmd,
                    CommandStage {
                        storage: Some(work.root.clone()),
                        duration: source.duration,
                        base: 0.0,
                        weight: 0.0,
                        index,
                        total,
                        sender,
                        control,
                        stage: "Preparing Subtitle Timing",
                    },
                )?;
                let retimed = work.root.join(format!("retimed-subtitle-{n}.{extension}"));
                if retime_subtitle(&original, &retimed, &kept, ass)? > 0 {
                    let flags=source_subtitle_flags.get(&track.index).cloned().ok_or("A retained subtitle has no disposition snapshot; the original is unchanged.")?;
                    retimed_subtitles.push((retimed, track.clone(), flags));
                    expected_kinds.push(("subtitle".into(), track.forced));
                }
            }
            let mut elapsed = 0.0;
            let mut parts = Vec::new();
            for (n, range) in kept.iter().enumerate() {
                let length = range.end - range.start;
                let name = format!("part-{n}.mkv");
                let mut cmd = ffmpeg(&work)?;
                if nonzero_origin {
                    // Transport streams with a shifted timestamp origin can
                    // falsely succeed with no frames after a direct fast seek.
                    // Seek near the cut, then decode at most a bounded lead-in.
                    let rewind = (range.start - 30.0).max(0.0);
                    if rewind > 0.0 {
                        cmd.args(["-ss", &format!("{rewind:.9}")]);
                    }
                    cmd.arg("-i").arg(&job.inputs[0]);
                    if range.start > rewind {
                        cmd.args(["-ss", &format!("{:.9}", range.start - rewind)]);
                    }
                } else {
                    cmd.args(["-ss", &format!("{:.9}", range.start), "-i"])
                        .arg(&job.inputs[0]);
                }
                cmd.args([
                    "-t",
                    &format!("{length:.9}"),
                    "-map",
                    "0:v?",
                    "-map",
                    "0:a?",
                    "-map",
                    "0:t?",
                    "-c:t",
                    "copy",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "192k",
                ]);
                encode_args(&mut cmd, encode)?;
                cmd.args(crate::backend::audio_encoder_arguments(&encode.advanced)?);
                expected_picture_dimensions = Some(filtered_dimensions(encode, source)?);
                let filters = video_filters(encode, source)?;
                if let Some(cap) = encode
                    .max_frame_rate
                    .as_deref()
                    .filter(|cap| *cap != "original")
                {
                    let (n, d) = crate::model::frame_rate_ratio(cap)
                        .ok_or("The selected frame rate is invalid.")?;
                    expected_frame_rate = Some(source.fps.min(n as f64 / d as f64));
                }
                if !filters.is_empty() {
                    cmd.arg("-vf").arg(filters.join(","));
                }
                set_defaults(&mut cmd, &expected_kinds);
                cmd.arg(work.root.join(&name));
                execute_encoding(
                    cmd,
                    Some(encode),
                    "0:v:0",
                    CommandStage {
                        storage: Some(work.root.clone()),
                        duration: length,
                        base: (elapsed / expected_duration * 0.65) as f32,
                        weight: (length / expected_duration * 0.65) as f32,
                        index,
                        total,
                        sender,
                        control,
                        stage: "Encoding Exact Cuts",
                    },
                )?;
                elapsed += length;
                parts.push(name);
            }
            let list = concat(&work, &parts)?;
            let mut cmd = ffmpeg(&work)?;
            cmd.args([
                "-f",
                "concat",
                "-safe",
                "0",
                "-protocol_whitelist",
                "file,pipe",
                "-i",
            ])
            .arg(list);
            for (path, _, _) in &retimed_subtitles {
                cmd.args(["-protocol_whitelist", "file,pipe", "-i"])
                    .arg(path);
            }
            let retained_timeline = kept
                .iter()
                .zip(&parts)
                .map(|(range, part)| {
                    Ok((
                        range.start,
                        range.end,
                        chapter_timeline(&work.root.join(part), &control.stop, false)?.1,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let timeline = metadata_inputs[0].0.trimmed(&retained_timeline)?;
            map_chapter_timeline(
                &mut cmd,
                &work,
                &timeline,
                retimed_subtitles.len() + 1,
                &job.output,
            )?;
            expected_timeline = Some(timeline);
            cmd.args(["-map", "0", "-c", "copy"]);
            if mp4 && !retimed_subtitles.is_empty() {
                cmd.args(["-c:s", "mov_text"]);
            }
            for (n, (_, track, _)) in retimed_subtitles.iter().enumerate() {
                cmd.args(["-map", &format!("{}:s:0", n + 1)]);
                cmd.arg(format!("-metadata:s:s:{n}"))
                    .arg(format!("language={}", track.language));
                cmd.arg(format!("-metadata:s:s:{n}"))
                    .arg(format!("title={}", track.title));
            }
            let restored_flags = selected_subtitle_defaults(
                retimed_subtitles.iter().map(|(_, _, flags)| flags.clone()),
            );
            set_trim_defaults(&mut cmd, &expected_kinds, &restored_flags);
            expected_subtitle_flags = Some(restored_flags);
            cmd.arg(&work.output);
            execute(
                cmd,
                CommandStage {
                    storage: Some(work.root.clone()),
                    duration: expected_duration,
                    base: 0.65,
                    weight: 0.15,
                    index,
                    total,
                    sender,
                    control,
                    stage: "Joining Retained Sections",
                },
            )?;
        }
    }
    wait_control(control)?;
    progress(sender, index, total, 0.8, None, "Verifying Output");
    let output_info = probe_cancellable(&work.output, &control.stop)?;
    if matches!(job.operation, Operation::Tracks { .. })
        && output_info.tracks.iter().any(|track| {
            !matches!(
                track.kind.as_str(),
                "video" | "audio" | "subtitle" | "attachment"
            )
        })
    {
        return Err("Verification found an unexpected auxiliary track. Choose MKV to omit it. The original is unchanged.".into());
    }
    if matches!(job.operation, Operation::Merge { .. }) {
        if !merge_attachments.is_empty()
            && !attachments(&copy_signature(&work.output, &control.stop)?)?
                .keys()
                .eq(merge_attachments.keys())
        {
            return Err("Merge verification found missing or changed attachments. The originals are unchanged.".into());
        }
        for kind in ["audio", "subtitle"] {
            let prefs = |t: &TrackInfo| {
                (
                    t.default,
                    t.forced,
                    t.language.to_ascii_lowercase(),
                    if mp4 { String::new() } else { t.title.clone() },
                )
            };
            if !source
                .tracks
                .iter()
                .filter(|t| t.kind == kind)
                .map(prefs)
                .eq(output_info
                    .tracks
                    .iter()
                    .filter(|t| t.kind == kind)
                    .map(prefs))
            {
                return Err(format!(
                    "Merge verification found changed {kind} language, title or default flags. The originals are unchanged."
                ));
            }
        }
    }
    if let Some(expected) = &expected_subtitle_flags {
        let actual = if expected.is_empty() {
            BTreeMap::new()
        } else {
            subtitle_flags(&work.output, &control.stop)?
        };
        validate_trim_subtitle_flags(expected, &actual)?;
    }
    if let Some(expected) = &expected_timeline {
        expected.validate_output(&chapter_timeline(&work.output, &control.stop, false)?.0)?;
    }
    if let Some(config) = encoding {
        if let Some((width, height)) = expected_picture_dimensions
            && (output_info.width != width || output_info.height != height)
        {
            return Err("The encoded dimensions differ from the selected crop/resolution.".into());
        }
        if output_info
            .tracks
            .iter()
            .filter(|track| track.kind == "video")
            .any(|track| track.codec != config.advanced.video_codec)
        {
            return Err("The encoded video codec differs from the selected codec.".into());
        }
        let normalised = matches!(
            job.operation,
            Operation::Trim { .. } | Operation::Merge { encode: Some(_) }
        );
        let expected_audio = if config.advanced.audio_mode == "copy" {
            if normalised { Some("aac") } else { None }
        } else {
            Some(config.advanced.audio_mode.as_str())
        };
        for track in output_info
            .tracks
            .iter()
            .filter(|track| track.kind == "audio")
        {
            if expected_audio.is_some_and(|codec| track.codec != codec) {
                return Err("The encoded audio codec differs from the selected operation.".into());
            }
            let channels = match config.advanced.audio_channels.as_str() {
                "mono" => Some(1),
                "stereo" => Some(2),
                _ => None,
            };
            if channels.is_some_and(|channels| track.channels != Some(channels)) {
                return Err("The encoded audio channels differ from the selected setting.".into());
            }
        }
        let normal_pixel = |video: &Value| {
            video["pix_fmt"]
                .as_str()
                .unwrap_or("")
                .replace("yuvj", "yuv")
        };
        if let (Some(original), Some(encoded)) = (
            source.video_streams.first(),
            output_info.video_streams.first(),
        ) {
            if normal_pixel(original) != normal_pixel(encoded) {
                return Err(
                    "Encoding changed source chroma or bit depth; the original is unchanged."
                        .into(),
                );
            }
            for field in [
                "color_range",
                "color_space",
                "color_transfer",
                "color_primaries",
            ] {
                if let Some(value) = original[field]
                    .as_str()
                    .filter(|value| !matches!(*value, "" | "unknown" | "unspecified" | "reserved"))
                    && encoded[field].as_str() != Some(value)
                {
                    return Err(
                        "Encoding changed source colour metadata; the original is unchanged."
                            .into(),
                    );
                }
            }
        }
    }
    if let Some(expected) = expected_frame_rate {
        let actual = output_info
            .video_streams
            .first()
            .and_then(crate::model::source_frame_rate)
            .map(|(n, d)| n as f64 / d as f64)
            .ok_or("The output frame rate could not be verified.")?;
        if (actual - expected).abs() > expected * 0.001 {
            return Err("The output frame rate differs from the selected maximum; the original media is unchanged.".into());
        }
    }
    for kind in ["video", "audio", "subtitle", "attachment"] {
        let expected = expected_kinds.iter().filter(|k| k.0 == kind).count();
        let actual = output_info.tracks.iter().filter(|t| t.kind == kind).count();
        if expected != actual {
            return Err("Verification found a missing or unexpected track. The original media is unchanged.".into());
        }
    }
    let tolerance = match job.operation {
        Operation::Trim { .. } => 0.35 + source.fps.max(1.0).recip() * 2.0,
        _ => 0.35,
    };
    if (output_info.duration - expected_duration).abs() > tolerance.max(expected_duration * 0.005) {
        return Err(
            "Verification found a different output duration. The original media is unchanged."
                .into(),
        );
    }
    if output_info
        .tracks
        .iter()
        .any(|t| t.kind == "video" || t.kind == "audio")
    {
        let mut cmd = ffmpeg(&work)?;
        cmd.arg("-xerror")
            .arg("-i")
            .arg(&work.output)
            .args(["-map", "0:v?", "-map", "0:a?", "-f", "null", "-"]);
        execute(
            cmd,
            CommandStage {
                storage: Some(work.root.clone()),
                duration: output_info.duration,
                base: 0.8,
                weight: 0.19,
                index,
                total,
                sender,
                control,
                stage: "Verifying Full Playback",
            },
        )?;
    }
    let mut sidecars = Vec::new();
    for (n, sidecar) in job.sidecars.iter().enumerate() {
        wait_control(control)?;
        let temporary = work.root.join(format!("sidecar-{n}"));
        copy_verified(&sidecar.source, &temporary, control)?;
        sidecars.push((temporary, sidecar.output.clone()));
    }
    wait_control(control)?;
    progress(
        sender,
        index,
        total,
        0.99,
        None,
        "Publishing Verified Output",
    );
    recheck_input_stamps(&input_stamps)?;
    verified.recheck_remote(job, control, |check, eta| {
        let _ = sender.send(MediaEvent::Progress {
            index,
            total,
            fraction: 0.99,
            eta_seconds: eta,
            eta_lower_seconds: None,
            eta_upper_seconds: None,
            eta_confidence: None,
            stage: "Rechecking Complete Remote Source Contents".into(),
            source_check: Some(check),
        });
    })?;
    let return_pair = if output_info.video_streams.is_empty() {
        None
    } else {
        verified_track_return(job, &work.output, &control.stop)?
    };
    wait_control(control)?;
    let mut transaction = OutputTransaction {
        published: Vec::new(),
        committed: false,
    };
    let published = publish(&work.output, &job.output, job.reserve_bytes, control)?;
    let bytes = published.identity.bytes;
    transaction.published.push(published);
    for (temporary, target) in sidecars {
        transaction
            .published
            .push(publish(&temporary, &target, job.reserve_bytes, control)?);
    }
    // Read the published media again so a disconnected/failed destination cannot be reported as done.
    if fs::metadata(&job.output).map(|m| m.len()).unwrap_or(0) != bytes {
        return Err(
            "The published output could not be read back. The original media is unchanged.".into(),
        );
    }
    recheck_input_stamps(&input_stamps)?;
    transaction.committed = true;
    if let Some(pair) = return_pair.filter(|pair| pair.output_length == bytes) {
        let _ = sender.send(MediaEvent::TrackCopyVerified { index, pair });
    }
    progress(sender, index, total, 1.0, Some(0.0), "Complete");
    Ok(bytes)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputStamp {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
    #[serde(default)]
    identity: Option<PublishedIdentity>,
    #[serde(default)]
    sha256: Option<String>,
}
pub(crate) fn input_stamp(path: &Path) -> Result<InputStamp> {
    ordinary(path)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let file = options
        .open(path)
        .map_err(|_| "A source became unavailable; the result cannot be accepted.")?;
    input_stamp_from_file(path, &file)
}
fn input_stamp_from_file(path: &Path, file: &fs::File) -> Result<InputStamp> {
    let metadata = file
        .metadata()
        .map_err(|_| "A source became unavailable; the result cannot be accepted.")?;
    if !metadata.is_file() {
        return Err(
            "A source is no longer an ordinary file; the result cannot be accepted.".into(),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err("Linked sources cannot be approved for media processing.".into());
        }
    }
    Ok(InputStamp {
        path: path.to_path_buf(),
        bytes: metadata.len(),
        modified: metadata.modified().map_err(
            |_| "A source modification time is unavailable; the result cannot be accepted.",
        )?,
        // Some ordinary NAS filesystems cannot supply a Windows file ID.
        // Size and modification time are mandatory; add the stronger identity
        // when available. Complete content approval is acquired separately on a worker.
        identity: PublishedIdentity::read(file).ok(),
        sha256: None,
    })
}
fn capture_input_stamps(inputs: &[PathBuf]) -> Result<Vec<InputStamp>> {
    inputs.iter().map(|path| input_stamp(path)).collect()
}
fn job_read_dependencies(job: &JobSpec) -> Vec<PathBuf> {
    let mut dependencies = job.inputs.clone();
    dependencies.extend(job.sidecars.iter().map(|sidecar| sidecar.source.clone()));
    if let Operation::Tracks {
        subtitles,
        burn_subtitle,
        ..
    } = &job.operation
    {
        dependencies.extend(subtitles.iter().map(|subtitle| subtitle.path.clone()));
        dependencies.extend(burn_subtitle.iter().cloned());
    }
    let mut seen = HashSet::new();
    dependencies.retain(|path| seen.insert(path.clone()));
    dependencies
}
pub(crate) fn recheck_input_stamps(stamps: &[InputStamp]) -> Result<()> {
    for expected in stamps {
        let actual = input_stamp(&expected.path)?;
        if !source_stamp_matches(expected, &actual) {
            return Err("A source changed after it was reviewed or processing began. Scan and review it again before retrying. The original media is unchanged by the app.".into());
        }
    }
    Ok(())
}
fn source_stamp_matches(expected: &InputStamp, actual: &InputStamp) -> bool {
    expected.path == actual.path
        && expected.bytes == actual.bytes
        && expected.modified == actual.modified
        && expected
            .identity
            .as_ref()
            .is_none_or(|identity| actual.identity.as_ref() == Some(identity))
}
fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn has_complete_approval(job: &JobSpec) -> bool {
    let dependencies = job_read_dependencies(job);
    !job.inputs.is_empty()
        && dependencies.len() == job.approved_inputs.len()
        && dependencies
            .iter()
            .zip(&job.approved_inputs)
            .all(|(path, stamp)| {
                *path == stamp.path && stamp.sha256.as_deref().is_some_and(valid_sha256)
            })
}

struct ProtectedInput {
    file: fs::File,
    stamp: InputStamp,
    _directories: Vec<fs::File>,
}
impl ProtectedInput {
    fn open(path: &Path) -> Result<Self> {
        ordinary(path)?;
        let mut directories = Vec::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
            let mut ancestors: Vec<_> = path
                .parent()
                .ok_or("A source has no parent directory.")?
                .ancestors()
                .collect();
            ancestors.reverse();
            for parent in ancestors {
                let directory=fs::OpenOptions::new().access_mode(1).share_mode(3).custom_flags(0x0200_0000|0x0020_0000).open(parent)
                    .map_err(|_|"A source folder cannot be protected against replacement. Stop changes to the source before preparing the queue.")?;
                let metadata = directory
                    .metadata()
                    .map_err(|_| "A source folder cannot be inspected.")?;
                if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
                    return Err("Source folders cannot be links or junctions.".into());
                }
                directories.push(directory);
            }
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1).custom_flags(0x0020_0000);
        }
        let file=options.open(path).map_err(|_|"The source is being changed or cannot be protected for reading. Finish downloads or editing before preparing the queue.")?;
        let stamp = input_stamp_from_file(path, &file)?;
        Ok(Self {
            file,
            stamp,
            _directories: directories,
        })
    }
    fn hash(&mut self, cancel: &AtomicBool, mut progress: impl FnMut(u64, u64)) -> Result<()> {
        self.file
            .rewind()
            .map_err(|_| "The protected source cannot be read from its beginning.")?;
        let total = self.stamp.bytes;
        let hash = crate::backend::hash_reader(
            &mut crate::bulk_io::BulkFile::new(&mut self.file),
            cancel,
            |done| progress(done, total),
        )?;
        let current = input_stamp_from_file(&self.stamp.path, &self.file)?;
        if !source_stamp_matches(&self.stamp, &current) {
            return Err("The source changed while its contents were being checked. Prepare the queue again.".into());
        }
        recheck_input_stamps(std::slice::from_ref(&self.stamp))?;
        self.stamp.sha256 = Some(hash);
        Ok(())
    }
}
/// Full content approval is called on preparation workers, never while painting.
pub(crate) fn approve_input(
    path: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(u64, u64),
) -> Result<InputStamp> {
    if cancel.load(Ordering::Acquire) {
        return Err("Source preparation stopped.".into());
    }
    let mut protected = ProtectedInput::open(path)?;
    protected.hash(cancel, progress)?;
    Ok(protected.stamp.clone())
}
pub(crate) fn approve_media(
    path: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(u64, u64),
) -> Result<(MediaInfo, InputStamp)> {
    if cancel.load(Ordering::Acquire) {
        return Err("Source preparation stopped.".into());
    }
    let mut protected = ProtectedInput::open(path)?;
    protected.hash(cancel, progress)?;
    let info = probe_cancellable(path, cancel)?;
    recheck_input_stamps(std::slice::from_ref(&protected.stamp))?;
    Ok((info, protected.stamp.clone()))
}
pub(crate) fn approve_jobs(
    mut jobs: Vec<JobSpec>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize, usize, SourceCheckProgress),
) -> Result<Vec<JobSpec>> {
    let mut seen = HashSet::new();
    let paths: Vec<PathBuf> = jobs
        .iter()
        .flat_map(job_read_dependencies)
        .filter(|path| seen.insert(path.clone()))
        .collect();
    let total = paths.len();
    let mut approvals = HashMap::new();
    // Cached values here are immutable approvals, never evidence that a source
    // remains unchanged. Dispatch always hashes again under protected handles.
    for (index, path) in paths.into_iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return Err("Queue preparation stopped.".into());
        }
        let expected = jobs
            .iter()
            .flat_map(|job| &job.approved_inputs)
            .find(|stamp| stamp.path == path);
        // Main media must retain its reviewed inventory snapshot. Additional
        // assets were just staged from reviewed subtitle documents; approve
        // their complete contents here before any ready queue row is exposed.
        if expected.is_none() && jobs.iter().any(|job| job.inputs.contains(&path)) {
            return Err(
                "A queued source has no reviewed snapshot. Scan and review it again.".into(),
            );
        }
        if let Some(expected) = expected {
            recheck_input_stamps(std::slice::from_ref(expected))?;
        }
        let stamp = approve_input(&path, cancel, |done, total_bytes| {
            progress(
                index + 1,
                total,
                SourceCheckProgress {
                    completed_bytes: done,
                    total_bytes,
                    reused: false,
                },
            )
        })?;
        if expected.is_some_and(|expected| {
            !source_stamp_matches(expected, &stamp)
                || expected.sha256.as_deref().is_some_and(|hash| {
                    !stamp
                        .sha256
                        .as_deref()
                        .is_some_and(|actual| actual.eq_ignore_ascii_case(hash))
                })
        }) {
            return Err(
                "A reviewed source changed before approval. Scan and review it again.".into(),
            );
        }
        approvals.insert(path, stamp);
    }
    for job in &mut jobs {
        job.approved_inputs = job_read_dependencies(job)
            .iter()
            .map(|path| {
                approvals
                    .get(path)
                    .cloned()
                    .ok_or_else(|| "A queued source approval is unavailable.".to_string())
            })
            .collect::<Result<Vec<_>>>()?;
        validate_job(job)?;
    }
    if cancel.load(Ordering::Acquire) {
        return Err("Queue preparation stopped.".into());
    }
    Ok(jobs)
}

#[derive(Default)]
struct VerifiedInputs {
    protected: HashMap<PathBuf, ProtectedInput>,
    remaining: HashMap<PathBuf, usize>,
}
impl VerifiedInputs {
    fn new(jobs: &[JobSpec]) -> Self {
        let mut remaining = HashMap::new();
        for job in jobs {
            for path in job_read_dependencies(job) {
                *remaining.entry(path).or_default() += 1;
            }
        }
        Self {
            protected: HashMap::new(),
            remaining,
        }
    }
    fn acquire(
        &mut self,
        job: &JobSpec,
        control: &Control,
        mut progress: impl FnMut(SourceCheckProgress, Option<f64>),
    ) -> Result<()> {
        if !job.approved_inputs.is_empty() && !has_complete_approval(job) {
            return Err("Complete approval of every source, subtitle and sidecar is required before processing.".into());
        }
        for path in job_read_dependencies(job) {
            wait_control(control)?;
            let expected = job.approved_inputs.iter().find(|stamp| stamp.path == path);
            if !self.protected.contains_key(&path) {
                self.protected
                    .insert(path.clone(), ProtectedInput::open(&path)?);
            }
            let pinned = self
                .protected
                .get_mut(&path)
                .ok_or("A protected source is unavailable.")?;
            recheck_input_stamps(std::slice::from_ref(&pinned.stamp))?;
            if let Some(expected) = expected {
                if !source_stamp_matches(expected, &pinned.stamp) {
                    return Err("A source changed after approval. Prepare the queue again.".into());
                }
                let expected_hash = expected
                    .sha256
                    .as_deref()
                    .filter(|hash| valid_sha256(hash))
                    .ok_or("Complete source approval is required before processing.")?;
                let reused = pinned.stamp.sha256.is_some() && !requires_final_hash(&path);
                if !reused {
                    hash_with_control(pinned, control, &mut progress)?;
                }
                if !pinned
                    .stamp
                    .sha256
                    .as_deref()
                    .is_some_and(|hash| hash.eq_ignore_ascii_case(expected_hash))
                {
                    return Err("The complete source contents changed after approval. No media processing was started; prepare and review the queue again.".into());
                }
                if reused {
                    progress(
                        SourceCheckProgress {
                            completed_bytes: pinned.stamp.bytes,
                            total_bytes: pinned.stamp.bytes,
                            reused: true,
                        },
                        Some(0.0),
                    );
                }
            }
        }
        Ok(())
    }
    fn recheck_remote(
        &mut self,
        job: &JobSpec,
        control: &Control,
        mut progress: impl FnMut(SourceCheckProgress, Option<f64>),
    ) -> Result<()> {
        let mut checked = HashSet::new();
        for expected in &job.approved_inputs {
            if !requires_final_hash(&expected.path) || !checked.insert(expected.path.clone()) {
                continue;
            }
            let pinned = self
                .protected
                .get_mut(&expected.path)
                .ok_or("A protected source was released before verification finished.")?;
            hash_with_control(pinned, control, &mut progress)?;
            if !pinned
                .stamp
                .sha256
                .as_deref()
                .zip(expected.sha256.as_deref())
                .is_some_and(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
            {
                return Err("Remote source contents changed during processing. The result was rejected before publication; the original media was not changed by the app.".into());
            }
        }
        Ok(())
    }
    fn release(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if let Some(remaining) = self.remaining.get_mut(path) {
                *remaining = remaining.saturating_sub(1);
                if *remaining == 0 {
                    self.protected.remove(path);
                }
            }
        }
    }
}
fn hash_with_control(
    pinned: &mut ProtectedInput,
    control: &Control,
    mut progress: impl FnMut(SourceCheckProgress, Option<f64>),
) -> Result<()> {
    let started = Instant::now();
    let mut paused = Duration::ZERO;
    let mut last = Instant::now() - Duration::from_secs(1);
    let mut estimator = crate::eta::Estimator::default();
    pinned.hash(&control.stop, |done, total| {
        let before = Instant::now();
        let _ = wait_control(control);
        paused += before.elapsed();
        if done == 0 || done == total || last.elapsed() >= Duration::from_millis(100) {
            let eta = estimator
                .update(
                    started.elapsed().saturating_sub(paused).as_secs_f64(),
                    done as f64,
                    total as f64,
                )
                .map(|value| value.seconds);
            progress(
                SourceCheckProgress {
                    completed_bytes: done,
                    total_bytes: total,
                    reused: false,
                },
                eta,
            );
            last = Instant::now();
        }
    })
}
fn requires_final_hash(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let root = match path.components().next() {
            Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
                std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => {
                    PathBuf::from(format!("{}:\\", drive as char))
                }
                _ => return true,
            },
            _ => return true,
        };
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDriveTypeW(root: *const u16) -> u32;
        }
        let wide: Vec<_> = root.as_os_str().encode_wide().chain(Some(0)).collect();
        !matches!(unsafe { GetDriveTypeW(wide.as_ptr()) }, 2 | 3 | 6)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PublishedIdentity {
    bytes: u64,
    modified: SystemTime,
    #[cfg(windows)]
    file_id: [u32; 3],
    #[cfg(windows)]
    created: [u32; 2],
}
impl PublishedIdentity {
    fn read(file: &fs::File) -> std::io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other(
                "The published item is not an ordinary file.",
            ));
        }
        #[cfg(windows)]
        let information = {
            use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
            #[repr(C)]
            #[derive(Default)]
            struct HandleInformation {
                attributes: u32,
                creation: [u32; 2],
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
                fn GetFileInformationByHandle(
                    file: isize,
                    information: *mut std::ffi::c_void,
                ) -> i32;
            }
            if metadata.file_attributes() & 0x400 != 0 {
                return Err(std::io::Error::other(
                    "The published item cannot be a reparse point.",
                ));
            }
            let mut information = HandleInformation::default();
            if unsafe {
                GetFileInformationByHandle(
                    file.as_raw_handle() as isize,
                    (&mut information as *mut HandleInformation).cast(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if information.index_high == 0 && information.index_low == 0 {
                return Err(std::io::Error::other(
                    "The destination cannot provide a stable file identity.",
                ));
            }
            information
        };
        Ok(Self {
            bytes: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(windows)]
            file_id: [
                information.volume,
                information.index_high,
                information.index_low,
            ],
            #[cfg(windows)]
            created: information.creation,
        })
    }
}
struct PublishedOutput {
    path: PathBuf,
    identity: PublishedIdentity,
}
fn publish_owned(temporary: &Path, output: &Path) -> std::io::Result<PublishedOutput> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Rename sharing permits publication, while writes to the verified
        // object are denied until its identity has been captured and moved.
        options.share_mode(1 | 4).custom_flags(0x0020_0000);
    }
    let file = options.open(temporary)?;
    let identity = PublishedIdentity::read(&file)?;
    publish_atomic(temporary, output)?;
    Ok(PublishedOutput {
        path: output.to_path_buf(),
        identity,
    })
}
#[cfg(windows)]
fn rollback_published(output: &PublishedOutput) -> std::io::Result<()> {
    use std::os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };
    let parent = output
        .path
        .parent()
        .ok_or_else(|| std::io::Error::other("The published item has no parent."))?;
    let mut ancestors = parent.ancestors().collect::<Vec<_>>();
    ancestors.reverse();
    let mut directory_pins = Vec::new();
    for ancestor in ancestors {
        let pin = fs::OpenOptions::new()
            .access_mode(0)
            .share_mode(3)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(ancestor)?;
        let metadata = pin.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
            return Err(std::io::Error::other(
                "Rollback folders cannot be links or junctions.",
            ));
        }
        directory_pins.push(pin);
    }
    // Opening without write/delete sharing closes the identity-check/delete
    // race. Deletion applies to this checked object, never a re-resolved path.
    let file = fs::OpenOptions::new()
        .access_mode(0x8001_0000)
        .share_mode(1)
        .custom_flags(0x0020_0000)
        .open(&output.path)?;
    if PublishedIdentity::read(&file)? != output.identity {
        return Err(std::io::Error::other(
            "The published item changed and was retained.",
        ));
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
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(windows))]
fn rollback_published(_output: &PublishedOutput) -> std::io::Result<()> {
    // A platform-specific identity-checked unlink is required before enabling
    // rollback here. Retaining an output is safer than unlinking a raced path.
    Err(std::io::Error::other(
        "Atomic identity-checked rollback is unavailable on this platform.",
    ))
}
struct OutputTransaction {
    published: Vec<PublishedOutput>,
    committed: bool,
}
impl Drop for OutputTransaction {
    fn drop(&mut self) {
        if !self.committed {
            for output in self.published.iter().rev() {
                let _ = rollback_published(output);
            }
        }
    }
}
fn copy_verified(source: &Path, target: &Path, control: &Control) -> Result<()> {
    ordinary(source)?;
    let mut input = fs::File::open(source).map_err(|_| "A subtitle draft cannot be read.")?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|_| "A staged subtitle cannot be created.")?;
    let mut reader = crate::bulk_io::BulkFile::new(&mut input);
    let mut writer = crate::bulk_io::BulkFile::new(&mut output);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        wait_control(control)?;
        let n = reader
            .read(&mut buffer)
            .map_err(|_| "A subtitle draft could not be read completely.")?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buffer[..n])
            .map_err(|_| "A subtitle draft could not be saved.")?;
    }
    writer
        .sync_all()
        .map_err(|_| "A staged subtitle could not be saved.")?;
    drop(writer);
    drop(reader);
    drop(output);
    drop(input);
    let mut input = fs::File::open(source).map_err(|_| "A subtitle draft cannot be verified.")?;
    let mut output = fs::File::open(target).map_err(|_| "A staged subtitle cannot be verified.")?;
    let mut input = crate::bulk_io::BulkFile::new(&mut input);
    let mut output = crate::bulk_io::BulkFile::new(&mut output);
    let mut other = vec![0u8; buffer.len()];
    loop {
        wait_control(control)?;
        let n = input
            .read(&mut buffer)
            .map_err(|_| "A subtitle draft cannot be verified.")?;
        if n == 0 {
            let mut extra = [0];
            if output
                .read(&mut extra)
                .map_err(|_| "A staged subtitle cannot be verified.")?
                != 0
            {
                return Err("The staged subtitle failed byte verification.".into());
            }
            break;
        }
        output
            .read_exact(&mut other[..n])
            .map_err(|_| "The staged subtitle was incomplete.")?;
        if buffer[..n] != other[..n] {
            return Err("The staged subtitle failed byte verification.".into());
        }
    }
    Ok(())
}
fn subtitle_seconds(text: &str) -> Result<f64> {
    let text = text.trim().replace(',', ".");
    let fields = text
        .split(':')
        .map(str::parse::<f64>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| "An exported subtitle contains an invalid timestamp.")?;
    if fields.len() != 3
        || fields.iter().any(|n| !n.is_finite() || *n < 0.0)
        || fields[1] >= 60.0
        || fields[2] >= 60.0
    {
        return Err("An exported subtitle contains an invalid timestamp.".into());
    }
    Ok(fields[0] * 3600.0 + fields[1] * 60.0 + fields[2])
}
fn subtitle_time(seconds: f64, ass: bool) -> String {
    let scale = if ass { 100 } else { 1000 };
    let units = (seconds.max(0.0) * scale as f64).round() as u64;
    let hours = units / (3600 * scale);
    let minutes = units / (60 * scale) % 60;
    let secs = units / scale % 60;
    let fraction = units % scale;
    if ass {
        format!("{hours}:{minutes:02}:{secs:02}.{fraction:02}")
    } else {
        format!("{hours:02}:{minutes:02}:{secs:02},{fraction:03}")
    }
}
fn retained_cues(start: f64, end: f64, kept: &[CutRange]) -> Vec<(f64, f64)> {
    let mut offset = 0.0;
    let mut intervals = Vec::new();
    for range in kept {
        let left = start.max(range.start);
        let right = end.min(range.end);
        if right > left {
            intervals.push((offset + left - range.start, offset + right - range.start));
        }
        offset += range.end - range.start;
    }
    intervals
}
fn retime_subtitle(input: &Path, output: &Path, kept: &[CutRange], ass: bool) -> Result<usize> {
    let text = fs::read_to_string(input)
        .map_err(|_| "An exported subtitle cannot be read for timing adjustment.")?
        .replace("\r\n", "\n");
    let mut result = String::new();
    let mut count = 0;
    if ass {
        let (mut events, mut fields, mut start_index, mut end_index) =
            (false, 10usize, 1usize, 2usize);
        let mut effect_index = Some(8);
        for line in text.lines() {
            if line.starts_with('[') {
                events = line.trim().eq_ignore_ascii_case("[events]");
            }
            if events && line.to_ascii_lowercase().starts_with("format:") {
                let format = line
                    .split_once(':')
                    .ok_or("The exported ASS event format is invalid.")?
                    .1
                    .split(',')
                    .map(str::trim)
                    .collect::<Vec<_>>();
                fields = format.len();
                if !format
                    .last()
                    .is_some_and(|field| field.eq_ignore_ascii_case("text"))
                {
                    return Err("The ASS event format must end with the Text field.".into());
                }
                effect_index = format
                    .iter()
                    .position(|field| field.eq_ignore_ascii_case("effect"));
                start_index = format
                    .iter()
                    .position(|f| f.eq_ignore_ascii_case("start"))
                    .ok_or("The ASS format has no start time.")?;
                end_index = format
                    .iter()
                    .position(|f| f.eq_ignore_ascii_case("end"))
                    .ok_or("The ASS format has no end time.")?;
            }
            if events && line.to_ascii_lowercase().starts_with("dialogue:") {
                let values = line.split_once(':').ok_or("An ASS event is invalid.")?.1;
                let mut values = values
                    .trim_start()
                    .splitn(fields, ',')
                    .map(str::to_string)
                    .collect::<Vec<_>>();
                if values.len() != fields {
                    return Err("An ASS event has missing fields.".into());
                }
                let start = subtitle_seconds(&values[start_index])?;
                let end = subtitle_seconds(&values[end_index])?;
                let intervals = retained_cues(start, end, kept);
                let effect = effect_index
                    .map(|index| values[index].as_str())
                    .unwrap_or("");
                if !intervals.is_empty()
                    && crate::subtitle::ass_has_timed_effect(effect, &values[fields - 1])
                    && !kept
                        .iter()
                        .any(|range| range.start <= start && end <= range.end)
                {
                    return Err("A cut crosses a subtitle with scrolling, karaoke or animation. Move the cut outside this cue or convert the subtitle to plain text before trimming.".into());
                }
                for (start, end) in intervals {
                    values[start_index] = subtitle_time(start, true);
                    values[end_index] = subtitle_time(end, true);
                    result.push_str("Dialogue: ");
                    result.push_str(&values.join(","));
                    result.push('\n');
                    count += 1;
                }
            } else {
                result.push_str(line);
                result.push('\n');
            }
        }
    } else {
        for block in text.split("\n\n") {
            let lines = block.lines().collect::<Vec<_>>();
            let Some(index) = lines.iter().position(|line| line.contains("-->")) else {
                continue;
            };
            let (start, end) = lines[index]
                .split_once("-->")
                .ok_or("An exported subtitle cue is invalid.")?;
            let start = subtitle_seconds(start)?;
            let end = subtitle_seconds(end.split_whitespace().next().unwrap_or(""))?;
            for (start, end) in retained_cues(start, end, kept) {
                count += 1;
                result.push_str(&format!(
                    "{count}\n{} --> {}\n",
                    subtitle_time(start, false),
                    subtitle_time(end, false)
                ));
                result.push_str(&lines[index + 1..].join("\n"));
                result.push_str("\n\n");
            }
        }
    }
    fs::write(output, result).map_err(|_| "Adjusted subtitles cannot be saved in job storage.")?;
    Ok(count)
}

#[derive(Debug)]
pub struct PreviewFrame {
    pub png: Vec<u8>,
    pub seconds: f64,
}
#[derive(Debug)]
pub struct PreviewEvent {
    pub generation: u64,
    pub result: Result<PreviewFrame>,
}
pub struct PreviewController {
    generation: u64,
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicU64>,
    sender: Sender<PreviewEvent>,
    receiver: Receiver<PreviewEvent>,
}
impl Default for PreviewController {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            generation: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            active: Arc::new(AtomicU64::new(0)),
            sender,
            receiver,
        }
    }
}
impl PreviewController {
    pub fn request(
        &mut self,
        input: PathBuf,
        seconds: f64,
        subtitles: Option<PathBuf>,
        width: u32,
        height: u32,
    ) -> Result<u64> {
        if !seconds.is_finite() || seconds < 0.0 {
            return Err("Choose a valid preview position.".into());
        }
        self.cancel.store(true, Ordering::Release);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let cancel = self.cancel.clone();
        let sender = self.sender.clone();
        let active = self.active.clone();
        active.store(generation, Ordering::Release);
        thread::spawn(move || {
            let result = render_frame(
                &input,
                seconds,
                subtitles.as_deref(),
                width,
                height,
                &cancel,
            );
            if !cancel.load(Ordering::Acquire) {
                let _ = sender.send(PreviewEvent { generation, result });
            }
            let _ = active.compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire);
        });
        Ok(generation)
    }
    pub fn poll(&mut self) -> Vec<PreviewEvent> {
        self.receiver
            .try_iter()
            .filter(|event| event.generation == self.generation)
            .collect()
    }
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }
    pub fn is_idle(&self) -> bool {
        self.active.load(Ordering::Acquire) == 0
    }
}
impl Drop for PreviewController {
    fn drop(&mut self) {
        self.stop();
    }
}
pub fn render_frame(
    input: &Path,
    seconds: f64,
    subtitles: Option<&Path>,
    width: u32,
    height: u32,
    cancel: &AtomicBool,
) -> Result<PreviewFrame> {
    ordinary(input)?;
    if !input.is_file() || !seconds.is_finite() || seconds < 0.0 {
        return Err("The preview source or position is invalid.".into());
    }
    let seconds = step_frame_cancellable(input, seconds, 0, cancel)?;
    if cancel.load(Ordering::Acquire) {
        return Err("Preview superseded or stopped.".into());
    }
    let work = WorkArea::new(
        &std::env::temp_dir(),
        &std::env::temp_dir().join("preview.png"),
    )?;
    let mut cmd = command("ffmpeg");
    cmd.current_dir(helper_current_dir(&work.root)?)
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-ss",
            &format!("{seconds:.9}"),
            "-i",
        ])
        .arg(input);
    let width = width.clamp(160, 1920);
    let height = height.clamp(90, 1080);
    let mut filters = Vec::new();
    if let Some(path) = subtitles {
        let subtitle = work.subtitle(path, 0)?;
        filters.push(crate::subtitle::libass_filter(&subtitle, None)?);
    }
    filters.push(preview_geometry_filter(width, height));
    // Seeking before input resets video PTS, so restore the source time while libass
    // chooses its cues, then reset PTS for the returned image.
    if subtitles.is_some() {
        filters.insert(0, format!("setpts=PTS+{seconds:.9}/TB"));
        filters.push("setpts=PTS-STARTPTS".into());
    }
    cmd.args([
        "-map",
        "0:v:0",
        "-an",
        "-sn",
        "-vf",
        &filters.join(","),
        "-frames:v",
        "1",
        "-f",
        "image2pipe",
        "-c:v",
        "png",
        "pipe:1",
    ]);
    let mut png = capture_unbudgeted(cmd, cancel, Duration::from_secs(45), 32 * 1024 * 1024)?;
    if !png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        // Some transport-stream demuxers report a successful fast seek but
        // return no decodable frames, particularly for short/non-zero-start
        // sources. Rewind a bounded window and perform accurate decoded seek.
        if cancel.load(Ordering::Acquire) {
            return Err("Preview superseded or stopped.".into());
        }
        let rewind = (seconds - 30.0).max(0.0);
        let mut fallback = command("ffmpeg");
        fallback.current_dir(helper_current_dir(&work.root)?).args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
        ]);
        if rewind > 0.0 {
            fallback.args(["-ss", &format!("{rewind:.9}")]);
        }
        fallback
            .arg("-i")
            .arg(input)
            .args(["-ss", &format!("{:.9}", seconds - rewind)]);
        let mut filters = Vec::new();
        if let Some(path) = subtitles {
            filters.push(format!("setpts=PTS+{rewind:.9}/TB"));
            let safe = work.subtitle(path, 1)?;
            filters.push(crate::subtitle::libass_filter(&safe, None)?);
        }
        filters.push(preview_geometry_filter(width, height));
        if subtitles.is_some() {
            filters.push("setpts=PTS-STARTPTS".into());
        }
        fallback.args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-vf",
            &filters.join(","),
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            "png",
            "pipe:1",
        ]);
        png = capture_unbudgeted(fallback, cancel, Duration::from_secs(45), 32 * 1024 * 1024)?;
    }
    if !png.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        return Err("No preview frame was available at that position.".into());
    }
    Ok(PreviewFrame { png, seconds })
}

fn preview_geometry_filter(width: u32, height: u32) -> String {
    // Fit the displayed image, including its sample aspect ratio, into square
    // output pixels before padding. Merely setting SAR after scaling stretches
    // anamorphic material. These expressions also work with older FFmpeg builds.
    format!(
        "scale=w='max(1,min({width},{height}*dar))':h='max(1,min({height},{width}/dar))',setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
    )
}

/// Resolves real decoded-frame timestamps, including variable-frame-rate media.
/// Average FPS is used only to size the bounded search window, never as a step.
pub fn step_frame(input: &Path, current: f64, frame_delta: i32) -> Result<f64> {
    step_frame_cancellable(input, current, frame_delta, &AtomicBool::new(false))
}
pub(crate) fn step_frame_cancellable(
    input: &Path,
    current: f64,
    frame_delta: i32,
    cancel: &AtomicBool,
) -> Result<f64> {
    if !current.is_finite() || current < 0.0 || frame_delta.unsigned_abs() > 1000 {
        return Err("Choose a valid frame position and a step of at most 1,000 frames.".into());
    }
    let info = probe_cancellable(input, cancel)?;
    if info.width == 0 {
        return Err("The source has no video frames.".into());
    }
    let current = current.min(info.duration);
    let count = frame_delta.unsigned_abs().max(1) as f64;
    let origin = timeline_origin(&timeline_data(input, cancel)?);
    let mut window = (count / info.fps.max(1.0) * 3.0 + 2.0).max(2.0);
    for _ in 0..4 {
        let from = (current - window).max(0.0);
        let to = (current + window).min(info.duration + 0.1);
        let mut cmd = command("ffprobe");
        cmd.args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-read_intervals",
            &format!("{:.9}%{:.9}", from + origin, to + origin),
            "-show_frames",
            "-show_entries",
            "frame=best_effort_timestamp_time",
            "-of",
            "json",
        ])
        .arg(input);
        let bytes = capture(cmd, cancel, Duration::from_secs(30), 16 * 1024 * 1024)?;
        let data: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Exact frame timestamps could not be decoded.")?;
        let mut times: Vec<f64> = data["frames"]
            .as_array()
            .ok_or("Exact frame timestamps are unavailable for this media.")?
            .iter()
            .filter_map(|f| {
                f["best_effort_timestamp_time"]
                    .as_str()
                    .and_then(|t| t.parse::<f64>().ok())
            })
            .map(|t| t - origin)
            .filter(|t| t.is_finite() && *t >= 0.0)
            .collect();
        times.sort_by(f64::total_cmp);
        times.dedup_by(|a, b| (*a - *b).abs() < 0.0000001);
        let anchor = times.iter().position(|t| *t >= current - 0.000001);
        if let Some(anchor) = anchor {
            let target = anchor as i64 + frame_delta as i64;
            if target >= 0 && (target as usize) < times.len() {
                return Ok(times[target as usize]);
            }
            if target < 0 && from == 0.0 {
                return times
                    .first()
                    .copied()
                    .ok_or_else(|| "No decoded video frames were found.".into());
            }
            if target >= times.len() as i64 && to >= info.duration {
                return times
                    .last()
                    .copied()
                    .ok_or_else(|| "No decoded video frames were found.".into());
            }
        } else if to >= info.duration
            && frame_delta <= 0
            && let Some(last) = times.last()
        {
            return Ok(*last);
        }
        if from == 0.0 && to >= info.duration {
            break;
        }
        window = (window * 3.0).min(600.0);
    }
    Err("Exact frame stepping could not resolve enough timestamps for this media. Use the timeline to seek instead.".into())
}
fn capture(cmd: Command, cancel: &AtomicBool, timeout: Duration, limit: usize) -> Result<Vec<u8>> {
    capture_with_budget(cmd, cancel, timeout, limit, true, Stdio::null())
}
fn capture_unbudgeted(
    cmd: Command,
    cancel: &AtomicBool,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>> {
    capture_with_budget(cmd, cancel, timeout, limit, false, Stdio::null())
}
fn capture_with_budget(
    mut cmd: Command,
    cancel: &AtomicBool,
    timeout: Duration,
    limit: usize,
    budgeted: bool,
    input: Stdio,
) -> Result<Vec<u8>> {
    if cancel.load(Ordering::Acquire) {
        return Err("Preview superseded or stopped.".into());
    }
    cmd.stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, _process_guard) = if budgeted {
        spawn_managed(&mut cmd)?
    } else {
        spawn_unbudgeted(&mut cmd)?
    };
    let stdout = child.stdout.take().ok_or("Media output was unavailable.")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Media diagnostics were unavailable.")?;
    let reader = thread::spawn(move || {
        let mut source = BufReader::new(stdout);
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        let mut excessive = false;
        loop {
            match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if bytes.len() + n <= limit {
                        bytes.extend_from_slice(&buffer[..n]);
                    } else {
                        excessive = true;
                    }
                }
                Err(_) => return Err("The media output was interrupted.".into()),
            }
        }
        if excessive {
            Err("The media response exceeded its safe size limit.".into())
        } else {
            Ok(bytes)
        }
    });
    let errors = thread::spawn(move || diagnostic_tail(stderr));
    let start = Instant::now();
    let mut parent_status = None;
    let mut failed_status = None;
    let result: Result<()> = loop {
        if cancel.load(Ordering::Acquire) || start.elapsed() > timeout {
            _process_guard.terminate();
            let _ = child.kill();
            let _ = child.wait();
            break Err(if cancel.load(Ordering::Acquire) {
                "Preview superseded or stopped.".into()
            } else {
                "The media response timed out. Check the source is accessible.".into()
            });
        }
        if parent_status.is_none() {
            match child.try_wait() {
                Ok(status) => parent_status = status,
                Err(_) => {
                    _process_guard.terminate();
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err("The media process could not be monitored.".into());
                }
            }
        }
        if let Some(status) = parent_status {
            if !status.success() {
                failed_status = Some(status.code());
                _process_guard.terminate();
                break Err("The media could not be rendered. Check that the source and subtitles are supported.".into());
            }
            if reader.is_finished() && errors.is_finished() {
                break Ok(());
            }
        }
        thread::sleep(Duration::from_millis(60));
    };
    let bytes = reader
        .join()
        .map_err(|_| "The media reader stopped unexpectedly.")?;
    let diagnostic = errors.join().unwrap_or_default();
    if let Some(code) = failed_status {
        return Err(media_failure("Media preview", code, &diagnostic));
    }
    result?;
    bytes
}

/// In-house PCM preview. The public adapter preserves editor call sites while
/// sound output and process cancellation run away from the UI thread.
pub type AudioPreview = crate::playback::AudioPreview;

/// Silence is a suggestion only. Call on a worker thread; it never queues cuts.
pub fn detect_silence(
    input: &Path,
    threshold_db: f64,
    min_seconds: f64,
    cancel: &AtomicBool,
) -> Result<Vec<CutRange>> {
    ordinary(input)?;
    if !threshold_db.is_finite()
        || !(-80.0..=-5.0).contains(&threshold_db)
        || !min_seconds.is_finite()
        || !(0.1..=60.0).contains(&min_seconds)
    {
        return Err(
            "Choose a silence threshold from −80 to −5 dB and a duration from 0.1 to 60 seconds."
                .into(),
        );
    }
    let info = probe(input)?;
    let mut cmd = command("ffmpeg");
    cmd.args(["-hide_banner", "-nostdin", "-v", "info", "-i"])
        .arg(input)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-af",
            &format!("silencedetect=noise={threshold_db}dB:d={min_seconds}"),
            "-f",
            "null",
            "-",
        ]);
    // Unlike regular progress, silencedetect's structured events use stderr.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (mut child, _process_guard) = spawn_managed(&mut cmd)?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Silence analysis diagnostics were unavailable.")?;
    let reader = thread::spawn(move || {
        let (mut ranges, mut start) = (Vec::new(), None);
        for line in BufReader::new(stderr)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if let Some(t) = line
                .split("silence_start: ")
                .nth(1)
                .and_then(|t| t.split_whitespace().next())
                .and_then(|t| t.parse::<f64>().ok())
            {
                start = Some(t.max(0.0));
            }
            if let Some(t) = line
                .split("silence_end: ")
                .nth(1)
                .and_then(|t| t.split_whitespace().next())
                .and_then(|t| t.parse::<f64>().ok())
                && let Some(from) = start.take()
                && t > from
                && ranges.len() < 10000
            {
                ranges.push(CutRange {
                    start: from,
                    end: t,
                });
            }
        }
        (ranges, start)
    });
    let result: Result<()> = loop {
        if cancel.load(Ordering::Acquire) {
            _process_guard.terminate();
            let _ = child.kill();
            let _ = child.wait();
            break Err("Silence analysis stopped.".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Ok(())
                } else {
                    Err("Silence analysis failed; check that the source has an audio track.".into())
                };
            }
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err("Silence analysis could not be monitored.".into());
            }
        }
        thread::sleep(Duration::from_millis(80));
    };
    let (mut ranges, tail) = reader
        .join()
        .map_err(|_| "Silence analysis stopped unexpectedly.")?;
    result?;
    if let Some(start) = tail
        && info.duration > start
    {
        ranges.push(CutRange {
            start,
            end: info.duration,
        });
    }
    Ok(ranges)
}

/// Exercises the real tools using generated fixtures only. No selected library,
/// preferences, credentials, installed application or playback device is used.
pub fn self_test() -> Result<Value> {
    let sandbox = WorkArea::new(
        &std::env::temp_dir(),
        &std::env::temp_dir().join("self-test.mkv"),
    )?;
    let root = &sandbox.root;
    let source = root.join("source.mkv");
    let subtitle = root.join("captions.srt");
    let styled = root.join("styled.ass");
    let storage = root.join("jobs with spaces, apostrophe's");
    fs::write(
        &subtitle,
        "1\n00:00:00,000 --> 00:00:01,900\nSynthetic subtitle\n",
    )
    .map_err(|_| "Test subtitle preparation failed.")?;
    fs::write(&styled,"[Script Info]\n; Language: en-GB\nScriptType: v4.00+\nPlayResX: 160\nPlayResY: 90\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,16,&H0000FFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,5,5,5,1\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.90,Default,,0,0,0,,Synthetic preview\n").map_err(|_|"Test style preparation failed.")?;
    let mut fixture = command("ffmpeg");
    fixture
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-i",
        ])
        .arg(&subtitle)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-map",
            "2:s",
            "-map",
            "2:s",
            "-map",
            "2:s",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "28",
            "-c:a",
            "aac",
            "-c:s",
            "srt",
            "-metadata:s:a:0",
            "language=rus",
            "-metadata:s:a:1",
            "language=ita",
            "-metadata:s:a:2",
            "language=eng",
            "-metadata:s:s:0",
            "language=rus",
            "-metadata:s:s:1",
            "language=ita",
            "-metadata:s:s:2",
            "language=eng",
            "-disposition:a:0",
            "default+original+comment",
            "-disposition:a:2",
            "forced+visual_impaired+comment",
            "-disposition:s:0",
            "default+original+hearing_impaired",
            "-disposition:s:2",
            "forced+hearing_impaired",
        ])
        .arg(&source);
    test_command(fixture, "synthetic source generation")?;
    let original = fs::read(&source).map_err(|_| "Test source could not be read.")?;
    let mut checks = Vec::new();
    let info = probe(&source)?;
    test_assert(info.tracks.len() == 7, "track discovery")?;
    checks.push("track discovery");
    test_assert(discover(root)?.len() == 1, "recursive video discovery")?;
    checks.push("recursive video discovery");
    let make = |name: &str, operation: Operation| JobSpec {
        approved_inputs: Vec::new(),
        inputs: vec![source.clone()],
        output: root.join(name),
        work_root: storage.clone(),
        reserve_bytes: 0,
        sidecars: Vec::new(),
        operation,
    };
    let mut tracks = make(
        "tracks.mkv",
        Operation::Tracks {
            streams: vec![0, 3, 6],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: None,
        },
    );
    // Match the GUI inventory stage before exercising full worker approval.
    tracks.approved_inputs = vec![input_stamp(&source)?];
    let cancel = AtomicBool::new(false);
    let mut approval_progress = Vec::new();
    let mut approved = approve_jobs(vec![tracks], &cancel, |index, total, check| {
        approval_progress.push((index, total, check))
    })?;
    let tracks = approved.remove(0);
    test_assert(
        has_complete_approval(&tracks)
            && approval_progress
                .first()
                .is_some_and(|(_, _, check)| check.completed_bytes == 0)
            && approval_progress.last().is_some_and(|(_, _, check)| {
                check.completed_bytes == original.len() as u64
                    && check.total_bytes == original.len() as u64
            }),
        "complete source approval and byte progress",
    )?;
    checks.push("complete source approval and byte progress");
    let mut cancelled_bytes = 0;
    let cancelled = approve_jobs(vec![tracks.clone()], &cancel, |_, _, check| {
        cancelled_bytes = check.completed_bytes;
        if cancelled_bytes > 0 {
            cancel.store(true, Ordering::Release);
        }
    });
    test_assert(
        cancelled.is_err()
            && cancelled_bytes > 0
            && fs::read(&source).map_err(|_| "Cancelled source verification failed.")? == original,
        "cancelled source approval preserves source",
    )?;
    checks.push("cancelled source approval preserves source");
    let mut changed = original.clone();
    changed[0] ^= 1;
    fs::write(&source, &changed).map_err(|_| "Changed-source fixture could not be prepared.")?;
    let modified = tracks.approved_inputs[0].modified;
    fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .and_then(|file| file.set_times(fs::FileTimes::new().set_modified(modified)))
        .map_err(|_| "Changed-source timing could not be restored.")?;
    let metadata_unchanged = recheck_input_stamps(&tracks.approved_inputs).is_ok();
    let changed_events = test_queue(vec![tracks.clone()]);
    fs::write(&source, &original).map_err(|_| "The generated source could not be restored.")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .and_then(|file| file.set_times(fs::FileTimes::new().set_modified(modified)))
        .map_err(|_| "Generated source timing could not be restored.")?;
    test_assert(metadata_unchanged && changed_events?.iter().any(|event|matches!(event,MediaEvent::JobFailed{message,..} if message.contains("complete source contents changed")))
        && !tracks.output.exists(),"same-metadata source content changes rejected")?;
    checks.push("same-metadata source content changes rejected");
    let audio = make(
        "audio.flac",
        Operation::ExtractAudio {
            stream_index: 3,
            format: AudioFormat::Flac,
            bitrate_kbps: 192,
        },
    );
    let merge = JobSpec {
        approved_inputs: Vec::new(),
        inputs: vec![source.clone(), source.clone()],
        output: root.join("merge.mkv"),
        work_root: storage.clone(),
        reserve_bytes: 0,
        sidecars: Vec::new(),
        operation: Operation::Merge { encode: None },
    };
    let config = EncodeConfig {
        encoder: "libx264".into(),
        quality: 25,
        preset: "ultrafast".into(),
        max_height: None,
        max_frame_rate: None,
        advanced: crate::model::AdvancedEncoding {
            video_codec: "h264".into(),
            ..Default::default()
        },
    };
    // Two distinct pictures expose accidental use of the first source stream.
    let selected_source = root.join("selected-second-picture.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=320x180:r=30:d=1",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=160x96:r=12:d=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=660:duration=1",
            "-map",
            "0:v:0",
            "-map",
            "1:v:0",
            "-map",
            "2:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "28",
            "-c:a",
            "aac",
        ])
        .arg(&selected_source);
    test_command(fixture, "different-picture track-review source generation")?;
    let selected_original = fs::read(&selected_source)
        .map_err(|_| "The generated multiple-picture source cannot be read.")?;
    let mut selected_config = config.clone();
    selected_config.advanced.rate_control = "bitrate".into();
    selected_config.advanced.video_bitrate_kbps = 250;
    selected_config.advanced.multipass = true;
    let selected_job = JobSpec {
        approved_inputs: Vec::new(),
        inputs: vec![selected_source.clone()],
        output: root.join("selected-second-picture-output.mkv"),
        work_root: storage.clone(),
        reserve_bytes: 0,
        sidecars: Vec::new(),
        operation: Operation::Tracks {
            streams: vec![1, 2],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: Some(selected_config),
        },
    };
    let selected_events = test_queue(vec![selected_job.clone()])?;
    if let Some(message) = selected_events.iter().find_map(|event| {
        if let MediaEvent::JobFailed { message, .. } = event {
            Some(message)
        } else {
            None
        }
    }) {
        return Err(format!(
            "Generated second-picture two-pass encoding: {message}"
        ));
    }
    let selected_output = probe(&selected_job.output)?;
    test_assert(
        selected_events
            .iter()
            .any(|event| matches!(event, MediaEvent::JobComplete { .. }))
            && (selected_output.width, selected_output.height) == (160, 96)
            && (selected_output.fps - 12.0).abs() < 0.01
            && selected_output.video_streams.len() == 1
            && selected_output
                .tracks
                .iter()
                .filter(|track| track.kind == "audio")
                .count()
                == 1,
        "selected non-first picture uses its own dimensions frame rate and audio in two-pass encoding",
    )?;
    let selected_preview = render_frame(
        &selected_job.output,
        0.25,
        None,
        160,
        96,
        &AtomicBool::new(false),
    )?;
    let selected_pixels = image::load_from_memory(&selected_preview.png)
        .map_err(|_| "The generated selected-picture preview is invalid.")?
        .to_rgb8();
    let centre = selected_pixels.get_pixel(80, 48).0;
    test_assert(
        centre[2] > 180
            && centre[0] < 60
            && fs::read(&selected_source).is_ok_and(|bytes| bytes == selected_original),
        "selected non-first picture content is retained and the multiple-picture original is unchanged",
    )?;
    checks.push("selected non-first picture two-pass encoding and original preservation");
    let trim = make(
        "trim.mkv",
        Operation::Trim {
            remove: vec![CutRange {
                start: 0.25,
                end: 0.75,
            }],
            encode: config.clone(),
        },
    );
    test_merge_and_subtitle_preservation(&merge, &trim, &tracks, &config)?;
    checks.push(
        "timecoded subtitles, MP4 exact trim, merge track identity, defaults and attachment union",
    );
    for (label, job) in [
        ("track removal and default", tracks.clone()),
        ("audio extraction", audio.clone()),
        ("ordered merge", merge.clone()),
        ("exact trim", trim.clone()),
    ] {
        let events = test_queue(vec![job])?;
        if let Some(message) = events.iter().find_map(|event| {
            if let MediaEvent::JobFailed { message, .. } = event {
                Some(message)
            } else {
                None
            }
        }) {
            return Err(format!(
                "Media tools self-test failed during {label}: {message}"
            ));
        }
        test_assert(
            events.iter().any(|event| {
                matches!(
                    event,
                    MediaEvent::Finished {
                        completed: 1,
                        failed: 0,
                        stopped: false
                    }
                )
            }),
            label,
        )?;
        checks.push(label);
    }
    let formats = [
        (AudioFormat::Flac, "flac"),
        (AudioFormat::Wav, "wav"),
        (AudioFormat::Mp3, "mp3"),
        (AudioFormat::Aac, "m4a"),
        (AudioFormat::Opus, "opus"),
        (AudioFormat::Copy, "m4a"),
    ];
    for (n, (format, extension)) in formats.into_iter().enumerate() {
        let job = make(
            &format!("audio-variant-{n}.{extension}"),
            Operation::ExtractAudio {
                stream_index: 3,
                format,
                bitrate_kbps: 192,
            },
        );
        let target = job.output.clone();
        let events = test_queue(vec![job])?;
        if let Some(message) = events.iter().find_map(|event| {
            if let MediaEvent::JobFailed { message, .. } = event {
                Some(message)
            } else {
                None
            }
        }) {
            return Err(format!("Generated {format:?} audio extraction: {message}"));
        }
        test_assert(
            events
                .iter()
                .any(|e| matches!(e, MediaEvent::JobComplete { .. })),
            "offered audio format extraction",
        )?;
        let extracted = probe(&target)?;
        test_assert(
            extracted.tracks.len() == 1 && extracted.tracks[0].kind == "audio",
            "offered audio format verification",
        )?;
        let expected_codec = match format {
            AudioFormat::Flac => "flac",
            AudioFormat::Wav => "pcm_s24le",
            AudioFormat::Mp3 => "mp3",
            AudioFormat::Aac | AudioFormat::Copy => "aac",
            AudioFormat::Opus => "opus",
        };
        test_assert(
            extracted.tracks[0].codec == expected_codec,
            "selected audio format codec",
        )?;
    }
    checks.push("all six offered audio output formats");
    let alternate = root.join("alternate-dimensions.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args(["-hide_banner", "-nostdin", "-v", "error", "-n", "-i"])
        .arg(&source)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a?",
            "-map",
            "0:s?",
            "-vf",
            "scale=320:180",
            "-r",
            "30",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "copy",
            "-c:s",
            "copy",
        ])
        .arg(&alternate);
    test_command(fixture, "different merge dimensions generation")?;
    let encoded_merge = JobSpec {
        approved_inputs: Vec::new(),
        inputs: vec![source.clone(), alternate],
        output: root.join("encoded-merge.mkv"),
        work_root: storage.clone(),
        reserve_bytes: 0,
        sidecars: Vec::new(),
        operation: Operation::Merge {
            encode: Some(config.clone()),
        },
    };
    let events = test_queue(vec![encoded_merge.clone()])?;
    if let Some(message) = events.iter().find_map(|event| {
        if let MediaEvent::JobFailed { message, .. } = event {
            Some(message)
        } else {
            None
        }
    }) {
        return Err(format!("Generated common-settings merge: {message}"));
    }
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobComplete { .. })),
        "encoded common-settings merge",
    )?;
    let common = probe(&encoded_merge.output)?;
    test_assert(
        common.width == info.width
            && common.height == info.height
            && (common.fps - info.fps).abs() < 0.01,
        "merge common dimensions and frame rate",
    )?;
    checks.push("encoded common-settings merge");
    let alternate_style = root.join("alternate-style.ass");
    let original_style =
        fs::read_to_string(&styled).map_err(|_| "Test subtitle style is unavailable.")?;
    fs::write(
        &alternate_style,
        original_style.replace("Default,Arial,16,", "Default,Arial,28,"),
    )
    .map_err(|_| "Test subtitle style could not be written.")?;
    let mut captioned = Vec::new();
    for captions in [&styled, &subtitle, &alternate_style] {
        let clip = root.join(format!("subtitle-merge-{}.mkv", captioned.len()));
        let mut cmd = command("ffmpeg");
        cmd.args(["-v", "error", "-nostdin", "-n", "-i"])
            .arg(&source)
            .arg("-i")
            .arg(captions)
            .args(["-map", "0:v:0", "-map", "1:s:0", "-c", "copy"])
            .arg(&clip);
        test_command(cmd, "merge subtitle fixture")?;
        captioned.push(clip);
    }
    for (i, input) in captioned.iter().enumerate().skip(1) {
        let mut job = encoded_merge.clone();
        job.inputs = vec![captioned[0].clone(), input.clone()];
        job.output = root.join(format!("refused-subtitle-merge-{i}.mkv"));
        let events = test_queue(vec![job.clone()])?;
        test_assert(
            events.iter().any(|event| {
                matches!(event, MediaEvent::JobFailed { message, .. }
            if message.contains("different subtitle formats, styles or track details"))
            }) && !job.output.exists(),
            "encoded merge blocks incompatible copied subtitles before publishing",
        )?;
    }
    checks.push("encoded merge rejects different subtitle codecs and style headers");
    let chapter_metadata = crate::chapter_metadata::Timeline::from_probe(
        &serde_json::json!({
            "format":{"tags":{"title":"Generated programme = #1; \\ Test","comment":"MiXeD case programme metadata"}},
            "chapters":[{"start_time":"0.0","end_time":"0.8","tags":{"title":"Opening = #1; \\ Test"}},
                {"start_time":"1.0","end_time":"1.8","tags":{"title":"MiXeD Ending"}}]
        }),
        info.duration,
    )?;
    let chapter_file = root.join("source-chapters.ffmeta");
    fs::write(&chapter_file, chapter_metadata.ffmetadata()?)
        .map_err(|_| "Generated chapter metadata cannot be saved.")?;
    let chaptered = root.join("chaptered.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args(["-hide_banner", "-nostdin", "-v", "error", "-n", "-i"])
        .arg(&source)
        .args(["-protocol_whitelist", "file,pipe", "-f", "ffmetadata", "-i"])
        .arg(&chapter_file)
        .args([
            "-map",
            "0",
            "-map_metadata",
            "1",
            "-map_chapters",
            "1",
            "-c",
            "copy",
        ])
        .arg(&chaptered);
    test_command(fixture, "ordinary chaptered programme generation")?;
    chapter_metadata
        .validate_output(&chapter_timeline(&chaptered, &AtomicBool::new(false), false)?.0)?;
    for (label, operation, chapter_count) in [
        (
            "chaptered direct merge",
            Operation::Merge { encode: None },
            4,
        ),
        (
            "chaptered encoded merge",
            Operation::Merge {
                encode: Some(config.clone()),
            },
            4,
        ),
        (
            "chaptered exact trim",
            Operation::Trim {
                remove: vec![CutRange {
                    start: 0.7,
                    end: 1.2,
                }],
                encode: config.clone(),
            },
            2,
        ),
    ] {
        let job = JobSpec {
            approved_inputs: Vec::new(),
            inputs: if matches!(operation, Operation::Merge { .. }) {
                vec![chaptered.clone(), chaptered.clone()]
            } else {
                vec![chaptered.clone()]
            },
            output: root.join(format!("{}.mkv", label.replace(' ', "-"))),
            work_root: storage.clone(),
            reserve_bytes: 0,
            sidecars: Vec::new(),
            operation,
        };
        let events = test_queue(vec![job.clone()])?;
        if let Some(message) = events.iter().find_map(|event| {
            if let MediaEvent::JobFailed { message, .. } = event {
                Some(message)
            } else {
                None
            }
        }) {
            return Err(format!("Generated {label}: {message}"));
        }
        let data = chapter_data(&job.output, &AtomicBool::new(false))?;
        test_assert(
            events
                .iter()
                .any(|event| matches!(event, MediaEvent::JobComplete { .. }))
                && data["chapters"]
                    .as_array()
                    .is_some_and(|chapters| chapters.len() == chapter_count)
                && data["chapters"][0]["tags"]["title"] == "Opening = #1; \\ Test"
                && data["format"]["tags"]["title"] == "Generated programme = #1; \\ Test",
            label,
        )?;
        checks.push(label);
    }
    let anamorphic = root.join("anamorphic.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args(["-hide_banner", "-nostdin", "-v", "error", "-n", "-i"])
        .arg(&source)
        .args([
            "-map",
            "0",
            "-c",
            "copy",
            "-c:v:0",
            "libx264",
            "-preset",
            "ultrafast",
            "-vf",
            "setsar=4/3",
        ])
        .arg(&anamorphic);
    test_command(fixture, "non-square pixel source generation")?;
    let anamorphic_before =
        fs::read(&anamorphic).map_err(|_| "Generated aspect fixture cannot be read.")?;
    let mut rejected_merge = encoded_merge.clone();
    rejected_merge.inputs = vec![anamorphic.clone(), source.clone()];
    rejected_merge.output = root.join("rejected-anamorphic-merge.mkv");
    let events = test_queue(vec![rejected_merge.clone()])?;
    test_assert(events.iter().any(|event|matches!(event,MediaEvent::JobFailed { message, .. } if message.contains("known square pixels")))
        && !rejected_merge.output.exists()
        && fs::read(&anamorphic).is_ok_and(|bytes|bytes==anamorphic_before),
        "encoded merge rejects non-square pixels without changing the source")?;
    checks.push("encoded merge rejects non-square pixels without changing the source");
    let mut direct_merge = rejected_merge;
    direct_merge.inputs = vec![anamorphic.clone(), anamorphic.clone()];
    direct_merge.operation = Operation::Merge { encode: None };
    direct_merge.output = root.join("direct-anamorphic-merge.mkv");
    let events = test_queue(vec![direct_merge.clone()])?;
    test_assert(
        events
            .iter()
            .any(|event| matches!(event, MediaEvent::JobComplete { .. }))
            && probe(&direct_merge.output)?.video_streams[0]["sample_aspect_ratio"]
                == probe(&anamorphic)?.video_streams[0]["sample_aspect_ratio"],
        "compatible direct merge preserves non-square pixel aspect ratio",
    )?;
    checks.push("compatible direct merge preserves non-square pixel aspect ratio");
    let white_anamorphic = root.join("white-anamorphic.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "color=c=white:s=160x120:r=2:d=1",
            "-vf",
            "setsar=4/3",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
        ])
        .arg(&white_anamorphic);
    test_command(fixture, "white non-square pixel preview source generation")?;
    let preview = render_frame(
        &white_anamorphic,
        0.0,
        None,
        160,
        120,
        &AtomicBool::new(false),
    )?;
    let preview = image::load_from_memory(&preview.png)
        .map_err(|_| "Generated aspect preview was invalid.")?
        .to_rgb8();
    test_assert(
        preview.dimensions() == (160, 120)
            && preview
                .get_pixel(80, 10)
                .0
                .iter()
                .all(|channel| *channel < 8)
            && preview
                .get_pixel(80, 20)
                .0
                .iter()
                .all(|channel| *channel > 240)
            && preview
                .get_pixel(80, 100)
                .0
                .iter()
                .all(|channel| *channel > 240)
            && preview
                .get_pixel(80, 110)
                .0
                .iter()
                .all(|channel| *channel < 8),
        "anamorphic preview uses display aspect ratio before letterboxing",
    )?;
    checks.push("anamorphic preview uses display aspect ratio before letterboxing");
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let long_base = storage.join("long generated storage #1");
        let mut long_storage = long_base.clone();
        while long_storage.as_os_str().encode_wide().count() < 270 {
            long_storage.push("generated long folder with spaces and punctuation, quote's");
        }
        let mut burn = make(
            "long-storage-burn.mkv",
            Operation::Tracks {
                streams: vec![0, 3],
                subtitles: Vec::new(),
                subtitle_order: Vec::new(),
                burn_subtitle: Some(styled.clone()),
                encode: Some(config.clone()),
            },
        );
        burn.work_root = long_storage.clone();
        let mut long_trim = trim.clone();
        long_trim.output = root.join("long-storage-trim.mkv");
        long_trim.work_root = long_storage.clone();
        let mut long_merge = encoded_merge.clone();
        long_merge.output = root.join("long-storage-merge.mkv");
        long_merge.work_root = long_storage.clone();
        for (label, job) in [
            ("long job storage styled burn", burn),
            ("long job storage exact trim", long_trim),
            ("long job storage encoded merge", long_merge),
        ] {
            let events = test_queue(vec![job])?;
            test_assert(
                events.iter().any(|event| {
                    matches!(
                        event,
                        MediaEvent::Finished {
                            completed: 1,
                            failed: 0,
                            stopped: false
                        }
                    )
                }),
                label,
            )?;
            checks.push(label);
        }
        // Configured storage roots are retained by design. Remove only the
        // empty ancestors introduced by this fixture, deepest first. Any
        // leaked job directory or resource makes remove_dir fail; recursive
        // deletion here would conceal a real WorkArea cleanup regression.
        let mut empty_directory = long_storage;
        loop {
            test_assert(
                empty_directory.starts_with(&long_base),
                "long storage cleanup scope",
            )?;
            fs::remove_dir(&empty_directory).map_err(|_| {
                "Long job storage retained temporary work or cannot be inspected.".to_string()
            })?;
            if empty_directory == long_base {
                break;
            }
            empty_directory = empty_directory
                .parent()
                .ok_or("Long test storage has no parent.")?
                .to_path_buf();
        }
        checks.push("long job storage temporary cleanup");
    }
    let kept = probe(&tracks.output)?;
    test_assert(
        kept.tracks.len() == 3
            && kept
                .tracks
                .iter()
                .filter(|t| t.kind == "audio" || t.kind == "subtitle")
                .all(|t| t.language == "eng" && t.default),
        "kept-track metadata and defaults",
    )?;
    checks.push("kept-track metadata and defaults");
    let dispositions = |path: &Path| -> Result<Vec<Value>> {
        let mut cmd = command("ffprobe");
        cmd.args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type:stream_disposition",
            "-of",
            "json",
        ])
        .arg(path);
        let value: Value = serde_json::from_slice(&capture(
            cmd,
            &AtomicBool::new(false),
            Duration::from_secs(15),
            64 * 1024,
        )?)
        .map_err(|_| "Generated disposition data was invalid.")?;
        value["streams"]
            .as_array()
            .cloned()
            .ok_or("Generated disposition data had no streams.".into())
    };
    let disposition_copy = make(
        "dispositions.mkv",
        Operation::Tracks {
            streams: vec![0, 3, 1, 6, 4],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: None,
        },
    );
    let events = test_queue(vec![disposition_copy.clone()])?;
    test_assert(
        events
            .iter()
            .any(|event| matches!(event, MediaEvent::JobComplete { .. })),
        "disposition copy completes",
    )?;
    let before_flags = dispositions(&source)?;
    let after_flags = dispositions(&disposition_copy.output)?;
    test_assert(
        before_flags[3]["disposition"]["visual_impaired"] == 1
            && before_flags[6]["disposition"]["hearing_impaired"] == 1
            && after_flags.len() == 5
            && [0usize, 3, 1, 6, 4]
                .iter()
                .enumerate()
                .all(|(output, source)| {
                    before_flags[*source]["disposition"]
                        .as_object()
                        .is_some_and(|flags| {
                            flags
                                .iter()
                                .filter(|(flag, _)| flag.as_str() != "default")
                                .all(|(flag, value)| {
                                    after_flags[output]["disposition"][flag] == *value
                                })
                        })
                })
            && after_flags[1]["disposition"]["default"] == 1
            && after_flags[2]["disposition"]["default"] == 0
            && after_flags[3]["disposition"]["default"] == 1
            && after_flags[4]["disposition"]["default"] == 0,
        "reordered defaults preserve forced accessibility commentary and other dispositions",
    )?;
    checks
        .push("reordered defaults preserve forced accessibility commentary and other dispositions");
    let source_subtitle_flags = subtitle_flags(&source, &AtomicBool::new(false))?;
    let trimmed_subtitle_flags = subtitle_flags(&trim.output, &AtomicBool::new(false))?;
    let expected_trim_flags = selected_subtitle_defaults(source_subtitle_flags.values().cloned());
    test_assert(
        expected_trim_flags.len() == 3
            && expected_trim_flags[0].contains("hearing_impaired")
            && expected_trim_flags[2].contains("forced")
            && expected_trim_flags[2].contains("hearing_impaired"),
        "generated trim disposition fixture is meaningful",
    )?;
    validate_trim_subtitle_flags(&expected_trim_flags, &trimmed_subtitle_flags)?;
    checks.push("exact trim preserves forced accessibility original and default dispositions");

    let existing_audio =
        fs::read(&audio.output).map_err(|_| "Existing generated output cannot be read.")?;
    let collision_events = test_queue(vec![audio.clone()])?;
    test_assert(collision_events.iter().any(|event|matches!(event,MediaEvent::JobFailed{message,..} if message.contains("output already exists")))
        && fs::read(&audio.output).is_ok_and(|bytes|bytes==existing_audio), "existing output protection")?;
    let mut collision = Controller::default();
    checks.push("existing output protection");
    let duplicate = make(
        "duplicate.mkv",
        Operation::Tracks {
            streams: vec![0],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: None,
        },
    );
    test_assert(
        collision.start(vec![duplicate.clone(), duplicate]).is_err(),
        "duplicate queue destinations",
    )?;
    checks.push("duplicate queue destinations");
    let imported = make(
        "imported.mkv",
        Operation::Tracks {
            streams: vec![0, 3],
            subtitles: vec![SubtitleInput {
                path: styled.clone(),
                language: "eng".into(),
                title: "Synthetic Captions".into(),
            }],
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: None,
        },
    );
    let events = test_queue(vec![imported.clone()])?;
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobComplete { .. })),
        "styled subtitle embedding",
    )?;
    test_assert(
        probe(&imported.output)?
            .tracks
            .iter()
            .any(|t| t.kind == "subtitle" && t.codec == "ass"),
        "embedded subtitle codec",
    )?;
    checks.push("styled subtitle embedding");
    let mixed = make(
        "mixed-subtitles.mkv",
        Operation::Tracks {
            streams: vec![0, 3, 4, 6],
            subtitles: vec![SubtitleInput {
                path: styled.clone(),
                language: "jpn".into(),
                title: "Styled Added Track".into(),
            }],
            subtitle_order: vec![
                SubtitleTrackRef::Added(0),
                SubtitleTrackRef::Existing(6),
                SubtitleTrackRef::Existing(4),
            ],
            burn_subtitle: None,
            encode: None,
        },
    );
    let events = test_queue(vec![mixed.clone()])?;
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobComplete { .. })),
        "mixed subtitle mapping",
    )?;
    let mixed_info = probe(&mixed.output)?;
    let mixed_tracks = mixed_info
        .tracks
        .iter()
        .filter(|t| t.kind == "subtitle")
        .collect::<Vec<_>>();
    test_assert(
        mixed_tracks.len() == 3
            && mixed_tracks[0].language == "jpn"
            && mixed_tracks[0].title == "Styled Added Track"
            && mixed_tracks[0].default
            && mixed_tracks[1].language == "eng"
            && !mixed_tracks[1].default
            && mixed_tracks[2].language == "rus"
            && !mixed_tracks[2].default,
        "mixed subtitle ordering and default",
    )?;
    checks.push("mixed subtitle ordering and default");
    let extracted = extract_text_subtitle(&source, 6, &AtomicBool::new(false))?;
    test_assert(
        !extracted.is_ass && extracted.text.contains("Synthetic subtitle"),
        "editable discovered SRT extraction",
    )?;
    let embedded_ass = mixed_info
        .tracks
        .iter()
        .find(|t| t.kind == "subtitle" && t.codec == "ass")
        .ok_or("The generated styled subtitle track is missing.")?;
    let extracted =
        extract_text_subtitle(&mixed.output, embedded_ass.index, &AtomicBool::new(false))?;
    test_assert(
        extracted.is_ass
            && extracted.text.contains("[V4+ Styles]")
            && extracted.text.contains("Synthetic preview"),
        "editable discovered ASS extraction",
    )?;
    checks.push("editable discovered subtitle extraction");
    let mut alongside = make(
        "alongside.mkv",
        Operation::Tracks {
            streams: vec![0, 3],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: None,
        },
    );
    let sidecar_output = root.join("alongside.ass");
    alongside.sidecars.push(SidecarOutput {
        source: styled.clone(),
        output: sidecar_output.clone(),
    });
    let events = test_queue(vec![alongside])?;
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobComplete { .. }))
            && fs::read(&sidecar_output).ok() == fs::read(&styled).ok(),
        "alongside subtitle byte verification",
    )?;
    checks.push("alongside subtitle byte verification");
    let blocked = root.join("blocked");
    fs::write(&blocked, b"preserve-existing-marker")
        .map_err(|_| "Rollback test preparation failed.")?;
    let mut rollback = make(
        "rollback.mkv",
        Operation::Tracks {
            streams: vec![0, 3],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: None,
        },
    );
    let rollback_output = rollback.output.clone();
    rollback.sidecars.push(SidecarOutput {
        source: styled.clone(),
        output: blocked.join("subtitle.ass"),
    });
    let events = test_queue(vec![rollback])?;
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobFailed { .. }))
            && !rollback_output.exists()
            && fs::read(&blocked).ok() == Some(b"preserve-existing-marker".to_vec()),
        "sidecar transaction rollback",
    )?;
    checks.push("sidecar transaction rollback");
    let burned = make(
        "burned.mkv",
        Operation::Tracks {
            streams: vec![0, 3],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: Some(styled.clone()),
            encode: Some(config.clone()),
        },
    );
    let events = test_queue(vec![burned])?;
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobComplete { .. })),
        "subtitle burn-in",
    )?;
    checks.push("subtitle burn-in");
    let cancel = AtomicBool::new(false);
    let plain = render_frame(&source, 0.5, None, 320, 180, &cancel)
        .map_err(|e| format!("Plain generated preview: {e}"))?;
    let captioned = render_frame(&source, 0.5, Some(&styled), 320, 180, &cancel)
        .map_err(|e| format!("Styled generated preview: {e}"))?;
    test_assert(plain.png != captioned.png, "libass preview rendering")?;
    checks.push("libass preview rendering");
    let mut invalid = config.clone();
    invalid.encoder = "unsupported-test-encoder".into();
    let bad = make(
        "bad.mkv",
        Operation::Tracks {
            streams: vec![0],
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: Some(invalid),
        },
    );
    let good = make(
        "after-failure.flac",
        Operation::ExtractAudio {
            stream_index: 3,
            format: AudioFormat::Flac,
            bitrate_kbps: 192,
        },
    );
    let mut missing = bad.clone();
    missing.inputs = vec![root.join("unavailable-source.mkv")];
    missing.output = root.join("unavailable-output.mkv");
    let events = test_queue(vec![bad, missing, good])?;
    test_assert(
        events.iter().any(|e| {
            matches!(
                e,
                MediaEvent::Finished {
                    completed: 1,
                    failed: 2,
                    stopped: false
                }
            )
        }),
        "independent queue failure",
    )?;
    checks.push("independent queue failure");
    test_assert(
        fs::read(&source).map_err(|_| "Test original readback failed.")? == original,
        "original byte preservation",
    )?;
    checks.push("original byte preservation");
    test_assert(
        fs::read_dir(&storage)
            .map_err(|_| "Test storage inspection failed.")?
            .next()
            .is_none(),
        "temporary storage cleanup",
    )?;
    checks.push("temporary storage cleanup");
    test_assert(
        kept_ranges(
            &[
                CutRange {
                    start: 0.0,
                    end: 0.5,
                },
                CutRange {
                    start: 0.4,
                    end: 0.8,
                },
            ],
            2.0,
        )
        .is_err(),
        "overlapping cut rejection",
    )?;
    checks.push("overlapping cut rejection");
    test_pause_and_stop(&source, &sandbox)?;
    checks.push("running-process pause and stop");
    let silent = root.join("silent.wav");
    let mut fixture = command("ffmpeg");
    fixture
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=48000:cl=stereo",
            "-t",
            "1",
            "-c:a",
            "pcm_s16le",
        ])
        .arg(&silent);
    test_command(fixture, "silence generation")?;
    let silence = detect_silence(&silent, -30.0, 0.2, &cancel)?;
    test_assert(
        silence.len() == 1 && silence[0].start < 0.05 && silence[0].end > 0.95,
        "silence suggestions",
    )?;
    checks.push("silence suggestions");
    let vfr = root.join("vfr.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24:duration=2",
            "-vf",
            "select='lt(n,12)+not(mod(n,3))'",
            "-fps_mode",
            "vfr",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
        ])
        .arg(&vfr);
    test_command(fixture, "variable frame rate generation")?;
    let early = step_frame(&vfr, 0.1, 1)? - step_frame(&vfr, 0.1, 0)?;
    let later = step_frame(&vfr, 0.8, 1)? - step_frame(&vfr, 0.8, 0)?;
    test_assert(later > early * 1.5, "variable frame rate stepping")?;
    checks.push("variable frame rate stepping");
    let offset = root.join("offset.ts");
    let mut fixture = command("ffmpeg");
    fixture
        .args(["-hide_banner", "-nostdin", "-v", "error", "-n", "-i"])
        .arg(&source)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-c:v",
            "copy",
            "-output_ts_offset",
            "10",
            "-f",
            "mpegts",
        ])
        .arg(&offset);
    test_command(fixture, "non-zero timestamp generation")?;
    let position = step_frame(&offset, 0.5, 1)?;
    test_assert(
        (0.49..0.65).contains(&position) && probe(&offset)?.duration < 3.0,
        "non-zero timestamp origin",
    )?;
    let offset_preview = render_frame(&offset, 0.5, None, 320, 180, &cancel)
        .map_err(|e| format!("Non-zero-origin generated preview: {e}"))?;
    let offset_styled = render_frame(&offset, 0.5, Some(&styled), 320, 180, &cancel)
        .map_err(|e| format!("Styled non-zero-origin generated preview: {e}"))?;
    test_assert(
        offset_preview.png == plain.png && offset_styled.png == captioned.png,
        "accurate seek fallback frame and subtitle timing",
    )?;
    checks.push("non-zero timestamp origin");
    checks.push("accurate seek fallback frame and subtitle timing");
    let offset_trim = JobSpec {
        approved_inputs: Vec::new(),
        inputs: vec![offset],
        output: root.join("offset-trim.mkv"),
        work_root: storage.clone(),
        reserve_bytes: 0,
        sidecars: Vec::new(),
        operation: Operation::Trim {
            remove: vec![CutRange {
                start: 0.0,
                end: 0.75,
            }],
            encode: config.clone(),
        },
    };
    let events = test_queue(vec![offset_trim.clone()])?;
    if let Some(message) = events.iter().find_map(|event| {
        if let MediaEvent::JobFailed { message, .. } = event {
            Some(message)
        } else {
            None
        }
    }) {
        return Err(format!("Generated non-zero-origin exact trim: {message}"));
    }
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobComplete { .. }))
            && (probe(&offset_trim.output)?.duration - 1.25).abs() < 0.1,
        "non-zero-origin exact trim",
    )?;
    checks.push("non-zero-origin exact trim");
    let short = root.join("short-audio.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args(["-hide_banner", "-nostdin", "-v", "error", "-n", "-i"])
        .arg(&source)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-c:v",
            "copy",
            "-af",
            "atrim=end=1",
            "-c:a",
            "aac",
        ])
        .arg(&short);
    test_command(fixture, "shorter audio generation")?;
    let short_job = JobSpec {
        approved_inputs: Vec::new(),
        inputs: vec![short],
        output: root.join("short-audio.flac"),
        work_root: storage.clone(),
        reserve_bytes: 0,
        sidecars: Vec::new(),
        operation: Operation::ExtractAudio {
            stream_index: 1,
            format: AudioFormat::Flac,
            bitrate_kbps: 192,
        },
    };
    let events = test_queue(vec![short_job])?;
    test_assert(
        events
            .iter()
            .any(|e| matches!(e, MediaEvent::JobComplete { .. })),
        "selected audio duration verification",
    )?;
    checks.push("selected audio duration verification");
    let animated = root.join("animated.ass");
    fs::write(
        &animated,
        fs::read_to_string(&styled)
            .map_err(|_| "Animated subtitle test preparation failed.")?
            .replace("Synthetic preview", r"{\k50}Synthetic preview"),
    )
    .map_err(|_| "Animated subtitle test preparation failed.")?;
    test_assert(
        retime_subtitle(
            &animated,
            &root.join("animated-result.ass"),
            &[
                CutRange {
                    start: 0.0,
                    end: 0.25,
                },
                CutRange {
                    start: 0.75,
                    end: 2.0,
                },
            ],
            true,
        )
        .is_err(),
        "animated subtitle cut protection",
    )?;
    checks.push("animated subtitle cut protection");
    test_auxiliary_track_replacement(root, &storage)?;
    checks.push(
        "verified auxiliary-track copy refuses changed bytes and replaces only after confirmation",
    );
    Ok(
        serde_json::json!({"language":"en-GB","passed":checks.len(),"checks":checks,"generated_media_only":true,"originals_preserved":true}),
    )
}
fn test_auxiliary_track_replacement(root: &Path, storage: &Path) -> Result<()> {
    let source = root.join("auxiliary-source.mp4");
    let output = root.join("auxiliary-copy.mkv");
    let mut fixture = command("ffmpeg");
    fixture
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=12:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-threads:v",
            "1",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            "-timecode",
            "00:00:00:00",
        ])
        .arg(&source);
    test_command(fixture, "generated auxiliary timecode track")?;
    let info = probe(&source)?;
    test_assert(
        info.tracks.iter().any(|track| track.kind == "data"),
        "synthetic auxiliary track exists",
    )?;
    let bytes = fs::read(&source).map_err(|error| error.to_string())?;
    let cancelled = AtomicBool::new(false);
    let approval = approve_input(&source, &cancelled, |_, _| {})?;
    let job = JobSpec {
        inputs: vec![source.clone()],
        approved_inputs: vec![approval],
        output: output.clone(),
        work_root: storage.to_owned(),
        reserve_bytes: 0,
        sidecars: Vec::new(),
        operation: Operation::Tracks {
            streams: info
                .tracks
                .iter()
                .filter(|track| matches!(track.kind.as_str(), "video" | "audio"))
                .map(|track| track.index)
                .collect(),
            subtitles: Vec::new(),
            subtitle_order: Vec::new(),
            burn_subtitle: None,
            encode: None,
        },
    };
    let mut mp4_job = job.clone();
    mp4_job.output.set_extension("mp4");
    test_queue(vec![mp4_job.clone()])?;
    test_assert(
        probe(&mp4_job.output)?.tracks.len() == 2,
        "MP4 timecode not regenerated",
    )?;
    let events = test_queue(vec![job])?;
    if let Some(message) = events.iter().find_map(|event| match event {
        MediaEvent::JobFailed { message, .. } => Some(message),
        _ => None,
    }) {
        return Err(format!("Generated auxiliary-track copy: {message}"));
    }
    let pair = events
        .iter()
        .find_map(|event| match event {
            MediaEvent::TrackCopyVerified { pair, .. } => Some(pair),
            _ => None,
        })
        .ok_or("The fully verified track copy did not supply a return record.")?;
    let retained = probe(&output)?;
    test_assert(
        retained.tracks.len() == 2
            && retained.tracks.iter().any(|track| track.kind == "video")
            && retained.tracks.iter().any(|track| track.kind == "audio")
            && fs::read(&source).is_ok_and(|current| current == bytes),
        "track copy omits only the auxiliary stream",
    )?;
    let clean_copy = fs::read(&output).map_err(|error| error.to_string())?;
    let mut altered = clean_copy.clone();
    altered[0] ^= 1;
    fs::write(&output, altered).map_err(|error| error.to_string())?;
    let receipts = root.join("track-return-receipts");
    fs::create_dir(&receipts).map_err(|error| error.to_string())?;
    let options = crate::return_outputs::ReturnOptions {
        replace_originals: true,
        move_outputs: true,
    };
    test_assert(
        crate::return_outputs::execute(pair, &receipts, options, &cancelled, |_| {}).is_err()
            && fs::read(&source).is_ok_and(|current| current == bytes),
        "track return refuses altered output",
    )?;
    fs::write(&output, &clean_copy).map_err(|error| error.to_string())?;
    let report = crate::return_outputs::execute(pair, &receipts, options, &cancelled, |_| {})?;
    test_assert(
        report.original_removed
            && report.output_removed
            && report.warnings.is_empty()
            && !source.exists()
            && !output.exists()
            && report.target_path == source.with_extension("mkv")
            && fs::read(&report.target_path).is_ok_and(|current| current == clean_copy),
        "track return publishes verified copy beside the original and replaces it",
    )
}

/// Returns synthetic video, SRT and ASS paths, in that order. The explicit root
/// must be empty; cleanup belongs to the caller so native GUI tests can inspect it.
pub fn prepare_gui_fixture(root: &Path) -> Result<Vec<PathBuf>> {
    ordinary(root)?;
    fs::create_dir_all(root).map_err(|_| "The isolated GUI test folder cannot be created.")?;
    if fs::read_dir(root)
        .map_err(|_| "The isolated GUI test folder cannot be inspected.")?
        .next()
        .is_some()
    {
        return Err("Use an empty isolated folder for generated GUI fixtures.".into());
    }
    let source = root.join("synthetic-video.mkv");
    let subtitle = root.join("synthetic-captions.srt");
    let styled = root.join("synthetic-captions.ass");
    let srt = "1\n00:00:00,000 --> 00:00:00,900\nSynthetic first cue\n\n2\n00:00:01,000 --> 00:00:01,900\nSynthetic second cue\n";
    let ass = "[Script Info]\n; Language: en-GB\nScriptType: v4.00+\nPlayResX: 160\nPlayResY: 90\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,16,&H0000FFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,5,5,5,1\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:00.90,Default,,0,0,0,,Synthetic first cue\nDialogue: 0,0:00:01.00,0:00:01.90,Default,,0,0,0,,Synthetic second cue\n";
    for (path, text) in [(&subtitle, srt), (&styled, ass)] {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| "A generated GUI fixture already exists or cannot be created.")?;
        file.write_all(text.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| "A generated GUI fixture cannot be saved.")?;
    }
    let mut fixture = command("ffmpeg");
    fixture
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-i",
        ])
        .arg(&subtitle)
        .args([
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-map",
            "2:s",
            "-map",
            "2:s",
            "-map",
            "2:s",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "28",
            "-c:a",
            "aac",
            "-c:s",
            "srt",
            "-metadata:s:a:0",
            "language=rus",
            "-metadata:s:a:1",
            "language=ita",
            "-metadata:s:a:2",
            "language=eng",
            "-metadata:s:s:0",
            "language=rus",
            "-metadata:s:s:1",
            "language=ita",
            "-metadata:s:s:2",
            "language=eng",
        ])
        .arg(&source);
    test_command(fixture, "synthetic GUI media generation")?;
    Ok(vec![source, subtitle, styled])
}
fn test_assert(condition: bool, label: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(format!("Media tools self-test failed: {label}."))
    }
}
fn test_command(command: Command, label: &str) -> Result<()> {
    capture(
        command,
        &AtomicBool::new(false),
        Duration::from_secs(60),
        1024 * 1024,
    )
    .map(|_| ())
    .map_err(|_| format!("Media tools self-test failed during {label}."))
}
fn test_merge_and_subtitle_preservation(
    merge: &JobSpec,
    trim: &JobSpec,
    tracks: &JobSpec,
    config: &EncodeConfig,
) -> Result<()> {
    let root = merge.output.parent().ok_or("Missing test root")?;
    let run = |job: &JobSpec| -> Result<MediaInfo> {
        let events = test_queue(vec![job.clone()])?;
        for e in events {
            if let MediaEvent::JobFailed { message, .. } = e {
                return Err(format!("Generated {}: {message}", job.output.display()));
            }
        }
        probe(&job.output)
    };
    let mut copies = Vec::new();
    for n in 0..3 {
        let clip = root.join(format!("merge-flags-{n}.mkv"));
        let file = root.join(format!("attachment-{n}.txt"));
        fs::write(&file, format!("Distinct content {n}")).map_err(|e| e.to_string())?;
        let mut cmd = command("ffmpeg");
        cmd.args(["-v", "error", "-nostdin", "-n", "-i"])
            .arg(&merge.inputs[0])
            .args([
                "-map",
                "0",
                "-c",
                "copy",
                "-disposition:a:0",
                "-default",
                "-disposition:a:1",
                "+default",
                "-disposition:s:0",
                "-default",
                "-disposition:s:1",
                "+default",
                "-attach",
            ])
            .arg(&file)
            .args(["-metadata:s:t:0", "mimetype=text/plain"]);
        if n == 2 {
            cmd.args(["-metadata:s:a:1", "language=spa"]);
        }
        cmd.arg(&clip);
        test_command(cmd, "merge flags fixture")?;
        copies.push(clip);
    }
    for encoded in [false, true] {
        let mut job = merge.clone();
        job.inputs = copies[..2].to_vec();
        job.operation = Operation::Merge {
            encode: encoded.then(|| config.clone()),
        };
        job.output = root.join(format!("union-{encoded}.mkv"));
        let merged = run(&job)?;
        for kind in ["audio", "subtitle"] {
            test_assert(
                merged
                    .tracks
                    .iter()
                    .filter(|t| t.kind == kind)
                    .map(|t| t.default)
                    .eq([false, true, false]),
                "merge keeps second default",
            )?;
        }
        test_assert(
            merged
                .tracks
                .iter()
                .filter(|t| t.kind == "attachment")
                .count()
                == 2,
            "both distinct attachments retained",
        )?;
        job.inputs[1] = copies[2].clone();
        job.output = root.join(format!("wrong-language-{encoded}.mkv"));
        test_assert(test_queue(vec![job.clone()])?.iter().any(|event|matches!(event,MediaEvent::JobFailed{message,..} if message.contains("different language"))) && !job.output.exists(),"language mismatch blocked")?;
    }
    let mp4 = root.join("timed-text.mp4");
    let mut cmd = command("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-n", "-i"])
        .arg(&merge.inputs[0])
        .args([
            "-map",
            "0:v",
            "-map",
            "0:a:0",
            "-map",
            "0:s:0",
            "-c",
            "copy",
            "-c:s",
            "mov_text",
            "-timecode",
            "00:00:00:00",
        ])
        .arg(&mp4);
    test_command(cmd, "timed text fixture")?;
    let mut job = tracks.clone();
    job.inputs = vec![mp4];
    job.approved_inputs.clear();
    if let Operation::Tracks { streams, .. } = &mut job.operation {
        *streams = vec![0, 1, 2];
    }
    job.output = root.join("text-copy.mkv");
    test_assert(run(&job)?.tracks[2].codec == "subrip", "mov_text to MKV")?;
    job.operation = trim.operation.clone();
    job.output = root.join("text-trim.mp4");
    test_assert(
        run(&job)?.tracks[2].codec == "mov_text",
        "retimed MP4 captions",
    )?;
    Ok(())
}

fn test_queue(jobs: Vec<JobSpec>) -> Result<Vec<MediaEvent>> {
    let mut controller = Controller::default();
    controller.start(jobs)?;
    let start = Instant::now();
    let mut events = Vec::new();
    while controller.is_busy() {
        events.extend(controller.poll());
        if start.elapsed() > Duration::from_secs(90) {
            controller.stop();
            return Err("The generated-media self-test timed out.".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    events.extend(controller.poll());
    Ok(events)
}
fn test_pause_and_stop(source: &Path, work: &WorkArea) -> Result<()> {
    let control = Arc::new(Control::default());
    let other = control.clone();
    let (tx, rx) = mpsc::channel();
    let mut cmd = ffmpeg(work)?;
    cmd.arg("-re")
        .arg("-i")
        .arg(source)
        .args(["-map", "0:v:0", "-an", "-f", "null", "-"]);
    let storage = work.root.clone();
    let worker = thread::spawn(move || {
        execute(
            cmd,
            CommandStage {
                storage: Some(storage),
                duration: 2.0,
                base: 0.0,
                weight: 1.0,
                index: 0,
                total: 1,
                sender: &tx,
                control: &other,
                stage: "Synthetic Playback",
            },
        )
    });
    let started = Instant::now();
    let mut progress_seen = false;
    while started.elapsed() < Duration::from_secs(5) {
        if rx.recv_timeout(Duration::from_millis(100)).is_ok() {
            progress_seen = true;
            break;
        }
    }
    if !progress_seen {
        control.stop.store(true, Ordering::Release);
        let _ = worker.join();
        return Err("Pause self-test could not start the generated process.".into());
    }
    control.pause.store(true, Ordering::Release);
    let wait = Instant::now();
    let mut paused = false;
    while wait.elapsed() < Duration::from_secs(3) {
        if let Ok(MediaEvent::Progress { stage, .. }) = rx.recv_timeout(Duration::from_millis(100))
            && stage == "Paused"
        {
            paused = true;
            break;
        }
    }
    control.pause.store(false, Ordering::Release);
    thread::sleep(Duration::from_millis(100));
    control.stop.store(true, Ordering::Release);
    let result = worker
        .join()
        .map_err(|_| "The pause self-test worker failed.")?;
    test_assert(
        paused && result.is_err(),
        "pause/resume and stop child process",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostic_capture_is_bounded_and_retains_the_latest_failure() {
        let mut bytes = vec![b'x'; DIAGNOSTIC_TAIL_LIMIT * 4];
        bytes.extend_from_slice(b"\nPermission denied\n");
        let tail = diagnostic_tail(std::io::Cursor::new(bytes));
        assert_eq!(tail.len(), DIAGNOSTIC_TAIL_LIMIT);
        assert!(tail.ends_with(b"Permission denied\n"));
        let message = media_failure("Encoding", Some(-22), &tail);
        assert!(message.contains("Access was denied"));
        assert!(message.contains("code -22"));
        assert!(message.contains(TECHNICAL_DETAILS));
        assert!(message.ends_with("Permission denied"));
    }
    #[test]
    fn recognised_media_errors_explain_timing_corruption_storage_and_missing_encoders() {
        for (diagnostic, expected) in [
            (
                "Non-monotonic DTS; previous: 100, current: 90",
                "timestamps go backwards",
            ),
            ("Invalid NAL unit size", "integrity check"),
            ("No space left on device", "Storage is full"),
            ("Unknown encoder 'generated'", "encoder is unavailable"),
        ] {
            let message = media_failure("Media preview", Some(1), diagnostic.as_bytes());
            assert!(message.contains(expected), "{message}");
            assert!(message.contains(diagnostic));
        }
        let message = media_failure("Encoding", None, &[0xf0, 0x9f, 0x92]);
        assert!(message.contains("Original media was retained"));
        assert!(!message.contains("code None"));
    }

    fn synthetic_queue_job(index: usize) -> JobSpec {
        JobSpec {
            inputs: vec![PathBuf::from(format!(
                "F:/generated-queue/source-{index}.mkv"
            ))],
            approved_inputs: Vec::new(),
            output: PathBuf::from(format!("F:/generated-queue/output-{index}.flac")),
            work_root: PathBuf::from("F:/generated-queue/work"),
            reserve_bytes: 0,
            sidecars: Vec::new(),
            operation: Operation::ExtractAudio {
                stream_index: 0,
                format: AudioFormat::Flac,
                bitrate_kbps: 192,
            },
        }
    }

    #[test]
    fn queue_spawn_failure_does_not_publish_busy_or_pending_state() {
        let mut controller = Controller::default();
        let result = controller.start_with_spawn(vec![synthetic_queue_job(0)], |work| {
            drop(work);
            Err(std::io::Error::other("injected thread spawn failure"))
        });
        assert!(result.unwrap_err().contains("could not be started"));
        assert!(!controller.is_busy());
        assert!(controller.receiver.is_none());
        assert!(controller.poll().is_empty());
    }

    #[test]
    fn queue_panic_preserves_completed_count_and_fails_only_the_active_job() {
        let (sender, receiver) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(true));
        let mut visited = Vec::new();
        run_media_queue(
            (0..3).map(synthetic_queue_job).collect(),
            sender,
            Arc::new(Control::default()),
            busy.clone(),
            |_, index, _, _, _, _| {
                visited.push(index);
                if index == 1 {
                    panic!("injected processing panic");
                }
                Ok(123)
            },
        );
        assert_eq!(visited, [0, 1]);
        assert!(!busy.load(Ordering::Acquire));
        let events: Vec<_> = receiver.try_iter().collect();
        assert!(events.iter().any(|event| matches!(
            event,
            MediaEvent::JobComplete {
                index: 0,
                bytes: 123,
                ..
            }
        )));
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    MediaEvent::JobFailed { index, .. } => Some(*index),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [1]
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, MediaEvent::QueueFailed { .. }))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            MediaEvent::Finished {
                completed: 1,
                failed: 1,
                stopped: true
            }
        )));
    }

    #[test]
    fn queue_disconnect_fails_the_observed_active_row_and_preserves_prior_results() {
        let (sender, receiver) = mpsc::channel();
        let mut controller = Controller::default();
        controller.receiver = Some(receiver);
        controller.pending_events = true;
        controller.busy.store(true, Ordering::Release);
        sender
            .send(MediaEvent::JobComplete {
                index: 0,
                output: PathBuf::new(),
                bytes: 123,
            })
            .unwrap();
        sender
            .send(MediaEvent::JobFailed {
                index: 1,
                message: "Previous failure".into(),
            })
            .unwrap();
        assert_eq!(controller.poll().len(), 2);
        sender
            .send(MediaEvent::JobStarted { index: 2, total: 4 })
            .unwrap();
        drop(sender);
        let events = controller.poll();
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    MediaEvent::JobFailed { index, .. } => Some(*index),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [2]
        );
        let failed = events
            .iter()
            .position(|event| matches!(event, MediaEvent::JobFailed { .. }))
            .unwrap();
        let queue_failed = events
            .iter()
            .position(|event| matches!(event, MediaEvent::QueueFailed { .. }))
            .unwrap();
        assert!(failed < queue_failed);
        assert!(events.iter().any(|event| matches!(
            event,
            MediaEvent::Finished {
                completed: 1,
                failed: 2,
                stopped: true
            }
        )));
        assert!(!controller.is_busy());
        assert!(controller.poll().is_empty());
    }

    #[test]
    fn queue_disconnect_between_jobs_reports_a_queue_error_without_failing_a_completed_row() {
        let (sender, receiver) = mpsc::channel();
        let mut controller = Controller::default();
        controller.receiver = Some(receiver);
        controller.pending_events = true;
        controller.busy.store(true, Ordering::Release);
        sender
            .send(MediaEvent::JobComplete {
                index: 0,
                output: PathBuf::new(),
                bytes: 123,
            })
            .unwrap();
        assert_eq!(controller.poll().len(), 1);
        drop(sender);
        let events = controller.poll();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, MediaEvent::QueueFailed { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, MediaEvent::JobFailed { .. }))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            MediaEvent::Finished {
                completed: 1,
                failed: 0,
                stopped: true
            }
        )));
        assert!(!controller.is_busy());
    }

    #[test]
    fn completed_queue_events_block_new_admission_until_the_final_results_are_polled() {
        let (sender, receiver) = mpsc::channel();
        let mut controller = Controller::default();
        controller.receiver = Some(receiver);
        controller.pending_events = true;
        sender
            .send(MediaEvent::JobComplete {
                index: 0,
                output: PathBuf::from("generated-verified-output.mkv"),
                bytes: 123,
            })
            .unwrap();
        sender
            .send(MediaEvent::Finished {
                completed: 1,
                failed: 0,
                stopped: false,
            })
            .unwrap();
        drop(sender);
        // The worker has released its atomic busy flag, but the UI still owns
        // an unacknowledged mapping from these events to the previous rows.
        assert!(controller.is_busy());
        assert!(
            controller
                .start(Vec::new())
                .unwrap_err()
                .contains("already running")
        );
        let events = controller.poll();
        assert!(events.iter().any(|event| matches!(
            event,
            MediaEvent::JobComplete {
                index: 0,
                bytes: 123,
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            MediaEvent::Finished {
                completed: 1,
                failed: 0,
                stopped: false
            }
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, MediaEvent::QueueFailed { .. }))
        );
        assert!(!controller.is_busy());
        assert!(
            controller
                .start(Vec::new())
                .unwrap_err()
                .contains("at least one")
        );
    }

    #[test]
    fn polling_a_still_running_queue_does_not_release_its_event_admission_latch() {
        let (sender, receiver) = mpsc::channel();
        let mut controller = Controller::default();
        controller.receiver = Some(receiver);
        controller.pending_events = true;
        controller.busy.store(true, Ordering::Release);
        sender
            .send(MediaEvent::JobStarted { index: 0, total: 1 })
            .unwrap();
        assert_eq!(controller.poll().len(), 1);
        assert!(controller.pending_events && controller.is_busy());
        sender
            .send(MediaEvent::Finished {
                completed: 0,
                failed: 0,
                stopped: true,
            })
            .unwrap();
        controller.busy.store(false, Ordering::Release);
        assert!(controller.is_busy());
        assert_eq!(controller.poll().len(), 1);
        assert!(!controller.is_busy());
    }

    #[test]
    fn cancelled_fast_merge_compatibility_does_not_launch_a_probe() {
        let cancel = AtomicBool::new(true);
        let error =
            copy_signature(Path::new("generated-unopened-merge-input.mkv"), &cancel).unwrap_err();
        assert!(error.contains("stopped"));
    }

    #[cfg(windows)]
    struct PublicationFixture(PathBuf);
    #[cfg(windows)]
    impl PublicationFixture {
        fn new() -> Self {
            let parent = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("generated-media-publication-tests");
            fs::create_dir_all(&parent).unwrap();
            let root = parent.join(stamp());
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    #[cfg(windows)]
    impl Drop for PublicationFixture {
        fn drop(&mut self) {
            let expected = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("generated-media-publication-tests");
            if let (Ok(root), Ok(parent)) = (self.0.canonicalize(), expected.canonicalize())
                && root.starts_with(&parent)
                && root != parent
            {
                let _ = fs::remove_dir_all(root);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn destination_temporary_collisions_preserve_existing_files_directories_and_links() {
        let fixture = PublicationFixture::new();
        let file = fixture.0.join("existing.partial");
        let link = fixture.0.join("linked.partial");
        let directory = fixture.0.join("directory.partial");
        fs::write(&file, b"unrelated generated sentinel").unwrap();
        fs::hard_link(&file, &link).unwrap();
        fs::create_dir(&directory).unwrap();
        for path in [&file, &link, &directory] {
            assert!(PartialOutput::create(path).is_err());
        }
        assert_eq!(fs::read(file).unwrap(), b"unrelated generated sentinel");
        assert_eq!(fs::read(link).unwrap(), b"unrelated generated sentinel");
        assert!(directory.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn partial_cleanup_deletes_only_its_held_created_object_after_a_path_replacement() {
        let fixture = PublicationFixture::new();
        let path = fixture.0.join("created.partial");
        let renamed = fixture.0.join("renamed.partial");
        let mut partial = PartialOutput::create(&path).unwrap();
        partial.file.write_all(b"owned partial copy").unwrap();
        fs::rename(&path, &renamed).unwrap();
        fs::write(&path, b"unrelated replacement").unwrap();
        drop(partial);
        assert_eq!(fs::read(path).unwrap(), b"unrelated replacement");
        assert!(!renamed.exists());
    }

    #[cfg(windows)]
    #[test]
    fn publication_uses_the_verified_held_object_and_preserves_a_temporary_path_replacement() {
        let fixture = PublicationFixture::new();
        let path = fixture.0.join("created.partial");
        let renamed = fixture.0.join("renamed.partial");
        let output = fixture.0.join("verified-output.mkv");
        let mut partial = PartialOutput::create(&path).unwrap();
        partial.file.write_all(b"verified owned copy").unwrap();
        partial.file.sync_all().unwrap();
        fs::rename(&path, &renamed).unwrap();
        fs::write(&path, b"unrelated replacement").unwrap();
        let published = partial.publish(&output).unwrap();
        assert_eq!(published.identity.bytes, 19);
        drop(partial);
        assert_eq!(fs::read(output).unwrap(), b"verified owned copy");
        assert_eq!(fs::read(path).unwrap(), b"unrelated replacement");
        assert!(!renamed.exists());
    }

    #[cfg(windows)]
    #[test]
    fn held_object_publication_refuses_an_existing_destination_without_changing_it() {
        let fixture = PublicationFixture::new();
        let path = fixture.0.join("created.partial");
        let output = fixture.0.join("existing-output.mkv");
        fs::write(&output, b"existing completed result").unwrap();
        let mut partial = PartialOutput::create(&path).unwrap();
        partial.file.write_all(b"new owned copy").unwrap();
        assert!(partial.publish(&output).is_err());
        drop(partial);
        assert!(!path.exists());
        assert_eq!(fs::read(output).unwrap(), b"existing completed result");
    }

    const NESTED_FIXTURE_TEST: &str = "media_engine::tests::nested_process_fixture";
    fn nested_fixture_command() -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--ignored", "--exact", NESTED_FIXTURE_TEST, "--nocapture"])
            .env("VIDEO_COMPRESSION_NESTED_PROCESS_TEST", "parent");
        cmd
    }
    #[test]
    #[ignore = "Only invoked by the isolated nested-process regression checks"]
    #[allow(
        clippy::zombie_processes,
        reason = "the private job owns the descendant after the launcher exits"
    )]
    fn nested_process_fixture() {
        match std::env::var("VIDEO_COMPRESSION_NESTED_PROCESS_TEST").as_deref() {
            Ok("parent") => {
                // Child deliberately inherits the monitored pipes and private
                // process job after this short-lived launcher returns.
                let mut child = Command::new(std::env::current_exe().unwrap());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    child.creation_flags(0x08000000);
                }
                let _child = child
                    .args(["--ignored", "--exact", NESTED_FIXTURE_TEST, "--nocapture"])
                    .env("VIDEO_COMPRESSION_NESTED_PROCESS_TEST", "child")
                    .stdin(Stdio::null())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap();
            }
            Ok("child") => {
                thread::sleep(Duration::from_millis(300));
                if let Some(path) = std::env::var_os("VIDEO_COMPRESSION_TEST_HEARTBEAT") {
                    // Record actual work independently of the controller's UI events.
                    // The bounded loop also lets a failed test release its pipes.
                    for tick in 1..=200 {
                        fs::OpenOptions::new()
                            .append(true)
                            .create(true)
                            .open(&path)
                            .unwrap()
                            .write_all(b".")
                            .unwrap();
                        println!("out_time_us={}", tick * 50_000);
                        std::io::stdout().flush().unwrap();
                        thread::sleep(Duration::from_millis(50));
                    }
                } else {
                    println!("out_time_us=100000");
                    std::io::stdout().flush().unwrap();
                    thread::sleep(Duration::from_secs(5));
                }
            }
            _ => {}
        }
    }
    #[test]
    fn capture_timeout_stays_active_after_a_launcher_exits() {
        let started = Instant::now();
        let result = capture(
            nested_fixture_command(),
            &AtomicBool::new(false),
            Duration::from_millis(700),
            4096,
        );
        assert!(result.is_err_and(|error| error.contains("timed out")));
        assert!(started.elapsed() < Duration::from_secs(4));
    }
    #[test]
    fn capture_cancellation_stays_active_after_a_launcher_exits() {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let signal = thread::spawn(move || {
            thread::sleep(Duration::from_millis(700));
            worker_cancel.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = capture(
            nested_fixture_command(),
            &cancel,
            Duration::from_secs(10),
            4096,
        );
        signal.join().unwrap();
        assert!(result.is_err_and(|error| error.contains("stopped")));
        assert!(started.elapsed() < Duration::from_secs(4));
    }
    fn wait_for_worker_progress(
        receiver: &Receiver<MediaEvent>,
        timeout: Duration,
        accept: impl Fn(&str, f32) -> bool,
    ) -> Option<f32> {
        let deadline = Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if let MediaEvent::Progress {
                stage, fraction, ..
            } = receiver.recv_timeout(left).ok()?
                && accept(&stage, fraction)
            {
                return Some(fraction);
            }
        }
        None
    }

    #[test]
    fn execute_pause_and_stop_stay_active_after_a_launcher_exits() {
        let fixture = InputStampFixture::new();
        let heartbeat = fixture.0.join("worker-ticks");
        let ticks = || fs::metadata(&heartbeat).map_or(0, |meta| meta.len());
        let mut cmd = nested_fixture_command();
        cmd.env("VIDEO_COMPRESSION_TEST_HEARTBEAT", &heartbeat);
        let control = Arc::new(Control::default());
        let worker_control = control.clone();
        let (sender, receiver) = mpsc::channel();
        const STAGE: &str = "Generated Nested Process";
        let worker = thread::spawn(move || {
            execute(
                cmd,
                CommandStage {
                    storage: None,
                    duration: 10.0,
                    base: 0.0,
                    weight: 1.0,
                    index: 0,
                    total: 1,
                    sender: &sender,
                    control: &worker_control,
                    stage: STAGE,
                },
            )
        });

        // Launching two executables under load is independent of pause latency.
        // A zero heartbeat or a final completion event is not evidence of active work.
        let ready = wait_for_worker_progress(&receiver, Duration::from_secs(10), |stage, f| {
            stage == STAGE && f > 0.0 && f < 1.0
        });
        let pause = || {
            control.pause.store(true, Ordering::Release);
            wait_for_worker_progress(&receiver, Duration::from_secs(1), |stage, _| {
                stage == "Paused"
            })
        };
        let paused = ready.and_then(|_| pause());
        let frozen = ticks();
        if paused.is_some() {
            thread::sleep(Duration::from_millis(250));
        }
        let still = ticks();
        let resumed = paused.and_then(|at| {
            control.pause.store(false, Ordering::Release);
            wait_for_worker_progress(&receiver, Duration::from_secs(2), |stage, f| {
                stage == STAGE && f > at && f < 1.0 && ticks() > still
            })
        });
        let paused_again = resumed.and_then(|_| pause());
        // Always stop and join before asserting, including on a missed event.
        let stopped_at = Instant::now();
        control.stop.store(true, Ordering::Release);
        let result = worker.join().unwrap();
        assert!(
            ready.is_some(),
            "No live descendant progress during startup: {result:?}"
        );
        assert!(
            paused.is_some(),
            "No pause acknowledgement within 1s: {result:?}"
        );
        assert!(frozen > 0, "The media worker did not start");
        assert_eq!(frozen, still, "Media work continued while paused");
        assert!(
            resumed.is_some(),
            "The paused worker did not resume: {result:?}"
        );
        assert!(
            paused_again.is_some(),
            "Second pause was not acknowledged: {result:?}"
        );
        assert!(result.is_err_and(|error| error.contains("Stopped")));
        assert!(stopped_at.elapsed() < Duration::from_secs(2));
    }
    #[test]
    fn cut_pairs_preserve_order_and_reject_overlap() {
        let kept = kept_ranges(
            &[
                CutRange {
                    start: 3.0,
                    end: 4.0,
                },
                CutRange {
                    start: 1.0,
                    end: 2.0,
                },
            ],
            5.0,
        )
        .unwrap();
        assert_eq!(
            kept,
            vec![
                CutRange {
                    start: 0.0,
                    end: 1.0
                },
                CutRange {
                    start: 2.0,
                    end: 3.0
                },
                CutRange {
                    start: 4.0,
                    end: 5.0
                }
            ]
        );
        assert!(
            kept_ranges(
                &[CutRange {
                    start: 0.0,
                    end: 5.0
                }],
                5.0
            )
            .is_err()
        );
        assert!(
            kept_ranges(
                &[CutRange {
                    start: f64::NAN,
                    end: 1.0
                }],
                5.0
            )
            .is_err()
        );
    }
    #[test]
    fn ratio_never_returns_non_finite() {
        assert_eq!(ratio("0/0"), 0.0);
        assert_eq!(ratio("24000/1001"), 24000.0 / 1001.0);
    }
    #[test]
    fn encoded_merge_requires_a_known_square_pixel_aspect_ratio() {
        for ratio in ["1:1", "2:2", "1000:1000"] {
            assert!(
                validate_encoded_merge_aspect(&serde_json::json!({"sample_aspect_ratio":ratio}))
                    .is_ok()
            );
        }
        for ratio in [
            "4:3", "3:4", "0:1", "1:0", "0:0", "N/A", "1/1", "", "1:1:1", "-1:-1",
        ] {
            assert!(
                validate_encoded_merge_aspect(&serde_json::json!({"sample_aspect_ratio":ratio}))
                    .is_err(),
                "{ratio}"
            );
        }
        assert!(validate_encoded_merge_aspect(&serde_json::json!({})).is_err());
    }
    #[test]
    fn encoded_merge_inventory_preflight_requires_no_file_access() {
        let mut source = MediaInfo {
            path: PathBuf::from("not-an-existing-media-file"),
            duration: 1.0,
            width: 160,
            height: 90,
            fps: 24.0,
            tracks: Vec::new(),
            video_streams: vec![serde_json::json!({"sample_aspect_ratio":"1:1"})],
        };
        assert!(validate_encoded_merge_source(&source).is_ok());
        source.video_streams[0]["sample_aspect_ratio"] = serde_json::json!("4:3");
        assert!(validate_encoded_merge_source(&source).is_err());
        source.video_streams.clear();
        assert!(validate_encoded_merge_source(&source).is_err());
    }
    #[test]
    fn default_track_changes_preserve_all_other_dispositions() {
        let mut cmd = Command::new("unused-generated-command");
        set_defaults(
            &mut cmd,
            &[
                ("video".into(), false),
                ("audio".into(), true),
                ("audio".into(), false),
                ("subtitle".into(), true),
                ("subtitle".into(), false),
            ],
        );
        let args = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "-disposition:a:0",
                "+default",
                "-disposition:a:1",
                "-default",
                "-disposition:s:0",
                "+default",
                "-disposition:s:1",
                "-default"
            ]
        );
    }
    #[test]
    fn rebuilt_subtitle_flags_preserve_all_source_flags_and_selected_defaults() {
        let data = serde_json::json!({"streams":[
            {"index":0,"codec_type":"video","disposition":{"default":1}},
            {"index":2,"codec_type":"subtitle","disposition":{"default":0,"original":1,"hearing_impaired":1,"forced":0}},
            {"index":5,"codec_type":"subtitle","disposition":{"default":1,"forced":1,"visual_impaired":1,"comment":1}}
        ]});
        let source = subtitle_flags_from_probe(&data).unwrap();
        let expected = selected_subtitle_defaults(source.values().cloned());
        assert_eq!(
            expected[0],
            BTreeSet::from([
                "default".into(),
                "original".into(),
                "hearing_impaired".into()
            ])
        );
        assert_eq!(
            expected[1],
            BTreeSet::from(["forced".into(), "visual_impaired".into(), "comment".into()])
        );
        let mut cmd = Command::new("unused-generated-command");
        set_trim_defaults(
            &mut cmd,
            &[
                ("video".into(), false),
                ("audio".into(), false),
                ("subtitle".into(), false),
                ("subtitle".into(), true),
            ],
            &expected,
        );
        let args = cmd
            .get_args()
            .map(|value| value.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "-disposition:a:0",
                "+default",
                "-disposition:s:0",
                "default+hearing_impaired+original",
                "-disposition:s:1",
                "comment+forced+visual_impaired"
            ]
        );
    }
    #[test]
    fn trim_publication_gate_rejects_lost_or_changed_subtitle_flags() {
        let expected = vec![
            BTreeSet::from(["default".into(), "hearing_impaired".into()]),
            BTreeSet::from(["forced".into()]),
        ];
        let mut actual = BTreeMap::from([(3, expected[0].clone()), (4, expected[1].clone())]);
        assert!(validate_trim_subtitle_flags(&expected, &actual).is_ok());
        actual.get_mut(&4).unwrap().clear();
        assert!(validate_trim_subtitle_flags(&expected, &actual).is_err());
        actual.insert(4, expected[1].clone());
        actual.get_mut(&3).unwrap().remove("hearing_impaired");
        assert!(validate_trim_subtitle_flags(&expected, &actual).is_err());
        actual.remove(&4);
        assert!(validate_trim_subtitle_flags(&expected, &actual).is_err());
    }
    #[test]
    fn disposition_snapshot_rejects_invalid_or_expression_like_flags() {
        for flags in [
            serde_json::json!({"forced+default":1}),
            serde_json::json!({"forced":-1}),
            serde_json::json!({"forced":"1"}),
        ] {
            assert!(subtitle_flags_from_probe(&serde_json::json!({"streams":[{"index":0,"codec_type":"subtitle","disposition":flags}]})).is_err());
        }
    }
    #[test]
    fn local_media_commands_restrict_nested_protocols() {
        for tool in ["ffmpeg", "ffprobe"] {
            assert_eq!(
                command(tool)
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
                ["-protocol_whitelist", "file,pipe"]
            );
        }
    }
    #[test]
    fn discovery_accepts_the_compression_formats_and_omits_partial_downloads() {
        let fixture = InputStampFixture::new();
        let mut expected = Vec::new();
        for extension in crate::backend::VIDEO_INPUT_EXTENSIONS {
            let path = fixture
                .0
                .join(format!("example.{}", extension.to_ascii_uppercase()));
            fs::write(&path, b"synthetic filename fixture").unwrap();
            assert_eq!(discover(&path).unwrap(), std::slice::from_ref(&path));
            expected.push(path);
        }
        for name in ["photo.jpg", "audio.flac", "draft.asf.part"] {
            let path = fixture.0.join(name);
            fs::write(&path, b"synthetic exclusion fixture").unwrap();
            assert!(discover(&path).is_err());
        }
        let mut found = discover(&fixture.0).unwrap();
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
    }
    #[test]
    fn trims_preserve_timed_ass_events_and_allow_literal_backslashes_in_dialogue() {
        let fixture = InputStampFixture::new();
        let input = fixture.0.join("original.ass");
        let output = fixture.0.join("retimed.ass");
        let crossing = [
            CutRange {
                start: 0.0,
                end: 2.0,
            },
            CutRange {
                start: 3.0,
                end: 7.0,
            },
        ];
        let kept_whole = [CutRange {
            start: 0.5,
            end: 6.0,
        }];
        // A nonstandard field order ensures the Effect field is found by name.
        let write = |effect: &str, text: &str| {
            fs::write(&input, format!(
            "[Events]\nFormat: Start, End, Effect, Style, Text\nDialogue: 0:00:01.00,0:00:05.00,{effect},Default,{text}\n"
        )).unwrap()
        };
        for (effect, text) in [
            ("Banner;20;0;0", "Titles"),
            ("Scroll up;0;400;20", "Titles"),
            ("", r"{\kf25}Singing"),
        ] {
            write(effect, text);
            assert!(
                retime_subtitle(&input, &output, &crossing, true)
                    .unwrap_err()
                    .contains("cut crosses")
            );
            assert!(!output.exists());
            assert_eq!(
                retime_subtitle(&input, &output, &kept_whole, true).unwrap(),
                1
            );
            let retimed = fs::read_to_string(&output).unwrap();
            assert!(retimed.contains(&format!("0:00:00.50,0:00:04.50,{effect},Default,{text}")));
            fs::remove_file(&output).unwrap();
        }
        let text = r"Look in C:\kitchen, then C:\movie";
        write("", text);
        assert_eq!(
            retime_subtitle(&input, &output, &crossing, true).unwrap(),
            2
        );
        assert_eq!(
            fs::read_to_string(&output).unwrap().matches(text).count(),
            2
        );
    }
    #[test]
    fn nvidia_encoding_uses_the_selected_preset_and_rejects_invalid_values() {
        for preset in ["p1", "p4", "p7"] {
            let config = EncodeConfig {
                encoder: "hevc_nvenc".into(),
                quality: 23,
                preset: preset.into(),
                max_height: None,
                max_frame_rate: None,
                advanced: Default::default(),
            };
            let mut cmd = Command::new("unused-generated-command");
            encode_args(&mut cmd, &config).unwrap();
            let args = cmd
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>();
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-preset:v:0" && pair[1] == preset)
            );
        }
        let config = EncodeConfig {
            encoder: "hevc_nvenc".into(),
            ..Default::default()
        };
        assert!(encode_args(&mut Command::new("unused-generated-command"), &config).is_err());
    }
    struct InputStampFixture(PathBuf);
    impl InputStampFixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "media-input-stamp-test-{}-{}",
                std::process::id(),
                stamp()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn source(&self) -> PathBuf {
            let path = self.0.join("synthetic-input.bin");
            fs::write(&path, b"generated fixture").unwrap();
            path
        }
    }
    impl Drop for InputStampFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn unchanged_sources_pass_before_publication() {
        let fixture = InputStampFixture::new();
        let source = fixture.source();
        let stamps = capture_input_stamps(std::slice::from_ref(&source)).unwrap();
        assert!(recheck_input_stamps(&stamps).is_ok());
        assert_eq!(fs::read(source).unwrap(), b"generated fixture");
    }
    fn approved_generated_job(fixture: &InputStampFixture) -> JobSpec {
        let source = fixture.source();
        let approval = approve_input(&source, &AtomicBool::new(false), |_, _| {}).unwrap();
        JobSpec {
            inputs: vec![source],
            approved_inputs: vec![approval],
            output: fixture.0.join("generated-output.flac"),
            work_root: fixture.0.join("work"),
            reserve_bytes: 0,
            sidecars: Vec::new(),
            operation: Operation::ExtractAudio {
                stream_index: 0,
                format: AudioFormat::Flac,
                bitrate_kbps: 192,
            },
        }
    }
    #[test]
    fn full_content_approval_rejects_same_file_same_size_and_restored_modification_time_at_dispatch()
     {
        let fixture = InputStampFixture::new();
        let job = approved_generated_job(&fixture);
        let source = job.inputs[0].clone();
        let expected = job.approved_inputs[0].clone();
        fs::write(&source, b"corrupted fixture").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&source).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(expected.modified))
            .unwrap();
        drop(file);
        assert!(
            recheck_input_stamps(std::slice::from_ref(&expected)).is_ok(),
            "The generated mutation deliberately preserves all metadata and file identity."
        );
        let mut controller = Controller::default();
        controller.start(vec![job.clone()]).unwrap();
        let mut events = Vec::new();
        let started = Instant::now();
        while controller.is_busy() && started.elapsed() < Duration::from_secs(5) {
            events.extend(controller.poll());
            thread::sleep(Duration::from_millis(5));
        }
        events.extend(controller.poll());
        assert!(!controller.is_busy());
        assert!(events.iter().any(|event|matches!(event,MediaEvent::JobFailed{message,..} if message.contains("complete source contents changed"))));
        assert!(!job.output.exists());
        assert_eq!(fs::read(source).unwrap(), b"corrupted fixture");
    }
    #[cfg(windows)]
    #[test]
    fn full_hash_cache_is_reused_only_under_live_read_protection_and_invalidated_after_release() {
        let fixture = InputStampFixture::new();
        let first = approved_generated_job(&fixture);
        let mut second = first.clone();
        second.output = fixture.0.join("second-output.flac");
        let mut cache = VerifiedInputs::new(&[first.clone(), second.clone()]);
        let control = Control::default();
        let mut first_progress = Vec::new();
        cache
            .acquire(&first, &control, |check, _| first_progress.push(check))
            .unwrap();
        assert!(
            first_progress
                .iter()
                .any(|check| !check.reused && check.completed_bytes == check.total_bytes)
        );
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(&first.inputs[0])
                .is_err()
        );
        let dependencies = job_read_dependencies(&first);
        cache.release(&dependencies);
        assert!(!cache.protected.is_empty());
        let mut second_progress = Vec::new();
        cache
            .acquire(&second, &control, |check, _| second_progress.push(check))
            .unwrap();
        assert!(second_progress.iter().all(|check| check.reused));
        assert!(!second_progress.is_empty());
        cache.release(&dependencies);
        assert!(cache.protected.is_empty());
        fs::write(&first.inputs[0], b"corrupted fixture").unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&first.inputs[0])
            .unwrap();
        file.set_times(fs::FileTimes::new().set_modified(first.approved_inputs[0].modified))
            .unwrap();
        drop(file);
        let mut fresh = VerifiedInputs::new(std::slice::from_ref(&first));
        assert!(
            fresh
                .acquire(&first, &control, |_, _| {})
                .unwrap_err()
                .contains("complete source contents changed")
        );
    }
    #[test]
    fn source_hash_approval_reports_streamed_bytes_and_cancellation_releases_protection() {
        let fixture = InputStampFixture::new();
        let source = fixture.0.join("generated-large.bin");
        fs::write(&source, vec![7u8; 3 * 1024 * 1024]).unwrap();
        let cancel = AtomicBool::new(false);
        let mut points = Vec::new();
        let approval = approve_input(&source, &cancel, |done, total| {
            points.push((done, total));
            if done >= 1024 * 1024 {
                cancel.store(true, Ordering::Release);
            }
        });
        assert!(approval.is_err());
        assert_eq!(points[0], (0, 3 * 1024 * 1024));
        assert!(points.last().unwrap().0 < 3 * 1024 * 1024);
        assert!(points.windows(2).all(|values| values[0].0 <= values[1].0));
        assert!(fs::OpenOptions::new().write(true).open(&source).is_ok());
        assert_eq!(fs::metadata(&source).unwrap().len(), 3 * 1024 * 1024);
        cancel.store(false, Ordering::Release);
        let mut completed = 0;
        let approved = approve_input(&source, &cancel, |done, _| completed = done).unwrap();
        assert_eq!(completed, 3 * 1024 * 1024);
        assert!(approved.sha256.as_deref().is_some_and(valid_sha256));
    }
    #[test]
    fn actual_queued_jobs_require_full_approval_but_trusted_internal_jobs_remain_explicit() {
        let fixture = InputStampFixture::new();
        let mut job = approved_generated_job(&fixture);
        assert!(has_complete_approval(&job));
        job.approved_inputs[0].sha256 = None;
        assert!(validate_job(&job).is_err());
        assert!(!has_complete_approval(&job));
        job.approved_inputs.clear();
        assert!(validate_job(&job).is_ok());
        assert!(!has_complete_approval(&job));
    }
    #[test]
    fn queue_approvals_cover_sidecars_embedded_and_burned_subtitles_and_reject_same_metadata_changes()
     {
        for changed_asset in 0..3 {
            let fixture = InputStampFixture::new();
            let mut job = approved_generated_job(&fixture);
            let assets = [
                fixture.0.join("sidecar.ass"),
                fixture.0.join("embedded.ass"),
                fixture.0.join("burned.ass"),
            ];
            for asset in &assets {
                fs::write(asset, b"approved caption").unwrap();
            }
            job.sidecars.push(SidecarOutput {
                source: assets[0].clone(),
                output: fixture.0.join("output-caption.ass"),
            });
            job.operation = Operation::Tracks {
                streams: vec![0],
                subtitles: vec![SubtitleInput {
                    path: assets[1].clone(),
                    language: "eng".into(),
                    title: "Generated Captions".into(),
                }],
                subtitle_order: Vec::new(),
                burn_subtitle: Some(assets[2].clone()),
                encode: Some(EncodeConfig::default()),
            };
            assert!(
                !has_complete_approval(&job),
                "Main-media approval alone cannot approve staged assets."
            );
            let mut jobs = approve_jobs(vec![job], &AtomicBool::new(false), |_, _, _| {}).unwrap();
            let job = jobs.remove(0);
            assert_eq!(job.approved_inputs.len(), 4);
            assert!(has_complete_approval(&job));
            let mut incomplete = job.clone();
            incomplete.approved_inputs.pop();
            assert!(!has_complete_approval(&incomplete));
            assert!(validate_job(&incomplete).is_err());
            let expected = job
                .approved_inputs
                .iter()
                .find(|stamp| stamp.path == assets[changed_asset])
                .unwrap();
            fs::write(&assets[changed_asset], b"modified caption").unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&assets[changed_asset])
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(expected.modified))
                .unwrap();
            assert!(
                recheck_input_stamps(&job.approved_inputs).is_ok(),
                "Mutation preserves file identity, size and modification time."
            );
            let mut verified = VerifiedInputs::new(std::slice::from_ref(&job));
            let error = verified
                .acquire(&job, &Control::default(), |_, _| {})
                .unwrap_err();
            assert!(
                error.contains("complete source contents changed"),
                "{error}"
            );
            assert!(!job.output.exists());
            assert!(!job.sidecars[0].output.exists());
        }
    }
    #[cfg(windows)]
    #[test]
    fn long_job_paths_launch_helpers_from_a_validated_short_local_directory() {
        use std::os::windows::ffi::OsStrExt;
        let fixture = InputStampFixture::new();
        let mut long = fixture.0.clone();
        while long.as_os_str().encode_wide().count() < 300 {
            long.push("generated long helper directory with spaces and punctuation, quote's");
        }
        fs::create_dir_all(&long).unwrap();
        let cwd = helper_current_dir(&long).unwrap();
        assert!(cwd.is_dir());
        assert!(cwd.as_os_str().encode_wide().count() < 260);
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--help")
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(fs::read_dir(long).unwrap().next().is_none());
    }
    #[test]
    fn source_approval_without_strong_file_identity_still_checks_size_and_modification_time() {
        let fixture = InputStampFixture::new();
        let source = fixture.source();
        let mut approved = input_stamp(&source).unwrap();
        approved.identity = None;
        assert!(recheck_input_stamps(std::slice::from_ref(&approved)).is_ok());
        let mut unavailable = approved.clone();
        unavailable.bytes += 1;
        assert!(!source_stamp_matches(&unavailable, &approved));
        unavailable = approved.clone();
        unavailable.modified += Duration::from_secs(1);
        assert!(!source_stamp_matches(&unavailable, &approved));
        fs::write(&source, b"generated changed source").unwrap();
        assert!(recheck_input_stamps(&[approved]).is_err());
    }
    #[cfg(windows)]
    #[test]
    fn replacing_an_approved_source_with_equal_size_and_modification_time_is_rejected() {
        let fixture = InputStampFixture::new();
        let source = fixture.source();
        let approved = input_stamp(&source).unwrap();
        assert!(
            approved.identity.is_some(),
            "The local generated fixture must expose a strong file identity."
        );
        let replacement = fixture.0.join("generated-replacement.bin");
        fs::write(&replacement, b"generated fixture").unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap();
        file.set_times(fs::FileTimes::new().set_modified(approved.modified))
            .unwrap();
        drop(file);
        fs::remove_file(&source).unwrap();
        fs::rename(&replacement, &source).unwrap();
        let actual = input_stamp(&source).unwrap();
        assert_eq!(actual.bytes, approved.bytes);
        assert_eq!(actual.modified, approved.modified);
        assert!(recheck_input_stamps(&[approved]).is_err());
        assert_eq!(fs::read(source).unwrap(), b"generated fixture");
    }
    #[test]
    fn cancelled_scan_does_not_discover_or_launch_a_probe() {
        let fixture = InputStampFixture::new();
        let source = fixture.source();
        let cancel = AtomicBool::new(true);
        assert!(
            discover_cancellable(&fixture.0, &cancel)
                .unwrap_err()
                .contains("stopped")
        );
        assert!(
            probe_cancellable(&source, &cancel)
                .unwrap_err()
                .contains("stopped")
        );
        cancel.store(false, Ordering::Release);
        assert!(
            discover_cancellable(&fixture.0, &cancel)
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn changed_source_size_or_modification_time_rejects_result() {
        let fixture = InputStampFixture::new();
        let source = fixture.source();
        let stamps = capture_input_stamps(std::slice::from_ref(&source)).unwrap();
        fs::write(&source, b"generated fixture changed").unwrap();
        assert!(recheck_input_stamps(&stamps).is_err());
        let stamps = capture_input_stamps(std::slice::from_ref(&source)).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&source).unwrap();
        file.set_times(
            fs::FileTimes::new().set_modified(stamps[0].modified + Duration::from_secs(2)),
        )
        .unwrap();
        assert!(recheck_input_stamps(&stamps).is_err());
        drop(file);
        fs::remove_file(&source).unwrap();
        assert!(recheck_input_stamps(&stamps).is_err());
    }
    #[test]
    fn changed_subtitle_dependencies_reject_the_processed_result() {
        let fixture = InputStampFixture::new();
        let source = fixture.source();
        let added = fixture.0.join("generated-added.ass");
        let sidecar = fixture.0.join("generated-alongside.ass");
        fs::write(&added, b"generated subtitle").unwrap();
        fs::write(&sidecar, b"generated alongside subtitle").unwrap();
        let job = JobSpec {
            approved_inputs: Vec::new(),
            inputs: vec![source],
            output: fixture.0.join("generated-output.mkv"),
            work_root: fixture.0.join("work"),
            reserve_bytes: 0,
            sidecars: vec![SidecarOutput {
                source: sidecar.clone(),
                output: fixture.0.join("generated-output.ass"),
            }],
            operation: Operation::Tracks {
                streams: vec![0],
                subtitles: vec![SubtitleInput {
                    path: added.clone(),
                    language: "und".into(),
                    title: String::new(),
                }],
                subtitle_order: Vec::new(),
                burn_subtitle: Some(added.clone()),
                encode: Some(EncodeConfig::default()),
            },
        };
        let dependencies = job_read_dependencies(&job);
        assert_eq!(dependencies.len(), 3);
        let stamps = capture_input_stamps(&dependencies).unwrap();
        assert!(recheck_input_stamps(&stamps).is_ok());
        fs::write(added, b"generated edited subtitle").unwrap();
        assert!(recheck_input_stamps(&stamps).is_err());
        let stamps = capture_input_stamps(&dependencies).unwrap();
        fs::write(sidecar, b"generated edited alongside subtitle").unwrap();
        assert!(recheck_input_stamps(&stamps).is_err());
    }
    #[test]
    #[cfg(windows)]
    fn source_change_after_publication_rolls_back_new_output_only() {
        let fixture = InputStampFixture::new();
        let source = fixture.source();
        let output = fixture.0.join("synthetic-output.bin");
        let stamps = capture_input_stamps(std::slice::from_ref(&source)).unwrap();
        assert!(recheck_input_stamps(&stamps).is_ok());
        {
            let temporary = fixture.0.join("generated-result.bin");
            fs::write(&temporary, b"generated result").unwrap();
            let published = publish_owned(&temporary, &output).unwrap();
            let _transaction = OutputTransaction {
                published: vec![published],
                committed: false,
            };
            fs::write(&source, b"generated source changed externally").unwrap();
            assert!(recheck_input_stamps(&stamps).is_err());
        }
        assert!(!output.exists());
        assert_eq!(
            fs::read(source).unwrap(),
            b"generated source changed externally"
        );
    }
    #[test]
    #[cfg(windows)]
    fn rollback_retains_an_externally_replaced_destination_even_with_matching_size_and_time() {
        let fixture = InputStampFixture::new();
        let temporary = fixture.0.join("generated-result.bin");
        let output = fixture.0.join("generated-output.bin");
        let renamed = fixture.0.join("generated-moved-output.bin");
        fs::write(&temporary, b"generated result").unwrap();
        let published = publish_owned(&temporary, &output).unwrap();
        let modified = published.identity.modified;
        let transaction = OutputTransaction {
            published: vec![published],
            committed: false,
        };
        fs::rename(&output, &renamed).unwrap();
        fs::write(&output, b"external content").unwrap();
        let replacement = fs::OpenOptions::new().write(true).open(&output).unwrap();
        replacement
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        drop(replacement);
        drop(transaction);
        assert_eq!(fs::read(&output).unwrap(), b"external content");
        assert_eq!(fs::read(&renamed).unwrap(), b"generated result");
    }
    #[test]
    #[cfg(windows)]
    fn rollback_retains_an_externally_edited_destination() {
        let fixture = InputStampFixture::new();
        let temporary = fixture.0.join("generated-result.bin");
        let output = fixture.0.join("generated-output.bin");
        fs::write(&temporary, b"generated result").unwrap();
        let published = publish_owned(&temporary, &output).unwrap();
        let transaction = OutputTransaction {
            published: vec![published],
            committed: false,
        };
        fs::write(&output, b"external edit retained").unwrap();
        drop(transaction);
        assert_eq!(fs::read(&output).unwrap(), b"external edit retained");
    }
    #[test]
    #[cfg(windows)]
    fn rollback_retains_a_destination_while_another_writer_holds_it() {
        let fixture = InputStampFixture::new();
        let temporary = fixture.0.join("generated-result.bin");
        let output = fixture.0.join("generated-output.bin");
        fs::write(&temporary, b"generated result").unwrap();
        let published = publish_owned(&temporary, &output).unwrap();
        let transaction = OutputTransaction {
            published: vec![published],
            committed: false,
        };
        let writer = fs::OpenOptions::new().write(true).open(&output).unwrap();
        drop(transaction);
        drop(writer);
        assert_eq!(fs::read(&output).unwrap(), b"generated result");
    }
}
#[cfg(test)]
mod frame_rate_tests {
    use super::*;
    fn frame_fixture(rate: &str, field_order: &str) -> MediaInfo {
        let (n, d) = crate::model::frame_rate_ratio(rate).unwrap_or((0, 1));
        MediaInfo {
            path: PathBuf::from("generated-fixture"),
            duration: 10.0,
            width: 1920,
            height: 1080,
            fps: n as f64 / d as f64,
            tracks: Vec::new(),
            video_streams: vec![
                serde_json::json!({"codec_type":"video","avg_frame_rate":rate,"field_order":field_order}),
            ],
        }
    }
    #[test]
    fn frame_caps_preserve_legacy_profiles_and_reject_unknown_or_interlaced_input() {
        let legacy = serde_json::json!({"encoder":"libx265","quality":23,"preset":"medium","max_height":null});
        let mut config: EncodeConfig = serde_json::from_value(legacy.clone()).unwrap();
        assert!(config.max_frame_rate.is_none());
        assert_eq!(serde_json::to_value(&config).unwrap(), legacy);
        assert!(
            frame_filter(&config, &frame_fixture("0/1", "tt"))
                .unwrap()
                .is_none()
        );
        config.max_frame_rate = Some("25".into());
        assert_eq!(
            frame_filter(&config, &frame_fixture("50/1", "progressive"))
                .unwrap()
                .as_deref(),
            Some("fps=fps=25:round=near")
        );
        assert!(
            frame_filter(&config, &frame_fixture("24000/1001", "progressive"))
                .unwrap()
                .is_none()
        );
        assert!(frame_filter(&config, &frame_fixture("50/1", "tt")).is_err());
        assert!(frame_filter(&config, &frame_fixture("0/1", "unknown")).is_err());
    }
    #[test]
    fn capped_merges_choose_one_exact_cadence_without_upsampling_lower_rate_inputs() {
        let mut config = EncodeConfig::default();
        let inputs = [
            frame_fixture("50/1", "progressive"),
            frame_fixture("24000/1001", "progressive"),
        ];
        assert!(merge_frame_rate(&config, &inputs).unwrap().is_none());
        config.max_frame_rate = Some("25".into());
        assert_eq!(
            merge_frame_rate(&config, &inputs).unwrap().as_deref(),
            Some("24000/1001")
        );
        assert_eq!(
            merge_frame_rate(&config, &inputs[..1]).unwrap().as_deref(),
            Some("25/1")
        );
    }
}

#[cfg(test)]
mod selected_track_encoding_tests {
    use super::*;
    fn fixture() -> MediaInfo {
        let track = |index| TrackInfo {
            index,
            kind: "video".into(),
            codec: "h264".into(),
            language: "und".into(),
            title: String::new(),
            default: false,
            forced: false,
            channels: None,
        };
        MediaInfo {
            path: "generated-input.mp4".into(),
            duration: 10.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            tracks: vec![track(0), track(2), track(4)],
            video_streams: vec![
                serde_json::json!({"index":0,"width":1920,"height":1080,"avg_frame_rate":"60/1","pix_fmt":"yuv420p"}),
                serde_json::json!({"index":2,"width":1280,"height":720,"avg_frame_rate":"24/1","pix_fmt":"yuv420p"}),
            ],
        }
    }
    #[test]
    fn selected_picture_metadata_replaces_first_source_for_encoding() {
        let source = fixture();
        let selected = selected_encoding_source(&source, &[2]).unwrap();
        assert_eq!(
            (selected.width, selected.height, selected.fps),
            (1280, 720, 24.0)
        );
        assert_eq!(selected.video_streams[0]["index"], 2);
        assert!(selected_encoding_source(&source, &[0, 2]).is_err());
        assert!(selected_encoding_source(&source, &[2, 4]).is_err());
        assert!(selected_encoding_source(&source, &[4]).is_err());
        assert!(selected_encoding_source(&source, &[]).is_err());
        assert_eq!(source.video_streams.len(), 2);
    }
    #[test]
    fn first_pass_uses_reviewed_picture_mapping_and_omits_other_tracks() {
        let original = [
            "-i",
            "generated-input.mp4",
            "-map",
            "0:2",
            "-map",
            "0:1",
            "-c:v:0",
            "libx265",
            "generated-output.mkv",
        ]
        .map(std::ffi::OsString::from);
        let first =
            first_pass_arguments(&original, std::ffi::OsStr::new("generated-pass"), "0:2").unwrap();
        let maps = first
            .windows(2)
            .filter(|pair| pair[0] == "-map")
            .map(|pair| pair[1].clone())
            .collect::<Vec<_>>();
        assert_eq!(maps, vec![std::ffi::OsString::from("0:2")]);
        assert!(
            !first
                .iter()
                .any(|value| value == "generated-output.mkv" || value == "0:v:0")
        );
        assert_eq!(first.last().unwrap(), "-");
    }
}

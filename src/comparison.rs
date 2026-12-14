// Language: en-GB
//! Original and synchronised comparison playback. FFmpeg reads the selected inputs;
//! fixed-size RGBA frames pass through a bounded queue without temporary files.
use crate::{
    audio_output::AudioClock,
    backend::executable,
    health,
    model::ComparisonPreview,
    playback::{self, AudioSession, AudioSettings, PreviewTrack},
};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;
const NO_WINDOW: u32 = 0x0800_0000;
const REPARSE_POINT: u32 = 0x400;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const DIAGNOSTIC_BYTES: usize = 16 * 1024;
const STALL_SECONDS: u64 = 30;
const MAX_DURATION: f64 = 31.0 * 24.0 * 60.0 * 60.0;

#[derive(Clone)]
pub struct ComparisonSource {
    pub original: PathBuf,
    pub compressed: PathBuf,
    /// The original's offset corresponding to the compressed clip's start.
    pub source_start: f64,
    pub duration: f64,
    /// Keeps a temporary estimate clip alive until its reader has stopped.
    pub preview_lease: Option<ComparisonPreview>,
}

impl ComparisonSource {
    fn is_original(&self) -> bool {
        self.preview_lease
            .as_ref()
            .is_some_and(ComparisonPreview::is_original)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PreviewOptions {
    pub panel_width: u32,
    pub panel_height: u32,
    pub fps: u32,
    pub audio: AudioSide,
    pub audio_track: Option<u32>,
    pub original_subtitle: Option<u32>,
    pub compressed_subtitle: Option<u32>,
    pub speed: f64,
    pub loop_range: Option<(f64, f64)>,
    pub volume: u32,
    pub muted: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSide {
    Original,
    Compressed,
    Off,
}
impl AudioSide {
    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Compressed => "Compressed",
            Self::Off => "Off",
        }
    }
}
#[derive(Clone, Default)]
pub struct ComparisonTracks {
    pub original: Vec<PreviewTrack>,
    pub compressed: Vec<PreviewTrack>,
}
impl Default for PreviewOptions {
    fn default() -> Self {
        Self {
            panel_width: 640,
            panel_height: 360,
            fps: 24,
            audio: AudioSide::Original,
            audio_track: None,
            original_subtitle: None,
            compressed_subtitle: None,
            speed: 1.0,
            loop_range: None,
            volume: 80,
            muted: false,
        }
    }
}

pub struct ComparisonFrame {
    pub generation: u64,
    /// Position relative to the comparison clip, not the complete original.
    pub position: f64,
    /// Width of the output texture: one panel for a file, two for a comparison.
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub enum ComparisonEvent {
    Frame(ComparisonFrame),
    /// Also acknowledges cancellation, after the old process releases inputs.
    Finished {
        generation: u64,
    },
    Failed {
        generation: u64,
        message: String,
    },
}

struct Request {
    generation: u64,
    source: ComparisonSource,
    position: f64,
    playing: bool,
    options: PreviewOptions,
    cancelled: Arc<AtomicBool>,
    _completion: Option<RequestCount>,
}
impl Request {
    // Call only after validating the panel dimensions.
    fn frame_width(&self) -> u32 {
        self.options.panel_width * if self.source.is_original() { 1 } else { 2 }
    }
}
struct RequestCount(Arc<AtomicU64>);
impl Drop for RequestCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
type SharedTracks = Arc<Mutex<Option<(PathBuf, PathBuf, ComparisonTracks)>>>;
enum Control {
    Request(Box<Request>),
    Stop,
    Shutdown,
}

/// Non-blocking UI handle. A single manager serialises seeks, so dragging the
/// timeline cannot accumulate FFmpeg processes or unbounded decoded frames.
pub struct ComparisonPlayer {
    commands: Sender<Control>,
    frames: Receiver<ComparisonFrame>,
    events: Receiver<ComparisonEvent>,
    generation: u64,
    startup_error: Option<String>,
    local_error: Option<ComparisonEvent>,
    pending: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    tracks: SharedTracks,
    volume: Arc<AtomicU32>,
}
impl ComparisonPlayer {
    pub fn new() -> Self {
        let (commands, command_rx) = mpsc::channel();
        let (frame_tx, frames) = mpsc::sync_channel(2);
        let (event_tx, events) = mpsc::channel();
        let tracks = Arc::new(Mutex::new(None));
        let worker_tracks = Arc::clone(&tracks);
        let volume = Arc::new(AtomicU32::new(80));
        let worker_volume = Arc::clone(&volume);
        let startup_error = thread::Builder::new()
            .name("comparison-manager".into())
            .spawn(move || manage(command_rx, frame_tx, event_tx, worker_tracks, worker_volume))
            .err()
            .map(|e| format!("Start comparison worker: {e}"));
        Self {
            commands,
            frames,
            events,
            generation: 0,
            startup_error,
            local_error: None,
            pending: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicBool::new(false)),
            tracks,
            volume,
        }
    }

    pub fn request(
        &mut self,
        source: ComparisonSource,
        position: f64,
        playing: bool,
        options: PreviewOptions,
    ) -> u64 {
        self.set_volume(if options.muted { 0 } else { options.volume });
        self.generation = self.generation.wrapping_add(1).max(1);
        self.cancelled.store(true, Ordering::Release);
        self.cancelled = Arc::new(AtomicBool::new(false));
        // Old queued images are no longer useful after a seek. The caller must
        // still filter generations because an in-flight image can arrive later.
        while self.frames.try_recv().is_ok() {}
        self.pending.fetch_add(1, Ordering::SeqCst);
        let request = Request {
            generation: self.generation,
            source,
            position,
            playing,
            options,
            cancelled: Arc::clone(&self.cancelled),
            _completion: Some(RequestCount(Arc::clone(&self.pending))),
        };
        if let Some(message) = self.startup_error.clone() {
            self.local_error = Some(ComparisonEvent::Failed {
                generation: self.generation,
                message,
            });
        } else if self
            .commands
            .send(Control::Request(Box::new(request)))
            .is_err()
        {
            let message = "The comparison worker is no longer available. Restart the app before using comparison again.".to_owned();
            self.startup_error = Some(message.clone());
            self.local_error = Some(ComparisonEvent::Failed {
                generation: self.generation,
                message,
            });
        }
        self.generation
    }

    pub fn stop(&mut self) {
        if !self.cancelled.swap(true, Ordering::AcqRel) {
            let _ = self.commands.send(Control::Stop);
        }
        while self.frames.try_recv().is_ok() {}
    }

    /// True only once every submitted request has released its process, pipe
    /// readers, input handles and retained temporary-clip lease.
    pub fn is_idle(&self) -> bool {
        self.pending.load(Ordering::SeqCst) == 0
    }
    pub fn set_volume(&self, percent: u32) {
        self.volume.store(percent.min(100), Ordering::Release);
    }
    pub fn tracks(&self, original: &Path, compressed: &Path) -> ComparisonTracks {
        self.tracks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(a, b, _)| a == original && b == compressed)
            .map(|(_, _, tracks)| tracks.clone())
            .unwrap_or_default()
    }

    pub fn try_recv(&mut self) -> Option<ComparisonEvent> {
        if let Some(error) = self.local_error.take() {
            return Some(error);
        }
        // Drain final frames before reporting natural completion. Control
        // events use their own channel, so a full frame queue cannot lose them.
        match self.frames.try_recv() {
            Ok(frame) => Some(ComparisonEvent::Frame(frame)),
            Err(_) => match self.events.try_recv() {
                Ok(event) => Some(event),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    if self.startup_error.is_some() {
                        return None;
                    }
                    let message = "The comparison worker stopped unexpectedly. Restart the app before using comparison again.".to_owned();
                    self.startup_error = Some(message.clone());
                    (self.generation != 0).then_some(ComparisonEvent::Failed {
                        generation: self.generation,
                        message,
                    })
                }
            },
        }
    }
}
impl Default for ComparisonPlayer {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for ComparisonPlayer {
    fn drop(&mut self) {
        // No process wait or thread join occurs on the UI thread. The manager
        // retains the source lease until its process and pipe readers finish.
        let _ = self.commands.send(Control::Shutdown);
        self.cancelled.store(true, Ordering::Release);
    }
}

fn validate(request: &mut Request) -> Result<usize> {
    if request.source.is_original() && request.options.audio == AudioSide::Compressed {
        // A previous comparison may have left the compressed side selected.
        request.options.audio = AudioSide::Original;
        request.options.audio_track = None;
    }
    let options = request.options;
    if !(2..=1920).contains(&options.panel_width)
        || !(2..=1080).contains(&options.panel_height)
        || !options.panel_width.is_multiple_of(2)
        || !options.panel_height.is_multiple_of(2)
        || !(1..=60).contains(&options.fps)
    {
        return Err("Comparison dimensions must be even, at most 1920 × 1080 per picture, with a frame rate from 1 to 60.".into());
    }
    if !request.source.duration.is_finite()
        || request.source.duration <= 0.0
        || request.source.duration > MAX_DURATION
        || !request.source.source_start.is_finite()
        || request.source.source_start < 0.0
        || request.source.source_start > MAX_DURATION
        || !request.position.is_finite()
    {
        return Err("The comparison has an invalid duration or timeline position.".into());
    }
    request.position = clamp_position(request.position, request.source.duration, options.fps);
    if !options.speed.is_finite() || !(0.5..=2.0).contains(&options.speed) {
        return Err("Choose a preview speed from 0.5× to 2×.".into());
    }
    if let Some((start, end)) = options.loop_range {
        if !start.is_finite()
            || !end.is_finite()
            || start < 0.0
            || end <= start
            || end > request.source.duration
        {
            return Err("Choose a loop end after its start within the preview duration.".into());
        }
        if request.position < start || request.position >= end {
            request.position = start;
        }
    }
    (request.frame_width() as usize)
        .checked_mul(options.panel_height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "The comparison frame is too large.".to_owned())
}

fn clamp_position(position: f64, duration: f64, fps: u32) -> f64 {
    position.clamp(0.0, (duration - 1.0 / fps as f64).max(0.0))
}

/// Pin both the file and its ordinary ancestors against rename/replacement.
/// FFmpeg receives an absolute file path; network and executable protocols are
/// excluded independently on each input.
fn pin_input(path: &Path) -> Result<Vec<File>> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err("Comparison inputs must be absolute ordinary file paths.".into());
    }
    let mut pins = Vec::new();
    for (index, ancestor) in path.ancestors().enumerate() {
        let before =
            fs::symlink_metadata(ancestor).map_err(|e| format!("Inspect comparison input: {e}"))?;
        if before.file_attributes() & REPARSE_POINT != 0
            || (index == 0 && !before.is_file())
            || (index != 0 && !before.is_dir())
        {
            return Err(
                "Comparison inputs must be ordinary files without links or junctions.".into(),
            );
        }
        let flags = OPEN_REPARSE_POINT | if index == 0 { 0 } else { BACKUP_SEMANTICS };
        let pin = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(flags)
            .open(ancestor)
            .map_err(|e| format!("Protect comparison input: {e}"))?;
        let after = pin
            .metadata()
            .map_err(|e| format!("Recheck comparison input: {e}"))?;
        if after.file_attributes() & REPARSE_POINT != 0
            || (index == 0 && (!after.is_file() || after.len() == 0))
            || (index != 0 && !after.is_dir())
        {
            return Err("A comparison input is empty or changed while it was being opened.".into());
        }
        pins.push(pin);
    }
    Ok(pins)
}

fn filters(options: PreviewOptions, original_only: bool) -> String {
    let (width, height, fps) = (options.panel_width, options.panel_height, options.fps);
    // dar includes the source sample aspect ratio. Both panels therefore keep
    // the correct display proportions, including anamorphic and portrait video.
    let panel = format!(
        "setpts=PTS-STARTPTS,fps=fps={fps}:round=near,scale=w='max(2,trunc(min({width},{height}*dar)/2)*2)':h='max(2,trunc(min({height},{width}/dar)/2)*2)',setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,format=rgba"
    );
    if original_only {
        return format!("[0:v:0]{panel}[comparison]");
    }
    format!(
        "[0:v:0]{panel}[original];[1:v:0]{panel}[compressed];[original][compressed]hstack=inputs=2:shortest=1,format=rgba[comparison]"
    )
}

fn filters_for(request: &Request) -> Result<String> {
    let original_only = request.source.is_original();
    let mut filter = filters(request.options, original_only);
    for (input, path, offset, track) in [
        (
            0,
            &request.source.original,
            request.source.source_start + request.position,
            request.options.original_subtitle,
        ),
        (
            1,
            &request.source.compressed,
            request.position,
            request.options.compressed_subtitle,
        ),
    ] {
        if input == 1 && original_only {
            break;
        }
        if let Some(track) = track {
            let subtitle = format!("{}:si={track}", crate::subtitle::libass_filter(path, None)?);
            // Input seeking resets PTS. Restore media time while libass chooses
            // cues, then reset both pictures onto their shared preview timeline.
            filter = filter.replacen(
                &format!("[{input}:v:0]"),
                &format!("[{input}:v:0]setpts=PTS+{offset:.9}/TB,{subtitle},"),
                1,
            );
        }
    }
    Ok(filter)
}

fn end_position(request: &Request) -> f64 {
    request
        .options
        .loop_range
        .map(|(_, end)| end)
        .unwrap_or(request.source.duration)
}

fn decode_command(request: &Request) -> Result<Command> {
    let mut command = Command::new(executable("ffmpeg"));
    command
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-v",
        "error",
        "-xerror",
        "-filter_complex_threads",
        "1",
    ]);
    let remaining = end_position(request) - request.position;
    let mut add_input = |path: &Path, position: f64| {
        command
            .args(["-protocol_whitelist", "file,pipe", "-threads", "2", "-ss"])
            .arg(format!("{position:.6}"))
            .arg("-t")
            .arg(format!("{remaining:.6}"))
            .arg("-i")
            .arg(path);
    };
    add_input(
        &request.source.original,
        request.source.source_start + request.position,
    );
    if !request.source.is_original() {
        add_input(&request.source.compressed, request.position);
    }
    command
        .arg("-filter_complex")
        .arg(filters_for(request)?)
        .args(["-map", "[comparison]", "-an", "-sn", "-dn", "-t"])
        .arg(format!("{remaining:.6}"));
    if !request.playing {
        command.args(["-frames:v", "1"]);
    }
    command.args([
        "-threads", "1", "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1",
    ]);
    Ok(command)
}

struct HeldChild(Child, crate::media_engine::ProcessGuard);
impl HeldChild {
    fn stop(&mut self) {
        self.1.terminate();
        // Package-manager shims can own the actual FFmpeg process. Killing
        // only the shim leaves inherited pipes and input handles alive.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = health::stop_child(&mut self.0);
        }
        let _ = self.0.wait();
    }
}
impl Drop for HeldChild {
    fn drop(&mut self) {
        self.stop();
    }
}

fn diagnostic_tail(mut pipe: impl Read) -> String {
    let mut tail = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                tail.extend_from_slice(&buffer[..count]);
                if tail.len() > DIAGNOSTIC_BYTES {
                    tail.drain(..tail.len() - DIAGNOSTIC_BYTES);
                }
            }
        }
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}

fn heartbeat(beat: &AtomicU64, started: Instant) {
    beat.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
}

struct ReaderSettings {
    generation: u64,
    position: f64,
    duration: f64,
    playing: bool,
    options: PreviewOptions,
    frame_bytes: usize,
    frame_width: u32,
    audio_clock: Option<Arc<AudioClock>>,
}
fn read_frames(
    mut pipe: impl Read,
    settings: ReaderSettings,
    frames: SyncSender<ComparisonFrame>,
    cancelled: Arc<AtomicBool>,
    beat: Arc<AtomicU64>,
    started: Instant,
) -> Result<u64> {
    let mut count = 0_u64;
    let mut playback_started = None;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(count);
        }
        let mut rgba = vec![0_u8; settings.frame_bytes];
        let mut read = 0;
        while read < rgba.len() {
            match pipe.read(&mut rgba[read..]) {
                Ok(0) if read == 0 => {
                    if cancelled.load(Ordering::Relaxed) {
                        return Ok(count);
                    }
                    if count == 0 {
                        return Err(
                            "No comparison frames could be decoded at this position.".into()
                        );
                    }
                    let expected = ((settings.duration - settings.position)
                        * settings.options.fps as f64)
                        .ceil() as u64;
                    let tolerance = (settings.options.fps as u64).div_ceil(2).max(1);
                    if settings.playing && count.saturating_add(tolerance) < expected {
                        return Err("The comparison ended before the selected clip finished; check the inputs for incomplete video.".into());
                    }
                    return Ok(count);
                }
                Ok(0) => {
                    return Err("The comparison decoder returned an incomplete picture.".into());
                }
                Ok(bytes) => {
                    read += bytes;
                    heartbeat(&beat, started);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("Read comparison picture: {e}")),
            }
            if cancelled.load(Ordering::Relaxed) {
                return Ok(count);
            }
        }
        if count == 0
            && let Some(clock) = &settings.audio_clock
        {
            while !clock.ready.load(Ordering::Acquire) && !clock.finished.load(Ordering::Acquire) {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(count);
                }
                heartbeat(&beat, started);
                thread::sleep(Duration::from_millis(4));
            }
            clock.release();
        }
        let clock = *playback_started.get_or_insert_with(Instant::now);
        let elapsed = || {
            settings
                .audio_clock
                .as_ref()
                .map(|audio| audio.seconds() * settings.options.speed)
                .unwrap_or_else(|| clock.elapsed().as_secs_f64() * settings.options.speed)
        };
        let due = count as f64 / settings.options.fps as f64;
        while settings.playing && elapsed() < due {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(count);
            }
            heartbeat(&beat, started);
            // Audio exhaustion without matching video is not silently played
            // on a second clock; the manager reports a truncated sound stream.
            if settings
                .audio_clock
                .as_ref()
                .is_some_and(|audio| audio.finished.load(Ordering::Acquire))
            {
                if due - elapsed() <= 0.1 {
                    break;
                }
                return Err("The sound stream ended before the preview picture. Preview stopped to keep playback in sync.".into());
            }
            thread::sleep(Duration::from_millis(4));
        }
        // When rendering falls behind, discard stale pictures rather than
        // building a visual backlog while sound keeps advancing.
        if settings.playing && elapsed() > due + 2.0 / settings.options.fps as f64 {
            count += 1;
            continue;
        }
        let mut frame = ComparisonFrame {
            generation: settings.generation,
            position: (settings.position + count as f64 / settings.options.fps as f64)
                .min(settings.duration),
            width: settings.frame_width,
            height: settings.options.panel_height,
            rgba,
        };
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(count);
            }
            match frames.try_send(frame) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    frame = returned;
                    if settings.playing && elapsed() > due + 2.0 / settings.options.fps as f64 {
                        break;
                    }
                    heartbeat(&beat, started);
                    thread::sleep(Duration::from_millis(5));
                }
                Err(TrySendError::Disconnected(_)) => return Ok(count),
            }
        }
        heartbeat(&beat, started);
        count += 1;
    }
}

fn newest(
    mut control: Control,
    commands: &Receiver<Control>,
    events: &Sender<ComparisonEvent>,
) -> Control {
    loop {
        match commands.try_recv() {
            Ok(next) => {
                if let Control::Request(ref request) = control {
                    let _ = events.send(ComparisonEvent::Finished {
                        generation: request.generation,
                    });
                }
                // Once shutdown is requested, no later request may revive it.
                if matches!(control, Control::Shutdown) {
                    return control;
                }
                control = next;
            }
            Err(TryRecvError::Empty) => return control,
            Err(TryRecvError::Disconnected) => return Control::Shutdown,
        }
    }
}

fn manage(
    commands: Receiver<Control>,
    frames: SyncSender<ComparisonFrame>,
    events: Sender<ComparisonEvent>,
    tracks: SharedTracks,
    volume: Arc<AtomicU32>,
) {
    let mut pending = None;
    loop {
        let control = match pending.take().or_else(|| commands.recv().ok()) {
            Some(control) => newest(control, &commands, &events),
            None => break,
        };
        match control {
            Control::Shutdown => break,
            Control::Stop => {}
            Control::Request(request) => {
                pending = run_request(*request, &commands, &frames, &events, &tracks, &volume)
            }
        }
    }
}

fn run_request(
    mut request: Request,
    commands: &Receiver<Control>,
    frames: &SyncSender<ComparisonFrame>,
    events: &Sender<ComparisonEvent>,
    tracks: &SharedTracks,
    volume: &Arc<AtomicU32>,
) -> Option<Control> {
    let generation = request.generation;
    let mut next = None;
    let mut natural_completion = false;
    let result = (|| -> Result<()> {
        let frame_bytes = validate(&mut request)?;
        // These handles are deliberately inside the closure: they drop before
        // request.preview_lease, which owns temporary comparison clip cleanup.
        let _original_pins = pin_input(&request.source.original)?;
        let original_only = request.source.is_original();
        let _compressed_pins = if original_only {
            None
        } else {
            Some(pin_input(&request.source.compressed)?)
        };
        // A paired preview always requires a real absolute second path. Keep
        // original metadata separate even if a caller supplied an unused path.
        let compressed_key = if original_only {
            Path::new("")
        } else {
            request.source.compressed.as_path()
        };
        let cached = tracks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(a, b, _)| a == &request.source.original && b == compressed_key)
            .map(|(_, _, tracks)| tracks.clone());
        let metadata = if let Some(cached) = cached {
            cached
        } else {
            let original = playback::inspect_tracks(&request.source.original, &request.cancelled)?;
            let compressed = if original_only {
                Vec::new()
            } else {
                playback::inspect_tracks(&request.source.compressed, &request.cancelled)?
            };
            let metadata = ComparisonTracks {
                original,
                compressed,
            };
            if !request.cancelled.load(Ordering::Acquire) {
                *tracks.lock().unwrap_or_else(|e| e.into_inner()) = Some((
                    request.source.original.clone(),
                    compressed_key.to_path_buf(),
                    metadata.clone(),
                ));
            }
            metadata
        };
        if request.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        let cancelled = Arc::clone(&request.cancelled);
        let audio_target = match request.options.audio {
            AudioSide::Original => Some((
                &request.source.original,
                &metadata.original,
                request.source.source_start + request.position,
            )),
            AudioSide::Compressed => Some((
                &request.source.compressed,
                &metadata.compressed,
                request.position,
            )),
            AudioSide::Off => None,
        };
        let mut audio = if request.playing && !request.options.muted {
            if let Some((path, tracks, position)) = audio_target
                .filter(|(_, tracks, _)| tracks.iter().any(|track| track.kind == "audio"))
            {
                if request.options.audio_track.is_some_and(|index| {
                    !tracks
                        .iter()
                        .any(|track| track.kind == "audio" && track.index == index)
                }) {
                    return Err("The selected preview audio track is unavailable.".into());
                }
                Some(AudioSession::start(
                    path,
                    AudioSettings {
                        position,
                        duration: end_position(&request) - request.position,
                        speed: request.options.speed,
                        stream: request.options.audio_track,
                    },
                    Arc::clone(&cancelled),
                    Arc::clone(volume),
                    true,
                )?)
            } else {
                None
            }
        } else {
            None
        };
        let (child, guard) = crate::media_engine::spawn_unbudgeted(&mut decode_command(&request)?)?;
        let mut child = HeldChild(child, guard);
        let stdout = child
            .0
            .stdout
            .take()
            .ok_or("The comparison decoder has no picture output")?;
        let stderr = child
            .0
            .stderr
            .take()
            .ok_or("The comparison decoder has no diagnostic output")?;
        let beat = Arc::new(AtomicU64::new(0));
        let started = Instant::now();
        let settings = ReaderSettings {
            generation,
            position: request.position,
            duration: end_position(&request),
            playing: request.playing,
            options: request.options,
            frame_bytes,
            frame_width: request.frame_width(),
            audio_clock: audio.as_ref().map(|audio| Arc::clone(&audio.clock)),
        };
        let frame_tx = frames.clone();
        let reader_cancelled = Arc::clone(&cancelled);
        let reader_beat = Arc::clone(&beat);
        let (done_tx, done_rx) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("comparison-pictures".into())
            .spawn(move || {
                let result = read_frames(
                    stdout,
                    settings,
                    frame_tx,
                    reader_cancelled,
                    reader_beat,
                    started,
                );
                let _ = done_tx.send(result);
            })
            .map_err(|e| format!("Start comparison picture reader: {e}"))?;
        let diagnostics = match thread::Builder::new()
            .name("comparison-diagnostics".into())
            .spawn(move || diagnostic_tail(stderr))
        {
            Ok(reader) => reader,
            Err(e) => {
                cancelled.store(true, Ordering::Relaxed);
                child.stop();
                let _ = reader.join();
                return Err(format!("Start comparison diagnostic reader: {e}"));
            }
        };
        let mut status: Option<ExitStatus> = None;
        let mut decoded = None;
        let mut failure = None;
        loop {
            if cancelled.load(Ordering::Acquire) {
                break;
            }
            match commands.try_recv() {
                Ok(control) => {
                    next = Some(newest(control, commands, events));
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    next = Some(Control::Shutdown);
                    break;
                }
                Err(TryRecvError::Empty) => {}
            }
            if decoded.is_none() {
                match done_rx.try_recv() {
                    Ok(result) => decoded = Some(result),
                    Err(TryRecvError::Disconnected) => {
                        failure =
                            Some("The comparison picture reader stopped unexpectedly.".to_owned());
                        break;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            if decoded.as_ref().is_some_and(|result| result.is_err()) {
                break;
            }
            if let Some(Err(error)) = audio.as_mut().and_then(AudioSession::poll) {
                failure = Some(error);
                break;
            }
            if status.is_none() {
                match child.0.try_wait() {
                    Ok(result) => status = result,
                    Err(e) => {
                        failure = Some(format!("Check comparison decoder: {e}"));
                        break;
                    }
                }
            }
            // A failed child must report its diagnostics even if the UI is
            // temporarily not draining the bounded picture queue.
            if status.is_some_and(|status| !status.success()) {
                break;
            }
            if status.is_some()
                && decoded.is_some()
                && audio
                    .as_ref()
                    .is_none_or(|audio| audio.clock.finished.load(Ordering::Acquire))
            {
                break;
            }
            if started.elapsed().as_millis() as u64
                > beat
                    .load(Ordering::Relaxed)
                    .saturating_add(STALL_SECONDS * 1000)
            {
                failure = Some("The comparison decoder did not produce a complete picture for 30 seconds. Check the source connection or try a lower preview resolution.".into());
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let superseded = (cancelled.load(Ordering::Acquire) && failure.is_none()) || next.is_some();
        cancelled.store(true, Ordering::Release);
        child.stop();
        let reader_joined = reader.join();
        let diagnostics = diagnostics
            .join()
            .map_err(|_| "The comparison diagnostic reader stopped unexpectedly".to_owned())?;
        drop(audio);
        if superseded {
            return Ok(());
        }
        if reader_joined.is_err() {
            return Err("The comparison picture reader stopped unexpectedly.".into());
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        if let Some(Err(message)) = decoded {
            return Err(if diagnostics.is_empty() {
                message
            } else {
                format!("{message} {diagnostics}")
            });
        }
        if !status.is_some_and(|status| status.success()) {
            let message = if original_only {
                "The player could not read this video."
            } else {
                "The comparison decoder could not read both videos."
            };
            return Err(if diagnostics.is_empty() {
                message.into()
            } else {
                format!("{message} {diagnostics}")
            });
        }
        natural_completion = true;
        Ok(())
    })();
    if natural_completion
        && result.is_ok()
        && next.is_none()
        && request.playing
        && let Some((start, _)) = request.options.loop_range
    {
        request.position = start;
        request.cancelled.store(false, Ordering::Release);
        // A loop remains one UI request and keeps the source lease pinned.
        return Some(Control::Request(Box::new(request)));
    }
    // Release the lease only after child, readers and file pins have gone.
    drop(request.source.preview_lease.take());
    let event = match result {
        Ok(()) => ComparisonEvent::Finished { generation },
        Err(message) => ComparisonEvent::Failed {
            generation,
            message,
        },
    };
    let _ = events.send(event);
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Request {
        Request {
            generation: 1,
            source: ComparisonSource {
                original: PathBuf::new(),
                compressed: PathBuf::new(),
                source_start: 50.0,
                duration: 8.0,
                preview_lease: None,
            },
            position: 0.0,
            playing: true,
            options: PreviewOptions::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
            _completion: None,
        }
    }

    fn disconnected_player(generation: u64) -> ComparisonPlayer {
        let (commands, command_rx) = mpsc::channel();
        let (frame_tx, frames) = mpsc::sync_channel(2);
        let (event_tx, events) = mpsc::channel();
        drop((command_rx, frame_tx, event_tx));
        ComparisonPlayer {
            commands,
            frames,
            events,
            generation,
            startup_error: None,
            local_error: None,
            pending: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicBool::new(false)),
            tracks: Arc::new(Mutex::new(None)),
            volume: Arc::new(AtomicU32::new(80)),
        }
    }

    #[test]
    fn disconnected_worker_reports_current_generation_once_and_rejects_later_requests() {
        let mut player = disconnected_player(7);
        assert!(matches!(
            player.try_recv(),
            Some(ComparisonEvent::Failed { generation: 7, .. })
        ));
        assert!(player.try_recv().is_none());
        let generation = player.request(request().source, 0.0, false, PreviewOptions::default());
        assert!(
            matches!(player.try_recv(), Some(ComparisonEvent::Failed { generation: actual, .. }) if actual == generation)
        );
        assert!(player.try_recv().is_none());
        assert!(player.is_idle());
    }

    #[test]
    fn a_failed_request_send_has_only_one_failure_event() {
        let mut player = disconnected_player(0);
        let generation = player.request(request().source, 0.0, false, PreviewOptions::default());
        assert!(
            matches!(player.try_recv(), Some(ComparisonEvent::Failed { generation: actual, .. }) if actual == generation)
        );
        assert!(player.try_recv().is_none());
        assert!(player.is_idle());
    }

    #[test]
    fn seek_clamps_to_a_decodable_final_frame() {
        assert_eq!(clamp_position(-5.0, 8.0, 24), 0.0);
        assert_eq!(clamp_position(8.0, 8.0, 24), 8.0 - 1.0 / 24.0);
        assert_eq!(clamp_position(10.0, 0.01, 24), 0.0);
    }

    #[test]
    fn rejects_non_finite_or_unbounded_requests_before_allocating_frames() {
        let mut request = request();
        assert_eq!(validate(&mut request).unwrap(), 640 * 2 * 360 * 4);
        request.position = f64::NAN;
        assert!(validate(&mut request).is_err());
        request.position = 0.0;
        request.options.panel_width = u32::MAX;
        assert!(validate(&mut request).is_err());
        request.options = PreviewOptions::default();
        request.options.fps = 0;
        assert!(validate(&mut request).is_err());
        request.options = PreviewOptions::default();
        request.source.duration = f64::INFINITY;
        assert!(validate(&mut request).is_err());
    }

    #[test]
    fn output_is_one_bounded_aspect_preserving_synchronised_stream() {
        let request = request();
        let filter = filters(request.options, false);
        assert!(filter.contains("setpts=PTS-STARTPTS,fps=fps=24"));
        assert!(filter.contains("360*dar"));
        assert!(filter.contains("640/dar"));
        assert!(filter.contains("hstack=inputs=2:shortest=1"));
        let command = decode_command(&request).unwrap();
        let arguments: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            arguments
                .iter()
                .filter(|arg| arg.as_str() == "file,pipe")
                .count(),
            2
        );
        assert!(arguments.iter().any(|arg| arg == "50.000000"));
        assert_eq!(arguments.last().map(String::as_str), Some("pipe:1"));
        assert!(!arguments.iter().any(|arg| arg == "-y"));
    }

    #[test]
    fn original_player_uses_one_video_input_and_original_track_controls() {
        let mut request = request();
        let path = PathBuf::from("C:/generated/player.mkv");
        let preview = ComparisonPreview::original(path.clone(), 8.0, "current".into());
        request.source = ComparisonSource {
            original: path.clone(),
            compressed: path.clone(),
            source_start: 0.0,
            duration: 8.0,
            preview_lease: Some(preview),
        };
        request.options.audio = AudioSide::Compressed;
        request.options.audio_track = Some(99);
        request.options.original_subtitle = Some(1);
        request.options.compressed_subtitle = Some(9);
        request.position = 2.0;
        assert_eq!(validate(&mut request).unwrap(), 640 * 360 * 4);
        assert_eq!(request.frame_width(), 640);
        assert_eq!(request.options.audio, AudioSide::Original);
        assert_eq!(request.options.audio_track, None);
        let command = decode_command(&request).unwrap();
        assert_eq!(command.get_args().filter(|arg| *arg == "-i").count(), 1);
        let filter = filters_for(&request).unwrap();
        assert!(filter.contains("PTS+2.000000000/TB") && filter.contains(":si=1"));
        assert!(
            !filter.contains("hstack") && !filter.contains(":si=9") && !filter.contains("[1:v:0]")
        );
        // Path equality is not evidence that a source is a standalone preview.
        request.source.preview_lease = Some(ComparisonPreview::sample(
            path.clone(),
            path,
            8.0,
            "current".into(),
        ));
        assert_eq!(validate(&mut request).unwrap(), 640 * 2 * 360 * 4);
        assert_eq!(
            decode_command(&request)
                .unwrap()
                .get_args()
                .filter(|arg| *arg == "-i")
                .count(),
            2
        );
    }

    #[test]
    fn original_player_decodes_a_generated_video_into_one_complete_panel() {
        use std::{
            io::Write,
            time::{SystemTime, UNIX_EPOCH},
        };
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let original =
            std::env::temp_dir().join(format!("encby-player-{}-{suffix}.y4m", std::process::id()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&original)
            .unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _cleanup = Fixture(original.clone());
        file.write_all(b"YUV4MPEG2 W16 H8 F2:1 Ip A1:1 C420jpeg\n")
            .unwrap();
        for _ in 0..4 {
            file.write_all(b"FRAME\n").unwrap();
            file.write_all(&[81; 128]).unwrap();
            file.write_all(&[90; 32]).unwrap();
            file.write_all(&[240; 32]).unwrap();
        }
        drop(file);
        let preview = ComparisonPreview::original(original.clone(), 2.0, "generated".into());
        let source = ComparisonSource {
            original,
            compressed: PathBuf::new(),
            source_start: 0.0,
            duration: 2.0,
            preview_lease: Some(preview),
        };
        let mut player = ComparisonPlayer::new();
        let options = PreviewOptions {
            panel_width: 32,
            panel_height: 16,
            fps: 2,
            muted: true,
            ..PreviewOptions::default()
        };
        let generation = player.request(source, 0.5, false, options);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut frame = None;
        loop {
            match player.try_recv() {
                Some(ComparisonEvent::Frame(picture)) => frame = Some(picture),
                Some(ComparisonEvent::Finished {
                    generation: finished,
                }) if finished == generation => break,
                Some(ComparisonEvent::Failed { message, .. }) => {
                    panic!("Generated original preview failed: {message}")
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
            assert!(
                Instant::now() < deadline,
                "Generated original preview timed out"
            );
        }
        let picture = frame.expect("The generated file must yield its requested picture");
        assert_eq!(
            (picture.width, picture.height, picture.rgba.len()),
            (32, 16, 32 * 16 * 4)
        );
        assert_eq!(picture.generation, generation);
        assert_eq!(picture.position, 0.5);
        assert!(
            picture
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[0] > 220 && pixel[1] < 30 && pixel[2] < 30 && pixel[3] == 255)
        );
    }

    #[test]
    fn incomplete_rgba_picture_is_reported_instead_of_displayed() {
        let (frames, receiver) = mpsc::sync_channel(2);
        let settings = ReaderSettings {
            generation: 1,
            position: 0.0,
            duration: 1.0,
            playing: false,
            options: PreviewOptions {
                panel_width: 2,
                panel_height: 2,
                fps: 24,
                ..Default::default()
            },
            frame_bytes: 32,
            frame_width: 4,
            audio_clock: None,
        };
        let result = read_frames(
            std::io::Cursor::new(vec![0_u8; 31]),
            settings,
            frames,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            Instant::now(),
        );
        assert!(result.unwrap_err().contains("incomplete picture"));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn cancellation_releases_a_reader_waiting_for_the_bounded_frame_queue() {
        struct CountedInput {
            input: std::io::Cursor<Vec<u8>>,
            read: Arc<AtomicU64>,
        }
        impl Read for CountedInput {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.input.read(buffer)?;
                self.read.fetch_add(count as u64, Ordering::Release);
                Ok(count)
            }
        }
        let (frames, receiver) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let bytes_read = Arc::new(AtomicU64::new(0));
        let input = CountedInput {
            input: std::io::Cursor::new(vec![64; 32 * 100]),
            read: Arc::clone(&bytes_read),
        };
        let settings = ReaderSettings {
            generation: 7,
            position: 0.0,
            duration: 10.0,
            playing: false,
            options: PreviewOptions {
                panel_width: 2,
                panel_height: 2,
                fps: 24,
                ..Default::default()
            },
            frame_bytes: 32,
            frame_width: 4,
            audio_clock: None,
        };
        let (done_tx, done_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let result = read_frames(
                input,
                settings,
                frames,
                worker_cancelled,
                Arc::new(AtomicU64::new(0)),
                Instant::now(),
            );
            let _ = done_tx.send(result);
        });
        let frame = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("first picture");
        assert_eq!(frame.generation, 7);
        let deadline = Instant::now() + Duration::from_secs(2);
        while bytes_read.load(Ordering::Acquire) < 96 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        cancelled.store(true, Ordering::Relaxed);
        assert!(
            bytes_read.load(Ordering::Acquire) >= 96,
            "The reader did not reach the full queue"
        );
        assert!(
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("cancellation acknowledgement")
                .is_ok()
        );
        reader.join().unwrap();
    }
    #[test]
    fn subtitle_filters_restore_source_time_and_loop_limits_decode_duration() {
        let mut request = request();
        request.source.original = PathBuf::from("C:/generated original.mkv");
        request.source.compressed = PathBuf::from("C:/generated output.mkv");
        request.position = 2.0;
        request.options.original_subtitle = Some(1);
        request.options.compressed_subtitle = Some(0);
        request.options.loop_range = Some((1.0, 4.0));
        let filter = filters_for(&request).unwrap();
        assert!(filter.contains("PTS+52.000000000/TB"));
        assert!(filter.contains("PTS+2.000000000/TB"));
        assert!(filter.contains(":si=1"));
        assert!(filter.contains(":si=0"));
        assert_eq!(end_position(&request), 4.0);
        request.options.loop_range = Some((4.0, 1.0));
        assert!(validate(&mut request).is_err());
    }
}

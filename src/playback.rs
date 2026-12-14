// Language: en-GB
//! Preview-only FFmpeg PCM decoding and in-house audio output. Every playback
//! generation owns its process, input pins and bounded audio buffers.
use crate::{
    audio_output::{self, AudioClock},
    backend::executable,
    health,
};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;
const NO_WINDOW: u32 = 0x0800_0000;

pub(crate) fn pin_input(path: &Path) -> Result<Vec<File>> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err("Preview inputs must be absolute ordinary file paths.".into());
    }
    let mut pins = Vec::new();
    for (index, ancestor) in path.ancestors().enumerate() {
        let before =
            fs::symlink_metadata(ancestor).map_err(|e| format!("Inspect preview input: {e}"))?;
        if before.file_attributes() & 0x400 != 0
            || (index == 0 && !before.is_file())
            || (index != 0 && !before.is_dir())
        {
            return Err("Preview inputs must be ordinary files without links or junctions.".into());
        }
        let flags = 0x0020_0000 | if index == 0 { 0 } else { 0x0200_0000 };
        let pin = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(flags)
            .open(ancestor)
            .map_err(|e| format!("Protect preview input: {e}"))?;
        let after = pin
            .metadata()
            .map_err(|e| format!("Recheck preview input: {e}"))?;
        if after.file_attributes() & 0x400 != 0
            || (index == 0 && (!after.is_file() || after.len() == 0))
            || (index != 0 && !after.is_dir())
        {
            return Err("A preview input is empty or changed while it was being opened.".into());
        }
        pins.push(pin);
    }
    Ok(pins)
}

pub(crate) struct HeldChild(pub Child, pub crate::media_engine::ProcessGuard);
impl HeldChild {
    pub fn stop(&mut self) {
        self.1.terminate();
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

fn tail(mut pipe: impl Read) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    while let Ok(count) = pipe.read(&mut buffer) {
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
        if bytes.len() > 16 * 1024 {
            bytes.drain(..bytes.len() - 16 * 1024);
        }
    }
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

#[derive(Clone, Debug)]
pub struct PreviewTrack {
    pub index: u32,
    pub ordinal: u32,
    pub kind: String,
    pub codec: String,
    pub label: String,
}
impl PreviewTrack {
    pub fn text_subtitle(&self) -> bool {
        self.kind == "subtitle"
            && matches!(
                self.codec.as_str(),
                "subrip" | "ass" | "ssa" | "mov_text" | "webvtt" | "text" | "microdvd"
            )
    }
}
pub fn inspect_tracks(path: &Path, cancel: &AtomicBool) -> Result<Vec<PreviewTrack>> {
    let mut command = Command::new(executable("ffprobe"));
    command
        .creation_flags(NO_WINDOW)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-show_entries",
            "stream=index,codec_type,codec_name:stream_tags=language,title",
            "-of",
            "json",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (child, guard) = crate::media_engine::spawn_unbudgeted(&mut command)?;
    let mut child = HeldChild(child, guard);
    let output = child
        .0
        .stdout
        .take()
        .ok_or("Preview track output is unavailable.")?;
    let errors = child
        .0
        .stderr
        .take()
        .ok_or("Preview track diagnostics are unavailable.")?;
    let read = thread::Builder::new()
        .name("preview-track-output".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let mut limited = output.take(256 * 1024 + 1);
            limited.read_to_end(&mut bytes).map(|_| bytes)
        })
        .map_err(|e| format!("Start preview track reader: {e}"))?;
    let errors = match thread::Builder::new()
        .name("preview-track-diagnostics".into())
        .spawn(move || tail(errors))
    {
        Ok(reader) => reader,
        Err(e) => {
            child.stop();
            let _ = read.join();
            return Err(format!("Start preview track diagnostic reader: {e}"));
        }
    };
    let start = Instant::now();
    let status = loop {
        if cancel.load(Ordering::Acquire) || start.elapsed() > Duration::from_secs(15) {
            child.stop();
            break None;
        }
        match child.0.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => {
                child.stop();
                break None;
            }
        }
    };
    child.stop();
    let bytes = read
        .join()
        .map_err(|_| "Preview track reader stopped unexpectedly.")?
        .map_err(|e| format!("Read preview tracks: {e}"))?;
    let errors = errors.join().unwrap_or_default();
    if cancel.load(Ordering::Acquire) {
        return Err("Preview superseded or stopped.".into());
    }
    if !status.is_some_and(|s| s.success()) {
        return Err(if errors.is_empty() {
            "Preview track inspection timed out or failed.".into()
        } else {
            format!("Preview track inspection failed. {errors}")
        });
    }
    if bytes.len() > 256 * 1024 {
        return Err("Preview track metadata exceeded its safe size limit.".into());
    }
    let data: Value =
        serde_json::from_slice(&bytes).map_err(|_| "Preview track metadata was invalid.")?;
    let mut audio = 0;
    let mut subtitles = 0;
    Ok(data["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|stream| {
            let index = u32::try_from(stream["index"].as_u64()?).ok()?;
            let kind = stream["codec_type"].as_str()?;
            let ordinal = match kind {
                "audio" => {
                    let n = audio;
                    audio += 1;
                    n
                }
                "subtitle" => {
                    let n = subtitles;
                    subtitles += 1;
                    n
                }
                _ => return None,
            };
            let codec = stream["codec_name"]
                .as_str()
                .unwrap_or("unknown")
                .to_owned();
            let language = stream["tags"]["language"].as_str().unwrap_or("und");
            let title = stream["tags"]["title"].as_str().unwrap_or("");
            Some(PreviewTrack {
                index,
                ordinal,
                kind: kind.into(),
                label: format!(
                    "{} · {} · {}{}",
                    ordinal + 1,
                    language,
                    codec,
                    if title.is_empty() {
                        String::new()
                    } else {
                        format!(" · {title}")
                    }
                ),
                codec,
            })
        })
        .collect())
}

#[derive(Clone, Copy)]
pub struct AudioSettings {
    pub position: f64,
    pub duration: f64,
    pub speed: f64,
    pub stream: Option<u32>,
}
pub fn audio_command(path: &Path, settings: AudioSettings) -> Result<Command> {
    if !settings.position.is_finite()
        || settings.position < 0.0
        || !settings.duration.is_finite()
        || settings.duration <= 0.0
        || !settings.speed.is_finite()
        || !(0.5..=2.0).contains(&settings.speed)
    {
        return Err(
            "Choose a valid audio position, duration and playback speed from 0.5× to 2×.".into(),
        );
    }
    let mut command = Command::new(executable("ffmpeg"));
    command
        .creation_flags(NO_WINDOW)
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-threads",
            "2",
            "-ss",
        ])
        .arg(format!("{:.9}", settings.position))
        .arg("-t")
        .arg(format!("{:.9}", settings.duration))
        .arg("-i")
        .arg(path)
        .args([
            "-map",
            &settings
                .stream
                .map(|index| format!("0:{index}"))
                .unwrap_or_else(|| "0:a:0".into()),
            "-vn",
            "-sn",
            "-dn",
            "-af",
            &format!(
                "aresample=48000:async=1:first_pts=0,atempo={:.6}",
                settings.speed
            ),
            "-ac",
            "2",
            "-ar",
            "48000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

pub struct AudioSession {
    child: HeldChild,
    worker: Option<JoinHandle<Result<()>>>,
    diagnostics: Option<JoinHandle<String>>,
    cancel: Arc<AtomicBool>,
    pub clock: Arc<AudioClock>,
    result: Option<Result<()>>,
    started: Instant,
    last_progress: Instant,
    last_position: f64,
    released: bool,
}
impl AudioSession {
    pub fn start(
        path: &Path,
        settings: AudioSettings,
        cancel: Arc<AtomicBool>,
        volume: Arc<AtomicU32>,
        gated: bool,
    ) -> Result<Self> {
        let (child, guard) =
            crate::media_engine::spawn_unbudgeted(&mut audio_command(path, settings)?)?;
        let mut child = HeldChild(child, guard);
        let output = child
            .0
            .stdout
            .take()
            .ok_or("The sound decoder has no PCM output.")?;
        let diagnostics = child
            .0
            .stderr
            .take()
            .ok_or("The sound decoder has no diagnostics.")?;
        let clock = Arc::new(AudioClock::default());
        if !gated {
            clock.release();
        }
        let worker_clock = Arc::clone(&clock);
        let worker_cancel = Arc::clone(&cancel);
        let worker = thread::Builder::new()
            .name("preview-audio-output".into())
            .spawn(move || {
                let result = audio_output::play(output, &worker_cancel, &worker_clock, &volume);
                worker_clock.finished.store(true, Ordering::Release);
                result
            })
            .map_err(|e| format!("Start preview sound output: {e}"))?;
        let diagnostics = match thread::Builder::new()
            .name("preview-audio-diagnostics".into())
            .spawn(move || tail(diagnostics))
        {
            Ok(worker) => worker,
            Err(e) => {
                cancel.store(true, Ordering::Release);
                child.stop();
                let _ = worker.join();
                return Err(format!("Start preview sound diagnostics: {e}"));
            }
        };
        Ok(Self {
            child,
            worker: Some(worker),
            diagnostics: Some(diagnostics),
            cancel,
            clock,
            result: None,
            started: Instant::now(),
            last_progress: Instant::now(),
            last_position: 0.0,
            released: false,
        })
    }
    pub fn poll(&mut self) -> Option<Result<()>> {
        if !self.released && self.clock.released.load(Ordering::Acquire) {
            self.released = true;
            self.last_progress = Instant::now();
        }
        let position = self.clock.seconds();
        if position > self.last_position {
            self.last_position = position;
            self.last_progress = Instant::now();
        }
        let starved = (!self.clock.ready.load(Ordering::Acquire)
            && self.started.elapsed() > Duration::from_secs(15))
            || (self.clock.ready.load(Ordering::Acquire)
                && self.clock.released.load(Ordering::Acquire)
                && self.last_progress.elapsed() > Duration::from_secs(15));
        if self.result.is_none()
            && starved
            && !self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
        {
            self.cancel.store(true, Ordering::Release);
            self.child.stop();
            self.result=Some(Err("Preview sound stopped advancing for 15 seconds. Playback was stopped to keep sound and pictures synchronised.".into()));
            return self.result.clone();
        }
        if self.worker.as_ref().is_some_and(|w| w.is_finished()) {
            self.child.stop();
            let result = self
                .worker
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err("Preview sound output stopped unexpectedly.".into()));
            let diagnostic = self
                .diagnostics
                .take()
                .and_then(|w| w.join().ok())
                .unwrap_or_default();
            self.result = Some(result.and_then(|()| {
                if diagnostic.is_empty() {
                    Ok(())
                } else {
                    Err(format!(
                        "Preview sound could not be fully decoded. {diagnostic}"
                    ))
                }
            }));
        }
        self.result.clone()
    }
}
impl Drop for AudioSession {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.child.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.diagnostics.take() {
            let _ = worker.join();
        }
    }
}

/// A single audio manager serialises stop/start requests away from the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioEndState {
    Unchanged,
    Complete,
    Short,
}

fn audio_end_decision(
    clock: Option<(u64, f64)>,
    generation: u64,
    active: bool,
    muted: bool,
    end: f64,
) -> AudioEndState {
    if muted || active {
        return AudioEndState::Unchanged;
    }
    let Some((_, position)) =
        clock.filter(|(version, position)| *version == generation && position.is_finite())
    else {
        return AudioEndState::Unchanged;
    };
    if end - position > 0.1 {
        AudioEndState::Short
    } else {
        AudioEndState::Complete
    }
}

type SharedClock = Arc<Mutex<Option<(Arc<AudioClock>, f64, f64, u64)>>>;
pub struct AudioPreview {
    commands: mpsc::Sender<Option<(PathBuf, AudioSettings, u64)>>,
    generation: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    clock: SharedClock,
    volume: Arc<AtomicU32>,
    error: Arc<Mutex<Option<String>>>,
    pending: Arc<AtomicU64>,
}
impl Default for AudioPreview {
    fn default() -> Self {
        let (commands, receiver) = mpsc::channel::<Option<(PathBuf, AudioSettings, u64)>>();
        let generation = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let clock = Arc::new(Mutex::new(None));
        let volume = Arc::new(AtomicU32::new(80));
        let error = Arc::new(Mutex::new(None));
        let pending = Arc::new(AtomicU64::new(0));
        let (
            worker_generation,
            worker_cancel,
            worker_clock,
            worker_volume,
            worker_error,
            worker_pending,
        ) = (
            Arc::clone(&generation),
            Arc::clone(&cancel),
            Arc::clone(&clock),
            Arc::clone(&volume),
            Arc::clone(&error),
            Arc::clone(&pending),
        );
        let _ = thread::Builder::new()
            .name("editor-audio-manager".into())
            .spawn(move || {
                while let Ok(request) = receiver.recv() {
                    let Some((path, settings, version)) = request else {
                        continue;
                    };
                    if worker_generation.load(Ordering::Acquire) != version {
                        worker_pending.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    worker_cancel.store(false, Ordering::Release);
                    let result = (|| -> Result<()> {
                        let _pins = pin_input(&path)?;
                        if worker_generation.load(Ordering::Acquire) != version {
                            return Ok(());
                        }
                        let mut audio = AudioSession::start(
                            &path,
                            settings,
                            Arc::clone(&worker_cancel),
                            Arc::clone(&worker_volume),
                            false,
                        )?;
                        *worker_clock.lock().unwrap_or_else(|e| e.into_inner()) = Some((
                            Arc::clone(&audio.clock),
                            settings.position,
                            settings.speed,
                            version,
                        ));
                        loop {
                            if worker_generation.load(Ordering::Acquire) != version
                                || worker_cancel.load(Ordering::Acquire)
                            {
                                break;
                            }
                            if let Some(result) = audio.poll() {
                                result?;
                                break;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                        Ok(())
                    })();
                    if worker_generation.load(Ordering::Acquire) == version
                        && let Err(error) = result
                    {
                        *worker_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
                    }
                    worker_pending.fetch_sub(1, Ordering::AcqRel);
                }
            });
        Self {
            commands,
            generation,
            cancel,
            clock,
            volume,
            error,
            pending,
        }
    }
}
impl AudioPreview {
    pub fn start_with(&mut self, input: &Path, settings: AudioSettings) -> Result<()> {
        self.stop();
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.pending.fetch_add(1, Ordering::AcqRel);
        if self
            .commands
            .send(Some((input.to_path_buf(), settings, generation)))
            .is_err()
        {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            return Err("The preview audio worker is unavailable.".into());
        }
        Ok(())
    }
    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.commands.send(None);
    }
    pub fn set_volume(&self, percent: u32) {
        self.volume.store(percent.min(100), Ordering::Release);
    }
    pub fn position(&self) -> Option<f64> {
        self.clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(_, _, _, version)| *version == self.generation.load(Ordering::Acquire))
            .map(|(clock, start, speed, _)| start + clock.seconds() * speed)
    }
    pub fn is_playing(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0
    }
    pub fn end_state(&self, end: f64, muted: bool) -> AudioEndState {
        let snapshot = self
            .clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(clock, start, speed, version)| (*version, start + clock.seconds() * speed));
        audio_end_decision(
            snapshot,
            self.generation.load(Ordering::Acquire),
            self.is_playing(),
            muted,
            end,
        )
    }
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}
impl Drop for AudioPreview {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoder_is_pcm_bounded_and_has_no_external_player() {
        let command = audio_command(
            Path::new("C:/preview.mp4"),
            AudioSettings {
                position: 3.0,
                duration: 8.0,
                speed: 1.5,
                stream: Some(2),
            },
        )
        .unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"0:2".into()));
        assert!(args.contains(&"pcm_s16le".into()));
        assert!(args.contains(&"file,pipe".into()));
        assert!(args.iter().any(|a| a.contains("atempo=1.500000")));
        assert!(!args.contains(&"-y".into()));
    }
    #[test]
    fn invalid_audio_clocks_are_rejected_before_spawn() {
        for speed in [f64::NAN, 0.0, 10.0] {
            assert!(
                audio_command(
                    Path::new("C:/preview.mp4"),
                    AudioSettings {
                        position: 0.0,
                        duration: 8.0,
                        speed,
                        stream: None
                    }
                )
                .is_err()
            );
        }
    }
    #[test]
    fn stale_audio_clock_cannot_move_a_new_generation() {
        let preview = AudioPreview::default();
        let clock = Arc::new(AudioClock::default());
        *preview.clock.lock().unwrap() = Some((clock, 12.0, 1.5, 7));
        preview.generation.store(8, Ordering::Release);
        assert!(preview.position().is_none());
        preview.generation.store(7, Ordering::Release);
        assert_eq!(preview.position(), Some(12.0));
    }
    #[test]
    fn audio_eof_decision_stops_short_audio_and_tolerates_a_final_fraction() {
        assert_eq!(
            audio_end_decision(Some((7, 7.0)), 7, false, false, 8.0),
            AudioEndState::Short
        );
        assert_eq!(
            audio_end_decision(Some((7, 7.96)), 7, false, false, 8.0),
            AudioEndState::Complete
        );
        assert_eq!(
            audio_end_decision(Some((7, 8.0)), 7, false, false, 8.0),
            AudioEndState::Complete
        );
        assert_eq!(
            audio_end_decision(Some((7, 3.0)), 8, false, false, 8.0),
            AudioEndState::Unchanged,
            "stale clock"
        );
        assert_eq!(
            audio_end_decision(Some((7, 3.0)), 7, true, false, 8.0),
            AudioEndState::Unchanged,
            "still playing"
        );
        assert_eq!(
            audio_end_decision(Some((7, 3.0)), 7, false, true, 8.0),
            AudioEndState::Unchanged,
            "muted preview"
        );
        assert_eq!(
            audio_end_decision(None, 7, false, false, 8.0),
            AudioEndState::Unchanged,
            "no audio track"
        );
    }
    #[test]
    fn generated_pcm_seek_and_speed_decode_without_opening_an_audio_device() {
        let root = std::env::temp_dir().join(format!(
            "generated-pcm-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let input = root.join("generated.wav");
        let length = audio_output::SAMPLE_RATE * 2 * 4;
        let mut wav = Vec::with_capacity(length as usize + 44);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(length + 36).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&192_000u32.to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&length.to_le_bytes());
        for frame in 0..96_000 {
            let sample =
                ((frame as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 2_000.0) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        fs::write(&input, wav).unwrap();
        let output = audio_command(
            &input,
            AudioSettings {
                position: 0.5,
                duration: 1.0,
                speed: 2.0,
                stream: Some(0),
            },
        )
        .unwrap()
        .output();
        let _ = fs::remove_file(input);
        let _ = fs::remove_dir(root);
        let output = output.expect("run generated PCM decoder");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let seconds = output.stdout.len() as f64 / (48_000.0 * 4.0);
        assert!(
            (0.45..=0.55).contains(&seconds),
            "decoded duration {seconds}"
        );
        assert!(output.stdout.iter().any(|byte| *byte != 0));
    }
}

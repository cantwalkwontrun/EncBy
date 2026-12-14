// Language: en-GB
// Completion audio is independent of processing, playback and shutdown.
use crate::themes::Checkbox;
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::os::windows::fs::OpenOptionsExt;
use std::{
    fs::{File, OpenOptions},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
type Result<T> = std::result::Result<T, String>;
const MAX_SOURCE: u64 = 8 * 1024 * 1024;
const MAX_PCM: u64 = 48_000 * 4 * 10;
const MAX_MANIFEST: u64 = 64 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);
const BUILTINS: [(&str, &str, &[u8]); 6] = [
    (
        "soft",
        "Soft Confirmation",
        include_bytes!("../assets/completion-sounds/soft.pcm"),
    ),
    (
        "clear",
        "Clear Confirmation",
        include_bytes!("../assets/completion-sounds/clear.pcm"),
    ),
    (
        "warm",
        "Warm Confirmation",
        include_bytes!("../assets/completion-sounds/warm.pcm"),
    ),
    (
        "bright",
        "Bright Confirmation",
        include_bytes!("../assets/completion-sounds/bright.pcm"),
    ),
    (
        "rise",
        "Short Rise",
        include_bytes!("../assets/completion-sounds/rise.pcm"),
    ),
    (
        "lift",
        "Gentle Lift",
        include_bytes!("../assets/completion-sounds/lift.pcm"),
    ),
];
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub selected: String,
    pub volume: u8,
    pub move_original: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            selected: "off".into(),
            volume: 60,
            move_original: true,
        }
    }
}
fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}
impl Settings {
    pub fn valid(&self) -> bool {
        self.volume <= 100
            && (self.selected == "off"
                || BUILTINS.iter().any(|x| x.0 == self.selected)
                || self.selected.strip_prefix("custom:").is_some_and(valid_id))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    id: String,
    name: String,
    extension: String,
    source_hash: String,
    source_len: u64,
    pcm_hash: String,
    pcm_len: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Library {
    language: String,
    schema_version: u32,
    entries: Vec<Entry>,
}
impl Default for Library {
    fn default() -> Self {
        Self {
            language: "en-GB".into(),
            schema_version: 1,
            entries: Vec::new(),
        }
    }
}
fn hash(bytes: &[u8]) -> Result<String> {
    crate::backend::hash_reader(&mut Cursor::new(bytes), &AtomicBool::new(false), |_| {})
}
fn valid_pcm(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len().is_multiple_of(4) && bytes.len() as u64 <= MAX_PCM
}
fn root() -> Result<PathBuf> {
    Ok(crate::preferences::data_root()?.join("notification-sounds"))
}
fn source_path(root: &Path, e: &Entry) -> PathBuf {
    root.join(format!("{}.source.{}", e.id, e.extension))
}
fn pcm_path(root: &Path, e: &Entry) -> PathBuf {
    root.join(format!("{}.pcm", e.id))
}
fn load(root: &Path) -> Result<(Library, Option<Vec<u8>>)> {
    let bytes = crate::preferences::read_document_bytes(&root.join("library.json"), MAX_MANIFEST)?;
    let library: Library = match &bytes {
        Some(b) => serde_json::from_slice(b)
            .map_err(|_| "The sound library cannot be read; existing sounds have been retained.")?,
        None => Library::default(),
    };
    if library.schema_version != 1 || library.language != "en-GB" || library.entries.len() > 32 {
        return Err(
            "The sound library version or size is unsupported; existing sounds have been retained."
                .into(),
        );
    }
    let mut ids = std::collections::HashSet::new();
    for e in &library.entries {
        if !valid_id(&e.id)
            || !ids.insert(e.id.to_ascii_lowercase())
            || !matches!(e.extension.as_str(), "wav" | "mp3" | "ogg" | "flac")
            || e.name.is_empty()
            || e.name.chars().count() > 80
            || e.name.chars().any(char::is_control)
            || e.source_len == 0
            || e.source_len > MAX_SOURCE
            || e.pcm_len == 0
            || e.pcm_len > MAX_PCM
            || e.pcm_len % 4 != 0
            || [&e.source_hash, &e.pcm_hash]
                .iter()
                .any(|h| h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(
                "The sound library contains an invalid record; existing sounds have been retained."
                    .into(),
            );
        }
    }
    Ok((library, bytes))
}
fn lease(root: &Path) -> Result<(Vec<File>, File)> {
    let pins =
        crate::preferences::pin_directories(root, true)?.ok_or("Sound storage is unavailable.")?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(0x0020_0000)
        .open(root.join(".library.lock"))
        .map_err(|_| {
            "The sound library is busy or unavailable. Try again after the current import finishes."
        })?;
    use std::os::windows::fs::MetadataExt;
    let meta = lock.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.file_attributes() & 0x400 != 0 {
        return Err("Sound storage cannot contain links.".into());
    }
    Ok((pins, lock))
}
fn save(root: &Path, library: &Library, expected: &Option<Vec<u8>>) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(library).map_err(|e| e.to_string())?;
    crate::preferences::save_document_bytes(&root.join("library.json"), &bytes, MAX_MANIFEST, |p| {
        if &crate::preferences::read_document_bytes(p, MAX_MANIFEST)? != expected {
            return Err("The sound library changed. Refresh before trying again.".into());
        }
        Ok(())
    })
}
// Keep the verified identity exclusive until registration and source retirement
// finish. Readback followed by closing the handle would leave a replacement gap.
fn write_new(path: &Path, bytes: &[u8]) -> Result<File> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(0x00200000)
        .open(path)
        .map_err(|e| format!("Create managed sound: {e}"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("Save managed sound: {e}"))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("Read managed sound: {e}"))?;
    let mut verified = Vec::new();
    Read::by_ref(&mut file)
        .take(bytes.len() as u64 + 1)
        .read_to_end(&mut verified)
        .map_err(|e| format!("Read managed sound: {e}"))?;
    if verified != bytes {
        return Err(
            "The imported sound failed its read-back check. The original was retained.".into(),
        );
    }
    Ok(file)
}
fn normalise(pcm: &mut [u8]) {
    let peak = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|x| i16::from_le_bytes([x[0], x[1]]) as i32)
        .map(i32::abs)
        .max()
        .unwrap_or(0)
        .max(10_000);
    let frames = pcm.len() / 4;
    for (i, frame) in pcm.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let fade = (i.min(frames.saturating_sub(i + 1)).min(480)) as i64;
        for sample in frame.as_chunks_mut::<2>().0 {
            let v = i16::from_le_bytes([sample[0], sample[1]]) as i64;
            sample
                .copy_from_slice(&((v * 10_000 * fade / (peak as i64 * 480)) as i16).to_le_bytes());
        }
    }
}
fn decode(bytes: &[u8], format: &str) -> Result<Vec<u8>> {
    let mut command = Command::new(crate::backend::executable("ffmpeg"));
    command
        .args([
            "-v",
            "error",
            "-nostdin",
            "-xerror",
            "-threads",
            "1",
            "-protocol_whitelist",
            "pipe",
            "-f",
            format,
            "-i",
            "pipe:0",
            "-map",
            "0:a:0",
            "-vn",
            "-t",
            "10.1",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-threads",
            "1",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::owned_process::OwnedProcess::spawn(
        &mut command,
        0x08000000 | 0x00004000,
    )
    .map_err(|error| {
        format!("Start sound decoder: {error}. FFmpeg must be available in the runtime tools.")
    })?;
    let input = bytes.to_vec();
    let mut stdin = child
        .take_stdin()
        .ok_or("Sound decoder input is unavailable.")?;
    let writer = thread::spawn(move || stdin.write_all(&input));
    let stdout = child
        .take_stdout()
        .ok_or("Sound decoder output is unavailable.")?;
    let reader = thread::spawn(move || {
        let mut pcm = Vec::new();
        stdout.take(MAX_PCM + 4).read_to_end(&mut pcm).map(|_| pcm)
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                break Err("Sound import timed out or failed; the original was retained.");
            }
        }
    };
    // A launcher may exit while descendants retain either pipe. End the private
    // process tree before joining readers, on successful exit as well as errors.
    child.terminate_tree();
    let _ = writer.join();
    let pcm = reader
        .join()
        .map_err(|_| "The sound decoder stopped unexpectedly.")?
        .map_err(|_| "The sound could not be read.")?;
    if !status?.success() || !valid_pcm(&pcm) {
        return Err("Choose a valid audio clip no longer than 10 seconds and no larger than 8 MiB. The original was retained.".into());
    }
    let mut pcm = pcm;
    normalise(&mut pcm);
    Ok(pcm)
}
fn import_with(
    root: &Path,
    path: &Path,
    move_original: bool,
    decoder: impl FnOnce(&[u8], &str) -> Result<Vec<u8>>,
) -> Result<(Library, String, String)> {
    if !path.is_absolute() {
        return Err("Choose an absolute sound location.".into());
    }
    let lower = |p: &Path| {
        p.components()
            .map(|x| x.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
    };
    let managed_alias = match (std::fs::canonicalize(path), std::fs::canonicalize(root)) {
        (Ok(source), Ok(storage)) => lower(&source).starts_with(&lower(&storage)),
        _ => false,
    };
    if lower(path).starts_with(&lower(root)) || managed_alias {
        return Err("This sound is already in app storage.".into());
    }
    let extension = path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "wav" | "mp3" | "ogg" | "flac") {
        return Err("Choose a WAV, MP3, OGG or FLAC sound.".into());
    }
    let original = crate::preferences::read_document_bytes(path, MAX_SOURCE)?
        .filter(|b| !b.is_empty())
        .ok_or("The selected sound is unavailable or empty.")?;
    let pcm = decoder(&original, &extension)?;
    if !valid_pcm(&pcm) {
        return Err("The prepared sound is empty or too long.".into());
    }
    let _lease = lease(root)?;
    let (mut library, expected) = load(root)?;
    if library.entries.len() >= 32 {
        return Err("The sound library is full. Remove an unused custom sound first.".into());
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let id = format!(
        "{:032x}",
        stamp
            ^ ((std::process::id() as u128) << 64)
            ^ SEQUENCE.fetch_add(1, Ordering::Relaxed) as u128
    );
    let name: String = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let entry = Entry {
        id: id.clone(),
        name: if name.trim().is_empty() {
            "Imported Sound".into()
        } else {
            name
        },
        extension,
        source_hash: hash(&original)?,
        source_len: original.len() as u64,
        pcm_hash: hash(&pcm)?,
        pcm_len: pcm.len() as u64,
    };
    let source = source_path(root, &entry);
    let prepared = pcm_path(root, &entry);
    let source_guard = write_new(&source, &original)?;
    let prepared_guard = match write_new(&prepared, &pcm) {
        Ok(guard) => guard,
        Err(error) => {
            drop(source_guard);
            let _ = crate::preferences::remove_document_matching(&source, &original, MAX_SOURCE);
            return Err(error);
        }
    };
    library.entries.push(entry);
    if let Err(error) = save(root, &library, &expected) {
        drop(prepared_guard);
        drop(source_guard);
        let _ = crate::preferences::remove_document_matching(&source, &original, MAX_SOURCE);
        let _ = crate::preferences::remove_document_matching(&prepared, &pcm, MAX_PCM);
        return Err(error);
    }
    let message = if move_original {
        match crate::preferences::remove_document_matching(path,&original,MAX_SOURCE){Ok(())=>"Sound moved into app storage.".into(),Err(_)=>"Sound imported. The original was retained because it changed or could not be removed.".into()}
    } else {
        "Sound copied into app storage.".into()
    };
    drop(prepared_guard);
    drop(source_guard);
    Ok((library, format!("custom:{id}"), message))
}
fn checked_file(path: &Path, len: u64, digest: &str, maximum: u64) -> Result<Option<Vec<u8>>> {
    let bytes = crate::preferences::read_document_bytes(path, maximum)?;
    if let Some(b) = &bytes
        && (b.len() as u64 != len || !hash(b)?.eq_ignore_ascii_case(digest))
    {
        return Err("A managed sound changed. It has been retained for review.".into());
    }
    Ok(bytes)
}
fn remove(root: &Path, id: &str) -> Result<Library> {
    if !valid_id(id) {
        return Err("Invalid sound selection.".into());
    }
    let _lease = lease(root)?;
    let (mut library, expected) = load(root)?;
    let e = library
        .entries
        .iter()
        .find(|e| e.id == id)
        .ok_or("The selected sound is no longer available.")?
        .clone();
    let original = checked_file(
        &source_path(root, &e),
        e.source_len,
        &e.source_hash,
        MAX_SOURCE,
    )?;
    let pcm = checked_file(&pcm_path(root, &e), e.pcm_len, &e.pcm_hash, MAX_PCM)?;
    // Validate both before removing either. Missing files permit stale-entry cleanup.
    if let Some(bytes) = original {
        crate::preferences::remove_document_matching(&source_path(root, &e), &bytes, MAX_SOURCE)?;
    }
    if let Some(bytes) = pcm {
        crate::preferences::remove_document_matching(&pcm_path(root, &e), &bytes, MAX_PCM)?;
    }
    library.entries.retain(|e| e.id != id);
    save(root, &library, &expected)?;
    Ok(library)
}
fn resolve(settings: &Settings) -> Result<Vec<u8>> {
    if let Some(b) = BUILTINS.iter().find(|b| b.0 == settings.selected) {
        return Ok(b.2.to_vec());
    }
    let root = root()?;
    let (library, _) = load(&root)?;
    let id = settings
        .selected
        .strip_prefix("custom:")
        .ok_or("Choose a completion sound first.")?;
    let e = library
        .entries
        .iter()
        .find(|e| e.id == id)
        .ok_or("The selected completion sound is unavailable. Select another sound or Off.")?;
    checked_file(&pcm_path(&root, e), e.pcm_len, &e.pcm_hash, MAX_PCM)?.ok_or_else(|| {
        "The selected completion sound is missing. Select another sound or Off.".into()
    })
}
fn silent() -> bool {
    cfg!(test)
        || std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_some()
        || std::env::args().any(|a| a.contains("self-test"))
}
struct Player {
    cancel: Arc<AtomicBool>,
    volume: Arc<AtomicU32>,
    thread: thread::JoinHandle<Result<()>>,
}
enum Task {
    Loaded(Result<Library>),
    Imported(Result<(Library, String, String)>),
    Removed(Result<Library>),
    Cancelled,
}
#[derive(Default)]
pub struct SoundUi {
    library: Option<Library>,
    task: Option<mpsc::Receiver<Task>>,
    player: Option<Player>,
    message: Option<String>,
    confirm: Option<String>,
}
impl Drop for SoundUi {
    fn drop(&mut self) {
        self.stop();
    }
}
impl SoundUi {
    pub fn stop(&mut self) {
        if let Some(p) = self.player.take() {
            p.cancel.store(true, Ordering::Release);
        }
    }
    pub fn notify(&mut self, settings: &Settings) {
        if settings.selected == "off" || settings.volume == 0 {
            return;
        }
        self.stop();
        let settings = settings.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let volume = Arc::new(AtomicU32::new(settings.volume as u32));
        let c = cancel.clone();
        let v = volume.clone();
        let thread = thread::spawn(move || {
            let pcm = resolve(&settings)?;
            if !silent() && !c.load(Ordering::Acquire) {
                let clock = crate::audio_output::AudioClock::default();
                clock.release();
                crate::audio_output::play(Cursor::new(pcm), &c, &clock, &v)?;
            }
            Ok(())
        });
        self.player = Some(Player {
            cancel,
            volume,
            thread,
        });
    }
    fn task(&mut self, work: impl FnOnce() -> Task + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        self.task = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(work());
        });
    }
    pub fn poll(&mut self, ctx: &egui::Context, settings: &mut Settings) {
        if let Some(p) = &self.player {
            p.volume.store(settings.volume as u32, Ordering::Release);
        }
        if self.player.as_ref().is_some_and(|p| p.thread.is_finished())
            && let Some(p) = self.player.take()
        {
            match p.thread.join() {
                Ok(Err(e)) => self.message = Some(format!("Completion sound: {e}")),
                Err(_) => {
                    self.message = Some(
                        "Completion sound stopped unexpectedly. Processing is unaffected.".into(),
                    )
                }
                _ => {}
            }
        }
        let result = self.task.as_ref().map(|rx| rx.try_recv());
        if let Some(result) = result {
            match result {
                Ok(task) => {
                    self.task = None;
                    match task {
                        Task::Loaded(r) => match r {
                            Ok(l) => self.library = Some(l),
                            Err(e) => {
                                self.library = Some(Library::default());
                                self.message = Some(e);
                            }
                        },
                        Task::Imported(r) => match r {
                            Ok((l, id, message)) => {
                                self.library = Some(l);
                                settings.selected = id;
                                self.message = Some(message);
                            }
                            Err(e) => self.message = Some(e),
                        },
                        Task::Removed(r) => match r {
                            Ok(l) => {
                                self.library = Some(l);
                                settings.selected = "off".into();
                                self.message = Some("Custom sound removed.".into());
                            }
                            Err(e) => self.message = Some(e),
                        },
                        Task::Cancelled => {}
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.task = None;
                    self.message=Some("The sound operation stopped unexpectedly. Existing settings are unchanged.".into());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.task.is_some() || self.player.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
    pub fn show(&mut self, ui: &mut egui::Ui, settings: &mut Settings) {
        if self.library.is_none() && self.task.is_none() {
            self.task(|| Task::Loaded(root().and_then(|r| load(&r).map(|x| x.0))));
        }
        let mut choices = vec![("off".to_string(), "Off".to_string())];
        choices.extend(BUILTINS.iter().map(|x| (x.0.into(), x.1.into())));
        if let Some(l) = &self.library {
            choices.extend(
                l.entries
                    .iter()
                    .map(|e| (format!("custom:{}", e.id), e.name.clone())),
            );
        }
        let old = settings.selected.clone();
        egui::ComboBox::from_id_salt("completion-sound-choice").selected_text(choices.iter().find(|x|x.0==settings.selected).map(|x|x.1.as_str()).unwrap_or("Unavailable custom sound")).width((ui.available_width()-32.0).clamp(80.0,280.0)).truncate().show_ui(ui,|ui|{for(id,label)in choices{ui.selectable_value(&mut settings.selected,id,label);}}).response.on_hover_text("Play once when a manual compression, integrity or media batch finishes, including results needing review. Pausing, cancelling, individual files and continuous watch folders remain silent.");
        if old != settings.selected {
            self.confirm = None;
            self.stop();
        }
        ui.add(
            egui::Slider::new(&mut settings.volume, 0..=100)
                .text("Volume")
                .suffix("%"),
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    settings.selected != "off" && settings.volume > 0,
                    egui::Button::new("Preview"),
                )
                .clicked()
            {
                self.notify(settings);
            }
            if ui
                .add_enabled(self.player.is_some(), egui::Button::new("Stop Sound"))
                .clicked()
            {
                self.stop();
            }
        });
        ui.add_enabled_ui(self.task.is_none(),|ui|{
   ui.add(Checkbox::new(&mut settings.move_original,"Move Original Into App Storage")).on_hover_text("Untick to copy instead. Moving removes the original only after the managed copy has been verified and registered.");
   if ui.button("Add Sound…").on_hover_text("WAV, MP3, OGG or FLAC. Maximum 10 seconds and 8 MiB. Imported sounds are stored locally with the app data.").clicked(){let moving=settings.move_original;self.task(move||{match rfd::FileDialog::new().set_title("Add Completion Sound").add_filter("Audio",&["wav","mp3","ogg","flac"]).pick_file(){Some(path)=>Task::Imported(root().and_then(|r|import_with(&r,&path,moving,decode))),None=>Task::Cancelled}});}
   if let Some(id)=settings.selected.strip_prefix("custom:")&& ui.button("Remove Custom Sound…").clicked(){self.confirm=Some(id.into());}
  });
        if let Some(id) = self.confirm.clone() {
            ui.group(|ui| {
                ui.label("Remove the app-managed original and playback copy? Select Off to disable the sound without deleting it.");
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(self.task.is_none(), egui::Button::new("Remove Sound")).clicked() {
                        self.confirm = None;
                        self.stop();
                        self.task(move || Task::Removed(root().and_then(|r| remove(&r, &id))));
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm = None;
                    }
                });
            });
        }
        if self.task.is_some() {
            ui.horizontal(|ui| {
                crate::pixel_activity::show(ui);
                ui.label("Updating sound library…");
            });
        }
        if let Some(message) = self.message.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.label(message);
                if ui.small_button("Dismiss").clicked() {
                    self.message = None;
                }
            });
        }
        ui.small("Sound information").on_hover_text("Six bundled sounds by Kenney, released under CC0. Licence details are included in About. Imported audio is volume-balanced for playback; the stored original remains unchanged. Notification volume does not alter system volume.");
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "encby-sound-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn pcm() -> Vec<u8> {
        vec![1; 1920]
    }
    #[test]
    fn defaults_are_silent_and_keys_are_bounded() {
        let mut s = Settings::default();
        assert!(s.valid());
        assert_eq!(s.selected, "off");
        s.selected = "custom:../../escape".into();
        assert!(!s.valid());
        s.selected = "soft".into();
        s.volume = 101;
        assert!(!s.valid());
        assert!(silent());
    }
    #[test]
    fn bundled_sounds_are_short_stereo_and_volume_bounded() {
        for (_, _, pcm) in BUILTINS {
            assert!(valid_pcm(pcm));
            assert!(pcm.len() < 192000);
            assert!(
                pcm.as_chunks::<2>()
                    .0
                    .iter()
                    .all(|s| (i16::from_le_bytes([s[0], s[1]]) as i32).abs() <= 10000)
            );
        }
    }
    #[test]
    fn copying_preserves_original_and_registers_verified_data() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let r = f.0.join("app");
        let (l, _, _) = import_with(&r, &p, false, |_, _| Ok(pcm())).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"original");
        let e = &l.entries[0];
        assert_eq!(std::fs::read(source_path(&r, e)).unwrap(), b"original");
        assert_eq!(load(&r).unwrap().0.entries.len(), 1);
    }
    #[test]
    fn moving_removes_source_only_after_registration() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let r = f.0.join("app");
        let (l, _, _) = import_with(&r, &p, true, |_, _| Ok(pcm())).unwrap();
        assert!(!p.exists());
        assert_eq!(
            std::fs::read(source_path(&r, &l.entries[0])).unwrap(),
            b"original"
        );
        assert_eq!(load(&r).unwrap().0.entries.len(), 1);
    }
    #[test]
    fn verified_managed_copy_stays_protected_until_retirement_finishes() {
        let f = Fixture::new();
        let p = f.0.join("managed.wav");
        let guard = write_new(&p, b"verified original").unwrap();
        assert!(std::fs::write(&p, b"replacement").is_err());
        assert!(std::fs::remove_file(&p).is_err());
        drop(guard);
        assert_eq!(std::fs::read(&p).unwrap(), b"verified original");
        std::fs::write(&p, b"replacement").unwrap();
    }
    #[test]
    fn changed_source_is_retained_after_import() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let (l, _, message) = import_with(&f.0.join("app"), &p, true, |_, _| {
            std::fs::write(&p, b"changed").unwrap();
            Ok(pcm())
        })
        .unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"changed");
        assert!(message.contains("retained"));
        assert_eq!(l.entries.len(), 1);
    }
    #[test]
    fn decode_failure_does_not_create_library_or_remove_source() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let r = f.0.join("app");
        assert!(import_with(&r, &p, true, |_, _| Err("bad".into())).is_err());
        assert!(p.exists());
        assert!(!r.exists());
    }
    #[test]
    fn future_library_is_retained_and_blocks_move() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let r = f.0.join("app");
        std::fs::create_dir(&r).unwrap();
        let bytes = br#"{"language":"en-GB","schema_version":99,"entries":[]}"#;
        std::fs::write(r.join("library.json"), bytes).unwrap();
        assert!(import_with(&r, &p, true, |_, _| Ok(pcm())).is_err());
        assert!(p.exists());
        assert_eq!(std::fs::read(r.join("library.json")).unwrap(), bytes);
    }
    #[test]
    fn changed_managed_sound_blocks_removal() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let r = f.0.join("app");
        let (l, _, _) = import_with(&r, &p, false, |_, _| Ok(pcm())).unwrap();
        let e = &l.entries[0];
        std::fs::write(pcm_path(&r, e), b"changed").unwrap();
        assert!(remove(&r, &e.id).is_err());
        assert!(source_path(&r, e).exists());
        assert!(p.exists());
    }
    #[test]
    fn library_lease_excludes_concurrent_writers() {
        let f = Fixture::new();
        let _first = lease(&f.0).unwrap();
        assert!(lease(&f.0).is_err());
    }
    #[test]
    fn managed_sources_cannot_be_imported_again() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        assert!(import_with(&f.0, &p, true, |_, _| panic!("must reject before decoding")).is_err());
        assert!(p.exists());
    }
    #[test]
    fn canonical_managed_alias_is_rejected_before_decoding_or_moving() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let alias = std::fs::canonicalize(&p).unwrap();
        assert!(
            import_with(&f.0, &alias, true, |_, _| panic!(
                "must reject managed alias"
            ))
            .is_err()
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"original");
    }
    #[test]
    fn interrupted_removal_can_finish_without_touching_unrelated_files() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let r = f.0.join("app");
        let (library, _, _) = import_with(&r, &p, false, |_, _| Ok(pcm())).unwrap();
        let entry = &library.entries[0];
        std::fs::remove_file(source_path(&r, entry)).unwrap();
        assert!(remove(&r, &entry.id).unwrap().entries.is_empty());
        assert!(!pcm_path(&r, entry).exists());
        assert_eq!(std::fs::read(&p).unwrap(), b"original");
    }
    #[test]
    fn removal_deletes_only_registered_copies() {
        let f = Fixture::new();
        let p = f.0.join("tone.wav");
        std::fs::write(&p, b"original").unwrap();
        let r = f.0.join("app");
        let (l, _, _) = import_with(&r, &p, false, |_, _| Ok(pcm())).unwrap();
        assert!(remove(&r, &l.entries[0].id).unwrap().entries.is_empty());
        assert!(p.exists());
    }
    #[test]
    fn settings_accept_old_documents_and_round_trip() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, Settings::default());
        assert_eq!(
            serde_json::from_slice::<Settings>(&serde_json::to_vec(&s).unwrap()).unwrap(),
            s
        );
    }
    #[test]
    fn actual_decoder_accepts_generated_wav_without_playback() {
        let samples = vec![0u8; 4800 * 4];
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + samples.len() as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(48000u32.to_le_bytes());
        wav.extend(192000u32.to_le_bytes());
        wav.extend(4u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend((samples.len() as u32).to_le_bytes());
        wav.extend(samples);
        let output = decode(&wav, "wav").unwrap();
        assert_eq!(output.len(), 19200);
        assert!(output.iter().all(|x| *x == 0));
        assert!(decode(b"invalid sound", "wav").is_err());
    }
    #[test]
    fn sound_controls_fit_narrow_settings_at_both_zoom_levels() {
        for zoom in [1.0, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let mut state = SoundUi::default();
            state.library = Some(Library::default());
            let mut settings = Settings::default();
            let result = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(360.0, 750.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(320.0, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                let right = ui.max_rect().right();
                                state.show(ui, &mut settings);
                                assert!(
                                    ui.min_rect().right() <= right + 0.5,
                                    "sound controls overflow at {zoom}: {:?}, limit {right}",
                                    ui.min_rect()
                                );
                            },
                        );
                    });
                },
            );
            assert!(!result.shapes.is_empty());
            assert_eq!(settings.selected, "off");
            assert!(state.player.is_none());
        }
    }
    #[test]
    fn off_never_starts_player_and_preview_uses_own_cancellation() {
        let mut state = SoundUi::default();
        state.notify(&Settings::default());
        assert!(state.player.is_none());
        let settings = Settings {
            selected: "soft".into(),
            ..Default::default()
        };
        state.notify(&settings);
        let cancel = state.player.as_ref().unwrap().cancel.clone();
        state.stop();
        assert!(cancel.load(Ordering::Acquire));
    }
}

// Language: en-GB
//! Opt-in, non-destructive watched folders. Stability is not proof of download completion.
use crate::media_engine::{self, EncodeConfig, JobSpec, Operation, SubtitleTrackRef};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;
const STORE_NAME: &str = "watch-folders-en-GB.json";
const MAX_STORE: u64 = 16 * 1024 * 1024;
const MAX_RECEIPT: u64 = 16 * 1024;
const MAX_PENDING: usize = 20_000;
const MAX_SCAN_ENTRIES: usize = 100_000;
const MAX_OBSERVATIONS: usize = 50_000;
const MAX_HANDLED: usize = 100_000;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum WatchMode {
    #[default]
    QueueForReview,
    AutoProcessCopies,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PendingState {
    Review,
    Ready,
    Processing,
    Complete,
    Failed,
    Skipped,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchProfile {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub source: PathBuf,
    pub output: PathBuf,
    #[serde(default = "legacy_output_scope")]
    pub output_scope: String,
    pub recursive: bool,
    pub settle_seconds: u64,
    pub mode: WatchMode,
    pub encode: EncodeConfig,
    pub omit_auxiliary_data_tracks: bool,
    pub container: String,
    pub work_root: PathBuf,
    pub reserve_bytes: u64,
}
impl Default for WatchProfile {
    fn default() -> Self {
        Self {
            id: unique_id(),
            name: "Watch Folder".into(),
            enabled: false,
            source: PathBuf::new(),
            output: PathBuf::new(),
            output_scope: "source-root".into(),
            recursive: true,
            settle_seconds: 120,
            mode: WatchMode::QueueForReview,
            encode: EncodeConfig::default(),
            omit_auxiliary_data_tracks: false,
            container: "mkv".into(),
            work_root: PathBuf::new(),
            reserve_bytes: 20 * 1024 * 1024 * 1024,
        }
    }
}
fn legacy_output_scope() -> String {
    "legacy".into()
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Fingerprint {
    pub bytes: u64,
    pub modified_ns: u128,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingItem {
    pub id: String,
    pub profile_id: String,
    pub input: PathBuf,
    pub output: PathBuf,
    pub fingerprint: Fingerprint,
    pub state: PendingState,
    pub message: String,
    pub output_bytes: Option<u64>,
    // Snapshot prevents later profile edits silently changing an approved operation.
    profile: WatchProfile,
}
impl PendingItem {
    pub(crate) fn profile_snapshot(&self) -> &WatchProfile {
        &self.profile
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Observation {
    fingerprint: Fingerprint,
    stable_since: u64,
}
#[derive(Deserialize)]
struct StoreDocument {
    #[serde(rename = "Language")]
    language: String,
    #[serde(rename = "SchemaVersion")]
    schema: u32,
    profiles: Vec<WatchProfile>,
    pending: Vec<PendingItem>,
    observations: HashMap<String, Observation>,
    #[serde(default)]
    handled: HashSet<String>,
}
// Borrow large collections when serialising. A capacity check can supply
// just the changed rows and borrow every other pending entry.
#[derive(Serialize)]
struct StoreSnapshot<'a, T> {
    #[serde(rename = "Language")]
    language: &'static str,
    #[serde(rename = "SchemaVersion")]
    schema: u32,
    profiles: &'a [WatchProfile],
    pending: T,
    observations: &'a HashMap<String, Observation>,
    handled: &'a HashSet<String>,
}
#[derive(Clone)]
pub struct WatchStore {
    pub profiles: Vec<WatchProfile>,
    pub pending: Vec<PendingItem>,
    pub warning: Option<String>,
    observations: HashMap<String, Observation>,
    handled: HashSet<String>,
    handled_limit: usize,
    root: PathBuf,
    // Shared with preparation snapshots so a second window cannot take ownership
    // while the first window still has a worker using its queue snapshot.
    _ownership: Option<Arc<File>>,
}
pub(crate) struct ApprovalCheck {
    id: String,
    snapshot: Option<Vec<u8>>,
    result: Result<()>,
}

fn approval_state(state: PendingState) -> bool {
    matches!(
        state,
        PendingState::Review | PendingState::Failed | PendingState::Ready
    )
}

impl Default for WatchStore {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
            pending: Vec::new(),
            warning: None,
            observations: HashMap::new(),
            handled: HashSet::new(),
            handled_limit: MAX_HANDLED,
            root: default_root().unwrap_or_default(),
            _ownership: None,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub enum ScriptKind {
    WatchFolder,
    CompletionHook,
}
#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    #[serde(rename = "Language")]
    language: String,
    schema: u32,
    profile_id: String,
    path: PathBuf,
    fingerprint: Option<Fingerprint>,
}
#[derive(Default)]
struct Inbox {
    observations: HashMap<String, Observation>,
    receipts: Vec<File>,
    accepted: usize,
    warning: Option<String>,
}

pub struct ScanReport {
    receipts: Vec<File>,
    original_observations: HashMap<String, Observation>,
    scanned_profiles: Vec<WatchProfile>,
    continuations: HashMap<String, ProfileScan>,
    observations: HashMap<String, Observation>,
    items: Vec<PendingItem>,
    pub warnings: Vec<String>,
    retired_history: Vec<(WatchProfile, HashSet<String>)>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn unique_id() -> String {
    format!(
        "{:x}-{:x}-{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
fn default_root() -> Result<PathBuf> {
    let root = std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join(crate::APP_NAME))
        })
        .ok_or("Local application data is unavailable.")?;
    absolute(&root)?;
    Ok(root)
}
fn absolute(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|p| matches!(p, Component::ParentDir | Component::CurDir))
    {
        return Err("An absolute location without parent-directory components is required.".into());
    }
    if path.to_string_lossy().contains(['\0', '\n', '\r']) {
        return Err("A location contains unsupported control characters.".into());
    }
    Ok(())
}
fn is_link(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}
fn no_links(path: &Path) -> Result<()> {
    absolute(path)?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        // Windows canonical paths use a verbatim prefix. The prefix alone
        // (for example a verbatim drive without its root separator) is not a
        // filesystem location and must not be inspected before RootDir.
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if is_link(&meta) => {
                return Err(
                    "Linked or redirected locations are excluded from watched folders.".into(),
                );
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("A watched-folder location cannot be inspected.".into()),
        }
    }
    Ok(())
}
fn projected(path: &Path) -> Result<PathBuf> {
    no_links(path)?;
    let mut existing = path.to_path_buf();
    let mut suffix = Vec::new();
    while !existing.exists() {
        suffix.push(
            existing
                .file_name()
                .ok_or("The location has no existing parent.")?
                .to_os_string(),
        );
        if !existing.pop() {
            return Err("The location has no existing parent.".into());
        }
    }
    let mut result = fs::canonicalize(existing).map_err(|_| "The location cannot be resolved.")?;
    for part in suffix.into_iter().rev() {
        result.push(part);
    }
    Ok(result)
}
fn key(path: &Path) -> String {
    #[cfg(windows)]
    {
        path.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}
fn within(path: &Path, folder: &Path) -> bool {
    #[cfg(windows)]
    {
        let p = key(path);
        let f = key(folder);
        p == f || p.starts_with(&format!("{}\\", f.trim_end_matches('\\')))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(folder)
    }
}
fn overlaps(a: &Path, b: &Path) -> bool {
    within(a, b) || within(b, a)
}
fn video(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| !name.to_string_lossy().starts_with('.'))
        && crate::backend::has_video_extension(path)
}
fn fingerprint(path: &Path) -> Result<Fingerprint> {
    no_links(path)?;
    let meta = fs::metadata(path).map_err(|_| "A watched source is unavailable.")?;
    if !meta.is_file() || meta.len() == 0 || !video(path) {
        return Err("Only non-empty supported video files can be queued.".into());
    }
    fingerprint_from_metadata(&meta)
}

fn fingerprint_from_metadata(meta: &fs::Metadata) -> Result<Fingerprint> {
    let modified_ns = meta
        .modified()
        .map_err(|_| "A source modification time is unavailable.")?
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "A source modification time is invalid.")?
        .as_nanos();
    Ok(Fingerprint {
        bytes: meta.len(),
        modified_ns,
    })
}
fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    no_links(path)?;
    let mut file = File::open(path).map_err(|_| "Saved watched-folder data cannot be read.")?;
    if !file
        .metadata()
        .map_err(|_| "Saved data cannot be inspected.")?
        .is_file()
    {
        return Err("Saved data is not an ordinary file.".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Saved data cannot be read.")?;
    if bytes.len() as u64 > limit {
        return Err("Saved watched-folder data exceeds the safety limit.".into());
    }
    Ok(bytes)
}
fn atomic_write(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    no_links(path)?;
    let parent = path
        .parent()
        .ok_or("The destination has no parent folder.")?;
    fs::create_dir_all(parent)
        .map_err(|_| "The watched-folder data location cannot be created.")?;
    no_links(parent)?;
    if !replace && path.exists() {
        return Err("The destination already exists; existing data is retained.".into());
    }
    let temporary = parent.join(format!(".watch-{}.tmp", unique_id()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|_| "Temporary data cannot be created.")?;
        file.write_all(bytes)
            .map_err(|_| "Watched-folder data cannot be written.")?;
        file.sync_all()
            .map_err(|_| "Watched-folder data cannot be flushed.")?;
        drop(file);
        if replace {
            #[cfg(windows)]
            {
                use std::os::windows::ffi::OsStrExt;
                #[link(name = "kernel32")]
                unsafe extern "system" {
                    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
                }
                let from: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
                let to: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
                if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 1 | 8) } == 0 {
                    return Err("Watched-folder data could not be published atomically.".into());
                }
            }
            #[cfg(not(windows))]
            {
                fs::rename(&temporary, path)
                    .map_err(|_| "Watched-folder data could not be published atomically.")?;
            }
        } else {
            // A hard link is a no-clobber atomic publication on the same volume.
            fs::hard_link(&temporary, path)
                .map_err(|_| "The destination exists or cannot be published safely.")?;
            let _ = fs::remove_file(&temporary);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

impl WatchStore {
    pub fn load_default() -> Result<Self> {
        Self::open_at(&default_root()?)
    }
    pub fn load_gui_default() -> Result<Self> {
        Self::open_gui_at(&default_root()?)
    }
    fn open_gui_at(root: &Path) -> Result<Self> {
        no_links(root)?;
        fs::create_dir_all(root)
            .map_err(|_| "The watched-folder data location cannot be created.")?;
        no_links(root)?;
        let path = root.join("watch-owner.lock");
        no_links(&path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // One GUI owner, automatically released even after a crash. Inbox
            // submissions use independent receipts and do not open this handle.
            options.share_mode(0).custom_flags(0x04000000);
        }
        let file = options.open(&path).map_err(|_| {
            "Watched-folder storage is already in use or cannot be locked. Monitoring and saving are disabled in this window."
        })?;
        #[cfg(not(windows))]
        file.try_lock().map_err(|_| {
            "Watched-folder storage is already in use or cannot be locked. Monitoring and saving are disabled in this window."
        })?;
        let mut store = Self::open_at(root)?;
        store._ownership = Some(Arc::new(file));
        Ok(store)
    }
    pub fn open_at(root: &Path) -> Result<Self> {
        no_links(root)?;
        let path = root.join(STORE_NAME);
        if !path.exists() {
            return Ok(Self {
                profiles: Vec::new(),
                pending: Vec::new(),
                warning: None,
                observations: HashMap::new(),
                handled: HashSet::new(),
                handled_limit: MAX_HANDLED,
                root: root.into(),
                _ownership: None,
            });
        }
        let doc: StoreDocument = serde_json::from_slice(&read_limited(&path, MAX_STORE)?)
            .map_err(|_| "Saved watched-folder data is invalid; it has been retained.")?;
        if doc.schema != 1
            || doc.language != "en-GB"
            || doc.profiles.len() > 64
            || doc.pending.len() > MAX_PENDING
            || doc.observations.len() > MAX_OBSERVATIONS
            || doc.handled.len() > MAX_HANDLED
        {
            return Err("Saved watched-folder data uses an unsupported version or exceeds the safety limits.".into());
        }
        let mut ids = HashSet::new();
        if doc
            .profiles
            .iter()
            .any(|p| !valid_id(&p.id) || !ids.insert(p.id.clone()))
        {
            return Err("Saved watched-folder profile identifiers are invalid.".into());
        }
        // Existing profiles predate route checks. Keep their settings but hold
        // only the affected routes, including any already queued approvals.
        let mut profiles = doc.profiles;
        let loops = automatic_cycles(&profiles);
        for profile in &mut profiles {
            if loops.contains(&profile.id) {
                profile.mode = WatchMode::QueueForReview;
            }
        }
        let mut pending = doc.pending;
        let mut recovered = false;
        let mut queue_ids = HashSet::new();
        for item in &mut pending {
            if !valid_id(&item.id)
                || !valid_id(&item.profile_id)
                || item.profile_id != item.profile.id
                || !queue_ids.insert(item.id.clone())
            {
                return Err("A saved watched-folder queue entry is invalid.".into());
            }
            if item.state == PendingState::Processing {
                item.state = PendingState::Review;
                item.message =
                    "Interrupted processing requires review. Existing outputs are retained.".into();
                recovered = true;
            } else if item.state == PendingState::Ready {
                let automatic_snapshot_matches = item.profile.mode == WatchMode::AutoProcessCopies
                    && profiles.iter().any(|profile| {
                        profile.id == item.profile_id
                            && profile.enabled
                            && same_profile(profile, &item.profile)
                    });
                if !automatic_snapshot_matches {
                    item.state = PendingState::Review;
                    item.message = "Saved approval requires review after reopening or a profile change. The original saved settings still apply; processing waits for approval.".into();
                    recovered = true;
                }
            }
        }
        Ok(Self {
            profiles,
            pending,
            warning: if loops.is_empty() {
                recovered
                    .then(|| "Saved watched-folder work requires review before processing.".into())
            } else {
                Some("Automatic watch folders fed back into one another. Those profiles now wait for review. Choose separate output folders before enabling automatic copies again.".into())
            },
            observations: doc.observations,
            handled: doc.handled,
            handled_limit: MAX_HANDLED,
            root: root.into(),
            _ownership: None,
        })
    }
    pub fn validate_profile(profile: &WatchProfile) -> Result<()> {
        if !["legacy", "source-root"].contains(&profile.output_scope.as_str()) {
            return Err("The output folder layout is unsupported.".into());
        }
        if !valid_id(&profile.id) || profile.name.trim().is_empty() || profile.name.len() > 200 {
            return Err("A profile name and valid identifier are required.".into());
        }
        if !(10..=86_400).contains(&profile.settle_seconds) {
            return Err("Readiness grace must be between 10 seconds and 24 hours.".into());
        }
        if !["mkv", "mp4"].contains(&profile.container.as_str()) {
            return Err("The profile container is unsupported.".into());
        }
        media_engine::validate_encode_config(&profile.encode)?;
        if profile.container == "mp4" && profile.encode.advanced.audio_mode == "opus" {
            return Err("Choose Matroska for Opus audio.".into());
        }
        if profile.output_scope == "source-root" && profile.source.file_name().is_none() {
            return Err("Choose a source folder below the drive or share root.".into());
        }
        let source = projected(&profile.source)?;
        let output = profile_output_root(profile)?;
        let work = projected(&profile.work_root)?;
        if !source.is_dir() {
            return Err("The watched source must be an available ordinary folder.".into());
        }
        if overlaps(&source, &output) || overlaps(&source, &work) || overlaps(&output, &work) {
            return Err(
                "Source, output and job storage must be separate, non-overlapping locations."
                    .into(),
            );
        }
        Ok(())
    }
    pub fn save(&self) -> Result<()> {
        if self.profiles.len() > 64
            || self.pending.len() > MAX_PENDING
            || self.observations.len() > MAX_OBSERVATIONS
            || self.handled.len() > self.handled_limit
        {
            return Err("The watched-folder safety limit has been reached; review the watched scope before continuing.".into());
        }
        if self
            .pending
            .iter()
            .any(|item| item.state == PendingState::Processing)
        {
            self.ensure_history_capacity(&HashSet::new())?;
        }
        let mut ids = HashSet::new();
        for profile in &self.profiles {
            if !valid_id(&profile.id) || !ids.insert(profile.id.clone()) {
                return Err("Profile identifiers must be valid and unique.".into());
            }
            // Offline sources must not prevent durable queue outcomes being saved.
            // Live containment/readiness validation is repeated by scan and dispatch.
            if profile.enabled
                && (profile.name.trim().is_empty()
                    || !(10..=86_400).contains(&profile.settle_seconds))
            {
                return Err("An enabled watched-folder profile is invalid.".into());
            }
        }
        let saved = self.root.join(STORE_NAME);
        if saved.exists() {
            let existing: serde_json::Value = serde_json::from_slice(&read_limited(
                &saved, MAX_STORE,
            )?)
            .map_err(|_| "Existing watched-folder data is invalid and has been retained.")?;
            if existing.get("SchemaVersion").and_then(|v| v.as_u64()) != Some(1) {
                return Err(
                    "Existing watched-folder data uses another schema and has been retained."
                        .into(),
                );
            }
        }
        let doc = StoreSnapshot {
            language: "en-GB",
            schema: 1,
            profiles: &self.profiles,
            pending: &self.pending,
            observations: &self.observations,
            handled: &self.handled,
        };
        let bytes =
            serde_json::to_vec(&doc).map_err(|_| "Watched-folder data could not be encoded.")?;
        if bytes.len() as u64 > MAX_STORE {
            return Err("Watched-folder data exceeds the storage safety limit.".into());
        }
        atomic_write(&self.root.join(STORE_NAME), &bytes, true)
    }
    pub fn handled_count(&self, profile_id: Option<&str>) -> usize {
        match profile_id {
            Some(id) => {
                let prefix = format!("{id}|");
                self.handled
                    .iter()
                    .filter(|value| value.starts_with(&prefix))
                    .count()
            }
            None => self.handled.len(),
        }
    }
    pub fn handled_capacity(&self) -> usize {
        self.handled_limit
    }
    fn ensure_history_capacity(&self, additional: &HashSet<String>) -> Result<()> {
        let mut reserved = self.handled.clone();
        reserved.extend(additional.iter().cloned());
        reserved.extend(
            self.pending
                .iter()
                .filter(|item| item.state == PendingState::Processing)
                .map(item_identity),
        );
        if reserved.len() > self.handled_limit {
            return Err("Handled-source history is full. Current unchanged sources remain protected from repeat processing. Check Now can retire absent or changed sources after a complete readable scan; reset a profile's handled history to review those sources again.".into());
        }
        let pending: Vec<_> = self
            .pending
            .iter()
            .map(|item| {
                if item.state == PendingState::Processing
                    || (!additional.is_empty() && additional.contains(&item_identity(item)))
                {
                    let mut item = item.clone();
                    // JSON can need six bytes per bounded error character.
                    item.state = PendingState::Complete;
                    item.output_bytes = Some(u64::MAX);
                    item.message = "\0".repeat(1000);
                    std::borrow::Cow::Owned(item)
                } else {
                    std::borrow::Cow::Borrowed(item)
                }
            })
            .collect();
        let document = StoreSnapshot {
            language: "en-GB",
            schema: 1,
            profiles: &self.profiles,
            pending,
            observations: &self.observations,
            handled: &reserved,
        };
        if serde_json::to_vec(&document)
            .map_err(|_| "Watched-folder capacity cannot be checked.")?
            .len() as u64
            > MAX_STORE
        {
            return Err("Watched-folder storage is full. Clear Finished Queue to reduce saved queue details, or reset a profile's handled history for review. Existing deduplication and pending work are retained; no new output was started.".into());
        }
        Ok(())
    }
    /// Reset is deliberate rediscovery, never automatic processing. Queue
    /// records and their saved encoding settings remain available for review.
    pub fn reset_handled_history(&mut self, profile_id: &str, confirmed: bool) -> Result<usize> {
        self.reset_history_scope(Some(profile_id), confirmed)
    }
    pub fn reset_all_handled_history(&mut self, confirmed: bool) -> Result<usize> {
        self.reset_history_scope(None, confirmed)
    }
    fn reset_history_scope(&mut self, scope: Option<&str>, confirmed: bool) -> Result<usize> {
        if !confirmed {
            return Err("Confirm the handled-history reset before continuing.".into());
        }
        if self.pending.iter().any(|item| {
            scope.is_none_or(|id| item.profile_id == id) && item.state == PendingState::Processing
        }) {
            return Err(
                "Finish or stop this profile's active video before resetting its handled history."
                    .into(),
            );
        }
        let previous = self.clone();
        if scope.is_some_and(|id| !self.profiles.iter().any(|profile| profile.id == id)) {
            return Err("The watch profile is unavailable.".into());
        }
        for profile in &mut self.profiles {
            if scope.is_none_or(|id| profile.id == id) {
                profile.mode = WatchMode::QueueForReview;
            }
        }
        let before = self.handled.len();
        self.handled
            .retain(|value| scope.is_some_and(|id| !value.starts_with(&format!("{id}|"))));
        for item in &mut self.pending {
            if scope.is_none_or(|id| item.profile_id == id) && item.state == PendingState::Ready {
                item.state = PendingState::Review;
                item.message="Handled history was reset. Existing work and saved settings are retained; approval is required before processing.".into();
            }
        }
        if let Err(error) = self.save() {
            *self = previous;
            return Err(error);
        }
        Ok(before - self.handled.len())
    }
    pub fn clear_finished_queue(&mut self) -> Result<usize> {
        let previous = self.pending.clone();
        self.pending
            .retain(|item| !matches!(item.state, PendingState::Complete | PendingState::Skipped));
        if let Err(error) = self.save() {
            self.pending = previous;
            return Err(error);
        }
        Ok(previous.len() - self.pending.len())
    }
    /// Commit the profile and waiting queue-state changes in one publication.
    /// Running jobs retain their approved snapshot and are not interrupted.
    pub fn upsert_profile(&mut self, profile: WatchProfile) -> Result<usize> {
        let disabling = !profile.enabled
            && self.profiles.iter().any(|current| {
                current.enabled
                    && same_profile(
                        current,
                        &WatchProfile {
                            enabled: true,
                            ..profile.clone()
                        },
                    )
            });
        if !disabling {
            Self::validate_profile(&profile)?;
        }
        let previous_profiles = self.profiles.clone();
        let previous_pending = self.pending.clone();
        if let Some(existing) = self.profiles.iter_mut().find(|item| item.id == profile.id) {
            *existing = profile.clone();
        } else {
            self.profiles.push(profile.clone());
        }
        if automatic_cycles(&self.profiles).contains(&profile.id) {
            self.profiles = previous_profiles;
            return Err(ROUTE_LOOP.into());
        }
        let mut returned_to_review = 0;
        for item in &mut self.pending {
            if item.profile_id == profile.id
                && item.state == PendingState::Ready
                && !same_profile(&item.profile, &profile)
            {
                item.state = PendingState::Review;
                item.message = "The monitoring profile changed. This item retains its original saved processing settings and requires review before starting.".into();
                returned_to_review += 1;
            }
        }
        if let Err(error) = self.save() {
            self.profiles = previous_profiles;
            self.pending = previous_pending;
            return Err(error);
        }
        Ok(returned_to_review)
    }
    // Measure compact JSON, including escaping and the per-item profile snapshot.
    // Keep space for status changes and durable handled-source identities.
    fn fit_scan(
        &mut self,
        previous: usize,
        old: &HashMap<String, Observation>,
    ) -> Result<(usize, usize)> {
        let empty = HashMap::new();
        let snapshot = StoreSnapshot {
            language: "en-GB",
            schema: 1,
            profiles: &self.profiles,
            pending: &self.pending[..previous],
            observations: &empty,
            handled: &self.handled,
        };
        let size = serde_json::to_vec(&snapshot)
            .map_err(|e| e.to_string())?
            .len();
        let mut available = (MAX_STORE as usize).saturating_sub(size + 256 * 1024);
        // Reserve the handled identity for work not yet completed as well.
        for item in &self.pending[..previous] {
            if !matches!(item.state, PendingState::Complete | PendingState::Skipped) {
                available = available.saturating_sub(
                    serde_json::to_vec(&item_identity(item))
                        .map_err(|e| e.to_string())?
                        .len()
                        + 1,
                );
            }
        }
        let mut end = previous;
        for item in &self.pending[previous..] {
            let cost = serde_json::to_vec(item).map_err(|e| e.to_string())?.len()
                + 2
                + serde_json::to_vec(&item_identity(item))
                    .map_err(|e| e.to_string())?
                    .len();
            if cost > available {
                break;
            }
            available -= cost;
            end += 1;
        }
        let deferred = self.pending.len() - end;
        self.pending.truncate(end);
        // Existing queued sources no longer need stability tracking. Keep older
        // observations first. Omitted observations must settle again, never auto-approve.
        for item in &self.pending[previous..] {
            let path = format!("{}|{}", item.profile_id, key(&item.input));
            if self
                .observations
                .get(&path)
                .is_some_and(|obs| obs.fingerprint == item.fingerprint)
            {
                self.observations.remove(&path);
            }
        }
        let mut sizes = Vec::with_capacity(self.observations.len());
        let mut total = 0;
        for (path, obs) in &self.observations {
            let bytes = serde_json::to_vec(&(path, obs))
                .map_err(|e| e.to_string())?
                .len();
            total += bytes;
            sizes.push((!old.contains_key(path), obs.stable_since, path, bytes));
        }
        let mut waiting = 0;
        if total > available {
            sizes.sort_unstable();
            let mut remove = Vec::new();
            for (_, _, path, bytes) in sizes {
                if bytes <= available {
                    available -= bytes;
                } else {
                    remove.push(path.clone());
                }
            }
            waiting = remove.len();
            for path in remove {
                self.observations.remove(&path);
            }
        }
        Ok((deferred, waiting))
    }

    pub fn apply_scan(&mut self, report: ScanReport) -> Result<usize> {
        let previous_observations = self.observations.clone();
        let previous_handled = self.handled.clone();
        let previous_warning = self.warning.clone();
        let previous_len = self.pending.len();
        // Do not resurrect candidates from a profile disabled or edited while scanning.
        let mut pending_identities = HashSet::new();
        if !report.items.is_empty() {
            pending_identities.extend(self.pending.iter().map(item_identity));
        }
        let mut over_limit = 0;
        for item in report.items {
            let Some(profile) = self
                .profiles
                .iter()
                .find(|p| p.id == item.profile_id && p.enabled)
            else {
                continue;
            };
            if !same_profile(profile, &item.profile) {
                continue;
            }
            let identity = item_identity(&item);
            if self.handled.contains(&identity) || !pending_identities.insert(identity) {
                continue;
            }
            if self.pending.len() >= MAX_PENDING {
                over_limit += 1;
                continue;
            }
            self.pending.push(item);
        }
        if !report.retired_history.is_empty() {
            let finished: HashSet<_> = self
                .pending
                .iter()
                .filter(|item| matches!(item.state, PendingState::Complete | PendingState::Skipped))
                .map(item_identity)
                .collect();
            for (snapshot, retired) in report.retired_history {
                if self
                    .profiles
                    .iter()
                    .any(|profile| same_profile(profile, &snapshot))
                {
                    self.handled
                        .retain(|value| !retired.contains(value) || finished.contains(value));
                }
            }
        }
        // Inbox receipts and profile edits can arrive while a bounded worker is
        // running. Preserve those newer observations instead of replacing them
        // with its older snapshot.
        let unchanged: HashSet<_> = report
            .scanned_profiles
            .iter()
            .filter(|snapshot| {
                self.profiles
                    .iter()
                    .any(|profile| profile.id == snapshot.id && same_profile(profile, snapshot))
            })
            .map(|profile| profile.id.as_str())
            .collect();
        let mut observations = report.observations;
        observations.retain(|path, _| {
            path.split_once('|')
                .is_some_and(|(id, _)| unchanged.contains(id))
        });
        for (path, current) in &self.observations {
            let current_profile = path.split_once('|').is_some_and(|(id, _)| {
                self.profiles
                    .iter()
                    .any(|profile| profile.id == id && profile.enabled)
            });
            let unchanged_profile = path
                .split_once('|')
                .is_some_and(|(id, _)| unchanged.contains(id));
            if current_profile
                && (!unchanged_profile || report.original_observations.get(path) != Some(current))
            {
                observations.insert(path.clone(), current.clone());
            }
        }
        self.observations = observations;
        self.warning = report.warnings.first().cloned();
        if over_limit == 0
            && report.receipts.is_empty()
            && self.pending.len() == previous_len
            && self.handled == previous_handled
            && self.observations == previous_observations
        {
            return Ok(0);
        }
        let mut deferred = false;
        let commit = self.fit_scan(previous_len, &previous_observations).and_then(|(items, observations)| {
            let items = items + over_limit;
            deferred = items > 0 || observations > 0;
            if deferred {
                self.warning = Some(format!(
                    "Watch storage is nearly full. {items} videos deferred and {observations} files waiting for stability checks. Clear finished queue entries to make space. Remaining files will be checked again."
                ));
                if self.pending.len() == previous_len
                    && self.observations == previous_observations
                    && self.handled == previous_handled
                {
                    return Ok(());
                }
            }
            self.save()
        });
        if let Err(error) = commit {
            self.pending.truncate(previous_len);
            self.observations = previous_observations;
            self.handled = previous_handled;
            self.warning = previous_warning;
            return Err(error);
        }
        // Never acknowledge a cancelled, stale or uncommitted snapshot.
        if !deferred
            && !report.receipts.is_empty()
            && unchanged.len() == report.scanned_profiles.len()
            && unchanged.len() == self.profiles.len()
        {
            let _ = thread::Builder::new()
                .name("watch-inbox-ack".into())
                .spawn(move || {
                    for file in report.receipts {
                        let _ = crate::return_outputs::remove_exact(&file);
                    }
                });
        }
        Ok(self.pending.len() - previous_len)
    }
    fn change(&mut self, ids: &[String], state: PendingState, message: Option<&str>) -> Result<()> {
        let by_id: HashMap<_, _> = self
            .pending
            .iter()
            .enumerate()
            .map(|(index, item)| (item.id.as_str(), index))
            .collect();
        let mut indices = Vec::with_capacity(ids.len());
        for id in ids {
            let &index = by_id
                .get(id.as_str())
                .ok_or("The watched-folder queue item is unavailable.")?;
            if self.pending[index].state == PendingState::Processing
                && !matches!(
                    state,
                    PendingState::Complete | PendingState::Failed | PendingState::Review
                )
            {
                return Err(
                    "A processing item must be stopped before its state can change.".into(),
                );
            }
            indices.push(index);
        }
        if state == PendingState::Skipped {
            let additional = indices
                .iter()
                .map(|&index| item_identity(&self.pending[index]))
                .collect();
            self.ensure_history_capacity(&additional)?;
        }
        let previous: Vec<_> = indices
            .iter()
            .map(|&i| (i, self.pending[i].clone()))
            .collect();
        let mut added = Vec::new();
        for index in indices {
            let item = &mut self.pending[index];
            item.state = state;
            if let Some(message) = message {
                item.message = message.chars().take(1000).collect();
            }
            if state == PendingState::Skipped {
                let identity = item_identity(item);
                if self.handled.insert(identity.clone()) {
                    added.push(identity);
                }
            }
        }
        if let Err(error) = self.save() {
            for (i, item) in previous {
                self.pending[i] = item;
            }
            for identity in added {
                self.handled.remove(&identity);
            }
            return Err(error);
        }
        Ok(())
    }
    pub fn approve(&mut self, ids: &[String]) -> Result<()> {
        let by_id: HashMap<_, _> = self
            .pending
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        for id in ids {
            let item = by_id
                .get(id.as_str())
                .ok_or("A queue item is unavailable.")?;
            if !matches!(item.state, PendingState::Review | PendingState::Failed) {
                return Err("Only review or failed items can be approved.".into());
            }
            self.validate_queued_item(item)?;
        }
        self.change(
            ids,
            PendingState::Ready,
            Some("Ready for non-destructive processing."),
        )
    }
    /// Approve independent queue entries together without allowing one changed
    /// source or occupied destination to block every other selected video.
    #[cfg(test)]
    pub fn approve_individually(&mut self, ids: &[String]) -> Result<(Vec<String>, usize)> {
        let checks = self.check_approvals(ids, &AtomicBool::new(false));
        self.apply_approvals(checks)
    }

    pub(crate) fn check_approvals(
        &self,
        ids: &[String],
        cancelled: &AtomicBool,
    ) -> Vec<ApprovalCheck> {
        let by_id: HashMap<_, _> = self
            .pending
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect();
        let mut seen = HashSet::new();
        ids.iter()
            .filter(|id| seen.insert((*id).clone()))
            .take_while(|_| !cancelled.load(Ordering::Acquire))
            .map(|id| {
                let item = by_id
                    .get(id.as_str())
                    .copied()
                    .filter(|item| approval_state(item.state));
                ApprovalCheck {
                    id: id.clone(),
                    snapshot: item.and_then(|item| serde_json::to_vec(item).ok()),
                    result: item
                        .ok_or_else(|| "The watched item is no longer available.".to_string())
                        .and_then(|item| self.validate_queued_item(item)),
                }
            })
            .collect()
    }

    pub(crate) fn apply_approvals(
        &mut self,
        checks: Vec<ApprovalCheck>,
    ) -> Result<(Vec<String>, usize)> {
        let previous = self.pending.clone();
        let by_id: HashMap<_, _> = previous
            .iter()
            .enumerate()
            .map(|(i, item)| (item.id.as_str(), i))
            .collect();
        let mut accepted = Vec::new();
        let mut rejected = 0;
        for check in checks {
            let Some(&index) = by_id.get(check.id.as_str()) else {
                rejected += 1;
                continue;
            };
            let item = &mut self.pending[index];
            if !approval_state(item.state)
                || check.snapshot.is_none()
                || serde_json::to_vec(item).ok() != check.snapshot
            {
                rejected += 1;
                continue;
            }
            match check.result {
                Ok(()) => {
                    item.state = PendingState::Ready;
                    item.message = "Ready for non-destructive processing.".into();
                    accepted.push(check.id);
                }
                Err(error) => {
                    item.state = PendingState::Failed;
                    item.message = error.chars().take(1000).collect();
                    rejected += 1;
                }
            }
        }
        if let Err(error) = self.save() {
            self.pending = previous;
            return Err(error);
        }
        Ok((accepted, rejected))
    }
    /// Restore only the checked skips. A restored item always needs manual
    /// approval, including the usual fingerprint and destination checks.
    pub fn undo_skips(&mut self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Err("Select skipped videos first.".into());
        }
        let chosen: HashSet<_> = ids.iter().collect();
        let mut outputs: HashSet<_> = self
            .pending
            .iter()
            .filter(|p| !matches!(p.state, PendingState::Skipped | PendingState::Failed))
            .map(|p| key(&p.output))
            .collect();
        let mut rows = Vec::new();
        for (i, item) in self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, p)| chosen.contains(&p.id))
        {
            if item.state != PendingState::Skipped {
                return Err("Only skipped videos can be returned to review.".into());
            }
            if !self
                .profiles
                .iter()
                .any(|p| p.enabled && same_profile(p, &item.profile))
            {
                return Err(
                    "The watch profile has changed or is disabled. Review the profile first."
                        .into(),
                );
            }
            if !outputs.insert(key(&item.output)) {
                return Err(
                    "Another item already uses that output. Review its destination first.".into(),
                );
            }
            rows.push((i, item_identity(item)));
        }
        if rows.len() != ids.len() {
            return Err("The selection changed. Select the skipped videos again.".into());
        }
        let previous = self.clone();
        for (i, identity) in rows {
            self.handled.remove(&identity);
            self.pending[i].state = PendingState::Review;
            self.pending[i].message = "Skip undone. Review before starting.".into();
        }
        if let Err(error) = self.save() {
            *self = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn skip(&mut self, ids: &[String]) -> Result<()> {
        self.change(
            ids,
            PendingState::Skipped,
            Some("Skipped; source retained."),
        )
    }
    pub fn return_failed_to_queue(&mut self, ids: &[String]) -> Result<()> {
        if ids.iter().any(|id| {
            !self
                .pending
                .iter()
                .any(|item| &item.id == id && item.state == PendingState::Failed)
        }) {
            return Err("Only failed watched-folder items can be returned for review.".into());
        }
        self.change(ids, PendingState::Review, None)
    }

    /// Pending manual starts stay held after Stop, even for automatic profiles.
    pub fn hold_waiting_approvals(&mut self, ids: &[String]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let waiting: HashSet<_> = ids.iter().collect();
        let ready: Vec<_> = self
            .pending
            .iter()
            .filter(|item| item.state == PendingState::Ready && waiting.contains(&item.id))
            .map(|item| item.id.clone())
            .collect();
        if ready.is_empty() {
            return Ok(());
        }
        self.change(
            &ready,
            PendingState::Review,
            Some("Stopped before starting. Select Start Selected to process."),
        )
    }

    pub fn mark_started(&mut self, id: &str) -> Result<()> {
        if self.automatic_is_ready(id)
            && automatic_cycles(&self.profiles).contains(&self.ready_item(id)?.profile_id)
        {
            return Err(ROUTE_LOOP.into());
        }
        if !self
            .pending
            .iter()
            .any(|p| p.id == id && p.state == PendingState::Ready)
        {
            return Err("Only an approved item can be started.".into());
        }
        // save() reserves capacity for all Processing items within this same
        // transaction, before control is given to the media engine.
        self.change(
            &[id.into()],
            PendingState::Processing,
            Some("Processing a copy; source retained."),
        )
    }
    pub fn mark_stopped(&mut self, id: &str) -> Result<()> {
        self.change(
            &[id.into()],
            PendingState::Review,
            Some("Stopped; source retained. Review before retrying."),
        )
    }
    pub fn mark_failed(&mut self, id: &str, message: &str) -> Result<()> {
        self.change(&[id.into()], PendingState::Failed, Some(message))
    }
    pub fn mark_complete(&mut self, id: &str, bytes: u64) -> Result<()> {
        let index = self
            .pending
            .iter()
            .position(|p| p.id == id)
            .ok_or("A queue item is unavailable.")?;
        let item = &mut self.pending[index];
        let previous = item.clone();
        item.output_bytes = Some(bytes);
        item.state = PendingState::Complete;
        item.message = "Completed and verified; source retained.".into();
        let identity = item_identity(item);
        let added = self.handled.insert(identity.clone());
        if let Err(error) = self.save() {
            self.pending[index] = previous;
            if added {
                self.handled.remove(&identity);
            }
            return Err(error);
        }
        Ok(())
    }
    fn automatic_item(&self, item: &PendingItem) -> bool {
        item.state == PendingState::Ready && self.automatic_profile_matches(item)
    }

    pub fn automatic_is_prepared(&self, id: &str) -> bool {
        self.pending.iter().any(|item| {
            item.id == id
                && item.state == PendingState::Processing
                && self.automatic_profile_matches(item)
        })
    }

    fn automatic_profile_matches(&self, item: &PendingItem) -> bool {
        item.profile.mode == WatchMode::AutoProcessCopies
            && self.profiles.iter().any(|profile| {
                profile.id == item.profile_id
                    && profile.enabled
                    && same_profile(profile, &item.profile)
            })
    }

    pub fn next_automatic_id(&self) -> Option<String> {
        self.pending
            .iter()
            .find(|item| self.automatic_item(item))
            .map(|item| item.id.clone())
    }

    pub fn automatic_is_ready(&self, id: &str) -> bool {
        self.pending
            .iter()
            .any(|item| item.id == id && self.automatic_item(item))
    }

    #[cfg(test)]
    fn ready_auto_ids(&self) -> Vec<String> {
        self.pending
            .iter()
            .filter(|item| self.automatic_item(item))
            .map(|item| item.id.clone())
            .collect()
    }

    fn ready_item(&self, id: &str) -> Result<&PendingItem> {
        let item = self
            .pending
            .iter()
            .find(|item| item.id == id)
            .ok_or("A queue item is unavailable.")?;
        if item.state != PendingState::Ready {
            return Err("Approve the queue item before processing.".into());
        }
        Ok(item)
    }

    #[cfg(test)]
    fn revalidate_job(&self, id: &str) -> Result<()> {
        self.validate_queued_item(self.ready_item(id)?)
    }
    fn validate_queued_item(&self, item: &PendingItem) -> Result<()> {
        if !self
            .profiles
            .iter()
            .any(|profile| profile.id == item.profile_id)
        {
            return Err("The watched-folder profile was removed. The source is retained.".into());
        }
        validate_item(item)
    }
    pub fn prepare_job(&mut self, id: &str) -> Result<JobSpec> {
        self.prepare_job_cancellable(id, &AtomicBool::new(false), |_, _| {})
    }
    pub fn prepare_job_cancellable(
        &self,
        id: &str,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64),
    ) -> Result<JobSpec> {
        let item = self.ready_item(id)?;
        self.ensure_history_capacity(&HashSet::from([item_identity(item)]))?;
        self.validate_queued_item(item)?;
        let (info, approval) = media_engine::approve_media(&item.input, cancel, progress)?;
        if !info.tracks.iter().any(|t| t.kind == "video") {
            return Err("The source has no video track.".into());
        }
        // Remote media may change while probing. Recheck before dispatch.
        // The engine also validates the approved content before use.
        validate_item(item)?;
        let streams = retained_streams(&info.tracks, item.profile.omit_auxiliary_data_tracks)?;
        let subtitle_order = info
            .tracks
            .iter()
            .filter(|t| t.kind == "subtitle")
            .map(|t| SubtitleTrackRef::Existing(t.index))
            .collect();
        Ok(JobSpec {
            approved_inputs: vec![approval],
            inputs: vec![item.input.clone()],
            output: item.output.clone(),
            work_root: item.profile.work_root.clone(),
            reserve_bytes: item.profile.reserve_bytes,
            sidecars: Vec::new(),
            operation: Operation::Tracks {
                streams,
                subtitles: Vec::new(),
                subtitle_order,
                burn_subtitle: None,
                encode: Some(item.profile.encode.clone()),
            },
        })
    }
    fn read_inbox(&self, cancel: &AtomicBool) -> Result<Inbox> {
        let mut warning = None;
        let inbox = self.root.join("watch-inbox");
        if !inbox.exists() {
            return Ok(Inbox::default());
        }
        no_links(&inbox)?;
        let mut accepted = Vec::new();
        let mut new_observations = HashMap::new();
        let mut count = 0;
        for entry in fs::read_dir(&inbox)
            .map_err(|_| "The watched-folder inbox cannot be read.")?
            .take(1000)
        {
            if cancel.load(Ordering::Relaxed) {
                return Err("Inbox check stopped.".into());
            }
            let path = entry.map_err(|_| "An inbox entry cannot be read.")?.path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            // Keep the exact receipt pinned until the commit or cancellation.
            // Disallow writing or replacing the file during this interval.
            let parsed = (|| -> Result<(Receipt, File)> {
                use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
                no_links(&path)?;
                let file = OpenOptions::new()
                    .access_mode(0x8000_0000 | 0x10000)
                    .share_mode(1)
                    .custom_flags(0x0020_0000)
                    .open(&path)
                    .map_err(|_| "An inbox receipt is busy or unreadable. It will be retried.")?;
                let meta = file.metadata().map_err(|_| "Cannot inspect receipt.")?;
                if !meta.is_file()
                    || meta.file_attributes() & 0x400 != 0
                    || meta.len() > MAX_RECEIPT
                {
                    return Err("Invalid or oversized inbox receipt retained for review.".into());
                }
                let receipt = serde_json::from_reader((&file).take(MAX_RECEIPT + 1))
                    .map_err(|_| "An inbox receipt is invalid.")?;
                Ok((receipt, file))
            })();
            match parsed {
                Ok((receipt, file)) => {
                    let valid = (|| -> Result<()> {
                        if receipt.schema != 1 || receipt.language != "en-GB" {
                            return Err("An inbox receipt uses an unsupported format.".into());
                        }
                        let profile = self
                            .profiles
                            .iter()
                            .find(|p| p.id == receipt.profile_id && p.enabled)
                            .ok_or("The queued profile is unavailable or disabled.")?;
                        let (input, current) = validate_notification(profile, &receipt.path)?;
                        if current != receipt.fingerprint {
                            return Err("An inbox source changed after submission; it will be observed again by the watcher.".into());
                        }
                        if let Some(current) = current {
                            let observation_key = format!("{}|{}", profile.id, key(&input));
                            if !self.observations.contains_key(&observation_key) {
                                new_observations
                                    .entry(observation_key)
                                    .or_insert(Observation {
                                        fingerprint: current,
                                        stable_since: now(),
                                    });
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = valid {
                        warning = Some(error);
                    } else {
                        count += 1;
                        accepted.push(file);
                    }
                }
                Err(error) => {
                    warning = Some(error);
                }
            }
        }
        Ok(Inbox {
            observations: new_observations,
            receipts: accepted,
            accepted: count,
            warning,
        })
    }

    pub fn drain_inbox(&mut self) -> Result<usize> {
        let Inbox {
            observations: new_observations,
            receipts: accepted,
            accepted: count,
            warning,
        } = self.read_inbox(&AtomicBool::new(false))?;
        if warning.is_some() {
            self.warning = warning;
        }
        // Persist new observations before acknowledging any receipts. A failed
        // commit leaves the existing observation set and inbox available for retry.
        if !new_observations.is_empty() {
            let keys: Vec<_> = new_observations.keys().cloned().collect();
            self.observations.extend(new_observations);
            if let Err(error) = self.save() {
                for key in keys {
                    self.observations.remove(&key);
                }
                return Err(error);
            }
        }
        for file in accepted {
            crate::return_outputs::remove_exact(&file)?;
        }
        Ok(count)
    }
    pub fn export_script(&self, profile_id: &str, path: &Path, kind: ScriptKind) -> Result<()> {
        let profile = self
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .ok_or("The watched-folder profile is unavailable.")?;
        Self::validate_profile(profile)?;
        let exe =
            std::env::current_exe().map_err(|_| "The application location is unavailable.")?;
        let script = script_text(profile, &exe, kind)?;
        atomic_write(path, script.as_bytes(), false)
    }
}
fn validate_source(profile: &WatchProfile, path: &Path) -> Result<(PathBuf, Fingerprint)> {
    WatchStore::validate_profile(profile)?;
    let source = projected(&profile.source)?;
    no_links(path)?;
    let input = fs::canonicalize(path).map_err(|_| "The submitted source is unavailable.")?;
    if !within(&input, &source)
        || input == source
        || (!profile.recursive && input.parent() != Some(source.as_path()))
    {
        return Err("The submitted video is outside the configured watched source.".into());
    }
    let stamp = fingerprint(&input)?;
    Ok((input, stamp))
}
fn validate_notification(
    profile: &WatchProfile,
    path: &Path,
) -> Result<(PathBuf, Option<Fingerprint>)> {
    WatchStore::validate_profile(profile)?;
    no_links(path)?;
    let input = fs::canonicalize(path).map_err(|_| "The submitted location is unavailable.")?;
    let source = projected(&profile.source)?;
    if !within(&input, &source)
        || (!profile.recursive && input != source && input.parent() != Some(source.as_path()))
    {
        return Err("The submitted location is outside the configured watched source.".into());
    }
    if input.is_dir() {
        if !profile.recursive && input != source {
            return Err("Enable Include Subfolders to submit a child folder, or submit a file directly inside the watched folder.".into());
        }
        Ok((input, None))
    } else {
        let (validated, stamp) = validate_source(profile, &input)?;
        Ok((validated, Some(stamp)))
    }
}
fn validate_item(item: &PendingItem) -> Result<()> {
    let (input, stamp) = validate_source(&item.profile, &item.input)?;
    if stamp != item.fingerprint {
        return Err(
            "The source changed after discovery; review a fresh observation before processing."
                .into(),
        );
    }
    let expected = destination(&item.profile, &input)?;
    if key(&expected) != key(&projected(&item.output)?) {
        return Err("The queued output differs from the configured output location.".into());
    }
    if expected.exists() {
        return Err("An output already exists; it will not be overwritten.".into());
    }
    Ok(())
}
// Validation and dispatch share the actual destination tree. The selected
// output may be a common parent of job storage without the generated output
// itself containing, or being contained by, another protected tree.
fn profile_output_root(profile: &WatchProfile) -> Result<PathBuf> {
    let selected = projected(&profile.output)?;
    let output = match profile.output_scope.as_str() {
        "legacy" => selected,
        "source-root" => selected.join(
            profile
                .source
                .file_name()
                .filter(|name| !name.is_empty())
                .ok_or("Choose a source folder below the drive or share root.")?,
        ),
        _ => return Err("The output folder layout is unsupported.".into()),
    };
    projected(&output)
}
const ROUTE_LOOP: &str = "These automatic watch folders feed back into one another. Choose a different output folder or use Queue for Review.";

// At most 64 profiles. Compute reachability between enabled automatic routes.
// One-way chains are fine. Manual review breaks a cycle.
fn automatic_cycles(profiles: &[WatchProfile]) -> HashSet<String> {
    let active: Vec<_> = profiles
        .iter()
        .filter(|p| p.enabled && p.mode == WatchMode::AutoProcessCopies)
        .collect();
    if active.len() < 2 {
        return HashSet::new();
    }
    let roots: Vec<_> = active
        .iter()
        .map(|p| {
            let source = projected(&p.source).unwrap_or_else(|_| p.source.clone());
            let output = profile_output_root(p).unwrap_or_else(|_| {
                if p.output_scope == "source-root" {
                    p.output.join(p.source.file_name().unwrap_or_default())
                } else {
                    p.output.clone()
                }
            });
            (source, output)
        })
        .collect();
    let mut reaches = vec![vec![false; active.len()]; active.len()];
    for (i, (_, output)) in roots.iter().enumerate() {
        for (j, (source, _)) in roots.iter().enumerate() {
            reaches[i][j] = i != j
                && ((within(output, source)
                    && (active[j].recursive || key(output) == key(source)))
                    || (active[i].recursive && within(source, output)));
        }
    }
    for via in 0..active.len() {
        for from in 0..active.len() {
            if reaches[from][via] {
                for to in 0..active.len() {
                    reaches[from][to] |= reaches[via][to];
                }
            }
        }
    }
    active
        .iter()
        .enumerate()
        .filter(|(i, _)| reaches[*i][*i])
        .map(|(_, profile)| profile.id.clone())
        .collect()
}

fn retained_streams(tracks: &[media_engine::TrackInfo], omit_data: bool) -> Result<Vec<u32>> {
    let mut streams = Vec::with_capacity(tracks.len());
    for track in tracks {
        match track.kind.as_str() {
            "video" | "audio" | "subtitle" | "attachment" => streams.push(track.index),
            "data" if omit_data => {}
            "data" => {
                return Err(format!(
                    "Auxiliary data track {} needs review. Use Review Tracks for this video. For future videos, enable Omit Auxiliary Data Tracks in the watch profile.",
                    track.index
                ));
            }
            _ => {
                return Err(format!(
                    "Unknown track {} needs individual review. No tracks were removed.",
                    track.index
                ));
            }
        }
    }
    Ok(streams)
}

fn destination(profile: &WatchProfile, input: &Path) -> Result<PathBuf> {
    let source = projected(&profile.source)?;
    let output = profile_output_root(profile)?;
    let relative = input
        .strip_prefix(&source)
        .map_err(|_| "The source is outside the watched folder.")?;
    let mut result = output.join(relative);
    result.set_extension(&profile.container);
    no_links(&result)?;
    Ok(result)
}

#[derive(Default)]
pub struct WatchScanner {
    receiver: Option<Receiver<Result<ScanReport>>>,
    cancel: Option<Arc<AtomicBool>>,
    next_profile: usize,
    continuations: Mutex<HashMap<String, ProfileScan>>,
}
impl WatchScanner {
    #[cfg(test)]
    pub fn start(&mut self, store: &WatchStore) -> Result<()> {
        self.start_shared(&Arc::new(store.clone()))
    }

    pub fn start_shared(&mut self, store: &Arc<WatchStore>) -> Result<()> {
        if self.is_busy() {
            return Err("A watched-folder scan is already active.".into());
        }
        let mut profiles = store.profiles.clone();
        if !profiles.is_empty() {
            let count = profiles.len();
            profiles.rotate_left(self.next_profile % count);
            self.next_profile = (self.next_profile + 1) % count;
        }
        let continuations = std::mem::take(
            self.continuations
                .get_mut()
                .map_err(|_| "Watched-folder scan state is unavailable.")?,
        );
        let snapshot = Arc::clone(store);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("watched-folder-scan".into())
            .spawn(move || {
                let mut snapshot = Arc::unwrap_or_clone(snapshot);
                let inbox = snapshot
                    .read_inbox(&worker_cancel)
                    .unwrap_or_else(|error| Inbox {
                        warning: Some(error),
                        ..Default::default()
                    });
                snapshot.observations.extend(inbox.observations);
                let result = scan_continuing(
                    ScanSnapshot {
                        profiles,
                        observations: snapshot.observations,
                        pending: snapshot.pending,
                        known: snapshot.handled,
                    },
                    &worker_cancel,
                    MAX_SCAN_ENTRIES,
                    continuations,
                    |path| fs::read_dir(path),
                )
                .map(|mut report| {
                    report.receipts = inbox.receipts;
                    report.warnings.extend(inbox.warning);
                    report
                });
                let _ = tx.send(result);
            })
            .map_err(|_| "The watched-folder scan cannot be started.")?;
        self.receiver = Some(rx);
        self.cancel = Some(cancel);
        Ok(())
    }
    pub fn poll(&mut self) -> Option<Result<ScanReport>> {
        let result = match self.receiver.as_ref()?.try_recv() {
            Ok(v) => Some(v),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("The watched-folder scan ended unexpectedly.".into()))
            }
        };
        if result.is_some() {
            let cancelled = self
                .cancel
                .as_ref()
                .is_some_and(|cancel| cancel.load(Ordering::Relaxed));
            self.receiver = None;
            self.cancel = None;
            if cancelled {
                return None;
            }
        }
        result.map(|result| {
            result.map(|mut report| {
                *self
                    .continuations
                    .get_mut()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    std::mem::take(&mut report.continuations);
                report
            })
        })
    }
    pub fn invalidate(&mut self) {
        self.stop();
        // Drop an already-delivered continuation too. A late send from the
        // cancelled worker now fails and drops its open directories there.
        self.receiver = None;
        self.cancel = None;
    }
    pub fn stop(&self) {
        self.continuations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
    pub fn is_busy(&self) -> bool {
        self.receiver.is_some()
    }
}
impl Drop for WatchScanner {
    fn drop(&mut self) {
        self.stop();
    }
}
fn item_identity(item: &PendingItem) -> String {
    format!(
        "{}|{}|{}|{}",
        item.profile_id,
        key(&item.input),
        item.fingerprint.bytes,
        item.fingerprint.modified_ns
    )
}
fn scan(
    profiles: Vec<WatchProfile>,
    observations: HashMap<String, Observation>,
    pending: Vec<PendingItem>,
    known: HashSet<String>,
    cancel: &AtomicBool,
) -> Result<ScanReport> {
    scan_bounded(
        profiles,
        observations,
        pending,
        known,
        cancel,
        MAX_SCAN_ENTRIES,
    )
}
fn scan_bounded(
    profiles: Vec<WatchProfile>,
    observations: HashMap<String, Observation>,
    pending: Vec<PendingItem>,
    known: HashSet<String>,
    cancel: &AtomicBool,
    entry_limit: usize,
) -> Result<ScanReport> {
    scan_readable(
        profiles,
        observations,
        pending,
        known,
        cancel,
        entry_limit,
        |path| fs::read_dir(path),
    )
}
fn scan_readable(
    profiles: Vec<WatchProfile>,
    observations: HashMap<String, Observation>,
    pending: Vec<PendingItem>,
    known: HashSet<String>,
    cancel: &AtomicBool,
    entry_limit: usize,
    read_folder: impl FnMut(&Path) -> std::io::Result<fs::ReadDir>,
) -> Result<ScanReport> {
    scan_continuing(
        ScanSnapshot {
            profiles,
            observations,
            pending,
            known,
        },
        cancel,
        entry_limit,
        HashMap::new(),
        read_folder,
    )
}

// Keep directory streams, not numeric offsets. Restarting an iterator and skipping
// its prefix would still starve the tail of a slow or very large stable folder.
struct OpenScanFolder {
    path: PathBuf,
    entries: fs::ReadDir,
}
struct ProfileScan {
    profile: WatchProfile,
    root: Option<PathBuf>,
    next_folder: Option<PathBuf>,
    folders: Vec<OpenScanFolder>,
    readable: bool,
    unseen_observations: HashSet<String>,
    unseen_history: HashSet<String>,
    traversed: bool,
    continued: bool,
    history_checks: Vec<String>,
    observation_checks: Vec<String>,
    observation_limit_reported: bool,
    queue_limit_reported: bool,
    destination_warning_reported: bool,
}
fn same_profile(a: &WatchProfile, b: &WatchProfile) -> bool {
    a == b
        && a.source.as_os_str() == b.source.as_os_str()
        && a.output.as_os_str() == b.output.as_os_str()
        && a.work_root.as_os_str() == b.work_root.as_os_str()
}
impl ProfileScan {
    fn new(
        profile: WatchProfile,
        observations: &HashMap<String, Observation>,
        handled: &HashSet<String>,
    ) -> Self {
        let prefix = format!("{}|", profile.id);
        Self {
            profile,
            root: None,
            next_folder: None,
            folders: Vec::new(),
            readable: true,
            unseen_observations: observations
                .keys()
                .filter(|path| path.starts_with(&prefix))
                .cloned()
                .collect(),
            unseen_history: handled
                .iter()
                .filter(|identity| identity.starts_with(&prefix))
                .cloned()
                .collect(),
            traversed: false,
            continued: false,
            history_checks: Vec::new(),
            observation_checks: Vec::new(),
            observation_limit_reported: false,
            queue_limit_reported: false,
            destination_warning_reported: false,
        }
    }
    fn readable_root(&self) -> bool {
        self.root.as_ref().is_some_and(|root| {
            no_links(root).is_ok()
                && fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
        })
    }
}
// Retirement is checked immediately before reporting it, after the complete
// readable traversal. A long continued pass must not retire an identity that
// reappeared behind its directory cursor, or prune an offline/unreadable root.
fn stale_handled_identity(state: &ProfileScan, identity: &str) -> bool {
    let Some(rest) = identity.strip_prefix(&format!("{}|", state.profile.id)) else {
        return false;
    };
    let mut parts = rest.rsplitn(3, '|');
    let (Some(modified), Some(bytes), Some(path)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let (Ok(modified), Ok(bytes)) = (modified.parse::<u128>(), bytes.parse::<u64>()) else {
        return false;
    };
    let path = Path::new(path);
    if !state.root.as_ref().is_some_and(|root| within(path, root)) || no_links(path).is_err() {
        return false;
    }
    match fs::symlink_metadata(path) {
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        Ok(meta) if is_link(&meta) => false,
        Ok(meta) => {
            !meta.is_file()
                || meta
                    .modified()
                    .ok()
                    .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                    .is_some_and(|value| meta.len() != bytes || value.as_nanos() != modified)
        }
    }
}
fn stale_observation(state: &ProfileScan, observation: &str) -> bool {
    let Some(path) = observation.strip_prefix(&format!("{}|", state.profile.id)) else {
        return false;
    };
    let path = Path::new(path);
    // A profile source edit makes its old-scope stability observations obsolete.
    if !state.root.as_ref().is_some_and(|root| within(path, root)) {
        return true;
    }
    if no_links(path).is_err() {
        return false;
    }
    match fs::symlink_metadata(path) {
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        Ok(meta) => !is_link(&meta) && !meta.is_file(),
    }
}
struct ScanSnapshot {
    profiles: Vec<WatchProfile>,
    observations: HashMap<String, Observation>,
    pending: Vec<PendingItem>,
    known: HashSet<String>,
}
fn scan_continuing(
    spec: ScanSnapshot,
    cancel: &AtomicBool,
    entry_limit: usize,
    mut continuations: HashMap<String, ProfileScan>,
    mut read_folder: impl FnMut(&Path) -> std::io::Result<fs::ReadDir>,
) -> Result<ScanReport> {
    let ScanSnapshot {
        profiles,
        mut observations,
        pending,
        mut known,
    } = spec;
    let original_observations = observations.clone();
    let original_handled = known.clone();
    let enabled: HashSet<_> = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.id.as_str())
        .collect();
    observations.retain(|path, _| {
        path.split_once('|')
            .is_some_and(|(id, _)| enabled.contains(id))
    });
    continuations.retain(|id, state| {
        profiles.iter().any(|profile| {
            profile.enabled && profile.id == *id && same_profile(profile, &state.profile)
        })
    });
    let order: Vec<_> = profiles
        .iter()
        .filter(|profile| profile.enabled)
        .map(|profile| profile.id.clone())
        .collect();
    for profile in profiles.iter().filter(|profile| profile.enabled) {
        continuations
            .entry(profile.id.clone())
            .or_insert_with(|| ProfileScan::new(profile.clone(), &observations, &original_handled));
    }
    known.extend(pending.iter().map(item_identity));
    let mut reserved_outputs: HashSet<_> = pending
        .iter()
        .filter(|p| !matches!(p.state, PendingState::Skipped | PendingState::Failed))
        .map(|p| key(&p.output))
        .collect();
    let started = Instant::now();
    let timestamp = now();
    let mut steps = 0;
    let mut items = Vec::new();
    let mut warnings = Vec::new();
    let mut retired: HashMap<String, (WatchProfile, HashSet<String>)> = HashMap::new();
    'rounds: while !continuations.is_empty() {
        for id in &order {
            if cancel.load(Ordering::Relaxed) {
                continuations.clear();
                break 'rounds;
            }
            if !continuations.contains_key(id) {
                continue;
            }
            if steps >= entry_limit || started.elapsed() > Duration::from_secs(20) {
                warnings.push(
                    "The bounded scan will continue from its current folders on the next check."
                        .into(),
                );
                for state in continuations.values_mut() {
                    state.continued = true;
                }
                break 'rounds;
            }
            steps += 1;
            let mut state = continuations.remove(id).unwrap();
            let mut one_step = || -> Result<bool> {
                if state.root.is_none() {
                    if let Err(error) = WatchStore::validate_profile(&state.profile) {
                        warnings.push(error);
                        return Ok(true);
                    }
                    match projected(&state.profile.source) {
                        Ok(root) => {
                            state.next_folder = Some(root.clone());
                            state.root = Some(root);
                        }
                        Err(error) => {
                            warnings.push(error);
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
                if let Some(folder) = state.next_folder.take() {
                    // DFS retains only its ancestors, not an unbounded breadth queue.
                    if state.folders.len() >= 256 {
                        state.readable = false;
                        warnings.push("A watched subfolder exceeds the supported scan depth; its history is retained.".into());
                        return Ok(false);
                    }
                    if no_links(&folder).is_err() {
                        state.readable = false;
                        warnings.push("A watched subfolder cannot be inspected safely.".into());
                        return Ok(false);
                    }
                    match read_folder(&folder) {
                        Ok(entries) => state.folders.push(OpenScanFolder {
                            path: folder,
                            entries,
                        }),
                        Err(_) => {
                            state.readable = false;
                            warnings.push("A watched subfolder cannot be read.".into());
                        }
                    }
                    return Ok(false);
                }
                if let Some(folder) = state.folders.last_mut() {
                    if no_links(&folder.path).is_err() {
                        state.readable = false;
                        state.folders.pop();
                        return Ok(false);
                    }
                    let entry = match folder.entries.next() {
                        Some(Ok(entry)) => entry,
                        Some(Err(_)) => {
                            state.readable = false;
                            state.folders.pop();
                            warnings.push("A watched folder read failed; its remaining entries will be retried on a later check.".into());
                            return Ok(false);
                        }
                        None => {
                            state.folders.pop();
                            return Ok(false);
                        }
                    };
                    let profile = &state.profile;
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        state.readable = false;
                        return Ok(false);
                    };
                    if is_link(&meta) {
                        return Ok(false);
                    }
                    if meta.is_dir() {
                        if profile.recursive {
                            state.next_folder = Some(path);
                        }
                        return Ok(false);
                    }
                    if !meta.is_file() || meta.len() == 0 || !video(&path) {
                        return Ok(false);
                    }
                    let Ok(current) = fingerprint_from_metadata(&meta) else {
                        state.readable = false;
                        return Ok(false);
                    };
                    let observation_key = format!("{}|{}", profile.id, key(&path));
                    state.unseen_observations.remove(&observation_key);
                    let source_identity = format!(
                        "{}|{}|{}|{}",
                        profile.id,
                        key(&path),
                        current.bytes,
                        current.modified_ns
                    );
                    state.unseen_history.remove(&source_identity);
                    if known.contains(&source_identity) {
                        // Finished and already-queued sources need no stability
                        // observations. Keep that bounded map for new arrivals.
                        observations.remove(&observation_key);
                        return Ok(false);
                    }
                    if !observations.contains_key(&observation_key)
                        && observations.len() >= MAX_OBSERVATIONS
                    {
                        if !state.observation_limit_reported {
                            warnings.push("The observation limit has been reached. Stale observations are cleared after a complete scan; remaining new items wait for the next scan.".into());
                            state.observation_limit_reported = true;
                        }
                        return Ok(false);
                    }
                    let observation = observations.entry(observation_key).or_insert(Observation {
                        fingerprint: current.clone(),
                        stable_since: timestamp,
                    });
                    if observation.fingerprint != current {
                        observation.fingerprint = current.clone();
                        observation.stable_since = timestamp;
                        return Ok(false);
                    }
                    if timestamp.saturating_sub(observation.stable_since) < profile.settle_seconds
                        || current.modified_ns / 1_000_000_000
                            > timestamp.saturating_sub(profile.settle_seconds) as u128
                    {
                        return Ok(false);
                    }
                    if items.len() + pending.len() >= MAX_PENDING {
                        if !state.queue_limit_reported {
                            warnings.push("The watched queue is full. Clear Finished Queue removes completed queue details while keeping handled-source protection.".into());
                            state.queue_limit_reported = true;
                        }
                        return Ok(false);
                    }
                    let output = match destination(profile, &path) {
                        Ok(output) => output,
                        Err(error) => {
                            if !state.destination_warning_reported {
                                warnings.push(format!(
                                    "{}: a watched video's output could not be prepared. {error}",
                                    profile.name
                                ));
                                state.destination_warning_reported = true;
                            }
                            return Ok(false);
                        }
                    };
                    let collision = !reserved_outputs.insert(key(&output)) || output.exists();
                    let (state, message) = if collision {
                        (
                            PendingState::Failed,
                            "An output exists or another queue item targets this destination; no output is overwritten.",
                        )
                    } else if profile.mode == WatchMode::AutoProcessCopies {
                        (
                            PendingState::Ready,
                            "Stable video observed. Automatic processing copies is enabled; source retained.",
                        )
                    } else {
                        (
                            PendingState::Review,
                            "Stable video observed. Stability does not prove download completion; review before processing.",
                        )
                    };
                    items.push(PendingItem {
                        id: unique_id(),
                        profile_id: profile.id.clone(),
                        input: path,
                        output,
                        fingerprint: current,
                        state,
                        message: message.into(),
                        output_bytes: None,
                        profile: profile.clone(),
                    });
                    return Ok(false);
                }
                if !state.readable {
                    return Ok(true);
                }
                // Preserve the existing complete single-pass policy. Continued
                // passes additionally revalidate unseen candidates below because
                // their enumeration can span several monitoring intervals.
                if !state.continued {
                    observations.retain(|path, _| !state.unseen_observations.contains(path));
                    retired
                        .entry(id.clone())
                        .or_insert_with(|| (state.profile.clone(), HashSet::new()))
                        .1
                        .extend(std::mem::take(&mut state.unseen_history));
                    return Ok(true);
                }
                if !state.traversed {
                    state.history_checks = std::mem::take(&mut state.unseen_history)
                        .into_iter()
                        .collect();
                    state.observation_checks = std::mem::take(&mut state.unseen_observations)
                        .into_iter()
                        .collect();
                    state.traversed = true;
                    return Ok(false);
                }
                if !state.readable_root() {
                    warnings.push("The watched source became unavailable; unseen history and observations are retained.".into());
                    return Ok(true);
                }
                if let Some(identity) = state.history_checks.pop() {
                    if stale_handled_identity(&state, &identity) {
                        retired
                            .entry(id.clone())
                            .or_insert_with(|| (state.profile.clone(), HashSet::new()))
                            .1
                            .insert(identity);
                    }
                    return Ok(false);
                }
                if let Some(path) = state.observation_checks.pop() {
                    if stale_observation(&state, &path) {
                        observations.remove(&path);
                    }
                    return Ok(false);
                }
                Ok(true)
            };
            if !one_step()? {
                continuations.insert(id.clone(), state);
            }
        }
    }
    Ok(ScanReport {
        receipts: Vec::new(),
        original_observations,
        scanned_profiles: profiles,
        continuations,
        observations,
        items,
        warnings,
        retired_history: retired.into_values().collect(),
    })
}

/// Used by exported hooks. Enqueues a durable receipt without opening a window or processing media.
pub fn enqueue_default(profile_id: &str, path: &Path) -> Result<()> {
    if !valid_id(profile_id) {
        return Err("The watched-folder profile identifier is invalid.".into());
    }
    let store = WatchStore::load_default()?;
    enqueue_in_store(&store, profile_id, path)
}
fn enqueue_in_store(store: &WatchStore, profile_id: &str, path: &Path) -> Result<()> {
    let profile = store
        .profiles
        .iter()
        .find(|p| p.id == profile_id && p.enabled)
        .ok_or("The watched-folder profile is unavailable or disabled.")?;
    let (input, stamp) = validate_notification(profile, path)?;
    let receipt = Receipt {
        language: "en-GB".into(),
        schema: 1,
        profile_id: profile_id.into(),
        fingerprint: stamp,
        path: input,
    };
    let bytes = serde_json::to_vec(&receipt)
        .map_err(|_| "The watched-folder receipt could not be encoded.")?;
    if bytes.len() as u64 > MAX_RECEIPT {
        return Err("The watched-folder receipt exceeds the safety limit.".into());
    }
    let inbox = store.root.join("watch-inbox");
    if inbox.exists()
        && fs::read_dir(&inbox)
            .map_err(|_| "The watched-folder inbox is unavailable.")?
            .take(20_001)
            .count()
            >= 20_000
    {
        return Err(
            "The watched-folder inbox is full. Open the application to review queued items.".into(),
        );
    }
    atomic_write(&inbox.join(format!("{}.json", unique_id())), &bytes, false)
}
fn ps_literal(value: &str) -> Result<String> {
    if value.contains(['\0', '\r', '\n']) {
        return Err("The script configuration contains unsupported control characters.".into());
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}
fn script_text(profile: &WatchProfile, exe: &Path, kind: ScriptKind) -> Result<String> {
    let exe = ps_literal(&exe.to_string_lossy())?;
    let id = ps_literal(&profile.id)?;
    let source = ps_literal(&profile.source.to_string_lossy())?;
    let body = match kind {
        ScriptKind::CompletionHook => format!(
            r#"param([Parameter(Mandatory = $true)][string]$InputPath)
$ErrorActionPreference = 'Stop'
$app = {exe}
$profile = {id}
# Receipt only. Processing requires the application to be open and the profile enabled.
& $app @('--watch-enqueue', $profile, '--path', $InputPath)
if ($LASTEXITCODE -ne 0) {{ throw 'The completed video could not be queued. No source was changed.' }}
"#
        ),
        ScriptKind::WatchFolder => format!(
            r#"param([ValidateRange(10, 86400)][int]$IntervalSeconds = 30)
$ErrorActionPreference = 'Stop'
$app = {exe}
$profile = {id}
$source = {source}
$seen = @{{}}
$extensions = @({extensions})
$lastScanWarning = ''
# Run manually. No service, scheduled task or startup entry is installed.
# Stability is checked by the application and does not prove a download has finished.
while ($true) {{
    $scanErrors = @()
    $items = @()
    try {{
        $items = Get-ChildItem -LiteralPath $source -File {recurse} -ErrorAction SilentlyContinue -ErrorVariable scanErrors
    }} catch {{
        $scanErrors = @($_)
    }}
    if ($scanErrors.Count -gt 0) {{
        $message = [string]$scanErrors[0]
        if ($message -ne $lastScanWarning) {{ Write-Warning "Watch folder scan incomplete. Will retry in $IntervalSeconds seconds. $message" }}
        $lastScanWarning = $message
    }} else {{
        $lastScanWarning = ''
    }}
    foreach ($item in $items) {{
        if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0 -or $extensions -notcontains $item.Extension.ToLowerInvariant()) {{ continue }}
        $stamp = [string]$item.Length + ':' + [string]$item.LastWriteTimeUtc.Ticks
        if ($seen[$item.FullName] -eq $stamp) {{ continue }}
        & $app @('--watch-enqueue', $profile, '--path', $item.FullName)
        if ($LASTEXITCODE -eq 0) {{ $seen[$item.FullName] = $stamp }}
    }}
    Start-Sleep -Seconds $IntervalSeconds
}}
"#,
            extensions = crate::backend::VIDEO_INPUT_EXTENSIONS
                .iter()
                .map(|extension| format!("'.{extension}'"))
                .collect::<Vec<_>>()
                .join(", "),
            recurse = if profile.recursive { "-Recurse" } else { "" }
        ),
    };
    // UTF-8 BOM keeps Windows PowerShell 5.1 paths intact without locale assumptions.
    Ok(format!(
        "\u{feff}# Language: en-GB\r\n# Originals are never moved, deleted or replaced.\r\n{}",
        body.replace('\n', "\r\n")
    ))
}

/// Isolated integration evidence, using only a generated two-second video.
pub fn self_test() -> Result<serde_json::Value> {
    struct Sandbox(PathBuf);
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = std::env::temp_dir().join(format!("watch-integration-{}", unique_id()));
    fs::create_dir(&root)
        .map_err(|_| "The isolated watched-folder test location cannot be created.")?;
    let sandbox = Sandbox(root.clone());
    let generated = media_engine::prepare_gui_fixture(&root.join("source"))?;
    let input = generated
        .first()
        .ok_or("Generated video is unavailable.")?
        .clone();
    let original = fs::read(&input).map_err(|_| "The generated video cannot be read.")?;
    let mut profile = WatchProfile {
        enabled: true,
        source: root.join("source"),
        output: root.join("output"),
        work_root: root.join("work"),
        settle_seconds: 10,
        reserve_bytes: 0,
        ..Default::default()
    };
    profile.encode.preset = "ultrafast".into();
    let file = OpenOptions::new()
        .write(true)
        .open(&input)
        .map_err(|_| "The generated modification time cannot be opened.")?;
    file.set_times(
        fs::FileTimes::new()
            .set_modified(UNIX_EPOCH + Duration::from_secs(now().saturating_sub(120))),
    )
    .map_err(|_| "The generated modification time cannot be prepared.")?;
    drop(file);
    let mut store = WatchStore::open_at(&root.join("settings"))?;
    store.profiles.push(profile.clone());
    store.save()?;
    enqueue_in_store(&store, &profile.id, &input)?;
    enqueue_in_store(&store, &profile.id, &profile.source)?;
    if store.drain_inbox()? != 2 {
        return Err("Watched-folder integration failed: inbox receipts.".into());
    }
    let fresh = scan(
        store.profiles.clone(),
        store.observations.clone(),
        Vec::new(),
        HashSet::new(),
        &AtomicBool::new(false),
    )?;
    if !fresh.items.is_empty() {
        return Err("Watched-folder integration failed: readiness grace.".into());
    }
    for observation in store.observations.values_mut() {
        observation.stable_since = now().saturating_sub(30);
    }
    let ready = scan(
        store.profiles.clone(),
        store.observations.clone(),
        Vec::new(),
        HashSet::new(),
        &AtomicBool::new(false),
    )?;
    if store.apply_scan(ready)? != 1 || store.pending[0].state != PendingState::Review {
        return Err("Watched-folder integration failed: default review queue.".into());
    }
    let id = store.pending[0].id.clone();
    store.approve(std::slice::from_ref(&id))?;
    let job = store.prepare_job(&id)?;
    store.mark_started(&id)?;
    let recovered = WatchStore::open_at(&root.join("settings"))?;
    if recovered.pending[0].state != PendingState::Review {
        return Err("Watched-folder integration failed: interrupted recovery.".into());
    }
    let mut controller = media_engine::Controller::default();
    controller.start(vec![job])?;
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut completed = false;
    while controller.is_busy() {
        for event in controller.poll() {
            match event {
                media_engine::MediaEvent::JobComplete { bytes, .. } => {
                    store.mark_complete(&id, bytes)?;
                    completed = true;
                }
                media_engine::MediaEvent::JobFailed { .. } => {
                    return Err("Watched-folder integration failed: generated compression.".into());
                }
                _ => {}
            }
        }
        if Instant::now() > deadline {
            controller.stop();
            return Err("Watched-folder integration timed out.".into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    // Drain the final queued event after a worker has finished.
    for event in controller.poll() {
        if let media_engine::MediaEvent::JobComplete { bytes, .. } = event {
            store.mark_complete(&id, bytes)?;
            completed = true;
        }
    }
    if !completed
        || fs::read(&input).map_err(|_| "The generated source cannot be verified.")? != original
    {
        return Err("Watched-folder integration failed: original preservation.".into());
    }
    let output = store.pending[0].output.clone();
    if !output.is_file() || media_engine::probe(&output)?.tracks.len() != 7 {
        return Err("Watched-folder integration failed: all tracks retained.".into());
    }
    store.pending.clear();
    store.save()?;
    let reloaded = WatchStore::open_at(&root.join("settings"))?;
    let dedup = scan(
        reloaded.profiles.clone(),
        reloaded.observations.clone(),
        Vec::new(),
        reloaded.handled.clone(),
        &AtomicBool::new(false),
    )?;
    if !dedup.items.is_empty() {
        return Err("Watched-folder integration failed: durable deduplication.".into());
    }
    store.export_script(
        &profile.id,
        &root.join("completion-hook.ps1"),
        ScriptKind::CompletionHook,
    )?;
    store.export_script(
        &profile.id,
        &root.join("manual-watch.ps1"),
        ScriptKind::WatchFolder,
    )?;
    let checks = vec![
        "Generated two-second media",
        "Durable file and folder completion receipts",
        "Readiness grace",
        "Review queue default",
        "Approval and source fingerprint recheck",
        "Interrupted item recovery",
        "Copy-only compression",
        "Seven discovered tracks retained",
        "Original bytes unchanged",
        "Durable deduplication after clearing history",
        "No-clobber script exports",
    ];
    drop(sandbox);
    Ok(
        serde_json::json!({"Language":"en-GB","Status":"Passed","Checks":checks,"OriginalsPreserved":true}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("watch-tests-{}", unique_id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn profile(&self) -> WatchProfile {
            let source = self.0.join("source");
            fs::create_dir(&source).unwrap();
            WatchProfile {
                enabled: true,
                source,
                output: self.0.join("output"),
                work_root: self.0.join("work"),
                settle_seconds: 10,
                ..Default::default()
            }
        }
        fn item(&self, profile: &WatchProfile, state: PendingState) -> PendingItem {
            let input = profile
                .source
                .join(format!("generated-{}.mkv", unique_id()));
            fs::write(&input, b"generated fixture").unwrap();
            let input = fs::canonicalize(input).unwrap();
            PendingItem {
                id: unique_id(),
                profile_id: profile.id.clone(),
                output: destination(profile, &input).unwrap(),
                fingerprint: fingerprint(&input).unwrap(),
                input,
                state,
                message: String::new(),
                output_bytes: None,
                profile: profile.clone(),
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn undo_skip_survives_restart_and_keeps_other_skips() {
        let f = Fixture::new();
        let p = f.profile();
        let a = f.item(&p, PendingState::Ready);
        let b = f.item(&p, PendingState::Review);
        let ids = [a.id.clone(), b.id.clone()];
        {
            let mut store = WatchStore::open_at(&f.0).unwrap();
            store.profiles.push(p);
            store.pending = vec![a, b];
            store.skip(&ids).unwrap();
        }
        {
            let mut store = WatchStore::open_at(&f.0).unwrap();
            assert!(
                store
                    .undo_skips(&[ids[0].clone(), "missing".into()])
                    .is_err()
            );
            assert_eq!(store.handled_count(None), 2);
            store.undo_skips(&ids[..1]).unwrap();
            assert!(store.undo_skips(&ids).is_err());
        }
        let store = WatchStore::open_at(&f.0).unwrap();
        assert_eq!(store.pending[0].state, PendingState::Review);
        assert_eq!(store.pending[1].state, PendingState::Skipped);
        assert_eq!(store.handled_count(None), 1);
        assert!(store.handled.contains(&item_identity(&store.pending[1])));
    }

    #[test]
    fn routes_reject_cycles_and_hold_only_affected_automatic_profiles_on_reopen() {
        let fixture = Fixture::new();
        let mut a = fixture.profile();
        a.mode = WatchMode::AutoProcessCopies;
        let mut b = a.clone();
        b.id = unique_id();
        b.source = a.output.clone();
        b.output = fixture.0.join("third");
        let mut c = b.clone();
        c.id = unique_id();
        c.source = b.output.clone();
        c.output = a.source.clone();
        fs::create_dir(&b.source).unwrap();
        fs::create_dir(&c.source).unwrap();
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.upsert_profile(a.clone()).unwrap();
        store.upsert_profile(b.clone()).unwrap();
        assert!(automatic_cycles(&store.profiles).is_empty());
        assert_eq!(store.upsert_profile(c.clone()).unwrap_err(), ROUTE_LOOP);
        assert_eq!(store.profiles.len(), 2);
        b.output = a.source.clone();
        assert_eq!(store.upsert_profile(b.clone()).unwrap_err(), ROUTE_LOOP);
        b.enabled = false;
        store.upsert_profile(b.clone()).unwrap();
        b.enabled = true;
        assert!(store.upsert_profile(b.clone()).is_err());
        store.profiles = vec![a.clone(), b, c];
        let item = fixture.item(&a, PendingState::Ready);
        let id = item.id.clone();
        store.pending.push(item);
        assert_eq!(store.mark_started(&id).unwrap_err(), ROUTE_LOOP);
        store.save().unwrap();
        let reopened = WatchStore::open_at(&fixture.0).unwrap();
        assert_eq!(reopened.pending[0].state, PendingState::Review);
        assert_eq!(reopened.profiles[0].mode, WatchMode::QueueForReview);
        assert_eq!(reopened.profiles[1].mode, WatchMode::QueueForReview);
        assert_eq!(reopened.profiles[2].mode, WatchMode::AutoProcessCopies);
        assert!(reopened.next_automatic_id().is_none());
    }

    #[test]
    fn track_omission_requires_opt_in_and_retains_subtitles_and_attachments() {
        let mut saved = serde_json::to_value(WatchProfile::default()).unwrap();
        saved
            .as_object_mut()
            .unwrap()
            .remove("omit_auxiliary_data_tracks");
        let restored: WatchProfile = serde_json::from_value(saved).unwrap();
        assert!(!restored.omit_auxiliary_data_tracks);
        let mut tracks: Vec<_> = ["video", "audio", "data", "subtitle", "attachment"]
            .iter()
            .enumerate()
            .map(|(i, kind)| media_engine::TrackInfo {
                index: i as u32,
                kind: kind.to_string(),
                codec: "bin_data".into(),
                language: String::new(),
                title: String::new(),
                default: false,
                forced: false,
                channels: None,
            })
            .collect();
        assert!(
            retained_streams(&tracks, false)
                .unwrap_err()
                .contains("track 2")
        );
        assert_eq!(retained_streams(&tracks, true).unwrap(), vec![0, 1, 3, 4]);
        tracks[2].kind = "unknown".into();
        assert!(
            retained_streams(&tracks, true)
                .unwrap_err()
                .contains("Unknown")
        );
    }

    #[test]
    fn invalidation_drops_open_directory_cursors_and_late_reports() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        old_generated_source(&profile.source.join("example.mkv"));
        let mut report = scan_bounded(
            vec![profile.clone()],
            HashMap::new(),
            vec![],
            HashSet::new(),
            &AtomicBool::new(false),
            2,
        )
        .unwrap();
        assert_eq!(report.continuations[&profile.id].folders.len(), 1);
        let (tx, rx) = mpsc::channel();
        let mut scanner = WatchScanner {
            continuations: Mutex::new(std::mem::take(&mut report.continuations)),
            receiver: Some(rx),
            cancel: None,
            next_profile: 0,
        };
        scanner.invalidate();
        assert!(scanner.continuations.lock().unwrap().is_empty());
        assert!(tx.send(Ok(report)).is_err());
        assert!(scanner.poll().is_none());
        fs::rename(profile.source, fixture.0.join("renamed")).unwrap();
    }

    #[test]
    fn indexed_destination_check_exempts_skipped_and_failed_at_scale() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let source = old_generated_source(&profile.source.join("same.mp4"));
        let candidate = fixture.item(&profile, PendingState::Review);
        let mut observations = scan(
            vec![profile.clone()],
            HashMap::new(),
            vec![],
            HashSet::new(),
            &AtomicBool::new(false),
        )
        .unwrap()
        .observations;
        for observation in observations.values_mut() {
            observation.stable_since = 0;
        }
        for size in [1_000, MAX_PENDING - 1] {
            let mut pending: Vec<_> = (0..size)
                .map(|i| {
                    let mut row = candidate.clone();
                    row.id = format!("row-{i}");
                    row.output = fixture.0.join(format!("{i}.mkv"));
                    row
                })
                .collect();
            pending[0].output = destination(&profile, &source).unwrap();
            pending[0].state = PendingState::Skipped;
            pending[1].output = pending[0].output.clone();
            pending[1].state = PendingState::Failed;
            let start = Instant::now();
            let report = scan(
                vec![profile.clone()],
                observations.clone(),
                pending,
                HashSet::new(),
                &AtomicBool::new(false),
            )
            .unwrap();
            eprintln!("{size} watched destination checks: {:?}", start.elapsed());
            assert_eq!(report.items.len(), 1);
            assert_eq!(report.items[0].state, PendingState::Review);
        }
    }

    #[test]
    fn new_copy_layout_groups_the_source_once_and_discovery_creates_no_output_folders() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let nested = profile.source.join("nested");
        fs::create_dir(&nested).unwrap();
        let input = nested.join("generated.mp4");
        fs::write(&input, b"generated fixture").unwrap();
        let actual = destination(&profile, &fs::canonicalize(input).unwrap()).unwrap();
        let expected = projected(&profile.output)
            .unwrap()
            .join("source/nested/generated.mkv");
        assert_eq!(actual, expected);
        assert!(!profile.output.exists());
        assert!(!profile.work_root.exists());
    }
    #[test]
    fn old_watch_profile_snapshots_keep_their_flat_destination_scope() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let input = profile.source.join("generated.mp4");
        fs::write(&input, b"generated fixture").unwrap();
        let mut saved = serde_json::to_value(&profile).unwrap();
        saved.as_object_mut().unwrap().remove("output_scope");
        let restored: WatchProfile = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.output_scope, "legacy");
        assert_eq!(
            destination(&restored, &fs::canonicalize(input).unwrap()).unwrap(),
            projected(&profile.output).unwrap().join("generated.mkv")
        );
    }
    #[test]
    fn output_layout_never_guesses_from_a_matching_destination_name() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.output = fixture.0.join("results/source");
        let input = profile.source.join("generated.mp4");
        fs::write(&input, b"generated fixture").unwrap();
        let input = fs::canonicalize(input).unwrap();
        assert_eq!(
            destination(&profile, &input).unwrap(),
            projected(&profile.output)
                .unwrap()
                .join("source/generated.mkv")
        );
        profile.output_scope = "unexpected".into();
        assert!(destination(&profile, &input).is_err());
    }
    #[test]
    fn defaults_are_disabled_and_review_only() {
        let p = WatchProfile::default();
        assert!(!p.enabled);
        assert_eq!(p.mode, WatchMode::QueueForReview);
    }
    #[test]
    fn storage_is_en_gb_and_preserves_disabled_drafts() {
        let f = Fixture::new();
        let mut s = WatchStore::open_at(&f.0).unwrap();
        s.profiles.push(WatchProfile::default());
        s.save().unwrap();
        let bytes = fs::read(f.0.join(STORE_NAME)).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["Language"], "en-GB");
        assert_eq!(WatchStore::open_at(&f.0).unwrap().profiles.len(), 1);
    }
    #[test]
    fn overlapping_locations_are_rejected() {
        let f = Fixture::new();
        let mut p = f.profile();
        p.output = p.source.join("output");
        assert!(WatchStore::validate_profile(&p).is_err());
        p.output = f.0.join("output");
        p.work_root = p.output.clone();
        assert!(WatchStore::validate_profile(&p).is_err());
    }
    #[test]
    fn grouped_output_validation_allows_common_parents_but_rejects_real_overlap() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.output = fixture.0.join("shared");
        profile.work_root = profile.output.join("job-storage");
        assert!(WatchStore::validate_profile(&profile).is_ok());
        let input = profile.source.join("nested/generated.mp4");
        fs::create_dir_all(input.parent().unwrap()).unwrap();
        fs::write(&input, b"generated fixture").unwrap();
        assert_eq!(
            destination(&profile, &fs::canonicalize(&input).unwrap()).unwrap(),
            projected(&profile.output)
                .unwrap()
                .join("source/nested/generated.mkv")
        );
        assert!(
            !profile.output.exists(),
            "Validation and discovery must not create destination folders"
        );
        profile.work_root = profile.output.join("source/job-storage");
        assert!(WatchStore::validate_profile(&profile).is_err());
        profile.work_root = fixture.0.join("job-storage");
        profile.output = profile.source.clone();
        assert!(WatchStore::validate_profile(&profile).is_err());
        profile.output = fixture.0.join("shared");
        profile.work_root = profile.output.join("job-storage");
        profile.output_scope = "legacy".into();
        assert!(
            WatchStore::validate_profile(&profile).is_err(),
            "Legacy snapshots retain their flat output boundary"
        );
    }
    #[test]
    fn grouped_destination_below_selected_parent_is_used_when_checking_source_overlap() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.source = fixture.0.join("shared/input/Library");
        fs::create_dir_all(&profile.source).unwrap();
        profile.output = fixture.0.join("shared");
        profile.work_root = fixture.0.join("jobs");
        assert!(WatchStore::validate_profile(&profile).is_ok());
        let input = profile.source.join("generated.mp4");
        fs::write(&input, b"generated fixture").unwrap();
        assert_eq!(
            destination(&profile, &fs::canonicalize(&input).unwrap()).unwrap(),
            projected(&profile.output)
                .unwrap()
                .join("Library/generated.mkv")
        );
        profile.source = fixture.0.join("shared/Library");
        fs::create_dir(&profile.source).unwrap();
        assert!(
            WatchStore::validate_profile(&profile).is_err(),
            "Actual generated output must not alias the source"
        );
    }
    #[test]
    fn partial_and_non_video_sources_are_rejected() {
        assert!(!video(Path::new("clip.mkv.part")));
        assert!(!video(Path::new("clip.mp4.!qB")));
        assert!(!video(Path::new(".clip.mp4")));
        assert!(!video(Path::new("notes.txt")));
        for extension in crate::backend::VIDEO_INPUT_EXTENSIONS {
            assert!(video(Path::new(&format!(
                "clip.{}",
                extension.to_ascii_uppercase()
            ))));
            assert!(!video(Path::new(&format!("clip.{extension}.partial"))));
        }
    }
    #[test]
    fn stable_observation_is_required_and_deduplicated() {
        let f = Fixture::new();
        let p = f.profile();
        let path = p.source.join("synthetic.mkv");
        fs::write(&path, b"generated fixture, never decoded").unwrap();
        let cancel = AtomicBool::new(false);
        let first = scan(
            vec![p.clone()],
            HashMap::new(),
            Vec::new(),
            HashSet::new(),
            &cancel,
        )
        .unwrap();
        assert!(first.items.is_empty());
        let mut observations = first.observations;
        for o in observations.values_mut() {
            o.stable_since = now().saturating_sub(30);
            o.fingerprint.modified_ns = 0;
        }
        let second = scan(vec![p], observations, Vec::new(), HashSet::new(), &cancel).unwrap();
        assert!(
            second.items.is_empty(),
            "changed fingerprint restarts readiness"
        );
    }
    #[test]
    fn complete_scan_reclaims_vanished_observations_and_admits_new_sources_after_capacity() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let input = profile.source.join("generated-current.mkv");
        fs::write(&input, b"generated metadata-only source").unwrap();
        let mut observations = HashMap::new();
        for index in 0..MAX_OBSERVATIONS {
            observations.insert(
                format!(
                    "{}|{}",
                    profile.id,
                    key(&profile.source.join(format!("vanished-{index}.mkv")))
                ),
                Observation {
                    fingerprint: Fingerprint {
                        bytes: 1,
                        modified_ns: 0,
                    },
                    stable_since: 0,
                },
            );
        }
        let first = scan(
            vec![profile.clone()],
            observations,
            Vec::new(),
            HashSet::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(first.items.is_empty());
        assert!(first.observations.is_empty());
        assert_eq!(first.warnings.len(), 1);
        let second = scan(
            vec![profile.clone()],
            first.observations,
            Vec::new(),
            HashSet::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(second.observations.len(), 1);
        assert!(second.items.is_empty());
        let mut observations = second.observations;
        let observation = observations.values_mut().next().unwrap();
        observation.stable_since = now().saturating_sub(1000);
        let file = fs::OpenOptions::new().write(true).open(&input).unwrap();
        file.set_times(
            fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
        )
        .unwrap();
        drop(file);
        observation.fingerprint = fingerprint(&input).unwrap();
        let third = scan(
            vec![profile],
            observations,
            Vec::new(),
            HashSet::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(third.items.len(), 1);
        assert_eq!(fs::read(input).unwrap(), b"generated metadata-only source");
    }
    #[test]
    fn interrupted_watch_scan_preserves_unseen_observations() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let observation_key = format!("{}|{}", profile.id, key(&profile.source.join("unseen.mkv")));
        let observations = HashMap::from([(
            observation_key.clone(),
            Observation {
                fingerprint: Fingerprint {
                    bytes: 1,
                    modified_ns: 0,
                },
                stable_since: 0,
            },
        )]);
        let report = scan(
            vec![profile],
            observations,
            Vec::new(),
            HashSet::new(),
            &AtomicBool::new(true),
        )
        .unwrap();
        assert!(report.observations.contains_key(&observation_key));
        assert!(report.items.is_empty());
    }
    #[test]
    fn complete_readable_scans_retire_only_absent_or_changed_handled_identities() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        let current = fixture.item(&profile, PendingState::Complete);
        let absent = fixture.item(&profile, PendingState::Complete);
        let changed = fixture.item(&profile, PendingState::Complete);
        store.profiles.push(profile.clone());
        store.handled = HashSet::from([
            item_identity(&current),
            item_identity(&absent),
            item_identity(&changed),
        ]);
        store.handled_limit = 3;
        fs::remove_file(&absent.input).unwrap();
        fs::write(&changed.input, b"different generated bytes").unwrap();
        store.observations.insert(
            format!("{}|{}", profile.id, key(&current.input)),
            Observation {
                fingerprint: current.fingerprint.clone(),
                stable_since: 0,
            },
        );
        let pending = fixture.item(&profile, PendingState::Review);
        store.pending.push(pending.clone());
        let report = scan(
            store.profiles.clone(),
            store.observations.clone(),
            store.pending.clone(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        store.apply_scan(report).unwrap();
        assert_eq!(store.handled, HashSet::from([item_identity(&current)]));
        assert!(!store.observations.contains_key(&format!(
            "{}|{}",
            profile.id,
            key(&current.input)
        )));
        assert_eq!(store.pending.len(), 1);
        assert_eq!(store.pending[0].id, pending.id);
        assert_eq!(store.pending[0].state, PendingState::Review);
        assert_eq!(fs::read(&current.input).unwrap(), b"generated fixture");
        assert_eq!(
            WatchStore::open_at(&fixture.0.join("settings"))
                .unwrap()
                .handled,
            store.handled
        );
    }
    #[test]
    fn bounded_cancelled_offline_and_unreadable_scans_keep_handled_protection() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let current = fixture.item(&profile, PendingState::Complete);
        let absent = format!(
            "{}|{}|1|0",
            profile.id,
            key(&profile.source.join("absent.mkv"))
        );
        let handled = HashSet::from([item_identity(&current), absent]);
        let second = fixture.item(&profile, PendingState::Review);
        let _ = second;
        let limited = scan_bounded(
            vec![profile.clone()],
            HashMap::new(),
            Vec::new(),
            handled.clone(),
            &AtomicBool::new(false),
            1,
        )
        .unwrap();
        assert!(limited.retired_history.is_empty());
        assert!(!limited.warnings.is_empty());
        let cancelled = scan(
            vec![profile.clone()],
            HashMap::new(),
            Vec::new(),
            handled.clone(),
            &AtomicBool::new(true),
        )
        .unwrap();
        assert!(cancelled.retired_history.is_empty());
        let nested = profile.source.join("unreadable");
        fs::create_dir(&nested).unwrap();
        let nested = fs::canonicalize(nested).unwrap();
        let mut denied = false;
        let unreadable = scan_readable(
            vec![profile.clone()],
            HashMap::new(),
            Vec::new(),
            handled.clone(),
            &AtomicBool::new(false),
            MAX_SCAN_ENTRIES,
            |path| {
                if path == nested {
                    denied = true;
                    Err(std::io::ErrorKind::PermissionDenied.into())
                } else {
                    fs::read_dir(path)
                }
            },
        )
        .unwrap();
        assert!(
            denied,
            "The generated unreadable-subfolder branch must execute."
        );
        assert!(unreadable.retired_history.is_empty());
        let mut offline = profile.clone();
        offline.source = fixture.0.join("offline-root");
        let offline = scan(
            vec![offline],
            HashMap::new(),
            Vec::new(),
            handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(offline.retired_history.is_empty());
        for report in [limited, cancelled, unreadable, offline] {
            let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
            store.profiles = vec![profile.clone()];
            store.handled = handled.clone();
            store.apply_scan(report).unwrap();
            assert_eq!(store.handled, handled);
        }
    }
    #[test]
    fn oversize_scan_saves_a_restartable_prefix_and_retains_receipts() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.name = "Large watch profile ".repeat(5);
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles.push(profile.clone());
        let mut report = scan(
            vec![profile.clone()],
            HashMap::new(),
            vec![],
            HashSet::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let item = fixture.item(&profile, PendingState::Review);
        let receipt = fixture.0.join("deferred-receipt");
        fs::write(&receipt, b"test").unwrap();
        report.receipts.push(File::open(&receipt).unwrap());
        report.items = (0..MAX_PENDING)
            .map(|i| {
                let mut row = item.clone();
                row.id = unique_id();
                let leaf = format!("clip-{i}.mkv");
                row.input.set_file_name(&leaf);
                row.output.set_file_name(leaf);
                row
            })
            .collect();
        let admitted = store.apply_scan(report).unwrap();
        assert!(admitted > 0 && admitted < MAX_PENDING);
        assert!(store.warning.as_deref().unwrap().contains("deferred"));
        assert!(receipt.exists());
        assert!(fs::metadata(fixture.0.join(STORE_NAME)).unwrap().len() < MAX_STORE);
        drop(store);
        assert_eq!(
            WatchStore::open_at(&fixture.0).unwrap().pending.len(),
            admitted
        );
    }
    #[test]
    fn unchanged_watch_scan_does_not_need_a_write_to_saved_settings() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles.push(profile.clone());
        store.save().unwrap();
        let report = scan(
            vec![profile],
            HashMap::new(),
            Vec::new(),
            HashSet::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let _guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(fixture.0.join(STORE_NAME))
            .unwrap();

        assert_eq!(store.apply_scan(report).unwrap(), 0);
        assert!(store.observations.is_empty());
        assert!(store.pending.is_empty());
    }

    #[test]
    fn failed_inbox_commit_keeps_receipt_and_previous_observations_for_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.enabled = true;
        let source = profile.source.join("submitted.mkv");
        fs::write(&source, b"generated watched media").unwrap();
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles.push(profile.clone());
        store.save().unwrap();
        enqueue_in_store(&store, &profile.id, &source).unwrap();
        let guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(fixture.0.join(STORE_NAME))
            .unwrap();
        assert!(store.drain_inbox().is_err());
        assert!(store.observations.is_empty());
        assert_eq!(
            fs::read_dir(fixture.0.join("watch-inbox")).unwrap().count(),
            1
        );

        drop(guard);
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert_eq!(store.observations.len(), 1);
        assert_eq!(
            fs::read_dir(fixture.0.join("watch-inbox")).unwrap().count(),
            0
        );
    }

    #[test]
    fn stopped_manual_jobs_do_not_enter_automatic_lane_after_reopen() {
        let fixture = Fixture::new();
        let settings = fixture.0.join("settings");
        let mut profile = fixture.profile();
        profile.enabled = true;
        profile.mode = WatchMode::AutoProcessCopies;
        let mut store = WatchStore::open_at(&settings).unwrap();
        store.profiles.push(profile.clone());
        let waiting = fixture.item(&profile, PendingState::Ready);
        let unrelated = fixture.item(&profile, PendingState::Ready);
        let manual_id = waiting.id.clone();
        let auto_id = unrelated.id.clone();
        store.pending = vec![waiting, unrelated];

        store
            .hold_waiting_approvals(std::slice::from_ref(&manual_id))
            .unwrap();
        assert_eq!(store.pending[0].state, PendingState::Review);
        assert!(!store.automatic_is_ready(&manual_id));
        assert_eq!(store.next_automatic_id().as_deref(), Some(auto_id.as_str()));
        drop(store);

        let store = WatchStore::open_at(&settings).unwrap();
        assert_eq!(store.pending[0].state, PendingState::Review);
        assert_eq!(store.next_automatic_id().as_deref(), Some(auto_id.as_str()));
    }

    #[test]
    fn returning_a_failure_for_review_does_not_rearm_automatic_processing() {
        let fixture = Fixture::new();
        let settings = fixture.0.join("settings");
        let mut profile = fixture.profile();
        profile.enabled = true;
        profile.mode = WatchMode::AutoProcessCopies;
        let mut store = WatchStore::open_at(&settings).unwrap();
        store.profiles.push(profile.clone());
        let mut failed = fixture.item(&profile, PendingState::Failed);
        failed.message = "The source location was unavailable.".into();
        let id = failed.id.clone();
        store.pending.push(failed.clone());
        store
            .return_failed_to_queue(std::slice::from_ref(&id))
            .unwrap();

        assert_eq!(store.pending[0].state, PendingState::Review);
        assert!(store.ready_auto_ids().is_empty());
        assert!(store.mark_started(&id).is_err());
        drop(store);
        let persisted = WatchStore::open_at(&settings).unwrap();
        assert_eq!(persisted.pending[0].state, PendingState::Review);
        assert_eq!(persisted.pending[0].input, failed.input);
        assert_eq!(persisted.pending[0].message, failed.message);
        assert!(persisted.ready_auto_ids().is_empty());
    }

    #[test]
    fn stale_scan_cannot_prune_an_edited_profile_or_a_new_completion() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let absent = format!(
            "{}|{}|1|0",
            profile.id,
            key(&profile.source.join("absent.mkv"))
        );
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        store.handled.insert(absent.clone());
        let report = scan(
            store.profiles.clone(),
            HashMap::new(),
            Vec::new(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        store.profiles[0].name = "Changed While Scanning".into();
        store.apply_scan(report).unwrap();
        assert!(store.handled.contains(&absent));
        let report = scan(
            store.profiles.clone(),
            HashMap::new(),
            Vec::new(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let recent = fixture.item(&profile, PendingState::Complete);
        store.handled.insert(item_identity(&recent));
        store.apply_scan(report).unwrap();
        assert!(!store.handled.contains(&absent));
        assert!(store.handled.contains(&item_identity(&recent)));
    }
    #[test]
    fn handled_capacity_is_reserved_before_start_and_cannot_be_consumed_by_skip() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        store.handled_limit = 2;
        let old = fixture.item(&profile, PendingState::Complete);
        store.handled.insert(item_identity(&old));
        let active = fixture.item(&profile, PendingState::Ready);
        let waiting = fixture.item(&profile, PendingState::Review);
        store.pending = vec![old, active.clone(), waiting.clone()];
        store.mark_started(&active.id).unwrap();
        assert!(
            store
                .skip(std::slice::from_ref(&waiting.id))
                .unwrap_err()
                .contains("history is full")
        );
        assert_eq!(store.pending[2].state, PendingState::Review);
        store.mark_complete(&active.id, 100).unwrap();
        assert_eq!(store.handled.len(), 2);
        assert_eq!(store.clear_finished_queue().unwrap(), 2);
        assert_eq!(store.pending[0].id, waiting.id);
        assert_eq!(store.handled.len(), 2);
        assert!(store.mark_started(&waiting.id).is_err());
    }
    #[test]
    fn full_history_refuses_new_output_before_processing_and_reclaims_absent_records() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        store.handled_limit = 1;
        store.handled.insert(format!(
            "{}|{}|1|0",
            profile.id,
            key(&profile.source.join("absent.mkv"))
        ));
        let waiting = fixture.item(&profile, PendingState::Ready);
        store.pending.push(waiting.clone());
        assert!(
            store
                .mark_started(&waiting.id)
                .unwrap_err()
                .contains("history is full")
        );
        assert_eq!(store.pending[0].state, PendingState::Ready);
        assert!(!waiting.output.exists());
        let report = scan(
            store.profiles.clone(),
            HashMap::new(),
            store.pending.clone(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        store.apply_scan(report).unwrap();
        store.mark_started(&waiting.id).unwrap();
        assert_eq!(store.pending[0].state, PendingState::Processing);
    }
    #[test]
    fn confirmed_history_reset_forces_review_preserves_queue_and_rejects_active_work() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.mode = WatchMode::AutoProcessCopies;
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        let waiting = fixture.item(&profile, PendingState::Ready);
        let finished = fixture.item(&profile, PendingState::Complete);
        store.handled.insert(item_identity(&finished));
        store.pending = vec![waiting.clone(), finished.clone()];
        assert!(store.reset_handled_history(&profile.id, false).is_err());
        assert_eq!(store.handled.len(), 1);
        assert_eq!(store.pending[0].state, PendingState::Ready);
        store.pending[0].state = PendingState::Processing;
        assert!(store.reset_handled_history(&profile.id, true).is_err());
        store.pending[0].state = PendingState::Ready;
        assert_eq!(store.reset_handled_history(&profile.id, true).unwrap(), 1);
        assert_eq!(store.profiles[0].mode, WatchMode::QueueForReview);
        assert_eq!(store.pending[0].state, PendingState::Review);
        assert_eq!(store.pending[1].state, PendingState::Complete);
        assert_eq!(store.pending[0].input, waiting.input);
        assert_eq!(
            serde_json::to_value(&store.pending[0].profile).unwrap(),
            serde_json::to_value(&waiting.profile).unwrap()
        );
        assert_eq!(fs::read(&finished.input).unwrap(), b"generated fixture");
        let reopened = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        assert!(reopened.handled.is_empty());
        assert_eq!(reopened.pending.len(), 2);
        assert!(reopened.ready_auto_ids().is_empty());
    }
    #[test]
    fn returning_absent_sources_become_fresh_observations_while_present_sources_stay_handled() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let item = fixture.item(&profile, PendingState::Complete);
        let bytes = fs::read(&item.input).unwrap();
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        store.handled.insert(item_identity(&item));
        fs::remove_file(&item.input).unwrap();
        let report = scan(
            store.profiles.clone(),
            HashMap::new(),
            Vec::new(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        store.apply_scan(report).unwrap();
        assert!(store.handled.is_empty());
        fs::write(&item.input, &bytes).unwrap();
        let report = scan(
            store.profiles.clone(),
            HashMap::new(),
            Vec::new(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(report.items.is_empty());
        assert_eq!(report.observations.len(), 1);
        let mut observations = report.observations;
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&item.input)
            .unwrap();
        file.set_times(
            fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
        )
        .unwrap();
        drop(file);
        for observation in observations.values_mut() {
            observation.fingerprint = fingerprint(&item.input).unwrap();
            observation.stable_since = 0;
        }
        let report = scan(
            store.profiles.clone(),
            observations,
            Vec::new(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].state, PendingState::Review);
    }
    #[test]
    fn completion_during_a_scan_keeps_its_durable_identity_even_if_that_scan_saw_it_absent() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let item = fixture.item(&profile, PendingState::Ready);
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        store.handled.insert(item_identity(&item));
        fs::remove_file(&item.input).unwrap();
        let report = scan(
            store.profiles.clone(),
            HashMap::new(),
            Vec::new(),
            store.handled.clone(),
            &AtomicBool::new(false),
        )
        .unwrap();
        store.pending.push(item.clone());
        store.mark_complete(&item.id, 20).unwrap();
        store.apply_scan(report).unwrap();
        assert!(store.handled.contains(&item_identity(&item)));
        assert_eq!(store.pending[0].state, PendingState::Complete);
    }
    #[test]
    fn confirmed_global_reset_reclaims_removed_profile_history_without_removing_pending_records() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.mode = WatchMode::AutoProcessCopies;
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        let pending = fixture.item(&profile, PendingState::Failed);
        store.pending.push(pending.clone());
        store
            .handled
            .insert("removed-profile|c:\\generated\\old.mkv|1|0".into());
        assert!(store.reset_all_handled_history(false).is_err());
        assert_eq!(store.handled.len(), 1);
        assert_eq!(store.reset_all_handled_history(true).unwrap(), 1);
        assert!(store.handled.is_empty());
        assert_eq!(store.pending[0].id, pending.id);
        assert_eq!(store.pending[0].state, PendingState::Failed);
        assert_eq!(store.profiles[0].mode, WatchMode::QueueForReview);
    }
    #[test]
    fn worker_does_not_acknowledge_inbox_until_successful_commit() {
        use std::os::windows::fs::OpenOptionsExt;
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.enabled = true;
        let source = profile.source.join("worker.mkv");
        fs::write(&source, b"generated watched media").unwrap();
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles.push(profile.clone());
        store.save().unwrap();
        enqueue_in_store(&store, &profile.id, &source).unwrap();
        let count = || fs::read_dir(fixture.0.join("watch-inbox")).unwrap().count();
        let scan = |store: &WatchStore| {
            let mut scanner = WatchScanner::default();
            scanner.start(store).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(report) = scanner.poll() {
                    break report.unwrap();
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
        };
        let report = scan(&store);
        assert_eq!(report.receipts.len(), 1);
        let path = fs::read_dir(fixture.0.join("watch-inbox"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(fs::write(&path, b"replacement").is_err());
        assert!(fs::remove_file(&path).is_err());
        assert_eq!(count(), 1);
        let guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(fixture.0.join(STORE_NAME))
            .unwrap();
        assert!(store.apply_scan(report).is_err());
        assert_eq!(count(), 1);
        assert!(store.observations.is_empty());
        drop(guard);
        store.apply_scan(scan(&store)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while count() != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(count(), 0);
        assert_eq!(store.observations.len(), 1);
    }
    #[test]
    fn scanner_rotates_profile_order_instead_of_starving_later_bounded_roots() {
        let fixture = Fixture::new();
        let first = fixture.profile();
        let mut second = first.clone();
        second.id = unique_id();
        let store = WatchStore {
            profiles: vec![first, second],
            ..Default::default()
        };
        let mut scanner = WatchScanner::default();
        for expected in [1, 0] {
            scanner.start(&store).unwrap();
            assert_eq!(scanner.next_profile, expected);
            scanner.stop();
            let deadline = Instant::now() + Duration::from_secs(2);
            while scanner.is_busy() && Instant::now() < deadline {
                let _ = scanner.poll();
                thread::sleep(Duration::from_millis(1));
            }
            assert!(!scanner.is_busy());
        }
    }
    fn old_generated_source(path: &Path) -> PathBuf {
        fs::write(path, b"generated scanner metadata fixture").unwrap();
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1)))
            .unwrap();
        fs::canonicalize(path).unwrap()
    }
    #[test]
    fn continued_low_budget_scans_reach_later_profiles_and_the_tail_without_reopening_prefixes() {
        let fixture = Fixture::new();
        let first = fixture.profile();
        let mut second = first.clone();
        second.id = unique_id();
        second.source = fixture.0.join("second-source");
        second.output = fixture.0.join("second-output");
        fs::create_dir(&second.source).unwrap();
        let mut paths = Vec::new();
        for index in 0..24 {
            paths.push((
                first.id.clone(),
                old_generated_source(&first.source.join(format!("entry-{index:02}.mkv"))),
            ));
        }
        let nested = first.source.join("nested");
        fs::create_dir(&nested).unwrap();
        paths.push((
            first.id.clone(),
            old_generated_source(&nested.join("nested-tail.mkv")),
        ));
        paths.push((
            second.id.clone(),
            old_generated_source(&second.source.join("later-profile.mkv")),
        ));
        let mut observations: HashMap<_, _> = paths
            .iter()
            .map(|(id, path)| {
                (
                    format!("{id}|{}", key(path)),
                    Observation {
                        fingerprint: fingerprint(path).unwrap(),
                        stable_since: 0,
                    },
                )
            })
            .collect();
        let mut states = HashMap::new();
        let mut pending = Vec::new();
        let mut opens: HashMap<PathBuf, usize> = HashMap::new();
        let mut later_seen_at = None;
        for turn in 0..150 {
            let mut profiles = vec![first.clone(), second.clone()];
            profiles.rotate_left(turn % 2);
            let mut report = scan_continuing(
                ScanSnapshot {
                    profiles,
                    observations,
                    pending: pending.clone(),
                    known: HashSet::new(),
                },
                &AtomicBool::new(false),
                1,
                states,
                |path| {
                    *opens.entry(path.into()).or_default() += 1;
                    fs::read_dir(path)
                },
            )
            .unwrap();
            if report.items.iter().any(|item| item.profile_id == second.id) {
                later_seen_at = Some(turn);
            }
            pending.append(&mut report.items);
            observations = report.observations;
            states = report.continuations;
            if pending.len() == paths.len() {
                break;
            }
        }
        assert_eq!(
            pending.len(),
            paths.len(),
            "The low-budget pass must reach its tail, not restart its prefix"
        );
        assert!(
            later_seen_at.is_some_and(|turn| turn < 12),
            "A later profile must receive service before the large profile finishes"
        );
        assert_eq!(pending.len(), paths.len());
        let queued: HashSet<_> = pending.iter().map(|item| key(&item.input)).collect();
        assert!(paths.iter().all(|(_, path)| queued.contains(&key(path))));
        assert_eq!(
            opens.get(&fs::canonicalize(&first.source).unwrap()),
            Some(&1),
            "The large directory must not reopen its prefix before reaching its tail"
        );
        assert!(
            paths
                .iter()
                .all(|(_, path)| fs::read(path).unwrap() == b"generated scanner metadata fixture")
        );
    }
    #[test]
    fn continued_retirement_rechecks_reappearing_sources_and_preserves_offline_history() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let input = old_generated_source(&profile.source.join("returning.mkv"));
        let stamp = fingerprint(&input).unwrap();
        let identity = format!(
            "{}|{}|{}|{}",
            profile.id,
            key(&input),
            stamp.bytes,
            stamp.modified_ns
        );
        let observation_key = format!("{}|{}", profile.id, key(&input));
        fs::remove_file(&input).unwrap();
        let mut observations = HashMap::from([(
            observation_key.clone(),
            Observation {
                fingerprint: stamp.clone(),
                stable_since: 0,
            },
        )]);
        let handled = HashSet::from([identity.clone()]);
        let mut states = HashMap::new();
        let mut reappeared = false;
        for _ in 0..20 {
            let report = scan_continuing(
                ScanSnapshot {
                    profiles: vec![profile.clone()],
                    observations,
                    pending: Vec::new(),
                    known: handled.clone(),
                },
                &AtomicBool::new(false),
                1,
                states,
                |path| fs::read_dir(path),
            )
            .unwrap();
            assert!(
                report
                    .retired_history
                    .iter()
                    .all(|(_, values)| !values.contains(&identity))
            );
            observations = report.observations;
            states = report.continuations;
            if !reappeared && states.get(&profile.id).is_some_and(|state| state.traversed) {
                old_generated_source(&input);
                reappeared = true;
            }
            if states.is_empty() {
                break;
            }
        }
        assert!(reappeared && states.is_empty());
        assert!(observations.contains_key(&observation_key));
        let absent = format!(
            "{}|{}|1|0",
            profile.id,
            key(&profile.source.join("absent.mkv"))
        );
        let mut report = scan_continuing(
            ScanSnapshot {
                profiles: vec![profile.clone()],
                observations,
                pending: Vec::new(),
                known: HashSet::from([absent.clone()]),
            },
            &AtomicBool::new(false),
            1,
            HashMap::new(),
            |path| fs::read_dir(path),
        )
        .unwrap();
        while !report
            .continuations
            .get(&profile.id)
            .is_some_and(|state| state.traversed)
        {
            report = scan_continuing(
                ScanSnapshot {
                    profiles: vec![profile.clone()],
                    observations: report.observations,
                    pending: Vec::new(),
                    known: HashSet::from([absent.clone()]),
                },
                &AtomicBool::new(false),
                1,
                report.continuations,
                |path| fs::read_dir(path),
            )
            .unwrap();
        }
        let offline = fixture.0.join("offline-source");
        fs::rename(&profile.source, &offline).unwrap();
        let report = scan_continuing(
            ScanSnapshot {
                profiles: vec![profile],
                observations: report.observations,
                pending: Vec::new(),
                known: HashSet::from([absent.clone()]),
            },
            &AtomicBool::new(false),
            10,
            report.continuations,
            |path| fs::read_dir(path),
        )
        .unwrap();
        assert!(
            report
                .retired_history
                .iter()
                .all(|(_, values)| !values.contains(&absent))
        );
        assert!(!report.warnings.is_empty());
        assert!(report.continuations.is_empty());
    }
    #[test]
    fn continuation_discards_edited_profiles_and_stop_releases_saved_iterators() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        old_generated_source(&profile.source.join("old.mkv"));
        let report = scan_continuing(
            ScanSnapshot {
                profiles: vec![profile.clone()],
                observations: HashMap::new(),
                pending: Vec::new(),
                known: HashSet::new(),
            },
            &AtomicBool::new(false),
            2,
            HashMap::new(),
            |path| fs::read_dir(path),
        )
        .unwrap();
        assert_eq!(report.continuations[&profile.id].folders.len(), 1);
        let mut edited = profile.clone();
        edited.name = "Edited During Scan".into();
        edited.source = fixture.0.join("edited-source");
        fs::create_dir(&edited.source).unwrap();
        let report = scan_continuing(
            ScanSnapshot {
                profiles: vec![edited.clone()],
                observations: report.observations,
                pending: Vec::new(),
                known: HashSet::new(),
            },
            &AtomicBool::new(false),
            2,
            report.continuations,
            |path| fs::read_dir(path),
        )
        .unwrap();
        assert!(report.items.is_empty());
        assert!(same_profile(
            &report.continuations[&edited.id].profile,
            &edited
        ));
        assert_eq!(report.continuations[&edited.id].folders.len(), 1);
        let mut scanner = WatchScanner::default();
        scanner.continuations = Mutex::new(report.continuations);
        scanner.stop();
        assert!(scanner.continuations.lock().unwrap().is_empty());
        let disabled = WatchProfile {
            enabled: false,
            ..edited
        };
        let report = scan_continuing(
            ScanSnapshot {
                profiles: vec![disabled],
                observations: HashMap::new(),
                pending: Vec::new(),
                known: HashSet::new(),
            },
            &AtomicBool::new(false),
            1,
            HashMap::new(),
            |path| fs::read_dir(path),
        )
        .unwrap();
        assert!(report.continuations.is_empty());
    }
    #[test]
    fn scan_merge_preserves_newer_inbox_observations_and_ignores_edited_profile_results() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let input = old_generated_source(&profile.source.join("inbox.mkv"));
        let observation_key = format!("{}|{}", profile.id, key(&input));
        let mut store = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        store.profiles = vec![profile.clone()];
        let report = scan_continuing(
            ScanSnapshot {
                profiles: vec![profile.clone()],
                observations: HashMap::new(),
                pending: Vec::new(),
                known: HashSet::new(),
            },
            &AtomicBool::new(false),
            1,
            HashMap::new(),
            |path| fs::read_dir(path),
        )
        .unwrap();
        let newer = Observation {
            fingerprint: fingerprint(&input).unwrap(),
            stable_since: now(),
        };
        store
            .observations
            .insert(observation_key.clone(), newer.clone());
        store.apply_scan(report).unwrap();
        assert_eq!(store.observations[&observation_key], newer);
        let report = scan_continuing(
            ScanSnapshot {
                profiles: vec![profile],
                observations: store.observations.clone(),
                pending: Vec::new(),
                known: HashSet::new(),
            },
            &AtomicBool::new(false),
            10,
            HashMap::new(),
            |path| fs::read_dir(path),
        )
        .unwrap();
        store.profiles[0].name = "Changed While Worker Ran".into();
        store.apply_scan(report).unwrap();
        assert_eq!(store.observations[&observation_key], newer);
        assert!(store.pending.is_empty());
        let report = scan_continuing(
            ScanSnapshot {
                profiles: store.profiles.clone(),
                observations: store.observations.clone(),
                pending: Vec::new(),
                known: HashSet::new(),
            },
            &AtomicBool::new(false),
            1,
            HashMap::new(),
            |path| fs::read_dir(path),
        )
        .unwrap();
        store.profiles.clear();
        store.apply_scan(report).unwrap();
        assert!(
            store.observations.is_empty(),
            "Removed profiles must not retain an observation slot indefinitely"
        );
    }
    #[test]
    fn completion_hook_respects_folder_depth() {
        let f = Fixture::new();
        let mut p = f.profile();
        let child = p.source.join("child");
        fs::create_dir(&child).unwrap();
        let file = p.source.join("clip.mkv");
        fs::write(&file, b"fixture").unwrap();
        for recursive in [false, true] {
            p.recursive = recursive;
            assert!(validate_notification(&p, &p.source).is_ok());
            assert!(validate_notification(&p, &file).is_ok());
            assert_eq!(validate_notification(&p, &child).is_ok(), recursive);
        }
    }
    #[test]
    fn source_outside_profile_is_rejected() {
        let f = Fixture::new();
        let p = f.profile();
        let outside = f.0.join("outside.mkv");
        fs::write(&outside, b"fixture").unwrap();
        assert!(validate_source(&p, &outside).is_err());
    }
    #[test]
    fn scripts_quote_literals_and_do_not_launch_background_registration() {
        let f = Fixture::new();
        let mut p = f.profile();
        p.source = f.0.join("it's $() ` literal");
        let script = script_text(
            &p,
            Path::new("C:\\app's\\tool.exe"),
            ScriptKind::CompletionHook,
        )
        .unwrap();
        assert!(script.contains("app''s"));
        assert!(script.contains("@('--watch-enqueue', $profile, '--path', $InputPath)"));
        assert!(!script.contains("Invoke-Expression"));
        assert!(!script.contains("Register-ScheduledTask"));
        assert!(script.starts_with('\u{feff}'));
    }
    #[test]
    fn exported_watcher_resumes_after_reconnect_and_accepts_every_supported_extension() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.source = fixture.0.join("temporarily-offline");
        let recorder = fixture.0.join("record.ps1");
        let watcher = fixture.0.join("watch.ps1");
        let harness = fixture.0.join("reconnect.ps1");
        fs::write(&recorder, "Add-Content -LiteralPath (Join-Path $PSScriptRoot 'queued.txt') -Value ([IO.Path]::GetExtension($args[-1]))\nexit 0").unwrap();
        fs::write(
            &watcher,
            script_text(&profile, &recorder, ScriptKind::WatchFolder).unwrap(),
        )
        .unwrap();
        let extensions: Vec<_> = crate::backend::VIDEO_INPUT_EXTENSIONS
            .iter()
            .map(|ext| format!(".{ext}"))
            .collect();
        fs::write(fixture.0.join("extensions.txt"), extensions.join("\n")).unwrap();
        fs::write(
            &harness,
            r#"
$ErrorActionPreference = 'Stop'
$global:polls = 0
function Start-Sleep {
    param($Seconds)
    if (++$global:polls -eq 1) {
        $sourceDir = Join-Path $PSScriptRoot 'temporarily-offline'
        [void][IO.Directory]::CreateDirectory($sourceDir)
        foreach ($ext in (Get-Content (Join-Path $PSScriptRoot 'extensions.txt'))) {
            [IO.File]::WriteAllText((Join-Path $sourceDir "fixture$ext"), 'fixture')
        }
    } else { throw 'end of watcher fixture' }
}
try { & (Join-Path $PSScriptRoot 'watch.ps1') }
catch { if ($_.Exception.Message -ne 'end of watcher fixture') { throw } }
"#,
        )
        .unwrap();
        let run = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(harness)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let mut actual: Vec<_> = fs::read_to_string(fixture.0.join("queued.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let mut expected = extensions;
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[test]
    fn script_exports_never_overwrite() {
        let f = Fixture::new();
        let p = f.profile();
        let mut s = WatchStore::open_at(&f.0).unwrap();
        let id = p.id.clone();
        s.profiles.push(p);
        let dest = f.0.join("hook.ps1");
        fs::write(&dest, b"existing").unwrap();
        assert!(
            s.export_script(&id, &dest, ScriptKind::CompletionHook)
                .is_err()
        );
        assert_eq!(fs::read(dest).unwrap(), b"existing");
    }
    #[test]
    fn interrupted_queue_returns_to_review() {
        let f = Fixture::new();
        let p = f.profile();
        let input = p.source.join("synthetic.mkv");
        fs::write(&input, b"fixture").unwrap();
        let mut s = WatchStore::open_at(&f.0).unwrap();
        s.profiles.push(p.clone());
        s.pending.push(PendingItem {
            id: unique_id(),
            profile_id: p.id.clone(),
            input: input.clone(),
            output: p.output.join("synthetic.mkv"),
            fingerprint: fingerprint(&input).unwrap(),
            state: PendingState::Processing,
            message: String::new(),
            output_bytes: None,
            profile: p,
        });
        s.save().unwrap();
        let loaded = WatchStore::open_at(&f.0).unwrap();
        assert_eq!(loaded.pending[0].state, PendingState::Review);
        assert!(input.exists());
    }
    #[test]
    fn changed_inputs_and_existing_outputs_cannot_be_approved() {
        let f = Fixture::new();
        let p = f.profile();
        let input = p.source.join("synthetic.mkv");
        fs::write(&input, b"fixture").unwrap();
        let mut s = WatchStore::open_at(&f.0).unwrap();
        s.profiles.push(p.clone());
        let id = unique_id();
        s.pending.push(PendingItem {
            id: id.clone(),
            profile_id: p.id.clone(),
            input: fs::canonicalize(&input).unwrap(),
            output: projected(&p.output).unwrap().join("synthetic.mkv"),
            fingerprint: fingerprint(&input).unwrap(),
            state: PendingState::Review,
            message: String::new(),
            output_bytes: None,
            profile: p,
        });
        fs::write(&input, b"changed fixture").unwrap();
        assert!(s.approve(&[id]).is_err());
        assert_eq!(s.pending[0].state, PendingState::Review);
    }
    #[test]
    fn mature_video_is_reviewed_and_skips_persist_after_history_clear() {
        let f = Fixture::new();
        let p = f.profile();
        let input = p.source.join("synthetic.mkv");
        fs::write(&input, b"fixture").unwrap();
        File::options()
            .write(true)
            .open(&input)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(now() - 100)),
            )
            .unwrap();
        let cancel = AtomicBool::new(false);
        let first = scan(
            vec![p.clone()],
            HashMap::new(),
            Vec::new(),
            HashSet::new(),
            &cancel,
        )
        .unwrap();
        assert!(
            !first.observations.is_empty(),
            "ordinary generated videos must be observed through canonical paths"
        );
        let mut observations = first.observations;
        for v in observations.values_mut() {
            v.stable_since = now() - 100;
        }
        let second = scan(
            vec![p.clone()],
            observations,
            Vec::new(),
            HashSet::new(),
            &cancel,
        )
        .unwrap();
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].state, PendingState::Review);
        let mut store = WatchStore::open_at(&f.0).unwrap();
        store.profiles.push(p);
        store.apply_scan(second).unwrap();
        let id = store.pending[0].id.clone();
        store.skip(&[id]).unwrap();
        store.pending.clear();
        store.save().unwrap();
        let loaded = WatchStore::open_at(&f.0).unwrap();
        let dedup = scan(
            loaded.profiles,
            loaded.observations,
            Vec::new(),
            loaded.handled,
            &cancel,
        )
        .unwrap();
        assert!(dedup.items.is_empty());
    }
    #[test]
    fn canonical_source_paths_are_ordinary_and_fingerprinted() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let input = profile.source.join("synthetic.mkv");
        fs::write(&input, b"generated fixture").unwrap();
        let canonical = fs::canonicalize(&input).unwrap();
        assert!(no_links(&canonical).is_ok());
        assert_eq!(
            fingerprint(&canonical).unwrap(),
            fingerprint(&input).unwrap()
        );
        let (validated, stamp) = validate_source(&profile, &canonical).unwrap();
        assert_eq!(validated, canonical);
        assert_eq!(stamp, fingerprint(&input).unwrap());
    }
    #[test]
    fn disabled_profiles_do_not_discover_or_accept_receipts() {
        let f = Fixture::new();
        let mut p = f.profile();
        p.enabled = false;
        let input = p.source.join("synthetic.mkv");
        fs::write(&input, b"fixture").unwrap();
        let mut store = WatchStore::open_at(&f.0).unwrap();
        store.profiles.push(p);
        assert!(enqueue_in_store(&store, &store.profiles[0].id, &input).is_err());
        assert!(
            scan(
                store.profiles.clone(),
                HashMap::new(),
                Vec::new(),
                HashSet::new(),
                &AtomicBool::new(false)
            )
            .unwrap()
            .items
            .is_empty()
        );
    }
    #[test]
    fn busy_and_future_inbox_entries_are_not_acknowledged() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Fixture::new();
        let mut store = WatchStore::open_at(&f.0).unwrap();
        let profile = f.profile();
        let source = profile.source.join("pending.mkv");
        fs::write(&source, b"generated").unwrap();
        store.profiles.push(profile.clone());
        store.save().unwrap();
        enqueue_in_store(&store, &profile.id, &source).unwrap();
        let dir = f.0.join("watch-inbox");
        let path = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let mut future: Receipt = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        future.schema = 2;
        let other = dir.join("future.json");
        fs::write(&other, serde_json::to_vec(&future).unwrap()).unwrap();
        let lock = File::options()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 0);
        drop(lock);
        assert_eq!(store.drain_inbox().unwrap(), 1);
        assert!(!path.exists() && other.exists());
    }
    #[test]
    fn inbox_rejects_invalid_and_oversized_receipts_without_media_changes() {
        let f = Fixture::new();
        let p = f.profile();
        let mut store = WatchStore::open_at(&f.0).unwrap();
        store.profiles.push(p);
        store.save().unwrap();
        let inbox = f.0.join("watch-inbox");
        fs::create_dir(&inbox).unwrap();
        fs::write(inbox.join("invalid.json"), b"{bad").unwrap();
        fs::write(
            inbox.join("large.json"),
            vec![b' '; MAX_RECEIPT as usize + 1],
        )
        .unwrap();
        assert_eq!(store.drain_inbox().unwrap(), 0);
        assert!(store.warning.is_some());
        assert!(store.pending.is_empty());
    }
    #[test]
    fn newer_schema_is_never_replaced() {
        let f = Fixture::new();
        fs::write(
            f.0.join(STORE_NAME),
            br#"{"Language":"en-GB","SchemaVersion":2}"#,
        )
        .unwrap();
        assert!(WatchStore::open_at(&f.0).is_err());
        let empty = WatchStore {
            root: f.0.clone(),
            ..Default::default()
        };
        assert!(empty.save().is_err());
    }
    #[test]
    fn gui_owner_is_exclusive_but_completion_receipts_remain_available() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let input = profile.source.join("generated.mkv");
        fs::write(&input, b"generated fixture").unwrap();
        let mut owner = WatchStore::open_gui_at(&fixture.0).unwrap();
        owner.profiles.push(profile.clone());
        owner.save().unwrap();
        assert!(WatchStore::open_gui_at(&fixture.0).is_err());
        let reader = WatchStore::open_at(&fixture.0).unwrap();
        enqueue_in_store(&reader, &profile.id, &input).unwrap();
        assert_eq!(owner.drain_inbox().unwrap(), 1);
        let preparation_snapshot = owner.clone();
        drop(owner);
        assert!(WatchStore::open_gui_at(&fixture.0).is_err());
        drop(preparation_snapshot);
        #[cfg(windows)]
        assert!(!fixture.0.join("watch-owner.lock").exists());
        assert!(WatchStore::open_gui_at(&fixture.0).is_ok());
    }
    #[test]
    fn cancelled_scan_results_are_discarded() {
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut scanner = WatchScanner {
            receiver: Some(receiver),
            cancel: Some(cancel),
            next_profile: 0,
            continuations: Mutex::new(HashMap::new()),
        };
        sender
            .send(Ok(ScanReport {
                receipts: Vec::new(),
                original_observations: HashMap::new(),
                scanned_profiles: Vec::new(),
                continuations: HashMap::new(),
                observations: HashMap::new(),
                items: Vec::new(),
                warnings: vec!["A result produced before cancellation.".into()],
                retired_history: Vec::new(),
            }))
            .unwrap();
        scanner.stop();
        assert!(scanner.poll().is_none());
        assert!(!scanner.is_busy());
    }
    #[test]
    fn independent_approval_preserves_valid_items_and_records_each_rejection() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles.push(profile.clone());
        let mut ids = Vec::new();
        for name in ["changed.mkv", "unchanged.mkv"] {
            let input = profile.source.join(name);
            fs::write(&input, b"generated fixture").unwrap();
            let input = fs::canonicalize(input).unwrap();
            let id = unique_id();
            ids.push(id.clone());
            store.pending.push(PendingItem {
                id,
                profile_id: profile.id.clone(),
                output: destination(&profile, &input).unwrap(),
                fingerprint: fingerprint(&input).unwrap(),
                input,
                state: PendingState::Review,
                message: String::new(),
                output_bytes: None,
                profile: profile.clone(),
            });
        }
        fs::write(&store.pending[0].input, b"different generated fixture").unwrap();
        let (accepted, rejected) = store.approve_individually(&ids).unwrap();
        assert_eq!(accepted, vec![ids[1].clone()]);
        assert_eq!(rejected, 1);
        assert_eq!(store.pending[0].state, PendingState::Failed);
        assert!(store.pending[0].message.contains("source changed"));
        assert_eq!(store.pending[1].state, PendingState::Ready);
        let loaded = WatchStore::open_at(&fixture.0).unwrap();
        assert_eq!(loaded.pending[0].state, PendingState::Failed);
        assert_eq!(loaded.pending[1].state, PendingState::Review);
        store.profiles.clear();
        assert!(store.revalidate_job(&ids[1]).is_err());
    }
    #[test]
    fn encoding_presets_must_match_the_selected_encoder() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.encode.preset = "p5".into();
        assert!(WatchStore::validate_profile(&profile).is_err());
        profile.encode.encoder = "hevc_nvenc".into();
        assert!(WatchStore::validate_profile(&profile).is_ok());
        profile.encode.preset = "medium".into();
        assert!(WatchStore::validate_profile(&profile).is_err());
    }
    #[test]
    fn duplicate_saved_queue_identifiers_are_rejected() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let input = profile.source.join("generated.mkv");
        fs::write(&input, b"generated fixture").unwrap();
        let input = fs::canonicalize(input).unwrap();
        let item = PendingItem {
            id: unique_id(),
            profile_id: profile.id.clone(),
            output: destination(&profile, &input).unwrap(),
            fingerprint: fingerprint(&input).unwrap(),
            input,
            state: PendingState::Review,
            message: String::new(),
            output_bytes: None,
            profile,
        };
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.pending = vec![item.clone(), item];
        store.save().unwrap();
        assert!(WatchStore::open_at(&fixture.0).is_err());
    }
    #[test]
    fn reopening_manual_approvals_requires_review_but_valid_automatic_work_stays_ready() {
        let fixture = Fixture::new();
        let manual = fixture.profile();
        let mut automatic = manual.clone();
        automatic.id = unique_id();
        automatic.mode = WatchMode::AutoProcessCopies;
        let mut stale_automatic = automatic.clone();
        stale_automatic.id = unique_id();
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles = vec![manual.clone(), automatic.clone(), stale_automatic.clone()];
        store.pending = vec![
            fixture.item(&manual, PendingState::Ready),
            fixture.item(&automatic, PendingState::Ready),
            fixture.item(&stale_automatic, PendingState::Ready),
        ];
        let automatic_id = store.pending[1].id.clone();
        store.profiles[2].name = "Changed Profile Name".into();
        store.save().unwrap();
        let loaded = WatchStore::open_at(&fixture.0).unwrap();
        assert_eq!(loaded.pending[0].state, PendingState::Review);
        assert_eq!(loaded.pending[1].state, PendingState::Ready);
        assert_eq!(loaded.pending[2].state, PendingState::Review);
        assert_eq!(loaded.ready_auto_ids(), vec![automatic_id]);
        assert!(loaded.warning.is_some());
    }
    #[test]
    fn profile_edits_return_only_waiting_ready_items_to_review_in_the_same_saved_document() {
        let fixture = Fixture::new();
        let mut profile = fixture.profile();
        profile.mode = WatchMode::AutoProcessCopies;
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles.push(profile.clone());
        let states = [
            PendingState::Ready,
            PendingState::Processing,
            PendingState::Skipped,
            PendingState::Failed,
            PendingState::Complete,
            PendingState::Review,
        ];
        store.pending = states
            .iter()
            .map(|state| fixture.item(&profile, *state))
            .collect();
        let waiting_snapshot = serde_json::to_value(&store.pending[0].profile).unwrap();
        let mut changed = profile;
        changed.name = "Updated Display Name".into();
        assert_eq!(store.upsert_profile(changed.clone()).unwrap(), 1);
        assert_eq!(store.pending[0].state, PendingState::Review);
        for (item, expected) in store.pending[1..].iter().zip(&states[1..]) {
            assert_eq!(&item.state, expected);
        }
        assert_eq!(
            serde_json::to_value(&store.pending[0].profile).unwrap(),
            waiting_snapshot
        );
        let saved: StoreDocument =
            serde_json::from_slice(&fs::read(fixture.0.join(STORE_NAME)).unwrap()).unwrap();
        assert_eq!(saved.profiles[0].name, changed.name);
        assert_eq!(saved.pending[0].state, PendingState::Review);
        assert_eq!(saved.pending[1].state, PendingState::Processing);
        assert!(store.ready_auto_ids().is_empty());
        assert_eq!(store.upsert_profile(changed).unwrap(), 0);
    }
    #[test]
    fn failed_profile_edit_restores_the_profile_and_waiting_states_together() {
        let fixture = Fixture::new();
        let profile = fixture.profile();
        let mut store = WatchStore::open_at(&fixture.0).unwrap();
        store.profiles.push(profile.clone());
        store
            .pending
            .push(fixture.item(&profile, PendingState::Ready));
        store.save().unwrap();
        let unsupported = br#"{"Language":"en-GB","SchemaVersion":2}"#;
        fs::write(fixture.0.join(STORE_NAME), unsupported).unwrap();
        let mut changed = profile.clone();
        changed.name = "Uncommitted Change".into();
        assert!(store.upsert_profile(changed).is_err());
        assert_eq!(store.profiles[0].name, profile.name);
        assert_eq!(store.pending[0].state, PendingState::Ready);
        assert!(store.pending[0].message.is_empty());
        assert_eq!(fs::read(fixture.0.join(STORE_NAME)).unwrap(), unsupported);
    }
}

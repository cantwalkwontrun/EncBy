// Language: en-GB
// Targeted cleanup: terminal records are archived before retirement. Pending
// recovery, reviewed outputs and remote media are preserved. File deletion is
// performed through an already-open handle.
use serde::{Deserialize, Serialize};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
};
use std::{
    ffi::{OsStr, c_void},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;
const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const DELETE_ON_CLOSE: u32 = 0x0400_0000;
const READ_AND_DELETE: u32 = 0x8001_0000;
static HISTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const LOG_NAMES: &[&str] = &[
    "input-probe.stdout.log",
    "input-probe.stderr.log",
    "output-probe.stdout.log",
    "output-probe.stderr.log",
    "encode.stdout.log",
    "encode.stderr.log",
    "decode.stdout.log",
    "decode.stderr.log",
    "input-decode.stdout.log",
    "input-decode.stderr.log",
    "first-pass.stdout.log",
    "first-pass.stderr.log",
    "colour-repair.stdout.log",
    "colour-repair.stderr.log",
    "audio-repair.stdout.log",
    "audio-repair.stderr.log",
    "audio-repair-decode.stdout.log",
    "audio-repair-decode.stderr.log",
    "video-pass-0.log",
    "video-pass-0.log.mbtree",
    "video-pass-0.log.temp",
    "video-pass-0.log.mbtree.temp",
];
const RUN_NAMES: &[&str] = &[
    "engine.ps1",
    "control.json",
    "control.json.new",
    "excluded-paths-en-GB.json",
    "selected-paths-en-GB.json",
    "summary-en-GB.json",
    "compression-en-GB.log",
    "progress-en-GB.jsonl",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CleanupReport {
    pub removed_files: u64,
    pub freed_bytes: u64,
    pub retained: Vec<String>,
}
impl CleanupReport {
    fn retain(&mut self, path: &Path, reason: &str) {
        self.retained.push(format!("{}: {reason}", path.display()));
    }
    fn removed(&mut self, bytes: u64) {
        self.removed_files += 1;
        self.freed_bytes = self.freed_bytes.saturating_add(bytes);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Journal {
    language: String,
    workflow_version: u32,
    mode: String,
    state: String,
    source_path: PathBuf,
    output_path: PathBuf,
    source_length: u64,
    source_hash: Option<String>,
    output_length: u64,
    output_hash: Option<String>,
    #[serde(default)]
    local_original_only: bool,
    #[serde(default)]
    original_deleted: bool,
    #[serde(default)]
    backup_path: Option<String>,
}

#[repr(C)]
#[derive(Default)]
struct FileInformation {
    attributes: u32,
    creation_low: u32,
    creation_high: u32,
    access_low: u32,
    access_high: u32,
    write_low: u32,
    write_high: u32,
    volume: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(file: isize, information: *mut c_void) -> i32;
    fn SetFileInformationByHandle(
        file: isize,
        information_class: u32,
        information: *const c_void,
        size: u32,
    ) -> i32;
}
#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptOpenAlgorithmProvider(
        provider: *mut isize,
        id: *const u16,
        implementation: *const u16,
        flags: u32,
    ) -> i32;
    fn BCryptCloseAlgorithmProvider(provider: isize, flags: u32) -> i32;
    fn BCryptCreateHash(
        provider: isize,
        hash: *mut isize,
        object: *mut u8,
        object_length: u32,
        secret: *mut u8,
        secret_length: u32,
        flags: u32,
    ) -> i32;
    fn BCryptHashData(hash: isize, input: *const u8, length: u32, flags: u32) -> i32;
    fn BCryptFinishHash(hash: isize, output: *mut u8, length: u32, flags: u32) -> i32;
    fn BCryptDestroyHash(hash: isize) -> i32;
}
struct Hasher {
    provider: isize,
    hash: isize,
}
impl Hasher {
    fn new() -> Result<Self> {
        let mut value = Self {
            provider: 0,
            hash: 0,
        };
        let name: Vec<u16> = OsStr::new("SHA256").encode_wide().chain(Some(0)).collect();
        if unsafe {
            BCryptOpenAlgorithmProvider(&mut value.provider, name.as_ptr(), std::ptr::null(), 0)
        } < 0
        {
            return Err("Windows SHA-256 provider is unavailable.".into());
        }
        if unsafe {
            BCryptCreateHash(
                value.provider,
                &mut value.hash,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
                0,
            )
        } < 0
        {
            return Err("Cannot create the workspace SHA-256 verifier.".into());
        }
        Ok(value)
    }
    fn finish(&mut self) -> Result<String> {
        let mut bytes = [0u8; 32];
        if unsafe { BCryptFinishHash(self.hash, bytes.as_mut_ptr(), 32, 0) } < 0 {
            return Err("Cannot finish workspace SHA-256 verification.".into());
        }
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }
}
impl Drop for Hasher {
    fn drop(&mut self) {
        unsafe {
            if self.hash != 0 {
                BCryptDestroyHash(self.hash);
            }
            if self.provider != 0 {
                BCryptCloseAlgorithmProvider(self.provider, 0);
            }
        }
    }
}
#[cfg(test)]
fn hash(reader: &mut impl Read) -> Result<String> {
    hash_cancellable(reader, None)
}
fn hash_cancellable(reader: &mut impl Read, cancelled: Option<&AtomicBool>) -> Result<String> {
    let state = &mut Hasher::new()?;
    let mut block = vec![0u8; 1024 * 1024];
    loop {
        check_cancelled(cancelled)?;
        let count = reader
            .read(&mut block)
            .map_err(|error| format!("Read workspace verification file: {error}"))?;
        if count == 0 {
            break;
        }
        if unsafe { BCryptHashData(state.hash, block.as_ptr(), count as u32, 0) } < 0 {
            return Err("Workspace SHA-256 verification failed.".into());
        }
    }
    state.finish()
}
fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn absolute_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path.file_name().is_none()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(
            "Cleanup requires an absolute folder below a drive root without '.' or '..'.".into(),
        );
    }
    Ok(())
}
// Directory handles deny deletion/renaming while their children are examined.
// OPEN_REPARSE_POINT prevents silently following a junction introduced between
// a directory entry inspection and the open call.
fn pin_directories(path: &Path) -> Result<Vec<File>> {
    absolute_path(path)?;
    let mut pins = Vec::new();
    let mut paths: Vec<_> = path.ancestors().collect();
    paths.reverse();
    for ancestor in paths {
        let file = OpenOptions::new()
            .access_mode(1)
            .share_mode(3)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(ancestor)
            .map_err(|error| format!("Protect cleanup folder {}: {error}", ancestor.display()))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("Read cleanup folder: {error}"))?;
        if !metadata.is_dir() || metadata.file_attributes() & REPARSE != 0 {
            return Err("Cleanup folders cannot contain links or junctions.".into());
        }
        pins.push(file);
    }
    Ok(pins)
}
fn open_file(path: &Path, delete_access: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT);
    if delete_access {
        options.access_mode(READ_AND_DELETE);
    }
    let file = options
        .open(path)
        .map_err(|error| format!("Protect cleanup file {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("Read cleanup file: {error}"))?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err("Cleanup files cannot be links, junctions or directories.".into());
    }
    Ok(file)
}
fn mark_deleted(file: &File) -> Result<u64> {
    use std::os::windows::io::AsRawHandle;
    let bytes = file
        .metadata()
        .map_err(|error| format!("Read temporary file size: {error}"))?
        .len();
    // FILE_DISPOSITION_INFO contains a one-byte BOOLEAN. Deletion applies to
    // this exact, protected handle rather than re-resolving a filename.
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
        return Err(format!(
            "Remove verified temporary file: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(bytes)
}
fn verified_cancellable(
    file: &mut File,
    expected_length: u64,
    expected_hash: &str,
    cancelled: Option<&AtomicBool>,
) -> Result<()> {
    if !valid_hash(expected_hash)
        || file.metadata().map_err(|error| error.to_string())?.len() != expected_length
        || !hash_cancellable(&mut crate::bulk_io::BulkFile::new(file), cancelled)?
            .eq_ignore_ascii_case(expected_hash)
    {
        return Err(
            "The file differs from its journal's SHA-256 or length; files have been retained."
                .into(),
        );
    }
    Ok(())
}
fn workspace_lock(work: &Path) -> Result<(Vec<File>, File)> {
    let pins = pin_directories(work)?;
    let lock = exclusive_lock(&work.join("compress.lock"))?;
    Ok((pins, lock))
}
pub(crate) fn recovery_workspace_lock(work: &Path) -> Result<(Vec<File>, File)> {
    let pins = pin_directories(work)?;
    // File presence is not proof of a live owner after a power loss. Obtain an
    // exclusive handle before deciding whether an empty lease can be retired.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .access_mode(0xC001_0000)
        .create(true)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(work.join("compress.lock"))
        .map_err(|_| {
            "The workspace is still owned by another worker. Wait for recovery to finish."
                .to_string()
        })?;
    use std::os::windows::io::AsRawHandle;
    let mut information = FileInformation::default();
    if unsafe {
        GetFileInformationByHandle(
            lock.as_raw_handle() as isize,
            (&mut information as *mut FileInformation).cast(),
        )
    } == 0
        || information.attributes & (REPARSE | 0x10) != 0
        || information.links != 1
        || information.size_high != 0
        || information.size_low != 0
    {
        return Err("The existing workspace lease contains unexpected data or links; it has been retained for review.".into());
    }
    mark_deleted(&lock)?;
    Ok((pins, lock))
}

fn exclusive_lock(lock_path: &Path) -> Result<File> {
    if let Ok(metadata) = fs::symlink_metadata(lock_path)
        && (!metadata.is_file() || metadata.file_attributes() & REPARSE != 0)
    {
        return Err("The workspace lock is not an ordinary file; cleanup was refused.".into());
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(DELETE_ON_CLOSE | OPEN_REPARSE_POINT)
        .open(lock_path)
        .map_err(|_| {
            "The workspace is busy or its lock is unavailable; temporary files have been preserved."
                .to_string()
        })?;
    use std::os::windows::io::AsRawHandle;
    let mut information = FileInformation::default();
    if unsafe {
        GetFileInformationByHandle(
            lock.as_raw_handle() as isize,
            (&mut information as *mut FileInformation).cast(),
        )
    } == 0
    {
        return Err(format!(
            "Read workspace lock identity: {}",
            std::io::Error::last_os_error()
        ));
    }
    if information.attributes & (REPARSE | 0x10) != 0 || information.links != 1 {
        return Err("The workspace lock must be an ordinary file without additional links; cleanup was refused.".into());
    }
    Ok(lock)
}
fn extension(path: &Path) -> Result<String> {
    let value = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if !crate::backend::VIDEO_INPUT_EXTENSIONS.contains(&value.as_str()) {
        return Err("The journal uses an unexpected video extension; staging was retained.".into());
    }
    Ok(value)
}
fn entries(folder: &Path) -> Result<Vec<PathBuf>> {
    fs::read_dir(folder)
        .map_err(|error| format!("Read cleanup folder: {error}"))?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .map_err(|error| format!("Read cleanup entry: {error}"))
        })
        .collect()
}
fn read_journal(path: &Path) -> Result<Journal> {
    let mut file = open_file(path, false)?;
    if file.metadata().map_err(|error| error.to_string())?.len() > 256 * 1024 {
        return Err("The recovery journal is unexpectedly large; staging was retained.".into());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("Read recovery journal: {error}"))?;
    serde_json::from_str(&text).map_err(|error| format!("Read recovery journal: {error}"))
}
fn check_cancelled(cancelled: Option<&AtomicBool>) -> Result<()> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(
            "Temporary-file cleanup was stopped; remaining files have been preserved.".into(),
        );
    }
    Ok(())
}
fn cleanup_job(
    folder: &Path,
    report: &mut CleanupReport,
    cancelled: Option<&AtomicBool>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let _job_pins = pin_directories(folder)?;
    let journal_path = folder.join("job.json");
    match fs::symlink_metadata(&journal_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Discovery can create a job directory before deciding to skip a
            // video. Without a journal, only these two probe logs are known
            // to be disposable. Media and every other filename are retained.
            let paths = entries(folder)?;
            let mut files = Vec::new();
            for path in paths {
                let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
                if !["input-probe.stdout.log", "input-probe.stderr.log"].contains(&name) {
                    return Err("A job without a recovery journal contains media or unknown files; all files were retained.".into());
                }
                files.push((path.clone(), open_file(&path, true)?));
            }
            check_cancelled(cancelled)?;
            for (path, file) in files {
                match mark_deleted(&file) {
                    Ok(bytes) => report.removed(bytes),
                    Err(error) => report.retain(&path, &error),
                }
            }
            drop(_job_pins);
            // remove_dir never recurses: a concurrently added file prevents
            // removal and remains untouched.
            if let Err(error) = fs::remove_dir(folder) {
                report.retain(folder, &format!("Probe-only folder retained: {error}"));
            }
            return Ok(());
        }
        Err(error) => return Err(format!("Read recovery journal entry: {error}")),
        Ok(_) => {}
    }
    let journal = read_journal(&journal_path)?;
    if journal.language != "en-GB"
        || journal.workflow_version != 2
        || journal.mode != "Keep"
        || journal.local_original_only
        || journal.original_deleted
        || journal
            .backup_path
            .as_ref()
            .is_some_and(|path| !path.is_empty())
        || ![
            "Staging", "Staged", "Encoding", "Skipped", "Complete", "Stopped",
        ]
        .contains(&journal.state.as_str())
    {
        return Err("Recovery, replacement or unpublished validated media may still be needed; staging was retained.".into());
    }
    absolute_path(&journal.source_path)?;
    absolute_path(&journal.output_path)?;
    if journal
        .source_path
        .as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&journal.output_path.as_os_str().to_string_lossy())
    {
        return Err("A keep-original journal unexpectedly refers to an in-place output; staging was retained.".into());
    }
    let input_name = format!("input.{}", extension(&journal.source_path)?);
    let output_extension = extension(&journal.output_path)?;
    let encoded_name = format!("encoded.{output_extension}");
    let audio_repair_name = format!("audio-repair.{output_extension}");
    let paths = entries(folder)?;
    // Unknown contents, including job.json.new, are retained as a whole.
    // An interrupted journal publication must be resolved by the engine.
    for path in &paths {
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or("An unexpected workspace filename was retained.")?;
        if name != "job.json"
            && name != input_name
            && name != encoded_name
            && name != audio_repair_name
            && name != "audio-repair-original.partial"
            && !(encoded_name == "encoded.mkv" && name == "colour-repair.mkv")
            && !LOG_NAMES.contains(&name)
        {
            return Err(
                "The job contains unknown or pending journal files; all staging was retained."
                    .into(),
            );
        }
        let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
            return Err("The job contains links or subfolders; all staging was retained.".into());
        }
    }
    let has_input = paths
        .iter()
        .any(|path| path.file_name() == Some(OsStr::new(&input_name)));
    let has_encoded = paths
        .iter()
        .any(|path| path.file_name() == Some(OsStr::new(&encoded_name)));
    if !has_input && !has_encoded && paths.len() == 1 {
        return Ok(());
    }
    if journal.state != "Complete"
        && has_encoded
        && journal.output_hash.as_deref().is_some_and(valid_hash)
    {
        return Err(
            "A validated unpublished encoding may be resumed; staging was retained.".into(),
        );
    }
    let source_hash = journal
        .source_hash
        .as_deref()
        .ok_or("The source hash was not committed; staging was retained for review.")?;
    let _source_pins = pin_directories(
        journal
            .source_path
            .parent()
            .ok_or("Missing source parent.")?,
    )?;
    // This helper admits Keep mode only and never mutates the source. The
    // workspace lease protects staging, while this held read handle prevents
    // source writes/deletion during hash verification and cleanup. Creating a
    // source-side lock would unnecessarily require a writable source folder.
    let mut source = open_file(&journal.source_path, false)?;
    verified_cancellable(&mut source, journal.source_length, source_hash, cancelled)?;
    // A published sample is needed for review and promotion. Verify but never
    // remove it. An uncommitted output path is never treated as disposable.
    let _output_pins;
    let _output;
    if journal.state == "Complete" {
        _output_pins = Some(pin_directories(
            journal
                .output_path
                .parent()
                .ok_or("Missing output parent.")?,
        )?);
        let mut output = open_file(&journal.output_path, false)?;
        verified_cancellable(
            &mut output,
            journal.output_length,
            journal
                .output_hash
                .as_deref()
                .ok_or("Published output hash is missing; staging was retained.")?,
            cancelled,
        )?;
        _output = Some(output);
    } else {
        if fs::symlink_metadata(&journal.output_path).is_ok() {
            return Err(
                "An output exists before a completed publication; all staging was retained.".into(),
            );
        }
        _output_pins = None;
        _output = None;
    }
    let mut removable = Vec::new();
    // Protect every candidate before deleting any. A locked or changed input
    // therefore cannot leave the job partially stripped of useful diagnostics.
    for path in &paths {
        if path.file_name() == Some(OsStr::new("job.json")) {
            continue;
        }
        let mut file = open_file(path, true)?;
        if path.file_name() == Some(OsStr::new(&input_name)) {
            verified_cancellable(&mut file, journal.source_length, source_hash, cancelled)?;
        }
        removable.push((path.clone(), file));
    }
    check_cancelled(cancelled)?;
    for (path, file) in removable {
        match mark_deleted(&file) {
            Ok(bytes) => report.removed(bytes),
            Err(error) => report.retain(&path, &error),
        }
    }
    Ok(())
}

/// Release verified disposable staging from inactive keep-original jobs.
/// Compact job.json checkpoints always remain; moved originals and validated
/// unpublished output are intentionally outside this helper's deletion scope.
#[cfg(test)]
pub fn clean_inactive(work: &Path) -> Result<CleanupReport> {
    clean_inactive_inner(work, None)
}
pub fn clean_inactive_cancellable(work: &Path, cancelled: &AtomicBool) -> Result<CleanupReport> {
    clean_inactive_inner(work, Some(cancelled))
}
fn clean_inactive_inner(work: &Path, cancelled: Option<&AtomicBool>) -> Result<CleanupReport> {
    check_cancelled(cancelled)?;
    if !work.exists() {
        return Ok(CleanupReport::default());
    }
    let (_work_pins, _lock) = workspace_lock(work)?;
    let mut report = CleanupReport::default();
    let jobs = work.join("jobs");
    if !jobs.exists() {
        return Ok(report);
    }
    let _job_root_pins = pin_directories(&jobs)?;
    for path in entries(&jobs)? {
        check_cancelled(cancelled)?;
        let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
        if !valid_hash(name) {
            report.retain(&path, "Unrecognised job directory; preserved.");
            continue;
        }
        if let Err(reason) = cleanup_job(&path, &mut report, cancelled) {
            report.retain(&path, &reason);
        }
    }
    Ok(report)
}

pub(crate) fn history_record_name(name: &str) -> bool {
    name.rsplit_once('.')
        .filter(|(_, extension)| extension.eq_ignore_ascii_case("json"))
        .and_then(|(stem, _)| stem.split_once('-'))
        .is_some_and(|(id, digest)| valid_hash(id) && valid_hash(digest))
}

// Publish the verified file object, without replacing a concurrently introduced
// archive. The caller holds the history directory pins and workspace lease.
fn rename_history_new(file: &File, target: &Path) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct RenameInformation {
        replace_if_exists: u32,
        root_directory: isize,
        name_length: u32,
        name: [u16; 1],
    }
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let name_bytes = name
        .len()
        .checked_mul(2)
        .ok_or("The completed history name is too long.")?;
    let size = std::mem::offset_of!(RenameInformation, name)
        .checked_add(name_bytes + 2)
        .ok_or("The completed history name is too long.")?
        .max(std::mem::size_of::<RenameInformation>());
    let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let information = storage.as_mut_ptr().cast::<RenameInformation>();
    unsafe {
        (*information).replace_if_exists = 0;
        (*information).root_directory = 0;
        (*information).name_length =
            u32::try_from(name_bytes).map_err(|_| "The completed history name is too long.")?;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*information).name).cast::<u16>(),
            name.len(),
        );
        if SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            3,
            information.cast(),
            u32::try_from(size).map_err(|_| "The completed history name is too long.")?,
        ) == 0
        {
            return Err(format!(
                "Publish completed job history atomically: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn publish_history_archive(
    target: &Path,
    bytes: &[u8],
    cancelled: &AtomicBool,
    write: impl FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
    mut flush: impl FnMut(&File) -> std::io::Result<()>,
) -> Result<bool> {
    check_cancelled(Some(cancelled))?;
    // Existing archives are never replaced. The caller opens and compares them
    // under a non-write-sharing handle before retiring the original journal.
    match fs::symlink_metadata(target) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Inspect completed job history: {error}")),
    }
    let folder = target
        .parent()
        .ok_or("Completed job history has no parent folder.")?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    let sequence = HISTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = folder.join(format!(
        ".checkpoint-en-GB.{}-{stamp}-{sequence}.pending",
        std::process::id()
    ));
    // Delete access and sharing allow handle-based rename and cleanup. The
    // temporary pathname is never used to delete or publish another object.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .access_mode(0xC001_0000)
        .create_new(true)
        .share_mode(5)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(&temporary)
        .map_err(|error| format!("Create pending completed job history: {error}"))?;
    let mut renamed = false;
    let published = (|| -> Result<bool> {
        write(&mut file, bytes).map_err(|error| format!("Save completed job history: {error}"))?;
        flush(&file).map_err(|error| format!("Flush completed job history: {error}"))?;
        check_cancelled(Some(cancelled))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|error| error.to_string())?;
        let mut readback = Vec::new();
        file.read_to_end(&mut readback)
            .map_err(|error| error.to_string())?;
        if readback != bytes {
            return Err(
                "Pending completed job history failed read-back; the recovery record was retained."
                    .into(),
            );
        }
        check_cancelled(Some(cancelled))?;
        rename_history_new(&file, target)?;
        renamed = true;
        // Persist the renamed object's metadata before the authoritative
        // working journal can be retired. A failed flush retains both copies.
        flush(&file).map_err(|error| format!("Flush published completed job history: {error}"))?;
        Ok(true)
    })();
    match published {
        Err(publish_error) if !renamed => {
            if let Err(error) = mark_deleted(&file) {
                return Err(format!(
                    "{publish_error} Pending history was retained: {error}"
                ));
            }
            Err(publish_error)
        }
        result => result,
    }
}

fn open_history_archive(path: &Path, write: bool) -> Result<File> {
    use std::os::windows::io::AsRawHandle;
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| format!("Protect completed job history: {error}"))?;
    let mut information = FileInformation::default();
    if unsafe {
        GetFileInformationByHandle(
            file.as_raw_handle() as isize,
            (&mut information as *mut FileInformation).cast(),
        )
    } == 0
    {
        return Err(format!(
            "Read completed job history identity: {}",
            std::io::Error::last_os_error()
        ));
    }
    if information.attributes & (REPARSE | 0x10) != 0 || information.links != 1 {
        return Err("Completed job history must be an ordinary file without additional links; the recovery record was retained.".into());
    }
    Ok(file)
}

fn archive_finished_job(
    folder: &Path,
    history: &Path,
    report: &mut CleanupReport,
    cancelled: &AtomicBool,
) -> Result<()> {
    archive_finished_job_with(
        folder,
        history,
        report,
        cancelled,
        |file, bytes| file.write_all(bytes),
        File::sync_all,
    )
}

fn archive_finished_job_with(
    folder: &Path,
    history: &Path,
    report: &mut CleanupReport,
    cancelled: &AtomicBool,
    write: impl FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
    mut flush: impl FnMut(&File) -> std::io::Result<()>,
) -> Result<()> {
    check_cancelled(Some(cancelled))?;
    let pins = pin_directories(folder)?;
    let paths = entries(folder)?;
    if paths.is_empty() {
        drop(pins);
        return fs::remove_dir(folder).map_err(|error| error.to_string());
    }
    // Terminal journals are the engine's durable commit record: all media has
    // already been returned and hash-verified. Any remaining payload, pending
    // journal write, unknown entry or local-original flag prevents retirement.
    if paths.len() != 1 || paths[0].file_name() != Some(OsStr::new("job.json")) {
        return Ok(());
    }
    let mut original = open_file(&paths[0], true)?;
    if original
        .metadata()
        .map_err(|error| error.to_string())?
        .len()
        > 256 * 1024
    {
        return Err("The terminal recovery record is unexpectedly large; retained.".into());
    }
    let mut bytes = Vec::new();
    original
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    let journal: Journal = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if journal.language != "en-GB"
        || journal.workflow_version != 2
        || journal.local_original_only
        || !["Keep", "Move", "Replace"].contains(&journal.mode.as_str())
        || !["Complete", "Restored", "Skipped"].contains(&journal.state.as_str())
        || !journal.source_hash.as_deref().is_some_and(valid_hash)
    {
        return Ok(());
    }
    absolute_path(&journal.source_path)?;
    absolute_path(&journal.output_path)?;
    if journal.state == "Complete" {
        if !journal.output_hash.as_deref().is_some_and(valid_hash)
            || journal.original_deleted != (journal.mode != "Keep")
        {
            return Ok(());
        }
    } else if journal.original_deleted || (journal.state == "Restored" && journal.mode != "Move") {
        return Ok(());
    }
    let digest = hash_cancellable(&mut std::io::Cursor::new(&bytes), Some(cancelled))?;
    let id = folder
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or("Invalid completed job identity")?;
    let target = history.join(format!("{id}-{digest}.json"));
    let created = publish_history_archive(&target, &bytes, cancelled, write, &mut flush)?;
    // Reopen the published name without write or delete sharing. A failure or
    // a replaced path retains the original instead of trusting a stale handle.
    let mut archived = open_history_archive(&target, !created)?;
    if archived
        .metadata()
        .map_err(|error| error.to_string())?
        .len()
        != bytes.len() as u64
    {
        return Err(
            "Completed job history length differs; the recovery record was retained.".into(),
        );
    }
    let mut readback = Vec::new();
    archived
        .read_to_end(&mut readback)
        .map_err(|error| error.to_string())?;
    if readback != bytes {
        return Err(
            "Completed job history failed read-back; the recovery record was retained.".into(),
        );
    }
    // An earlier attempt may have published a complete archive but failed to
    // flush its rename. Verify and flush that exact existing object on retry.
    if !created {
        flush(&archived)
            .map_err(|error| format!("Flush existing completed job history: {error}"))?;
    }
    check_cancelled(Some(cancelled))?;
    report.removed(mark_deleted(&original)?);
    drop(original);
    drop(pins);
    // Never recurse. Any concurrently introduced entry keeps its folder.
    fs::remove_dir(folder).map_err(|error| format!("Completed job folder retained: {error}"))
}

/// Retire only terminal, metadata-only jobs after durable history read-back.
/// Recovery payloads and unknown contents remain under the exclusive work lock.
pub fn archive_finished(
    work: &Path,
    history: &Path,
    cancelled: &AtomicBool,
) -> Result<CleanupReport> {
    check_cancelled(Some(cancelled))?;
    if !work.exists() {
        return Ok(CleanupReport::default());
    }
    absolute_path(history)?;
    let (_work_pins, _lock) = workspace_lock(work)?;
    let history_pins = pin_directories(history)?;
    let jobs = work.join("jobs");
    if history.starts_with(&jobs) || jobs.starts_with(history) {
        return Err("Completed history must be outside temporary jobs.".into());
    }
    let mut report = CleanupReport::default();
    if !jobs.exists() {
        return Ok(report);
    }
    let job_pins = pin_directories(&jobs)?;
    for folder in entries(&jobs)? {
        check_cancelled(Some(cancelled))?;
        if !folder
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(valid_hash)
        {
            continue;
        }
        if let Err(error) = archive_finished_job(&folder, history, &mut report, cancelled) {
            report.retain(&folder, &error);
        }
    }
    drop(job_pins);
    drop(history_pins);
    if entries(&jobs)?.is_empty() {
        fs::remove_dir(&jobs).map_err(|error| format!("Empty job root retained: {error}"))?;
    }
    Ok(report)
}

/// Remove only the known per-run control, log and embedded-engine artefacts.
/// The caller must first archive/read the summary and release its file guards.
pub fn clean_run(folder: &Path, work: &Path) -> Result<CleanupReport> {
    absolute_path(folder)?;
    let expected = work.join("app-runs");
    if folder.parent() != Some(expected.as_path()) {
        return Err(
            "Run cleanup must remain inside the selected workspace's app-runs folder.".into(),
        );
    }
    let (_work_pins, _lock) = workspace_lock(work)?;
    let pins = pin_directories(folder)?;
    let mut report = CleanupReport::default();
    let paths = entries(folder)?;
    let mut files = Vec::new();
    for path in paths {
        let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
        if !RUN_NAMES.contains(&name) {
            report.retain(
                folder,
                "Unknown files exist; this run folder was preserved.",
            );
            return Ok(report);
        }
        match open_file(&path, true) {
            Ok(file) => files.push((path, file)),
            Err(error) => {
                report.retain(folder, &error);
                return Ok(report);
            }
        }
    }
    for (path, file) in files {
        match mark_deleted(&file) {
            Ok(bytes) => report.removed(bytes),
            Err(error) => report.retain(&path, &error),
        }
    }
    drop(pins);
    if let Err(error) = fs::remove_dir(folder) {
        report.retain(folder, &format!("Run folder retained: {error}"));
    }
    Ok(report)
}

/// Remove the two historical workspace-root logs after their useful contents
/// have been durably archived by the caller. No other root file is considered.
pub fn clean_legacy_logs(work: &Path, archived_log: Option<&Path>) -> Result<CleanupReport> {
    if !work.exists() {
        return Ok(CleanupReport::default());
    }
    let (_work_pins, _lock) = workspace_lock(work)?;
    let mut report = CleanupReport::default();
    let mut files = Vec::new();
    for name in ["compression-en-GB.log", "progress-en-GB.jsonl"] {
        let path = work.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => match open_file(&path, true) {
                Ok(file) => files.push((path, file)),
                Err(error) => {
                    report.retain(&path, &error);
                    return Ok(report);
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                report.retain(&path, &format!("Read legacy log: {error}"));
                return Ok(report);
            }
        }
    }
    // Archival precedes the workspace lock in the caller. Recheck the exact
    // archived bytes while this lock and both non-write-sharing handles are
    // held, so a log appended during that interval cannot be discarded.
    let _archive_guard = if let Some((path, live)) = files
        .iter_mut()
        .find(|(path, _)| path.file_name() == Some(OsStr::new("compression-en-GB.log")))
    {
        let verify_archive = (|| -> Result<(Vec<File>, File)> {
            let archive_path = archived_log
                .ok_or("No verified archive was supplied; legacy logs were preserved.")?;
            absolute_path(archive_path)?;
            let pins = pin_directories(
                archive_path
                    .parent()
                    .ok_or("The log archive has no parent folder.")?,
            )?;
            let mut archive = open_file(archive_path, false)?;
            let length = live
                .metadata()
                .map_err(|error| format!("Read legacy log size: {error}"))?
                .len();
            let expected_hash = hash_cancellable(&mut crate::bulk_io::BulkFile::new(live), None)?;
            verified_cancellable(&mut archive, length, &expected_hash, None)?;
            Ok((pins, archive))
        })();
        match verify_archive {
            Ok(guard) => Some(guard),
            Err(error) => {
                report.retain(
                    path,
                    &format!("Archive verification failed; legacy logs were preserved: {error}"),
                );
                return Ok(report);
            }
        }
    } else {
        None
    };
    for (path, file) in files {
        match mark_deleted(&file) {
            Ok(bytes) => report.removed(bytes),
            Err(error) => report.retain(&path, &error),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn root() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "video-compression-cleanup-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }
    fn fixture(root: &Path, state: &str, source_bytes: &[u8]) -> (PathBuf, PathBuf, PathBuf) {
        let source = root.join("source.mp4");
        fs::write(&source, source_bytes).unwrap();
        let output = root.join("sample.mp4");
        let job = root.join("jobs").join("a".repeat(64));
        fs::create_dir_all(&job).unwrap();
        fs::write(job.join("input.mp4"), b"original").unwrap();
        fs::write(job.join("encoded.mp4"), b"partial").unwrap();
        let journal = json!({"Language":"en-GB","WorkflowVersion":2,"Mode":"Keep","State":state,"SourcePath":source,"OutputPath":output,
            "SourceLength":8,"SourceHash":hash(&mut &b"original"[..]).unwrap(),"OutputLength":6,
            "OutputHash":if ["Complete", "Validated"].contains(&state) { Some(hash(&mut &b"sample"[..]).unwrap()) } else { None },"OriginalDeleted":false});
        fs::write(job.join("job.json"), serde_json::to_vec(&journal).unwrap()).unwrap();
        (job, source, output)
    }

    #[test]
    fn recovery_can_reclaim_an_empty_stale_lease_but_cannot_take_over_a_live_worker() {
        let root = root();
        let path = root.join("compress.lock");
        fs::write(&path, b"").unwrap();
        let lease = recovery_workspace_lock(&root).unwrap();
        assert!(workspace_lock(&root).is_err());
        drop(lease);
        assert!(!path.exists());
        let live = workspace_lock(&root).unwrap();
        assert!(recovery_workspace_lock(&root).is_err());
        drop(live);
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn recovery_retains_nonempty_and_hard_linked_lease_entries() {
        let root = root();
        let path = root.join("compress.lock");
        fs::write(&path, b"unknown").unwrap();
        assert!(recovery_workspace_lock(&root).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"unknown");
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"").unwrap();
        let alias = root.join("retained-alias");
        fs::hard_link(&path, &alias).unwrap();
        assert!(recovery_workspace_lock(&root).is_err());
        assert!(path.exists() && alias.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn interrupted_keep_staging_is_removed_without_touching_original_or_checkpoint() {
        let root = root();
        let (job, source, _) = fixture(&root, "Encoding", b"original");
        let report = clean_inactive(&root).unwrap();
        assert_eq!(report.removed_files, 2);
        assert_eq!(report.freed_bytes, 15);
        assert!(report.retained.is_empty());
        assert_eq!(fs::read(source).unwrap(), b"original");
        assert!(job.join("job.json").is_file());
        assert!(!job.join("input.mp4").exists());
        assert!(!root.join("compress.lock").exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn interrupted_two_pass_logs_are_cleared_only_with_verified_disposable_staging() {
        let root = root();
        let (job, source, _) = fixture(&root, "Encoding", b"original");
        let names = [
            "first-pass.stdout.log",
            "first-pass.stderr.log",
            "video-pass-0.log",
            "video-pass-0.log.mbtree",
            "video-pass-0.log.temp",
            "video-pass-0.log.mbtree.temp",
        ];
        for name in names {
            fs::write(job.join(name), b"generated pass data").unwrap();
        }
        let report = clean_inactive(&root).unwrap();
        assert_eq!(report.removed_files, 8);
        assert!(report.retained.is_empty());
        assert_eq!(fs::read(source).unwrap(), b"original");
        assert!(job.join("job.json").is_file());
        for name in names {
            assert!(!job.join(name).exists());
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn two_pass_cleanup_preserves_changed_originals_and_unrecognised_pass_data() {
        for changed in [false, true] {
            let root = root();
            let (job, source, _) = fixture(
                &root,
                "Encoding",
                if changed { b"modified" } else { b"original" },
            );
            fs::write(job.join("video-pass-0.log"), b"generated pass data").unwrap();
            if !changed {
                fs::write(job.join("video-pass-1.log"), b"unrecognised data").unwrap();
            }
            assert_eq!(clean_inactive(&root).unwrap().removed_files, 0);
            assert!(job.join("video-pass-0.log").is_file());
            assert!(source.is_file());
            fs::remove_dir_all(root).unwrap();
        }
    }
    #[test]
    fn keep_cleanup_does_not_create_open_or_delete_a_source_side_lease() {
        let root = root();
        let (job, source, _) = fixture(&root, "Encoding", b"original");
        let mut lease_name = source.as_os_str().to_os_string();
        lease_name.push(".codex-compress.lock");
        let lease_path = PathBuf::from(lease_name);
        fs::write(&lease_path, b"unrelated source-side state").unwrap();
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lease_path)
            .unwrap();
        let report = clean_inactive(&root).unwrap();
        assert_eq!(report.removed_files, 2);
        assert!(report.retained.is_empty());
        assert!(job.join("job.json").is_file());
        assert_eq!(fs::read(&source).unwrap(), b"original");
        drop(lease);
        assert_eq!(
            fs::read(&lease_path).unwrap(),
            b"unrelated source-side state"
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn less_common_video_extensions_release_only_verified_disposable_staging() {
        for suffix in ["f4v", "3g2", "asf", "m2v", "mpe", "qt"] {
            let root = root();
            let (job, source, _) = fixture(&root, "Encoding", b"original");
            let renamed = source.with_extension(suffix);
            fs::rename(&source, &renamed).unwrap();
            fs::rename(job.join("input.mp4"), job.join(format!("input.{suffix}"))).unwrap();
            let checkpoint = job.join("job.json");
            let mut journal: serde_json::Value =
                serde_json::from_slice(&fs::read(&checkpoint).unwrap()).unwrap();
            journal["SourcePath"] = json!(renamed);
            fs::write(&checkpoint, serde_json::to_vec(&journal).unwrap()).unwrap();
            let report = clean_inactive(&root).unwrap();
            assert_eq!(report.removed_files, 2, "{suffix}");
            assert!(report.retained.is_empty(), "{suffix}");
            assert_eq!(fs::read(&renamed).unwrap(), b"original");
            assert!(checkpoint.is_file());
            assert!(!job.join(format!("input.{suffix}")).exists());
            fs::remove_dir_all(root).unwrap();
        }
    }
    #[test]
    fn changed_source_and_changed_local_input_are_preserved() {
        let root = root();
        let (job, source, _) = fixture(&root, "Encoding", b"modified");
        assert_eq!(clean_inactive(&root).unwrap().removed_files, 0);
        assert!(job.join("encoded.mp4").exists());
        fs::write(&source, b"original").unwrap();
        fs::write(job.join("input.mp4"), b"modified").unwrap();
        assert_eq!(clean_inactive(&root).unwrap().removed_files, 0);
        assert!(job.join("encoded.mp4").exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn validated_unpublished_sample_and_moved_original_are_preserved() {
        let root = root();
        let (job, _, _) = fixture(&root, "Validated", b"original");
        assert_eq!(clean_inactive(&root).unwrap().removed_files, 0);
        let journal_path = job.join("job.json");
        let mut journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        journal["Mode"] = json!("Move");
        journal["State"] = json!("Encoding");
        journal["LocalOriginalOnly"] = json!(true);
        fs::write(journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
        assert_eq!(clean_inactive(&root).unwrap().removed_files, 0);
        assert!(job.join("input.mp4").is_file());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn completed_sample_remains_available_for_review_and_promotion() {
        let root = root();
        let (job, _, output) = fixture(&root, "Complete", b"original");
        fs::write(&output, b"sample").unwrap();
        assert_eq!(clean_inactive(&root).unwrap().removed_files, 2);
        assert_eq!(fs::read(output).unwrap(), b"sample");
        assert!(job.join("job.json").is_file());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn active_work_lock_and_unknown_job_files_prevent_cleanup() {
        let root = root();
        let (job, _, _) = fixture(&root, "Encoding", b"original");
        let lock = exclusive_lock(&root.join("compress.lock")).unwrap();
        assert!(clean_inactive(&root).is_err());
        drop(lock);
        fs::write(job.join("unrecognised.txt"), b"keep").unwrap();
        assert_eq!(clean_inactive(&root).unwrap().removed_files, 0);
        assert!(job.join("input.mp4").is_file());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unexplained_workspace_lease_and_hardlink_collisions_are_preserved() {
        let root = root();
        let (job, source, _) = fixture(&root, "Encoding", b"original");
        let lease = root.join("compress.lock");
        fs::write(&lease, b"unrelated lease data").unwrap();
        assert!(clean_inactive(&root).is_err());
        assert_eq!(fs::read(&lease).unwrap(), b"unrelated lease data");
        assert!(job.join("input.mp4").is_file());
        fs::remove_file(&lease).unwrap();
        fs::hard_link(&source, &lease).unwrap();
        assert!(clean_inactive(&root).is_err());
        assert_eq!(fs::read(&lease).unwrap(), b"original");
        assert_eq!(fs::read(&source).unwrap(), b"original");
        assert!(job.join("input.mp4").is_file());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn an_original_open_for_mutation_prevents_keep_cleanup() {
        let root = root();
        let (job, source, _) = fixture(&root, "Encoding", b"original");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&source)
            .unwrap();
        assert_eq!(clean_inactive(&root).unwrap().removed_files, 0);
        assert!(job.join("input.mp4").is_file());
        drop(lock);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn cancelled_cleanup_preserves_all_staging() {
        let root = root();
        let (job, _, _) = fixture(&root, "Encoding", b"original");
        assert!(clean_inactive_cancellable(&root, &AtomicBool::new(true)).is_err());
        assert!(job.join("input.mp4").is_file());
        assert!(job.join("encoded.mp4").is_file());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn run_cleanup_is_bounded_and_refuses_unknown_contents() {
        let root = root();
        let run = root.join("app-runs").join("run-1");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("engine.ps1"), b"embedded").unwrap();
        fs::write(run.join("personal.txt"), b"retain").unwrap();
        assert_eq!(clean_run(&run, &root).unwrap().removed_files, 0);
        fs::remove_file(run.join("personal.txt")).unwrap();
        assert_eq!(clean_run(&run, &root).unwrap().removed_files, 1);
        assert!(!run.exists());
        assert!(clean_run(&root, &root).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn legacy_log_cleanup_only_removes_named_logs_and_respects_active_lock() {
        let root = root();
        fs::write(root.join("compression-en-GB.log"), b"human log").unwrap();
        fs::write(root.join("progress-en-GB.jsonl"), b"progress").unwrap();
        fs::write(root.join("personal.txt"), b"retain").unwrap();
        let archive = root.join("archived-log.txt");
        fs::write(&archive, b"different").unwrap();
        let lock = exclusive_lock(&root.join("compress.lock")).unwrap();
        assert!(clean_legacy_logs(&root, Some(&archive)).is_err());
        assert!(root.join("compression-en-GB.log").is_file());
        drop(lock);
        assert_eq!(clean_legacy_logs(&root, None).unwrap().removed_files, 0);
        assert_eq!(
            clean_legacy_logs(&root, Some(&archive))
                .unwrap()
                .removed_files,
            0
        );
        assert!(root.join("compression-en-GB.log").is_file());
        assert!(root.join("progress-en-GB.jsonl").is_file());
        fs::write(&archive, b"human log").unwrap();
        let report = clean_legacy_logs(&root, Some(&archive)).unwrap();
        assert_eq!(report.removed_files, 2);
        assert_eq!(report.freed_bytes, 17);
        assert!(report.retained.is_empty());
        assert_eq!(fs::read(root.join("personal.txt")).unwrap(), b"retain");
        assert_eq!(fs::read(&archive).unwrap(), b"human log");
        fs::write(root.join("progress-en-GB.jsonl"), b"new progress").unwrap();
        assert_eq!(clean_legacy_logs(&root, None).unwrap().removed_files, 1);
        assert!(!root.join("compress.lock").exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn probe_only_jobs_are_removed_without_a_journal_but_media_and_unknown_files_are_preserved() {
        let root = root();
        let jobs = root.join("jobs");
        let probe_only = jobs.join("b".repeat(64));
        let media = jobs.join("c".repeat(64));
        let unknown = jobs.join("d".repeat(64));
        for folder in [&probe_only, &media, &unknown] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("input-probe.stdout.log"), b"probe").unwrap();
            fs::write(folder.join("input-probe.stderr.log"), b"diagnostic").unwrap();
        }
        fs::write(media.join("input.mp4"), b"keep media").unwrap();
        fs::write(unknown.join("personal.txt"), b"keep unknown").unwrap();
        let report = clean_inactive(&root).unwrap();
        assert_eq!(report.removed_files, 2);
        assert_eq!(report.freed_bytes, 15);
        assert!(!probe_only.exists());
        assert_eq!(report.retained.len(), 2);
        for folder in [&media, &unknown] {
            assert!(folder.join("input-probe.stdout.log").is_file());
            assert!(folder.join("input-probe.stderr.log").is_file());
        }
        assert_eq!(fs::read(media.join("input.mp4")).unwrap(), b"keep media");
        assert_eq!(
            fs::read(unknown.join("personal.txt")).unwrap(),
            b"keep unknown"
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn terminal_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (job, source, output) = fixture(root, "Complete", b"original");
        for path in entries(&job).unwrap() {
            if path.file_name() != Some(OsStr::new("job.json")) {
                fs::remove_file(path).unwrap();
            }
        }
        fs::write(&output, b"sample").unwrap();
        (job, source, output)
    }
    #[test]
    fn terminal_records_are_saved_before_working_folders_are_removed() {
        for (mode, state, deleted) in [
            ("Keep", "Complete", false),
            ("Move", "Complete", true),
            ("Replace", "Complete", true),
            ("Move", "Restored", false),
            ("Move", "Skipped", false),
        ] {
            let root = root();
            let (job, source, output) = terminal_fixture(&root);
            let path = job.join("job.json");
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            record["Mode"] = json!(mode);
            record["State"] = json!(state);
            record["OriginalDeleted"] = json!(deleted);
            let bytes = serde_json::to_vec(&record).unwrap();
            fs::write(&path, &bytes).unwrap();
            let history = root.join("history");
            fs::create_dir(&history).unwrap();
            let report = archive_finished(&root, &history, &AtomicBool::new(false)).unwrap();
            assert_eq!(report.removed_files, 1);
            assert!(report.retained.is_empty());
            assert!(!root.join("jobs").exists());
            let saved = entries(&history).unwrap();
            assert_eq!(saved.len(), 1);
            assert!(history_record_name(
                saved[0].file_name().unwrap().to_str().unwrap()
            ));
            assert_eq!(fs::read(&saved[0]).unwrap(), bytes);
            assert_eq!(fs::read(source).unwrap(), b"original");
            assert_eq!(fs::read(output).unwrap(), b"sample");
            assert_eq!(
                archive_finished(&root, &history, &AtomicBool::new(false))
                    .unwrap()
                    .removed_files,
                0
            );
            fs::remove_dir_all(root).unwrap();
        }
    }
    #[test]
    fn pending_payloads_unknown_entries_and_local_originals_are_not_retired() {
        let root = root();
        let (job, _, _) = fixture(&root, "Complete", b"original");
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            archive_finished(&root, &history, &cancelled)
                .unwrap()
                .removed_files,
            0
        );
        for path in entries(&job).unwrap() {
            if path.file_name() != Some(OsStr::new("job.json")) {
                fs::remove_file(path).unwrap();
            }
        }
        let path = job.join("job.json");
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["LocalOriginalOnly"] = json!(true);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(
            archive_finished(&root, &history, &cancelled)
                .unwrap()
                .removed_files,
            0
        );
        record["LocalOriginalOnly"] = json!(false);
        record["State"] = json!("Encoding");
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert_eq!(
            archive_finished(&root, &history, &cancelled)
                .unwrap()
                .removed_files,
            0
        );
        record["State"] = json!("Complete");
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        fs::write(job.join("unknown"), b"retain").unwrap();
        assert_eq!(
            archive_finished(&root, &history, &cancelled)
                .unwrap()
                .removed_files,
            0
        );
        assert!(path.is_file());
        assert!(entries(&history).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn archive_failure_cancellation_and_active_locks_preserve_terminal_working_records() {
        let root = root();
        let (job, _, _) = terminal_fixture(&root);
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let record = job.join("job.json");
        let bytes = fs::read(&record).unwrap();
        let digest = hash(&mut std::io::Cursor::new(bytes)).unwrap();
        let destination = history.join(format!("{}-{digest}.json", "a".repeat(64)));
        fs::write(destination, b"corrupt").unwrap();
        let report = archive_finished(&root, &history, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.removed_files, 0);
        assert!(!report.retained.is_empty());
        assert!(record.is_file());
        assert!(archive_finished(&root, &history, &AtomicBool::new(true)).is_err());
        assert!(record.is_file());
        let (_pins, lock) = workspace_lock(&root).unwrap();
        assert!(archive_finished(&root, &history, &AtomicBool::new(false)).is_err());
        drop(lock);
        drop(_pins);
        assert!(record.is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_or_partial_history_writes_never_publish_an_archive_and_keep_the_original() {
        for prefix in [0, 17] {
            let root = root();
            let (job, source, output) = terminal_fixture(&root);
            let record = job.join("job.json");
            let bytes = fs::read(&record).unwrap();
            let history = root.join("history");
            fs::create_dir(&history).unwrap();
            let foreign = history.join("unrecognised-review.pending");
            fs::write(&foreign, b"retain review evidence").unwrap();
            let mut report = CleanupReport::default();
            let failure =
                archive_finished_job_with(
                    &job,
                    &history,
                    &mut report,
                    &AtomicBool::new(false),
                    |file, bytes| {
                        assert!(!entries(&history).unwrap().iter().any(
                            |path| history_record_name(path.file_name().unwrap().to_str().unwrap())
                        ));
                        file.write_all(&bytes[..prefix])?;
                        Err(std::io::Error::other(
                            "Injected history storage write failure",
                        ))
                    },
                    File::sync_all,
                );
            assert!(
                failure
                    .unwrap_err()
                    .contains("Injected history storage write failure")
            );
            assert_eq!(fs::read(&record).unwrap(), bytes);
            assert_eq!(report.removed_files, 0);
            assert_eq!(entries(&history).unwrap(), vec![foreign.clone()]);
            assert_eq!(fs::read(&foreign).unwrap(), b"retain review evidence");
            assert_eq!(fs::read(source).unwrap(), b"original");
            assert_eq!(fs::read(output).unwrap(), b"sample");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn cancellation_after_history_write_preserves_the_original_and_allows_a_clean_retry() {
        let root = root();
        let (job, source, output) = terminal_fixture(&root);
        let record = job.join("job.json");
        let bytes = fs::read(&record).unwrap();
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut report = CleanupReport::default();
        let failure = archive_finished_job_with(
            &job,
            &history,
            &mut report,
            &cancelled,
            |file, bytes| {
                file.write_all(bytes)?;
                cancelled.store(true, Ordering::SeqCst);
                Ok(())
            },
            File::sync_all,
        );
        assert!(failure.is_err());
        assert_eq!(fs::read(&record).unwrap(), bytes);
        assert_eq!(report.removed_files, 0);
        assert!(entries(&history).unwrap().is_empty());
        cancelled.store(false, Ordering::SeqCst);
        let retry = archive_finished(&root, &history, &cancelled).unwrap();
        assert_eq!(retry.removed_files, 1);
        assert!(retry.retained.is_empty());
        let archived = entries(&history).unwrap();
        assert_eq!(archived.len(), 1);
        assert_eq!(fs::read(&archived[0]).unwrap(), bytes);
        assert_eq!(fs::read(source).unwrap(), b"original");
        assert_eq!(fs::read(output).unwrap(), b"sample");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changed_history_readback_is_not_published_or_used_to_retire_the_original() {
        let root = root();
        let (job, _, _) = terminal_fixture(&root);
        let record = job.join("job.json");
        let bytes = fs::read(&record).unwrap();
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let mut report = CleanupReport::default();
        let failure = archive_finished_job_with(
            &job,
            &history,
            &mut report,
            &AtomicBool::new(false),
            |file, bytes| {
                let mut altered = bytes.to_vec();
                altered[0] ^= 1;
                file.write_all(&altered)
            },
            File::sync_all,
        );
        assert!(failure.unwrap_err().contains("read-back"));
        assert_eq!(fs::read(record).unwrap(), bytes);
        assert_eq!(report.removed_files, 0);
        assert!(entries(&history).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_concurrent_history_destination_is_never_overwritten() {
        let root = root();
        let (job, _, _) = terminal_fixture(&root);
        let record = job.join("job.json");
        let bytes = fs::read(&record).unwrap();
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let digest = hash(&mut std::io::Cursor::new(&bytes)).unwrap();
        let target = history.join(format!(
            "{}-{digest}.json",
            job.file_name().unwrap().to_str().unwrap()
        ));
        let mut report = CleanupReport::default();
        let failure = archive_finished_job_with(
            &job,
            &history,
            &mut report,
            &AtomicBool::new(false),
            |file, bytes| {
                file.write_all(bytes)?;
                fs::write(
                    &target,
                    b"conflicting archive introduced before publication",
                )
            },
            File::sync_all,
        );
        assert!(failure.is_err());
        assert_eq!(report.removed_files, 0);
        assert_eq!(fs::read(&record).unwrap(), bytes);
        assert_eq!(
            fs::read(&target).unwrap(),
            b"conflicting archive introduced before publication"
        );
        assert_eq!(entries(&history).unwrap(), vec![target]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn history_publication_uses_the_held_file_object_after_a_temporary_name_swap() {
        let root = root();
        let (job, source, output) = terminal_fixture(&root);
        let bytes = fs::read(job.join("job.json")).unwrap();
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let relocated = history.join("relocated-pending-review.tmp");
        let mut foreign = PathBuf::new();
        let mut report = CleanupReport::default();
        archive_finished_job_with(
            &job,
            &history,
            &mut report,
            &AtomicBool::new(false),
            |file, bytes| {
                file.write_all(bytes)?;
                let pending = entries(&history).unwrap().pop().unwrap();
                fs::rename(&pending, &relocated)?;
                fs::write(&pending, b"foreign temporary replacement")?;
                foreign = pending;
                Ok(())
            },
            File::sync_all,
        )
        .unwrap();
        assert_eq!(report.removed_files, 1);
        assert!(!job.exists());
        assert!(!relocated.exists());
        assert_eq!(
            fs::read(&foreign).unwrap(),
            b"foreign temporary replacement"
        );
        let archived: Vec<_> = entries(&history)
            .unwrap()
            .into_iter()
            .filter(|path| history_record_name(path.file_name().unwrap().to_str().unwrap()))
            .collect();
        assert_eq!(archived.len(), 1);
        assert_eq!(fs::read(&archived[0]).unwrap(), bytes);
        assert_eq!(fs::read(source).unwrap(), b"original");
        assert_eq!(fs::read(output).unwrap(), b"sample");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_history_write_cleans_only_the_held_object_after_a_temporary_name_swap() {
        let root = root();
        let (job, _, _) = terminal_fixture(&root);
        let record = job.join("job.json");
        let bytes = fs::read(&record).unwrap();
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let relocated = history.join("relocated-pending-review.tmp");
        let mut foreign = PathBuf::new();
        let mut report = CleanupReport::default();
        let failure = archive_finished_job_with(
            &job,
            &history,
            &mut report,
            &AtomicBool::new(false),
            |file, bytes| {
                file.write_all(&bytes[..17])?;
                let pending = entries(&history).unwrap().pop().unwrap();
                fs::rename(&pending, &relocated)?;
                fs::write(&pending, b"foreign temporary replacement")?;
                foreign = pending;
                Err(std::io::Error::other("Injected interrupted write"))
            },
            File::sync_all,
        );
        assert!(failure.is_err());
        assert_eq!(report.removed_files, 0);
        assert_eq!(fs::read(record).unwrap(), bytes);
        assert!(!relocated.exists());
        assert_eq!(
            fs::read(&foreign).unwrap(),
            b"foreign temporary replacement"
        );
        assert_eq!(entries(&history).unwrap(), vec![foreign]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completed_history_supports_long_paths_and_preserves_unfinished_pending_evidence() {
        let root = root();
        let (job, _, _) = terminal_fixture(&root);
        let bytes = fs::read(job.join("job.json")).unwrap();
        let history = root
            .join("history")
            .join("retained-history-context-".repeat(3))
            .join("a".repeat(64));
        fs::create_dir_all(&history).unwrap();
        let interrupted = history.join(".checkpoint-en-GB.interrupted.pending");
        fs::write(&interrupted, b"").unwrap();
        let report = archive_finished(&root, &history, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.removed_files, 1);
        assert!(report.retained.is_empty());
        assert_eq!(fs::read(&interrupted).unwrap(), b"");
        let archived: Vec<_> = entries(&history)
            .unwrap()
            .into_iter()
            .filter(|path| history_record_name(path.file_name().unwrap().to_str().unwrap()))
            .collect();
        assert_eq!(archived.len(), 1);
        assert!(archived[0].as_os_str().encode_wide().count() > 260);
        assert_eq!(fs::read(&archived[0]).unwrap(), bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_post_rename_flush_keeps_both_copies_and_retry_flushes_before_retirement() {
        let root = root();
        let (job, source, output) = terminal_fixture(&root);
        let record = job.join("job.json");
        let bytes = fs::read(&record).unwrap();
        let history = root.join("history");
        fs::create_dir(&history).unwrap();
        let mut report = CleanupReport::default();
        let mut flushes = 0;
        let failure = archive_finished_job_with(
            &job,
            &history,
            &mut report,
            &AtomicBool::new(false),
            |file, bytes| file.write_all(bytes),
            |file| {
                flushes += 1;
                if flushes == 2 {
                    return Err(std::io::Error::other("Injected post-rename flush failure"));
                }
                file.sync_all()
            },
        );
        assert!(
            failure
                .unwrap_err()
                .contains("Flush published completed job history")
        );
        assert_eq!(flushes, 2);
        assert_eq!(report.removed_files, 0);
        assert_eq!(fs::read(&record).unwrap(), bytes);
        let archived = entries(&history).unwrap();
        assert_eq!(archived.len(), 1);
        assert!(history_record_name(
            archived[0].file_name().unwrap().to_str().unwrap()
        ));
        assert_eq!(fs::read(&archived[0]).unwrap(), bytes);
        let mut retry_flushes = 0;
        archive_finished_job_with(
            &job,
            &history,
            &mut report,
            &AtomicBool::new(false),
            |_, _| panic!("An existing archive must not be rewritten"),
            |file| {
                retry_flushes += 1;
                assert_eq!(fs::read(&record).unwrap(), bytes);
                assert_eq!(fs::read(&archived[0]).unwrap(), bytes);
                file.sync_all()
            },
        )
        .unwrap();
        assert_eq!(retry_flushes, 1);
        assert_eq!(report.removed_files, 1);
        assert!(!job.exists());
        assert_eq!(entries(&history).unwrap(), archived);
        assert_eq!(fs::read(&archived[0]).unwrap(), bytes);
        assert_eq!(fs::read(source).unwrap(), b"original");
        assert_eq!(fs::read(output).unwrap(), b"sample");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn existing_read_only_or_linked_archives_do_not_allow_original_retirement() {
        for linked in [false, true] {
            let root = root();
            let (job, _, _) = terminal_fixture(&root);
            let record = job.join("job.json");
            let bytes = fs::read(&record).unwrap();
            let history = root.join("history");
            fs::create_dir(&history).unwrap();
            let digest = hash(&mut std::io::Cursor::new(&bytes)).unwrap();
            let archived = history.join(format!(
                "{}-{digest}.json",
                job.file_name().unwrap().to_str().unwrap()
            ));
            fs::write(&archived, &bytes).unwrap();
            let permissions = fs::metadata(&archived).unwrap().permissions();
            if linked {
                fs::hard_link(&archived, root.join("linked-review-evidence.json")).unwrap();
            } else {
                let mut readonly = permissions.clone();
                readonly.set_readonly(true);
                fs::set_permissions(&archived, readonly).unwrap();
            }
            let report = archive_finished(&root, &history, &AtomicBool::new(false)).unwrap();
            assert_eq!(report.removed_files, 0);
            assert!(!report.retained.is_empty());
            assert_eq!(fs::read(&record).unwrap(), bytes);
            assert_eq!(fs::read(&archived).unwrap(), bytes);
            if !linked {
                fs::set_permissions(&archived, permissions).unwrap();
            }
            fs::remove_dir_all(root).unwrap();
        }
    }
}

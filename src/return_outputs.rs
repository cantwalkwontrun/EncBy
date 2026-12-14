// Language: en-GB
//! Verified return transactions. Preview validates mapping only.
//! Completed compression history is input evidence and is never rewritten here.
#![deny(clippy::undocumented_unsafe_blocks)]

use crate::bulk_io::BulkFile;
use serde::{Deserialize, Serialize};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedPair {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_repair_stream: Option<u64>,
    pub original_path: PathBuf,
    pub original_length: u64,
    pub original_sha256: String,
    pub output_path: PathBuf,
    pub output_length: u64,
    pub output_sha256: String,
    pub target_path: PathBuf,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReturnOptions {
    pub replace_originals: bool,
    pub move_outputs: bool,
}
const REVIEWED_REPLACEMENT_OPTIONS: ReturnOptions = ReturnOptions {
    replace_originals: true,
    move_outputs: false,
};
impl Default for ReturnOptions {
    fn default() -> Self {
        Self {
            replace_originals: false,
            move_outputs: true,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReturnPreview {
    pub pair: RecordedPair,
    pub options: ReturnOptions,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ReturnPhase {
    CheckingOriginal,
    CheckingOutput,
    Copying,
    CheckingReturned,
    RemovingOriginal,
    RemovingOutput,
    Complete,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReturnProgress {
    pub phase: ReturnPhase,
    pub bytes_done: u64,
    pub bytes_total: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ReturnReport {
    pub original_path: PathBuf,
    pub output_path: PathBuf,
    pub target_path: PathBuf,
    pub receipt_path: PathBuf,
    pub already_present: bool,
    pub original_removed: bool,
    pub output_removed: bool,
    pub bytes_copied: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub original_backup: Option<PathBuf>,
}
impl ReturnReport {
    pub fn is_complete(&self) -> bool {
        self.warnings.is_empty()
    }
}

const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const RECEIPT_LIMIT: u64 = 256 * 1024;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn stopped(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err("Return stopped safely. Verified copies and return records are retained.".into())
    } else {
        Ok(())
    }
}
fn failure(context: &str, error: impl std::fmt::Display) -> String {
    format!("{context}: {error}")
}
fn path_equal(first: &Path, second: &Path) -> Result<bool> {
    crate::backend::sample_path_equal(first, second)
}
fn valid_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path.to_str().is_none()
        || path
            .to_string_lossy()
            .split(['\\', '/'])
            .any(|part| part == "." || part == "..")
        || path.components().any(|part| match part {
            Component::CurDir | Component::ParentDir => true,
            Component::Normal(name) => name
                .to_string_lossy()
                .chars()
                .any(|value| value == ':' || value == '\0'),
            _ => false,
        })
    {
        return Err("Return paths must be absolute ordinary locations without relative components, alternate streams or invalid characters.".into());
    }
    Ok(())
}
fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Mirrors Get-DistinctName in the compression worker. Derive the leaf
/// from the original, never from an arbitrary path in a saved journal.
pub(crate) fn distinct_output(source: &Path, normal: &Path) -> Option<PathBuf> {
    let ext = source.extension()?.to_str()?.to_ascii_lowercase();
    let format = normal.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(format.as_str(), "mkv" | "mp4")
        || ext == format
        || ext.is_empty()
        || ext.len() > 12
        || !ext.bytes().all(|ch| ch.is_ascii_alphanumeric())
    {
        return None;
    }
    let mut name = source.file_stem()?.to_os_string();
    name.push(format!(" ({ext}).{format}"));
    Some(normal.with_file_name(name))
}

pub(crate) fn return_target(original: &Path, output: &Path) -> Result<PathBuf> {
    let extension = output
        .extension()
        .filter(|ext| !ext.is_empty())
        .ok_or("The recorded output has no container extension.")?;
    let normal = original.with_extension(extension);
    if let Some(distinct) = distinct_output(original, &normal)
        && output.file_name() == distinct.file_name()
    {
        return Ok(distinct);
    }
    Ok(normal)
}

pub(crate) fn preview(pair: &RecordedPair, options: ReturnOptions) -> Result<ReturnPreview> {
    for path in [&pair.original_path, &pair.output_path, &pair.target_path] {
        valid_path(path)?;
    }
    if !valid_hash(&pair.original_sha256)
        || !valid_hash(&pair.output_sha256)
        || pair.original_length == 0
        || pair.output_length == 0
    {
        return Err(
            "A complete recorded source/output hash and length are required before return.".into(),
        );
    }
    if !path_equal(
        &return_target(&pair.original_path, &pair.output_path)?,
        &pair.target_path,
    )? {
        return Err("The return target must match the recorded original location and completed output name.".into());
    }
    if path_equal(&pair.original_path, &pair.output_path)? {
        return Err("The original and completed output must be separate recorded files.".into());
    }
    Ok(ReturnPreview {
        pair: pair.clone(),
        options,
    })
}

#[repr(C)]
#[derive(Default)]
struct HandleInformation {
    attributes: u32,
    creation: [u32; 2],
    access: [u32; 2],
    written: [u32; 2],
    volume: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    volume: u32,
    index_high: u32,
    index_low: u32,
    created_low: u32,
    created_high: u32,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "GetFileInformationByHandle"]
    fn return_handle_information(file: isize, information: *mut std::ffi::c_void) -> i32;
    fn SetFileInformationByHandle(
        file: isize,
        class: u32,
        information: *const std::ffi::c_void,
        size: u32,
    ) -> i32;
}
fn identity(file: &File) -> Result<Identity> {
    let metadata = file
        .metadata()
        .map_err(|error| failure("Inspect protected return file", error))?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err("Return requires ordinary files, without links or reparse points.".into());
    }
    let mut information = HandleInformation::default();
    // SAFETY: file owns a live file handle and information is writable
    // BY_HANDLE_FILE_INFORMATION storage for this call.
    if unsafe {
        return_handle_information(
            file.as_raw_handle() as isize,
            (&mut information as *mut HandleInformation).cast(),
        )
    } == 0
    {
        return Err(failure(
            "Read protected return identity",
            std::io::Error::last_os_error(),
        ));
    }
    if information.links != 1 || (information.index_high == 0 && information.index_low == 0) {
        return Err(
            "Return requires single-link files with stable identities. All media is retained."
                .into(),
        );
    }
    Ok(Identity {
        volume: information.volume,
        index_high: information.index_high,
        index_low: information.index_low,
        created_low: information.creation[0],
        created_high: information.creation[1],
    })
}
enum Access {
    Read,
    ReadAndDelete,
}

impl Access {
    fn for_removal(remove: bool) -> Self {
        if remove {
            Self::ReadAndDelete
        } else {
            Self::Read
        }
    }
}

fn open_optional(path: &Path, access: Access) -> Result<Option<File>> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT);
    if matches!(access, Access::ReadAndDelete) {
        options.access_mode(0x8001_0000);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failure("Protect recorded return file", error)),
    };
    identity(&file)?;
    Ok(Some(file))
}
pub(crate) fn remove_exact(file: &File) -> Result<()> {
    identity(file)?;
    let delete = 1u8;
    // SAFETY: The file handle remains live and FileDispositionInfo takes a
    // one-byte BOOLEAN structure supplied here.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            4,
            (&delete as *const u8).cast(),
            1,
        )
    } == 0
    {
        return Err(failure(
            "Remove verified file through its protected handle",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}
fn rename_exact(file: &File, target: &Path) -> Result<()> {
    #[repr(C)]
    struct RenameInformation {
        replace: u32,
        root: isize,
        name_bytes: u32,
        name: [u16; 1],
    }
    valid_path(target)?;
    identity(file)?;
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err("The return target contains an invalid character.".into());
    }
    const NAME_OFFSET: usize = std::mem::offset_of!(RenameInformation, name);
    let name_bytes = name
        .len()
        .checked_mul(2)
        .ok_or("The return target is too long.")?;
    let size = name_bytes
        .checked_add(NAME_OFFSET + 2)
        .ok_or("The return target is too long.")?
        .max(std::mem::size_of::<RenameInformation>());
    let size_u32 = u32::try_from(size).map_err(|_| "The return target is too long.")?;
    let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let information = storage.as_mut_ptr().cast::<RenameInformation>();
    // SAFETY: Word-aligned storage holds the repr(C) header and the entire
    // disjoint UTF-16 filename plus a zero terminator. The borrowed file keeps
    // the handle live for the synchronous call.
    unsafe {
        // The zeroed ReplaceIfExists field prevents overwriting a destination.
        (*information).name_bytes = name_bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            information.cast::<u8>().add(NAME_OFFSET).cast::<u16>(),
            name.len(),
        );
        if SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            3,
            information.cast(),
            size_u32,
        ) == 0
        {
            return Err(failure(
                "Publish returned file without overwriting existing content",
                std::io::Error::last_os_error(),
            ));
        }
    }
    Ok(())
}
struct OwnedTemporary {
    file: File,
    path: PathBuf,
    armed: bool,
}
impl OwnedTemporary {
    fn create(folder: &Path) -> Result<Self> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos();
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!(
            ".return-{}-{stamp}-{sequence}.partial",
            std::process::id()
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .access_mode(0xc001_0000)
            .create_new(true)
            .share_mode(1)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(&path)
            .map_err(|error| failure("Create owned return temporary", error))?;
        let owned = Self {
            file,
            path,
            armed: true,
        };
        identity(&owned.file)?;
        Ok(owned)
    }
    fn publish(mut self, target: &Path) -> Result<File> {
        rename_exact(&self.file, target)?;
        self.armed = false;
        self.file
            .sync_all()
            .map_err(|error| failure("Flush published return object", error))?;
        self.file
            .try_clone()
            .map_err(|error| failure("Retain protected publication handle", error))
    }
}
impl Drop for OwnedTemporary {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_exact(&self.file);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Receipt {
    generation: u32,
    pair: RecordedPair,
    options: ReturnOptions,
    state: String,
    original_delete_intent: bool,
    original_removed: bool,
    output_delete_intent: bool,
    output_removed: bool,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    temporary_path: Option<PathBuf>,
    #[serde(default)]
    temporary_identity: Option<Identity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_backup_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_backup_identity: Option<Identity>,
    // Absent in old receipts. Do not change the serialised pair or its directory key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repair_history_known: Option<bool>,
}
fn repair_history_known(previous: Option<&Receipt>) -> bool {
    previous.is_none_or(|old| old.repair_history_known == Some(true))
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Envelope {
    language: String,
    schema_version: u32,
    receipt: Receipt,
    sha256: String,
}
struct ReceiptStore {
    folder: PathBuf,
    _pins: Vec<File>,
    _owner: File,
    latest: Option<Receipt>,
    latest_path: Option<PathBuf>,
}
fn digest(bytes: &[u8]) -> Result<String> {
    crate::backend::hash_reader(&mut &bytes[..], &AtomicBool::new(false), |_| {})
}
impl ReceiptStore {
    fn open(root: &Path, pair: &RecordedPair) -> Result<Self> {
        valid_path(root)?;
        let mut pins = crate::backend::sample_pin_directories(root)?;
        let key = digest(&serde_json::to_vec(pair).map_err(|error| error.to_string())?)?;
        let folder = root.join(key);
        match fs::create_dir(&folder) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(failure("Create return receipt folder", error)),
        }
        pins.extend(crate::backend::sample_pin_directories(&folder)?);
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(folder.join("owner.lock"))
            .map_err(
                |_| "Another return operation owns this recorded pair. All media is retained.",
            )?;
        identity(&owner)?;
        if owner.metadata().map_err(|error| error.to_string())?.len() != 0 {
            return Err(
                "The return ownership record is unrecognised; it has been retained.".into(),
            );
        }
        let mut candidates = Vec::new();
        for (index, entry) in fs::read_dir(&folder)
            .map_err(|error| error.to_string())?
            .enumerate()
        {
            if index >= 4096 {
                return Err(
                    "Too many return receipt entries; all records and media are retained.".into(),
                );
            }
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(number) = name
                .strip_prefix("receipt-")
                .and_then(|name| name.strip_suffix(".json"))
                && number.len() == 8
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && let Ok(generation) = number.parse::<u32>()
            {
                candidates.push((generation, entry.path()));
            }
        }
        candidates.sort_by_key(|(generation, _)| *generation);
        let (latest, latest_path) = if let Some((generation, path)) = candidates.pop() {
            let mut file = open_optional(&path, Access::Read)?
                .ok_or("The latest return receipt disappeared; all media is retained.")?;
            if file.metadata().map_err(|error| error.to_string())?.len() > RECEIPT_LIMIT {
                return Err("The return receipt is too large; all media is retained.".into());
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|error| failure("Read return receipt", error))?;
            let envelope: Envelope = serde_json::from_slice(&bytes)
                .map_err(|_| "The return receipt is unreadable; all media is retained.")?;
            if envelope.language != "en-GB"
                || envelope.schema_version != 1
                || envelope.receipt.generation != generation
                || envelope.receipt.pair != *pair
                || !digest(
                    &serde_json::to_vec(&envelope.receipt).map_err(|error| error.to_string())?,
                )?
                .eq_ignore_ascii_case(&envelope.sha256)
            {
                return Err("The return receipt identity, schema or checksum differs; all media is retained.".into());
            }
            (Some(envelope.receipt), Some(path))
        } else {
            (None, None)
        };
        Ok(Self {
            folder,
            _pins: pins,
            _owner: owner,
            latest,
            latest_path,
        })
    }
    fn save(&mut self, receipt: &mut Receipt, state: &str) -> Result<()> {
        receipt.state = state.into();
        receipt.generation = self
            .latest
            .as_ref()
            .map_or(0, |previous| previous.generation)
            .checked_add(1)
            .ok_or("The return receipt generation is exhausted.")?;
        if receipt.generation > 99_999_999 {
            return Err(
                "The return receipt generation limit was reached; all media is retained.".into(),
            );
        }
        let sha256 = digest(&serde_json::to_vec(receipt).map_err(|error| error.to_string())?)?;
        let bytes = serde_json::to_vec_pretty(&Envelope {
            language: "en-GB".into(),
            schema_version: 1,
            receipt: receipt.clone(),
            sha256,
        })
        .map_err(|error| error.to_string())?;
        if bytes.len() as u64 > RECEIPT_LIMIT {
            return Err("The return receipt exceeds its size limit; all media is retained.".into());
        }
        let mut temporary = OwnedTemporary::create(&self.folder)?;
        temporary
            .file
            .write_all(&bytes)
            .and_then(|_| temporary.file.sync_all())
            .map_err(|error| failure("Save durable return receipt", error))?;
        temporary
            .file
            .seek(SeekFrom::Start(0))
            .map_err(|error| error.to_string())?;
        let mut readback = Vec::new();
        temporary
            .file
            .read_to_end(&mut readback)
            .map_err(|error| error.to_string())?;
        if readback != bytes {
            return Err(
                "The return receipt failed read-back verification; all media is retained.".into(),
            );
        }
        let path = self
            .folder
            .join(format!("receipt-{:08}.json", receipt.generation));
        let _published = temporary.publish(&path)?;
        self.latest = Some(receipt.clone());
        self.latest_path = Some(path);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RecoveryEntry {
    pub pair: RecordedPair,
    pub options: ReturnOptions,
    pub state: String,
    pub output_removed: bool,
    pub output_removal_intent: bool,
    pub complete: bool,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct RecoveryScan {
    pub entries: Vec<RecoveryEntry>,
    pub warnings: Vec<String>,
}
fn read_recovery_receipt(
    folder: &Path,
    name: &str,
    cancelled: &AtomicBool,
) -> Result<Option<Receipt>> {
    let _folder_pins = crate::backend::sample_pin_directories(folder)?;
    let mut latest = None;
    for (count, file) in fs::read_dir(folder)
        .map_err(|error| error.to_string())?
        .enumerate()
    {
        stopped(cancelled)?;
        if count >= 4096 {
            return Err("Too many entries in one return recovery transaction.".into());
        }
        let file = file.map_err(|error| error.to_string())?;
        let text = file.file_name().to_string_lossy().into_owned();
        if let Some(number) = text
            .strip_prefix("receipt-")
            .and_then(|value| value.strip_suffix(".json"))
            && number.len() == 8
            && number.bytes().all(|value| value.is_ascii_digit())
        {
            let generation = number.parse::<u32>().map_err(|error| error.to_string())?;
            if latest.as_ref().is_none_or(|(old, _)| generation > *old) {
                latest = Some((generation, file.path()));
            }
        }
    }
    let Some((generation, path)) = latest else {
        return Ok(None);
    };
    let mut file =
        open_optional(&path, Access::Read)?.ok_or("A return recovery receipt disappeared.")?;
    if file.metadata().map_err(|error| error.to_string())?.len() > RECEIPT_LIMIT {
        return Err("A return recovery receipt is too large.".into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    let value: Envelope = serde_json::from_slice(&bytes)
        .map_err(|_| "A return recovery receipt could not be read.")?;
    let receipt = value.receipt;
    if value.language != "en-GB"
        || value.schema_version != 1
        || receipt.generation != generation
        || !digest(&serde_json::to_vec(&receipt).map_err(|error| error.to_string())?)?
            .eq_ignore_ascii_case(&value.sha256)
        || !digest(&serde_json::to_vec(&receipt.pair).map_err(|error| error.to_string())?)?
            .eq_ignore_ascii_case(name)
    {
        return Err("A return recovery receipt failed validation.".into());
    }
    preview(&receipt.pair, receipt.options)?;
    if let Some(path) = &receipt.original_backup_path {
        backup_path_valid(path, &receipt.pair)?;
    }
    Ok(Some(receipt))
}
fn read_recovery_entry(
    folder: &Path,
    name: &str,
    cancelled: &AtomicBool,
) -> Result<Option<RecoveryEntry>> {
    Ok(
        read_recovery_receipt(folder, name, cancelled)?.map(|receipt| RecoveryEntry {
            pair: receipt.pair,
            options: receipt.options,
            state: receipt.state.clone(),
            output_removed: receipt.output_removed,
            output_removal_intent: receipt.output_delete_intent,
            complete: receipt.state == "Complete",
        }),
    )
}
fn reviewed_receipt(
    root: &Path,
    pair: &RecordedPair,
    cancelled: &AtomicBool,
) -> Result<Option<Receipt>> {
    let options = REVIEWED_REPLACEMENT_OPTIONS;
    preview(pair, options)?;
    let key = digest(&serde_json::to_vec(pair).map_err(|error| error.to_string())?)?;
    let folder = root.join(&key);
    if fs::symlink_metadata(&folder)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    let Some(_pins) = crate::preferences::pin_directories(&folder, false)? else {
        return Ok(None);
    };
    Ok(
        read_recovery_receipt(&folder, &key, cancelled)?.filter(|receipt| {
            receipt.state == "Complete" && receipt.options == options && receipt.pair == *pair
        }),
    )
}
/// Replay only the exact repair approval, without touching media or creating a receipt.
pub(crate) fn reviewed_replacement_complete(root: &Path, pair: &RecordedPair) -> Result<bool> {
    Ok(reviewed_receipt(root, pair, &AtomicBool::new(false))?.is_some())
}

pub(crate) enum ApprovedOriginal {
    Backup(PathBuf),
    Removed,
}

fn open_approved_replacement(
    pair: &RecordedPair,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(ReturnProgress),
) -> Result<File> {
    if !path_equal(&pair.target_path, &pair.original_path)?
        && !fs::symlink_metadata(&pair.original_path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("The original filename is occupied after replacement. Review the saved replacement and backup.".into());
    }
    let mut target = open_optional(&pair.target_path, Access::Read)?
        .ok_or("The recorded replacement is unavailable.")?;
    verify_file(
        &mut target,
        pair.output_length,
        &pair.output_sha256,
        ReturnPhase::CheckingReturned,
        cancelled,
        progress,
    )?;
    Ok(target)
}

fn verify_approved_backup(
    backup: &mut File,
    receipt: &Receipt,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(ReturnProgress),
) -> Result<()> {
    if Some(identity(backup)?) != receipt.original_backup_identity {
        return Err("The recorded original backup has been replaced.".into());
    }
    verify_file(
        backup,
        receipt.pair.original_length,
        &receipt.pair.original_sha256,
        ReturnPhase::CheckingOriginal,
        cancelled,
        progress,
    )
}

/// Recover the health summary from the exact completed receipt and media.
/// For a row already marked replaced, check only a recorded backup removal.
pub(crate) fn verified_approved_original(
    root: &Path,
    pair: &RecordedPair,
    only_backup_removal: bool,
    cancelled: &AtomicBool,
) -> Result<Option<ApprovedOriginal>> {
    let Some(receipt) = reviewed_receipt(root, pair, cancelled)? else {
        return Ok(None);
    };
    if only_backup_removal && !receipt.original_delete_intent {
        return Ok(None);
    }
    let backup_path = receipt
        .original_backup_path
        .as_ref()
        .ok_or("The completed replacement is missing its original backup record.")?;
    let _pins = crate::backend::sample_pin_directories(
        pair.original_path
            .parent()
            .ok_or("The original has no folder.")?,
    )?;
    let backup = if receipt.original_removed {
        None
    } else {
        open_optional(backup_path, Access::Read)?
    };
    if only_backup_removal && backup.is_some() {
        return Ok(None);
    }
    let _target = open_approved_replacement(pair, cancelled, &mut |_| {})?;
    match backup {
        Some(mut file) => {
            verify_approved_backup(&mut file, &receipt, cancelled, &mut |_| {})?;
            Ok(Some(ApprovedOriginal::Backup(backup_path.clone())))
        }
        // The intent predates deletion. A crash before the final receipt
        // can leave the backup absent while the replacement remains verified.
        None if receipt.original_delete_intent => Ok(Some(ApprovedOriginal::Removed)),
        None => Err("The recorded original backup is unavailable.".into()),
    }
}

pub(crate) fn remove_approved_backup(
    root: &Path,
    pair: &RecordedPair,
    expected_backup: &Path,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(ReturnProgress),
) -> Result<()> {
    stopped(cancelled)?;
    preview(pair, REVIEWED_REPLACEMENT_OPTIONS)?;
    let mut store = ReceiptStore::open(root, pair)?;
    let mut receipt = store
        .latest
        .clone()
        .filter(|record| {
            record.state == "Complete" && record.options == REVIEWED_REPLACEMENT_OPTIONS
        })
        .ok_or("The original backup can be removed after the replacement has been verified.")?;
    let path = receipt
        .original_backup_path
        .clone()
        .ok_or("The approved replacement has no recorded original backup.")?;
    backup_path_valid(&path, pair)?;
    if !path_equal(&path, expected_backup)? {
        return Err("The original backup record changed. Reopen the recovery result.".into());
    }
    if receipt.original_removed {
        return Ok(());
    }
    let _pins = crate::backend::sample_pin_directories(
        pair.original_path
            .parent()
            .ok_or("The original has no folder.")?,
    )?;
    let _target = open_approved_replacement(pair, cancelled, &mut progress)?;
    if let Some(mut backup) = open_optional(&path, Access::ReadAndDelete)? {
        verify_approved_backup(&mut backup, &receipt, cancelled, &mut progress)?;
        stopped(cancelled)?;
        receipt.original_delete_intent = true;
        store.save(&mut receipt, "Complete")?;
        stopped(cancelled)?;
        notify(
            &mut progress,
            ReturnPhase::RemovingOriginal,
            0,
            pair.original_length,
        );
        remove_exact(&backup)?;
        drop(backup);
    } else if !receipt.original_delete_intent {
        return Err("The recorded original backup is unavailable.".into());
    }
    receipt.original_removed = true;
    store.save(&mut receipt, "Complete")
}

/// Read validated durable transactions without creating storage or changing
/// media. One damaged transaction is retained for review while valid recovery
/// entries remain accessible. Warnings are bounded for large damaged stores.
pub(crate) fn recovery_entries(root: &Path, cancelled: &AtomicBool) -> Result<RecoveryScan> {
    valid_path(root)?;
    if !root.exists() {
        return Ok(RecoveryScan::default());
    }
    let _pins = crate::backend::sample_pin_directories(root)?;
    let mut result = RecoveryScan::default();
    let mut unreadable = 0usize;
    for (index, entry) in fs::read_dir(root)
        .map_err(|error| failure("Read return recovery", error))?
        .enumerate()
    {
        stopped(cancelled)?;
        if index >= 20_000 {
            result.warnings.push(
                "Return recovery scanning reached its limit. Remaining records were retained."
                    .into(),
            );
            break;
        }
        let entry = match entry {
            Ok(value) => value,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() != 64 || !name.bytes().all(|value| value.is_ascii_hexdigit()) {
            continue;
        }
        match read_recovery_entry(&entry.path(), &name, cancelled) {
            Ok(Some(value)) => result.entries.push(value),
            Ok(None) => {}
            Err(error) => {
                stopped(cancelled)?;
                unreadable += 1;
                if result.warnings.len() < 16 {
                    result.warnings.push(format!("A return recovery record requires review: {error} Records and media were retained."));
                }
            }
        }
    }
    if unreadable > 0 {
        result.warnings.push(format!("{unreadable} return recovery records could not be loaded. Valid recorded returns remain available."));
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) fn test_rewrite_output_removal_intent(root: &Path, pair: &RecordedPair) -> Result<()> {
    let mut store = ReceiptStore::open(root, pair)?;
    let mut receipt = store
        .latest
        .clone()
        .ok_or("A generated return receipt is required")?;
    receipt.output_delete_intent = true;
    receipt.output_removed = false;
    store.save(&mut receipt, "OutputRemovalIntent")
}

fn notify(progress: &mut impl FnMut(ReturnProgress), phase: ReturnPhase, done: u64, total: u64) {
    progress(ReturnProgress {
        phase,
        bytes_done: done,
        bytes_total: total,
    });
}
fn verify_file(
    file: &mut File,
    length: u64,
    expected: &str,
    phase: ReturnPhase,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(ReturnProgress),
) -> Result<()> {
    stopped(cancelled)?;
    identity(file)?;
    if file.metadata().map_err(|error| error.to_string())?.len() != length {
        return Err("A recorded return file has changed length. All copies are retained.".into());
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let actual = crate::backend::hash_reader(&mut BulkFile::new(file), cancelled, |done| {
        notify(progress, phase, done, length)
    })?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("A recorded return file has changed content. All copies are retained.".into());
    }
    Ok(())
}
fn missing_original_allowed(previous: Option<&Receipt>) -> bool {
    previous.is_some_and(|receipt| {
        receipt.original_removed
            || receipt.options.replace_originals && receipt.original_delete_intent
    })
}
fn reclaim_temporary(
    previous: &Receipt,
    pair: &RecordedPair,
    reference: &mut File,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(ReturnProgress),
) -> Result<()> {
    let Some(path) = &previous.temporary_path else {
        return Ok(());
    };
    valid_path(path)?;
    if !path_equal(
        path.parent()
            .ok_or("The saved return temporary has no parent folder.")?,
        pair.target_path.parent().unwrap(),
    )? || !path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        name.starts_with(".return-") && name.ends_with(".partial")
    }) || [&pair.original_path, &pair.output_path, &pair.target_path]
        .iter()
        .any(|media| path_equal(path, media).unwrap_or(true))
    {
        return Err("The saved return temporary has an unexpected location. All media and temporary files are retained.".into());
    }
    let Some(mut temporary) = open_optional(path, Access::ReadAndDelete)? else {
        return Ok(());
    };
    let expected = previous
        .temporary_identity
        .ok_or("The saved return temporary has no ownership identity; it requires review.")?;
    if identity(&temporary)? != expected
        || (expected.created_low == 0 && expected.created_high == 0)
    {
        return Err("The saved return temporary was replaced or lacks a creation identity. It has been retained for review.".into());
    }
    let length = temporary
        .metadata()
        .map_err(|error| error.to_string())?
        .len();
    if length > pair.output_length {
        return Err(
            "The saved return temporary exceeds its recorded output length; it has been retained."
                .into(),
        );
    }
    reference
        .seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let expected_prefix = crate::backend::hash_reader(
        &mut BulkFile::new(reference).take(length),
        cancelled,
        |_| {},
    )?;
    let actual =
        crate::backend::hash_reader(&mut BulkFile::new(&mut temporary), cancelled, |done| {
            notify(progress, ReturnPhase::CheckingReturned, done, length)
        })?;
    if !actual.eq_ignore_ascii_case(&expected_prefix) {
        return Err("The saved return temporary no longer matches the verified output prefix; it has been retained.".into());
    }
    stopped(cancelled)?;
    remove_exact(&temporary)?;
    Ok(())
}

fn backup_path_valid(path: &Path, pair: &RecordedPair) -> Result<()> {
    valid_path(path)?;
    let original_parent = pair
        .original_path
        .parent()
        .ok_or("The recorded original has no parent folder.")?;
    if !path_equal(
        path.parent()
            .ok_or("The saved original backup has no parent.")?,
        original_parent,
    )? || !path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        name.starts_with(".return-original-") && name.ends_with(".backup")
    }) || [&pair.original_path, &pair.output_path, &pair.target_path]
        .iter()
        .any(|media| path_equal(path, media).unwrap_or(true))
    {
        return Err(
            "The saved original backup has an unexpected location. All copies are retained.".into(),
        );
    }
    Ok(())
}
fn new_backup_path(parent: &Path) -> Result<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    Ok(parent.join(format!(
        ".return-original-{}-{stamp}-{}.backup",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )))
}
fn hash_protected(
    file: &mut File,
    cancelled: &AtomicBool,
    progress: &mut impl FnMut(ReturnProgress),
) -> Result<(u64, String)> {
    identity(file)?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let hash = crate::backend::hash_reader(&mut BulkFile::new(file), cancelled, |done| {
        notify(progress, ReturnPhase::CheckingOriginal, done, length)
    })?;
    Ok((length, hash))
}
/// Same-container replacement never overwrites a pathname. It first verifies a
/// complete return copy, then moves the protected original to a uniquely named,
/// durable-recorded backup. The backup survives until publication is verified.
type MediaCheck = fn(&File, &File, &AtomicBool) -> Result<()>;

fn execute_with_backup(
    pair: &RecordedPair,
    evidence_root: &Path,
    options: ReturnOptions,
    retain_backup: bool,
    check: Option<MediaCheck>,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(ReturnProgress),
) -> Result<ReturnReport> {
    if !options.replace_originals {
        return Err("This return uses the same container. Enable Replace After Verification to return it to the original location.".into());
    }
    let mut store = ReceiptStore::open(evidence_root, pair)?;
    let parent = pair
        .original_path
        .parent()
        .ok_or("The original has no parent folder.")?;
    let mut _pins = crate::backend::sample_pin_directories(parent)?;
    let output_parent = pair
        .output_path
        .parent()
        .ok_or("The output has no parent folder.")?;
    if output_parent.exists() {
        _pins.extend(crate::backend::sample_pin_directories(output_parent)?);
    }
    let previous = store.latest.clone();
    let known = repair_history_known(previous.as_ref());
    let retention_required = retain_backup;
    let retain_backup = retention_required || !known;
    let mut current = open_optional(&pair.original_path, Access::ReadAndDelete)?;
    let mut output = open_optional(&pair.output_path, Access::for_removal(options.move_outputs))?;
    if let Some(file) = output.as_mut() {
        verify_file(
            file,
            pair.output_length,
            &pair.output_sha256,
            ReturnPhase::CheckingOutput,
            cancelled,
            &mut progress,
        )?;
    }
    let mut backup = None;
    if let Some(path) = previous
        .as_ref()
        .and_then(|value| value.original_backup_path.as_ref())
    {
        backup_path_valid(path, pair)?;
        backup = open_optional(path, Access::ReadAndDelete)?;
        if let Some(file) = backup.as_mut() {
            if previous
                .as_ref()
                .and_then(|value| value.original_backup_identity)
                != Some(identity(file)?)
            {
                return Err(
                    "The saved original backup identity changed. All copies are retained.".into(),
                );
            }
            verify_file(
                file,
                pair.original_length,
                &pair.original_sha256,
                ReturnPhase::CheckingOriginal,
                cancelled,
                &mut progress,
            )?;
        }
    }
    let same_container = path_equal(&pair.original_path, &pair.target_path)?;
    let mut returned = if same_container {
        None
    } else {
        open_optional(&pair.target_path, Access::Read)?
    };
    if let Some(file) = returned.as_mut() {
        if backup.is_none() {
            return Err(
                "The replacement destination is occupied. Both files were retained.".into(),
            );
        }
        verify_file(
            file,
            pair.output_length,
            &pair.output_sha256,
            ReturnPhase::CheckingReturned,
            cancelled,
            &mut progress,
        )?;
    }
    let mut original = None;
    if let Some(mut file) = current.take() {
        let (length, hash) = hash_protected(&mut file, cancelled, &mut progress)?;
        if same_container
            && length == pair.output_length
            && hash.eq_ignore_ascii_case(&pair.output_sha256)
            && previous
                .as_ref()
                .is_some_and(|value| value.original_backup_path.is_some())
        {
            returned = Some(file);
        } else if length == pair.original_length
            && hash.eq_ignore_ascii_case(&pair.original_sha256)
            && backup.is_none()
        {
            original = Some(file);
        } else {
            return Err("The current original location differs from the recorded original or verified return. All copies and backups are retained.".into());
        }
    } else if backup.is_none() {
        return Err(
            "The original and its recorded backup are unavailable. Existing copies are retained."
                .into(),
        );
    }
    if original.is_some() && backup.is_some() {
        return Err("Both original and backup locations are occupied; review is required.".into());
    }
    if returned.is_none() && output.is_none() {
        return Err(
            "No verified completed output is available. The original or its backup is retained."
                .into(),
        );
    }
    if let (Some(check), Some(source), Some(copy)) = (
        check,
        original.as_ref().or(backup.as_ref()),
        output.as_ref().or(returned.as_ref()),
    ) {
        check(source, copy, cancelled)?;
    }
    let output_id = output.as_ref().map(identity).transpose()?;
    for protected in [original.as_ref(), backup.as_ref(), returned.as_ref()]
        .into_iter()
        .flatten()
    {
        if output_id == Some(identity(protected)?) {
            return Err(
                "A completed-output path aliases protected source media. No file was removed."
                    .into(),
            );
        }
    }
    if let Some(value) = &previous {
        reclaim_temporary(
            value,
            pair,
            output
                .as_mut()
                .or(returned.as_mut())
                .ok_or("No verified recovery reference is available.")?,
            cancelled,
            &mut progress,
        )?;
    }
    let already_present = returned.is_some();
    let original_removed = already_present && backup.is_none();
    if original_removed
        && (retention_required
            || !previous
                .as_ref()
                .is_some_and(|v| v.original_delete_intent || v.original_removed))
    {
        return Err("The recorded original backup is missing without confirmed removal. Review the original location before retrying. The separate copy is retained.".into());
    }
    let mut receipt = Receipt {
        generation: 0,
        repair_history_known: Some(known),
        pair: pair.clone(),
        options,
        state: String::new(),
        original_delete_intent: original_removed,
        original_removed,
        output_delete_intent: output.is_none(),
        output_removed: output.is_none(),
        warnings: Vec::new(),
        temporary_path: None,
        temporary_identity: None,
        original_backup_path: previous
            .as_ref()
            .and_then(|value| value.original_backup_path.clone()),
        original_backup_identity: previous
            .as_ref()
            .and_then(|value| value.original_backup_identity),
    };
    store.save(&mut receipt, "Prepared")?;
    let mut bytes_copied = 0u64;
    if returned.is_none() {
        let source = output
            .as_mut()
            .ok_or("The completed output is unavailable.")?;
        source
            .seek(SeekFrom::Start(0))
            .map_err(|error| error.to_string())?;
        let mut temporary = OwnedTemporary::create(parent)?;
        receipt.temporary_path = Some(temporary.path.clone());
        receipt.temporary_identity = Some(identity(&temporary.file)?);
        store.save(&mut receipt, "Copying")?;
        let mut input = BulkFile::new(source);
        let mut writer = BulkFile::new(&mut temporary.file);
        let mut buffer = vec![0u8; 1024 * 1024];
        notify(&mut progress, ReturnPhase::Copying, 0, pair.output_length);
        loop {
            stopped(cancelled)?;
            let count = match input.read(&mut buffer) {
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.to_string()),
            };
            if count == 0 {
                break;
            }
            writer
                .write_all(&buffer[..count])
                .map_err(|error| failure("Write verified return copy", error))?;
            bytes_copied = bytes_copied
                .checked_add(count as u64)
                .ok_or("Return byte count overflow")?;
            if bytes_copied > pair.output_length {
                return Err(
                    "The protected output length changed. Original media is retained.".into(),
                );
            }
            notify(
                &mut progress,
                ReturnPhase::Copying,
                bytes_copied,
                pair.output_length,
            );
        }
        writer.sync_all().map_err(|error| error.to_string())?;
        drop(writer);
        drop(input);
        verify_file(
            &mut temporary.file,
            pair.output_length,
            &pair.output_sha256,
            ReturnPhase::CheckingReturned,
            cancelled,
            &mut progress,
        )?;
        stopped(cancelled)?;
        if let Some(file) = original.take() {
            let path = if let Some(path) = &receipt.original_backup_path {
                backup_path_valid(path, pair)?;
                path.clone()
            } else {
                new_backup_path(parent)?
            };
            receipt.original_backup_path = Some(path.clone());
            receipt.original_backup_identity = Some(identity(&file)?);
            store.save(&mut receipt, "OriginalBackupIntent")?;
            stopped(cancelled)?;
            // The original bytes are unchanged. Its read/delete handle must
            // not acquire write access merely to flush a metadata rename.
            // Durable intent precedes rename; recovery checks both locations
            // and safely repeats it if a power loss leaves the original name.
            rename_exact(&file, &path)?;
            backup = Some(file);
            store.save(&mut receipt, "OriginalBackedUp")?;
        }
        // No overwrite flag is ever used. An unrelated arrival leaves the
        // protected original backup and the separate completed output intact.
        returned = Some(temporary.publish(&pair.target_path)?);
    }
    receipt.temporary_path = None;
    receipt.temporary_identity = None;
    verify_file(
        returned
            .as_mut()
            .ok_or("The returned copy is unavailable.")?,
        pair.output_length,
        &pair.output_sha256,
        ReturnPhase::CheckingReturned,
        cancelled,
        &mut progress,
    )?;
    let cleanup = (|| -> Result<()> {
        store.save(&mut receipt, "Published")?;
        if let Some(file) = backup.as_ref().filter(|_| !retain_backup) {
            notify(
                &mut progress,
                ReturnPhase::RemovingOriginal,
                0,
                pair.original_length,
            );
            stopped(cancelled)?;
            receipt.original_delete_intent = true;
            store.save(&mut receipt, "OriginalRemovalIntent")?;
            stopped(cancelled)?;
            remove_exact(file)?;
            drop(backup.take());
            receipt.original_removed = true;
            store.save(&mut receipt, "OriginalRemoved")?;
        }
        if options.move_outputs
            && let Some(file) = output.as_ref()
        {
            notify(
                &mut progress,
                ReturnPhase::RemovingOutput,
                0,
                pair.output_length,
            );
            stopped(cancelled)?;
            receipt.output_delete_intent = true;
            store.save(&mut receipt, "OutputRemovalIntent")?;
            stopped(cancelled)?;
            remove_exact(file)?;
            drop(output.take());
            receipt.output_removed = true;
            store.save(&mut receipt, "OutputRemoved")?;
        }
        store.save(&mut receipt, "Complete")?;
        Ok(())
    })();
    if let Err(error) = cleanup {
        receipt.warnings.push(format!(
            "The returned output is verified. Further cleanup requires review: {error}"
        ));
        if let Err(error) = store.save(&mut receipt, "ReviewRequired") {
            receipt.warnings.push(format!(
                "Earlier durable recovery records remain available: {error}"
            ));
        }
    }
    notify(
        &mut progress,
        ReturnPhase::Complete,
        pair.output_length,
        pair.output_length,
    );
    Ok(ReturnReport {
        original_path: pair.original_path.clone(),
        output_path: pair.output_path.clone(),
        target_path: pair.target_path.clone(),
        receipt_path: store
            .latest_path
            .clone()
            .ok_or("The return receipt is unavailable.")?,
        already_present,
        original_removed: receipt.original_removed,
        output_removed: receipt.output_removed,
        bytes_copied,
        warnings: receipt.warnings,
        original_backup: if retain_backup && backup.is_some() {
            receipt.original_backup_path
        } else {
            None
        },
    })
}

/// Repair approval uses separate receipts and keeps both the original backup
/// and the local validated copy available after publication.
pub(crate) fn approve_recovery(
    pair: &RecordedPair,
    evidence_root: &Path,
    cancelled: &AtomicBool,
    progress: impl FnMut(ReturnProgress),
) -> Result<ReturnReport> {
    let options = REVIEWED_REPLACEMENT_OPTIONS;
    preview(pair, options)?;
    stopped(cancelled)?;
    execute_with_backup(
        pair,
        evidence_root,
        options,
        true,
        None,
        cancelled,
        progress,
    )
}

/// Execute only a trusted recorded pair. The caller supplies an existing ordinary
/// evidence directory and owns queue-wide destination collision checks. Every
/// present source is independently length/hash verified under a write-denying
/// handle. Removal booleans describe the verified end state, including retries.
pub(crate) fn execute(
    pair: &RecordedPair,
    evidence_root: &Path,
    options: ReturnOptions,
    cancelled: &AtomicBool,
    progress: impl FnMut(ReturnProgress),
) -> Result<ReturnReport> {
    execute_with_check(pair, evidence_root, options, None, cancelled, progress)
}
pub(crate) fn execute_with_check(
    pair: &RecordedPair,
    evidence_root: &Path,
    options: ReturnOptions,
    check: Option<MediaCheck>,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(ReturnProgress),
) -> Result<ReturnReport> {
    preview(pair, options)?;
    stopped(cancelled)?;
    let retain_backup = pair.audio_repair_stream.is_some() && options.replace_originals;
    if retain_backup || path_equal(&pair.original_path, &pair.target_path)? {
        return execute_with_backup(
            pair,
            evidence_root,
            options,
            retain_backup,
            check,
            cancelled,
            progress,
        );
    }
    let mut store = ReceiptStore::open(evidence_root, pair)?;
    let original_parent = pair
        .original_path
        .parent()
        .ok_or("The recorded original has no parent folder.")?;
    let mut _media_pins = crate::backend::sample_pin_directories(original_parent)?;
    let output_parent = pair
        .output_path
        .parent()
        .ok_or("The recorded output has no parent folder.")?;
    if output_parent.exists() {
        _media_pins.extend(crate::backend::sample_pin_directories(output_parent)?);
    }
    let same_output_target = path_equal(&pair.output_path, &pair.target_path)?;
    let mut original = open_optional(
        &pair.original_path,
        Access::for_removal(options.replace_originals),
    )?;
    let mut returned = open_optional(&pair.target_path, Access::Read)?;
    let mut output = if same_output_target {
        None
    } else {
        open_optional(&pair.output_path, Access::for_removal(options.move_outputs))?
    };

    if let Some(file) = original.as_mut() {
        verify_file(
            file,
            pair.original_length,
            &pair.original_sha256,
            ReturnPhase::CheckingOriginal,
            cancelled,
            &mut progress,
        )?;
    } else if returned.is_none() || !missing_original_allowed(store.latest.as_ref()) {
        return Err("The matched original is unavailable without a recorded removal intent. Return was refused; existing copies are retained.".into());
    }
    if let Some(file) = output.as_mut() {
        verify_file(
            file,
            pair.output_length,
            &pair.output_sha256,
            ReturnPhase::CheckingOutput,
            cancelled,
            &mut progress,
        )?;
    }
    if let Some(file) = returned.as_mut() {
        verify_file(
            file,
            pair.output_length,
            &pair.output_sha256,
            ReturnPhase::CheckingReturned,
            cancelled,
            &mut progress,
        )?;
    } else if output.is_none() {
        return Err("The completed output and verified return target are unavailable. The original is retained.".into());
    }
    if let (Some(check), Some(source), Some(copy)) = (
        check,
        original.as_ref(),
        output.as_ref().or(returned.as_ref()),
    ) {
        check(source, copy, cancelled)?;
    }
    // IDs supplement path checks, including hard-link and mapped-drive aliases.
    let original_id = original.as_ref().map(identity).transpose()?;
    let output_id = output.as_ref().map(identity).transpose()?;
    let returned_id = returned.as_ref().map(identity).transpose()?;
    if original_id.is_some() && (original_id == output_id || original_id == returned_id) {
        return Err("A return path aliases the matched original. All copies are retained.".into());
    }
    if options.move_outputs && output_id.is_some() && output_id == returned_id {
        return Err("The output location aliases the return target. Select copy or review the locations; no file was removed.".into());
    }
    if let Some(previous) = store.latest.as_ref() {
        let reference = output
            .as_mut()
            .or(returned.as_mut())
            .ok_or("No protected output is available for return recovery.")?;
        reclaim_temporary(previous, pair, reference, cancelled, &mut progress)?;
    }
    let already_present = returned.is_some();
    let known = repair_history_known(store.latest.as_ref());
    let original_removed = original.is_none();
    let output_removed = !same_output_target && output.is_none() && already_present;
    let mut receipt = Receipt {
        generation: 0,
        repair_history_known: Some(known),
        pair: pair.clone(),
        options,
        state: String::new(),
        original_delete_intent: original_removed,
        original_removed,
        output_delete_intent: output_removed,
        output_removed,
        warnings: Vec::new(),
        temporary_path: None,
        temporary_identity: None,
        original_backup_path: None,
        original_backup_identity: None,
    };
    store.save(&mut receipt, "Prepared")?;
    let mut bytes_copied = 0u64;
    if returned.is_none() {
        let source = output
            .as_mut()
            .ok_or("The completed output disappeared before return.")?;
        source
            .seek(SeekFrom::Start(0))
            .map_err(|error| error.to_string())?;
        let mut temporary = OwnedTemporary::create(original_parent)?;
        receipt.temporary_path = Some(temporary.path.clone());
        receipt.temporary_identity = Some(identity(&temporary.file)?);
        store.save(&mut receipt, "Copying")?;
        let mut input = BulkFile::new(source);
        let mut writer = BulkFile::new(&mut temporary.file);
        let mut bytes = vec![0u8; 1024 * 1024];
        notify(&mut progress, ReturnPhase::Copying, 0, pair.output_length);
        loop {
            stopped(cancelled)?;
            let count = match input.read(&mut bytes) {
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(failure("Read protected completed output", error)),
            };
            if count == 0 {
                break;
            }
            writer
                .write_all(&bytes[..count])
                .map_err(|error| failure("Copy completed output to the source location", error))?;
            bytes_copied = bytes_copied
                .checked_add(count as u64)
                .ok_or("The returned byte count exceeds the supported range.")?;
            if bytes_copied > pair.output_length {
                return Err("The protected output length changed during return. Originals and completed copies are retained.".into());
            }
            notify(
                &mut progress,
                ReturnPhase::Copying,
                bytes_copied,
                pair.output_length,
            );
        }
        if bytes_copied != pair.output_length {
            return Err("The completed output ended before its recorded length. All source copies are retained.".into());
        }
        writer
            .sync_all()
            .map_err(|error| failure("Flush returned copy", error))?;
        drop(writer);
        drop(input);
        verify_file(
            &mut temporary.file,
            pair.output_length,
            &pair.output_sha256,
            ReturnPhase::CheckingReturned,
            cancelled,
            &mut progress,
        )?;
        stopped(cancelled)?;
        // Publication renames the exact verified object, refuses an occupied
        // destination, and retains its write/delete-denying handle throughout
        // original/output removal. No unprotected reopen gap is introduced.
        returned = Some(temporary.publish(&pair.target_path)?);
    }
    receipt.temporary_path = None;
    receipt.temporary_identity = None;
    let target_pin = returned
        .as_ref()
        .ok_or("The verified return target is not protected.")?;
    identity(target_pin)?;
    let cleanup = (|| -> Result<()> {
        store.save(&mut receipt, "Published")?;
        if options.replace_originals
            && known
            && let Some(file) = original.as_ref()
        {
            notify(
                &mut progress,
                ReturnPhase::RemovingOriginal,
                0,
                pair.original_length,
            );
            stopped(cancelled)?;
            receipt.original_delete_intent = true;
            store.save(&mut receipt, "OriginalRemovalIntent")?;
            stopped(cancelled)?;
            remove_exact(file)?;
            drop(original.take());
            receipt.original_removed = true;
            store.save(&mut receipt, "OriginalRemoved")?;
        }
        if options.move_outputs
            && !same_output_target
            && let Some(file) = output.as_ref()
        {
            notify(
                &mut progress,
                ReturnPhase::RemovingOutput,
                0,
                pair.output_length,
            );
            stopped(cancelled)?;
            receipt.output_delete_intent = true;
            store.save(&mut receipt, "OutputRemovalIntent")?;
            stopped(cancelled)?;
            remove_exact(file)?;
            drop(output.take());
            receipt.output_removed = true;
            store.save(&mut receipt, "OutputRemoved")?;
        }
        store.save(&mut receipt, "Complete")?;
        Ok(())
    })();
    if let Err(error) = cleanup {
        receipt.warnings.push(format!(
            "The returned output is verified. Further cleanup stopped and requires review: {error}"
        ));
        if let Err(error) = store.save(&mut receipt, "ReviewRequired") {
            receipt.warnings.push(format!("The latest return state could not be saved. Earlier durable return records remain available: {error}"));
        }
    }
    notify(
        &mut progress,
        ReturnPhase::Complete,
        pair.output_length,
        pair.output_length,
    );
    let receipt_path = store
        .latest_path
        .clone()
        .ok_or("The completed return receipt is unavailable.")?;
    Ok(ReturnReport {
        original_path: pair.original_path.clone(),
        output_path: pair.output_path.clone(),
        target_path: pair.target_path.clone(),
        receipt_path,
        already_present,
        original_removed: receipt.original_removed,
        output_removed: receipt.output_removed,
        bytes_copied,
        warnings: receipt.warnings,
        original_backup: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinct_returns_require_the_exact_generated_leaf_beside_the_original() {
        let mut pair = Fixture::new().pair.clone();
        pair.output_path.set_file_name("original (mp4).mkv");
        pair.target_path.set_file_name("original (mp4).mkv");
        assert!(preview(&pair, ReturnOptions::default()).is_ok());
        pair.target_path.set_file_name("original (wmv).mkv");
        assert!(preview(&pair, ReturnOptions::default()).is_err());
        pair.target_path = pair.output_path.clone();
        assert!(preview(&pair, ReturnOptions::default()).is_err());
    }

    struct Fixture {
        root: PathBuf,
        base: PathBuf,
        pair: RecordedPair,
        evidence: PathBuf,
        original: Vec<u8>,
        output: Vec<u8>,
    }
    impl Fixture {
        fn new() -> Self {
            let base = std::env::var_os("VIDEO_COMPRESSION_RETURN_TEST_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = base.join(format!(
                "verified-return-test-{}-{stamp}-{}",
                std::process::id(),
                TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            for folder in ["library", "outputs", "evidence"] {
                fs::create_dir(root.join(folder)).unwrap();
            }
            let original = b"generated original content".to_vec();
            let output = b"generated completed output".to_vec();
            let original_path = root.join("library/original.mp4");
            let output_path = root.join("outputs/original.mkv");
            fs::write(&original_path, &original).unwrap();
            fs::write(&output_path, &output).unwrap();
            let pair = RecordedPair {
                audio_repair_stream: None,
                original_path: original_path.clone(),
                original_length: original.len() as u64,
                original_sha256: digest(&original).unwrap(),
                output_path,
                output_length: output.len() as u64,
                output_sha256: digest(&output).unwrap(),
                target_path: original_path.with_extension("mkv"),
            };
            let evidence = root.join("evidence");
            Self {
                root,
                base,
                pair,
                evidence,
                original,
                output,
            }
        }
        fn run(&self, options: ReturnOptions) -> Result<ReturnReport> {
            execute(
                &self.pair,
                &self.evidence,
                options,
                &AtomicBool::new(false),
                |_| {},
            )
        }
        fn unchanged(&self) {
            assert_eq!(fs::read(&self.pair.original_path).unwrap(), self.original);
            assert_eq!(fs::read(&self.pair.output_path).unwrap(), self.output);
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            // Generated roots only. Refuse cleanup after a reparse/ownership change.
            if let (Ok(root), Ok(base), Ok(metadata)) = (
                self.root.canonicalize(),
                self.base.canonicalize(),
                fs::symlink_metadata(&self.root),
            ) && root.parent() == Some(base.as_path())
                && metadata.file_attributes() & REPARSE == 0
                && root
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("verified-return-test-"))
            {
                let _ = fs::remove_dir_all(root);
            }
        }
    }
    #[test]
    fn reviewed_recovery_keeps_original_backup_and_is_repeatable_for_both_container_paths() {
        for fixture in [Fixture::new(), same_container_fixture()] {
            let approve = || {
                approve_recovery(
                    &fixture.pair,
                    &fixture.evidence,
                    &AtomicBool::new(false),
                    |_| {},
                )
            };
            let result = approve().unwrap();
            let backup = result.original_backup.unwrap();
            assert_eq!(fs::read(&backup).unwrap(), fixture.original);
            assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
            assert_eq!(fs::read(&fixture.pair.output_path).unwrap(), fixture.output);
            assert_eq!(approve().unwrap().original_backup, Some(backup.clone()));
            assert!(matches!(
                verified_approved_original(&fixture.evidence, &fixture.pair, false, &AtomicBool::new(false))
                    .unwrap(),
                Some(ApprovedOriginal::Backup(path)) if path == backup
            ));
            assert_eq!(fs::read(&backup).unwrap(), fixture.original);
            fs::write(&backup, b"unrelated replacement for the original backup").unwrap();
            assert!(
                verified_approved_original(
                    &fixture.evidence,
                    &fixture.pair,
                    false,
                    &AtomicBool::new(false)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn approved_backup_removal_verifies_both_files_and_can_be_retried() {
        for fixture in [Fixture::new(), same_container_fixture()] {
            let cancelled = AtomicBool::new(false);
            let backup = approve_recovery(&fixture.pair, &fixture.evidence, &cancelled, |_| {})
                .unwrap()
                .original_backup
                .unwrap();
            let remove = || {
                remove_approved_backup(
                    &fixture.evidence,
                    &fixture.pair,
                    &backup,
                    &cancelled,
                    |_| {},
                )
            };
            fs::write(&fixture.pair.target_path, b"changed replacement").unwrap();
            assert!(remove().is_err());
            assert_eq!(fs::read(&backup).unwrap(), fixture.original);
            fs::write(&fixture.pair.target_path, &fixture.output).unwrap();
            fs::write(&backup, b"changed original backup").unwrap();
            assert!(remove().is_err());
            assert_eq!(fs::read(&backup).unwrap(), b"changed original backup");
            fs::write(&backup, &fixture.original).unwrap();
            remove().unwrap();
            remove().unwrap();
            assert!(!backup.exists());
            assert!(reviewed_replacement_complete(&fixture.evidence, &fixture.pair).unwrap());
            assert!(matches!(
                verified_approved_original(&fixture.evidence, &fixture.pair, true, &cancelled)
                    .unwrap(),
                Some(ApprovedOriginal::Removed)
            ));
            assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
            assert_eq!(fs::read(&fixture.pair.output_path).unwrap(), fixture.output);
        }
    }

    #[test]
    fn interrupted_approved_backup_removal_keeps_the_complete_receipt() {
        let fixture = Fixture::new();
        let cancelled = AtomicBool::new(false);
        let backup = approve_recovery(&fixture.pair, &fixture.evidence, &cancelled, |_| {})
            .unwrap()
            .original_backup
            .unwrap();
        let mut store = ReceiptStore::open(&fixture.evidence, &fixture.pair).unwrap();
        let mut intent = store.latest.clone().unwrap();
        intent.original_delete_intent = true;
        store.save(&mut intent, "Complete").unwrap();
        drop(store);
        assert!(
            verified_approved_original(&fixture.evidence, &fixture.pair, true, &cancelled)
                .unwrap()
                .is_none()
        );
        fs::remove_file(&backup).unwrap();
        assert!(matches!(
            verified_approved_original(&fixture.evidence, &fixture.pair, true, &cancelled).unwrap(),
            Some(ApprovedOriginal::Removed)
        ));
        remove_approved_backup(
            &fixture.evidence,
            &fixture.pair,
            &backup,
            &cancelled,
            |_| {},
        )
        .unwrap();
        assert!(
            ReceiptStore::open(&fixture.evidence, &fixture.pair)
                .unwrap()
                .latest
                .unwrap()
                .original_removed
        );
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
    }

    #[test]
    fn reviewed_recovery_refuses_a_changed_copy_or_occupied_destination() {
        let fixture = Fixture::new();
        fs::write(&fixture.pair.target_path, b"unrelated existing video").unwrap();
        assert!(
            approve_recovery(
                &fixture.pair,
                &fixture.evidence,
                &AtomicBool::new(false),
                |_| {}
            )
            .is_err()
        );
        assert_eq!(
            fs::read(&fixture.pair.target_path).unwrap(),
            b"unrelated existing video"
        );
        fixture.unchanged();
        fs::remove_file(&fixture.pair.target_path).unwrap();
        let mut changed = fixture.output.clone();
        changed[0] ^= 1;
        fs::write(&fixture.pair.output_path, changed).unwrap();
        assert!(
            approve_recovery(
                &fixture.pair,
                &fixture.evidence,
                &AtomicBool::new(false),
                |_| {}
            )
            .is_err()
        );
        assert_eq!(
            fs::read(&fixture.pair.original_path).unwrap(),
            fixture.original
        );
        assert!(!fixture.pair.target_path.exists());
    }

    #[test]
    fn preview_does_not_claim_content_verification_and_blocks_same_container_or_other_destination()
    {
        let fixture = Fixture::new();
        let mut pair = fixture.pair.clone();
        fs::write(&pair.output_path, b"tampered").unwrap();
        assert!(preview(&pair, ReturnOptions::default()).is_ok());
        pair.target_path = pair.original_path.clone();
        assert!(preview(&pair, ReturnOptions::default()).is_err());
        pair.target_path = fixture.root.join("other.mkv");
        assert!(preview(&pair, ReturnOptions::default()).is_err());
    }
    #[test]
    fn original_and_completed_output_same_length_tampering_are_refused() {
        for original in [true, false] {
            let fixture = Fixture::new();
            let path = if original {
                &fixture.pair.original_path
            } else {
                &fixture.pair.output_path
            };
            let mut bytes = fs::read(path).unwrap();
            bytes[0] ^= 1;
            fs::write(path, &bytes).unwrap();
            assert!(fixture.run(ReturnOptions::default()).is_err());
            assert!(!fixture.pair.target_path.exists());
            assert!(fixture.pair.original_path.exists() && fixture.pair.output_path.exists());
        }
    }
    #[test]
    fn unrelated_identical_length_target_is_never_overwritten() {
        let fixture = Fixture::new();
        let mut collision = fixture.output.clone();
        collision[0] ^= 1;
        fs::write(&fixture.pair.target_path, &collision).unwrap();
        assert!(
            fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true
                })
                .is_err()
        );
        fixture.unchanged();
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), collision);
    }
    #[test]
    fn a_destination_appearing_during_copy_is_retained_and_only_the_owned_temporary_is_removed() {
        let fixture = Fixture::new();
        let mut created = false;
        let result = execute(
            &fixture.pair,
            &fixture.evidence,
            ReturnOptions::default(),
            &AtomicBool::new(false),
            |progress| {
                if progress.phase == ReturnPhase::Copying && progress.bytes_done > 0 && !created {
                    fs::write(&fixture.pair.target_path, b"unrelated arrival").unwrap();
                    created = true;
                }
            },
        );
        assert!(result.is_err());
        fixture.unchanged();
        assert_eq!(
            fs::read(&fixture.pair.target_path).unwrap(),
            b"unrelated arrival"
        );
        assert!(
            !fs::read_dir(fixture.pair.target_path.parent().unwrap())
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".return-"))
        );
    }
    #[test]
    fn cancellation_during_copy_preserves_original_output_and_unrelated_temporary_then_allows_retry()
     {
        let fixture = Fixture::new();
        let unrelated = fixture
            .pair
            .target_path
            .parent()
            .unwrap()
            .join(".return-unrelated.partial");
        fs::write(&unrelated, b"retained").unwrap();
        let cancelled = AtomicBool::new(false);
        let result = execute(
            &fixture.pair,
            &fixture.evidence,
            ReturnOptions::default(),
            &cancelled,
            |progress| {
                if progress.phase == ReturnPhase::Copying && progress.bytes_done > 0 {
                    cancelled.store(true, Ordering::Release);
                }
            },
        );
        assert!(result.is_err());
        fixture.unchanged();
        assert!(!fixture.pair.target_path.exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"retained");
        let report = fixture.run(ReturnOptions::default()).unwrap();
        assert!(report.warnings.is_empty());
        assert!(!report.original_removed && report.output_removed);
    }
    #[test]
    fn identical_target_retry_accepts_a_previously_moved_copy_and_can_remove_only_the_matched_original()
     {
        let fixture = Fixture::new();
        let initial = fixture.run(ReturnOptions::default()).unwrap();
        assert!(!initial.already_present && !initial.original_removed && initial.output_removed);
        assert!(initial.warnings.is_empty());
        assert_eq!(
            fs::read(&fixture.pair.original_path).unwrap(),
            fixture.original
        );
        assert!(!fixture.pair.output_path.exists());
        let next = fixture
            .run(ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            })
            .unwrap();
        assert!(
            next.already_present
                && next.original_removed
                && next.output_removed
                && next.warnings.is_empty()
        );
        assert!(!fixture.pair.original_path.exists());
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
        for _ in 0..2 {
            let repeat = fixture.run(ReturnOptions::default()).unwrap();
            assert!(
                repeat.already_present
                    && repeat.original_removed
                    && repeat.output_removed
                    && repeat.warnings.is_empty()
            );
        }
    }
    #[test]
    fn removal_order_keeps_the_returned_target_protected_before_original_and_output_removal() {
        let fixture = Fixture::new();
        let mut phases = Vec::new();
        let report = execute(
            &fixture.pair,
            &fixture.evidence,
            ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            },
            &AtomicBool::new(false),
            |progress| {
                if matches!(
                    progress.phase,
                    ReturnPhase::RemovingOriginal | ReturnPhase::RemovingOutput
                ) {
                    phases.push(progress.phase);
                    assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
                    assert!(fs::write(&fixture.pair.target_path, b"unrelated write").is_err());
                    assert!(fixture.pair.output_path.exists());
                    assert_eq!(
                        fixture.pair.original_path.exists(),
                        progress.phase == ReturnPhase::RemovingOriginal
                    );
                }
            },
        )
        .unwrap();
        assert_eq!(
            phases,
            [ReturnPhase::RemovingOriginal, ReturnPhase::RemovingOutput]
        );
        assert!(report.original_removed && report.output_removed && report.warnings.is_empty());
    }
    #[test]
    fn copy_option_keeps_both_input_files_and_produces_a_checksummed_separate_receipt() {
        let fixture = Fixture::new();
        let report = fixture
            .run(ReturnOptions {
                replace_originals: false,
                move_outputs: false,
            })
            .unwrap();
        fixture.unchanged();
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
        assert!(!report.original_removed && !report.output_removed && report.warnings.is_empty());
        let envelope: Envelope =
            serde_json::from_slice(&fs::read(report.receipt_path).unwrap()).unwrap();
        assert_eq!(envelope.language, "en-GB");
        assert_eq!(envelope.receipt.state, "Complete");
        assert_eq!(
            digest(&serde_json::to_vec(&envelope.receipt).unwrap()).unwrap(),
            envelope.sha256
        );
    }
    #[test]
    fn original_removal_refusal_returns_a_warning_and_preserves_the_completed_copy() {
        let fixture = Fixture::new();
        let permissions = fs::metadata(&fixture.pair.original_path)
            .unwrap()
            .permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&fixture.pair.original_path, readonly).unwrap();
        let result = fixture.run(ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        });
        fs::set_permissions(&fixture.pair.original_path, permissions).unwrap();
        let report = result.unwrap();
        assert!(!report.is_complete() && !report.original_removed && !report.output_removed);
        fixture.unchanged();
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
    }
    #[test]
    fn output_cleanup_refusal_reports_the_already_removed_original_accurately() {
        let fixture = Fixture::new();
        let permissions = fs::metadata(&fixture.pair.output_path)
            .unwrap()
            .permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&fixture.pair.output_path, readonly).unwrap();
        let result = fixture.run(ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        });
        fs::set_permissions(&fixture.pair.output_path, permissions).unwrap();
        let report = result.unwrap();
        assert!(!report.is_complete() && report.original_removed && !report.output_removed);
        assert!(!fixture.pair.original_path.exists());
        assert_eq!(fs::read(&fixture.pair.output_path).unwrap(), fixture.output);
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
        let retry = fixture
            .run(ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            })
            .unwrap();
        assert!(retry.original_removed && retry.output_removed && retry.warnings.is_empty());
    }
    #[test]
    fn cancellation_after_original_removal_retains_output_and_reports_actual_state() {
        let fixture = Fixture::new();
        let cancelled = AtomicBool::new(false);
        let report = execute(
            &fixture.pair,
            &fixture.evidence,
            ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            },
            &cancelled,
            |progress| {
                if progress.phase == ReturnPhase::RemovingOutput {
                    cancelled.store(true, Ordering::Release);
                }
            },
        )
        .unwrap();
        assert!(report.original_removed && !report.output_removed && !report.warnings.is_empty());
        assert!(!fixture.pair.original_path.exists());
        assert_eq!(fs::read(&fixture.pair.output_path).unwrap(), fixture.output);
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
    }
    #[test]
    fn an_identical_target_without_a_current_output_copy_is_accepted_after_source_verification() {
        let fixture = Fixture::new();
        fs::write(&fixture.pair.target_path, &fixture.output).unwrap();
        fs::remove_file(&fixture.pair.output_path).unwrap();
        let report = fixture
            .run(ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            })
            .unwrap();
        assert!(
            report.already_present
                && report.original_removed
                && report.output_removed
                && report.warnings.is_empty()
        );
        assert_eq!(report.bytes_copied, 0);
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
    }
    #[test]
    fn an_unrecorded_missing_original_is_not_claimed_as_a_successful_return() {
        let fixture = Fixture::new();
        fs::write(&fixture.pair.target_path, &fixture.output).unwrap();
        fs::remove_file(&fixture.pair.original_path).unwrap();
        assert!(fixture.run(ReturnOptions::default()).is_err());
        assert_eq!(fs::read(&fixture.pair.output_path).unwrap(), fixture.output);
    }
    #[test]
    fn an_output_already_at_the_return_target_is_not_removed() {
        let fixture = Fixture::new();
        fs::write(&fixture.pair.target_path, &fixture.output).unwrap();
        let mut pair = fixture.pair.clone();
        pair.output_path = pair.target_path.clone();
        let report = execute(
            &pair,
            &fixture.evidence,
            ReturnOptions::default(),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(
            report.already_present
                && !report.original_removed
                && !report.output_removed
                && report.warnings.is_empty()
        );
        assert_eq!(fs::read(&pair.target_path).unwrap(), fixture.output);
    }
    fn interrupted_temporary(fixture: &Fixture) -> PathBuf {
        let mut store = ReceiptStore::open(&fixture.evidence, &fixture.pair).unwrap();
        let mut temporary =
            OwnedTemporary::create(fixture.pair.target_path.parent().unwrap()).unwrap();
        let mut receipt = Receipt {
            generation: 0,
            repair_history_known: Some(true),
            pair: fixture.pair.clone(),
            options: ReturnOptions::default(),
            state: String::new(),
            original_delete_intent: false,
            original_removed: false,
            output_delete_intent: false,
            output_removed: false,
            warnings: Vec::new(),
            temporary_path: Some(temporary.path.clone()),
            temporary_identity: Some(identity(&temporary.file).unwrap()),
            original_backup_path: None,
            original_backup_identity: None,
        };
        store.save(&mut receipt, "Copying").unwrap();
        temporary.file.write_all(&fixture.output[..8]).unwrap();
        temporary.file.sync_all().unwrap();
        // Simulate process termination: its owned handle closes without Drop cleanup.
        temporary.armed = false;
        temporary.path.clone()
    }
    #[test]
    fn an_interrupted_owned_copy_is_reclaimed_only_after_identity_and_content_prefix_verification()
    {
        let fixture = Fixture::new();
        let partial = interrupted_temporary(&fixture);
        assert!(partial.exists());
        let report = fixture
            .run(ReturnOptions {
                replace_originals: false,
                move_outputs: false,
            })
            .unwrap();
        assert!(!partial.exists() && report.warnings.is_empty());
        fixture.unchanged();
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
    }
    #[test]
    fn a_replacement_at_an_interrupted_temporary_name_is_retained_without_touching_media() {
        let fixture = Fixture::new();
        let partial = interrupted_temporary(&fixture);
        let retained = partial.with_extension("retained");
        fs::rename(&partial, &retained).unwrap();
        fs::write(&partial, b"unrelated content").unwrap();
        assert!(fixture.run(ReturnOptions::default()).is_err());
        fixture.unchanged();
        assert_eq!(fs::read(partial).unwrap(), b"unrelated content");
        assert_eq!(fs::read(retained).unwrap(), fixture.output[..8]);
    }
    fn same_container_fixture() -> Fixture {
        let mut fixture = Fixture::new();
        let output = fixture.pair.output_path.with_extension("mp4");
        fs::rename(&fixture.pair.output_path, &output).unwrap();
        fixture.pair.output_path = output;
        fixture.pair.target_path = fixture.pair.original_path.clone();
        fixture
    }
    fn same_container_backup(fixture: &Fixture, publish: bool) -> PathBuf {
        let mut store = ReceiptStore::open(&fixture.evidence, &fixture.pair).unwrap();
        let original = open_optional(&fixture.pair.original_path, Access::ReadAndDelete)
            .unwrap()
            .unwrap();
        let path = new_backup_path(fixture.pair.original_path.parent().unwrap()).unwrap();
        let mut receipt = Receipt {
            generation: 0,
            repair_history_known: Some(true),
            pair: fixture.pair.clone(),
            options: ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            },
            state: String::new(),
            original_delete_intent: false,
            original_removed: false,
            output_delete_intent: false,
            output_removed: false,
            warnings: Vec::new(),
            temporary_path: None,
            temporary_identity: None,
            original_backup_path: Some(path.clone()),
            original_backup_identity: Some(identity(&original).unwrap()),
        };
        store.save(&mut receipt, "OriginalBackupIntent").unwrap();
        rename_exact(&original, &path).unwrap();
        store.save(&mut receipt, "OriginalBackedUp").unwrap();
        drop(original);
        if publish {
            fs::write(&fixture.pair.target_path, &fixture.output).unwrap();
        }
        path
    }
    #[test]
    fn same_container_requires_explicit_replacement_and_preserves_original_before_confirmation() {
        let fixture = same_container_fixture();
        assert!(preview(&fixture.pair, ReturnOptions::default()).is_ok());
        assert!(
            fixture
                .run(ReturnOptions::default())
                .unwrap_err()
                .contains("Replace After Verification")
        );
        fixture.unchanged();
    }
    #[test]
    fn same_container_replacement_and_idempotent_retry_keep_verified_target() {
        for move_outputs in [true, false] {
            let fixture = same_container_fixture();
            let options = ReturnOptions {
                replace_originals: true,
                move_outputs,
            };
            let report = fixture.run(options).unwrap();
            assert!(report.original_removed && report.warnings.is_empty());
            assert_eq!(report.output_removed, move_outputs);
            assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
            assert_eq!(fixture.pair.output_path.exists(), !move_outputs);
            let again = fixture.run(options).unwrap();
            assert!(again.already_present && again.original_removed && again.warnings.is_empty());
            assert!(
                !fs::read_dir(fixture.pair.target_path.parent().unwrap())
                    .unwrap()
                    .any(|v| v
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".return-original-"))
            );
        }
    }
    #[test]
    fn same_container_copy_cancellation_never_moves_the_original() {
        let fixture = same_container_fixture();
        let cancelled = AtomicBool::new(false);
        assert!(
            execute(
                &fixture.pair,
                &fixture.evidence,
                ReturnOptions {
                    replace_originals: true,
                    move_outputs: true
                },
                &cancelled,
                |progress| {
                    if progress.phase == ReturnPhase::Copying && progress.bytes_done > 0 {
                        cancelled.store(true, Ordering::Release);
                    }
                }
            )
            .is_err()
        );
        fixture.unchanged();
        assert!(
            fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true
                })
                .unwrap()
                .warnings
                .is_empty()
        );
    }
    #[test]
    fn missing_backup_before_delete_intent_preserves_separate_output() {
        let fixture = same_container_fixture();
        let backup = same_container_backup(&fixture, true);
        fs::rename(&backup, backup.with_extension("external-test-retained")).unwrap();
        assert!(
            fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true
                })
                .is_err()
        );
        assert_eq!(fs::read(&fixture.pair.output_path).unwrap(), fixture.output);
    }
    #[test]
    fn repaired_audio_always_keeps_original_on_return() {
        for mut fixture in [same_container_fixture(), Fixture::new()] {
            fixture.pair.audio_repair_stream = Some(1);
            let report = fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true,
                })
                .unwrap();
            assert!(report.is_complete());
            let row = crate::return_outputs_ui::ResultRow::completed(&report);
            assert_eq!(row.backup, report.original_backup);
            assert!(row.complete && row.backup.as_deref() != Some(&report.target_path));
            assert_eq!(
                fs::read(report.original_backup.unwrap()).unwrap(),
                fixture.original
            );
            assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
        }
    }
    #[test]
    fn legacy_confirmed_removal_finishes_cleanup_without_phantom_backup() {
        let f = same_container_fixture();
        let backup = same_container_backup(&f, true);
        {
            let mut store = ReceiptStore::open(&f.evidence, &f.pair).unwrap();
            let mut old = store.latest.clone().unwrap();
            old.repair_history_known = None;
            old.original_delete_intent = true;
            old.original_removed = true;
            fs::remove_file(backup).unwrap();
            store.save(&mut old, "OriginalRemoved").unwrap();
        }
        let r = f
            .run(ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            })
            .unwrap();
        assert!(r.is_complete() && r.original_removed && r.original_backup.is_none());
        assert_eq!(fs::read(&f.pair.target_path).unwrap(), f.output);
    }
    #[test]
    fn old_return_receipts_preserve_the_original_when_repair_history_is_unknown() {
        for published in [false, true] {
            let fixture = same_container_fixture();
            let backup = same_container_backup(&fixture, published);
            {
                let mut store = ReceiptStore::open(&fixture.evidence, &fixture.pair).unwrap();
                let mut old = store.latest.clone().unwrap();
                old.repair_history_known = None;
                store.save(&mut old, "OriginalBackedUp").unwrap();
            }
            let report = fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true,
                })
                .unwrap();
            assert!(report.is_complete());
            assert_eq!(report.original_backup.as_ref(), Some(&backup));
            assert_eq!(fs::read(backup).unwrap(), fixture.original);
        }
        let fixture = Fixture::new();
        let _partial = interrupted_temporary(&fixture);
        {
            let mut store = ReceiptStore::open(&fixture.evidence, &fixture.pair).unwrap();
            let mut old = store.latest.clone().unwrap();
            old.repair_history_known = None;
            old.options.replace_originals = true;
            store.save(&mut old, "Copying").unwrap();
        }
        let report = fixture
            .run(ReturnOptions {
                replace_originals: true,
                move_outputs: false,
            })
            .unwrap();
        assert!(report.is_complete() && !report.original_removed);
        assert_eq!(
            fs::read(&fixture.pair.original_path).unwrap(),
            fixture.original
        );
    }
    #[test]
    fn same_container_recovery_handles_crash_after_backup_and_after_publication() {
        for published in [false, true] {
            let fixture = same_container_fixture();
            let backup = same_container_backup(&fixture, published);
            assert_eq!(fs::read(&backup).unwrap(), fixture.original);
            let recovered = recovery_entries(&fixture.evidence, &AtomicBool::new(false)).unwrap();
            assert_eq!(recovered.entries.len(), 1);
            assert_eq!(recovered.entries[0].pair, fixture.pair);
            assert!(!recovered.entries[0].complete);
            let report = fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true,
                })
                .unwrap();
            assert!(report.original_removed && report.output_removed && report.warnings.is_empty());
            assert!(!backup.exists());
            assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
        }
    }
    #[test]
    fn same_container_recovery_keeps_a_changed_backup_and_unrelated_target() {
        let fixture = same_container_fixture();
        let backup = same_container_backup(&fixture, false);
        fs::write(&fixture.pair.target_path, b"unrelated arrival").unwrap();
        assert!(
            fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true
                })
                .is_err()
        );
        assert_eq!(fs::read(&backup).unwrap(), fixture.original);
        assert_eq!(
            fs::read(&fixture.pair.target_path).unwrap(),
            b"unrelated arrival"
        );
        fs::remove_file(&fixture.pair.target_path).unwrap();
        let retained = backup.with_extension("retained");
        fs::rename(&backup, &retained).unwrap();
        fs::write(&backup, &fixture.original).unwrap();
        assert!(
            fixture
                .run(ReturnOptions {
                    replace_originals: true,
                    move_outputs: true
                })
                .is_err()
        );
        assert_eq!(fs::read(&retained).unwrap(), fixture.original);
        assert_eq!(fs::read(&backup).unwrap(), fixture.original);
    }
    #[test]
    fn same_container_cleanup_cancel_can_be_recovered_from_receipt() {
        let fixture = same_container_fixture();
        let cancelled = AtomicBool::new(false);
        let report = execute(
            &fixture.pair,
            &fixture.evidence,
            ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            },
            &cancelled,
            |progress| {
                if progress.phase == ReturnPhase::RemovingOriginal {
                    cancelled.store(true, Ordering::Release);
                }
            },
        )
        .unwrap();
        assert!(!report.original_removed && !report.output_removed && !report.warnings.is_empty());
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
        let report = fixture
            .run(ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            })
            .unwrap();
        assert!(report.original_removed && report.output_removed && report.warnings.is_empty());
    }
    #[test]
    fn new_receipt_fields_preserve_legacy_checksum_serialisation() {
        let fixture = Fixture::new();
        let report = fixture.run(ReturnOptions::default()).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(report.receipt_path).unwrap()).unwrap();
        assert!(value["Receipt"].get("OriginalBackupPath").is_none());
        assert!(value["Receipt"].get("OriginalBackupIdentity").is_none());
        let envelope: Envelope = serde_json::from_value(value.take()).unwrap();
        assert_eq!(
            digest(&serde_json::to_vec(&envelope.receipt).unwrap()).unwrap(),
            envelope.sha256
        );
        assert_eq!(
            recovery_entries(&fixture.evidence, &AtomicBool::new(false))
                .unwrap()
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn same_container_recovery_reconciles_a_rename_not_persisted_at_power_loss() {
        let fixture = same_container_fixture();
        let backup = same_container_backup(&fixture, false);
        // The intent and subsequent receipt are durable, but emulate a
        // filesystem returning the unchanged original under its former name.
        fs::rename(&backup, &fixture.pair.original_path).unwrap();
        let report = fixture
            .run(ReturnOptions {
                replace_originals: true,
                move_outputs: true,
            })
            .unwrap();
        assert!(report.original_removed && report.output_removed && report.warnings.is_empty());
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
        assert!(!backup.exists());
    }

    #[test]
    fn directory_rename_is_blocked_by_real_directory_pins_and_allowed_after_release() {
        let fixture = Fixture::new();
        let folder = fixture.pair.original_path.parent().unwrap();
        let renamed = fixture.root.join("renamed-library");
        let pins = crate::backend::sample_pin_directories(folder).unwrap();
        let attempted = fs::rename(folder, &renamed);
        // If protection regresses, put the generated fixture back before failing.
        if attempted.is_ok() {
            fs::rename(&renamed, folder).unwrap();
        }
        assert!(
            attempted.is_err(),
            "Directory protection must deny rename without relying on an open media file"
        );
        drop(pins);
        fs::rename(folder, &renamed).unwrap();
        fs::rename(&renamed, folder).unwrap();
        fixture.unchanged();
    }
    #[test]
    fn copy_pins_source_output_and_receipt_ancestors_against_rename() {
        let fixture = Fixture::new();
        let mut checked = false;
        let report = execute(
            &fixture.pair,
            &fixture.evidence,
            ReturnOptions::default(),
            &AtomicBool::new(false),
            |progress| {
                if progress.phase == ReturnPhase::Copying && !checked {
                    for (folder, name) in [
                        (fixture.pair.original_path.parent().unwrap(), "moved-source"),
                        (fixture.pair.output_path.parent().unwrap(), "moved-output"),
                        (fixture.evidence.as_path(), "moved-evidence"),
                    ] {
                        let renamed = fixture.root.join(name);
                        let attempted = fs::rename(folder, &renamed);
                        if attempted.is_ok() {
                            fs::rename(&renamed, folder).unwrap();
                        }
                        assert!(
                            attempted.is_err(),
                            "Protected return ancestors must remain stable during copying"
                        );
                    }
                    checked = true;
                }
            },
        )
        .unwrap();
        assert!(checked && report.warnings.is_empty());
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), fixture.output);
    }
}

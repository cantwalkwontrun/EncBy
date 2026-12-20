// Language: en-GB
// Current-user installation only. This module never downloads dependencies,
// changes the registry, terminates another app instance or deletes app folders.
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
    process::CommandExt,
};
use std::{
    ffi::{OsStr, c_void},
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;
const APP_NAME: &str = crate::APP_NAME;
// Keep existing installation records and executable targets compatible.
const PREVIOUS_APP_NAME: &str = "Media Foundry";
const LEGACY_APP_NAME: &str = "Video Compression";
const EXE_NAME: &str = "EncBy.exe";
const INTENT_NAME: &str = "EncBy.install-pending.json";
const MSI_MARKER: &str = "EncBy.msi-managed";
const RECORD_NAME: &str = "EncBy.install.json";
const SHORTCUT_MARKER: &str = "EncBy - managed application shortcut";
const PREVIOUS_SHORTCUT_MARKER: &str = "Media Foundry - managed application shortcut";
const LEGACY_SHORTCUT_MARKER: &str = "Video Compression - managed application shortcut";
const REPARSE: u32 = 0x400;
const NO_WINDOW: u32 = 0x08000000;

#[derive(Clone, Debug)]
pub struct SetupPaths {
    pub install_dir: PathBuf,
    pub desktop_shortcut: PathBuf,
    pub start_menu_shortcut: PathBuf,
}
#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub destination: PathBuf,
    pub desktop_shortcut: bool,
    pub start_menu_shortcut: bool,
}
#[derive(Clone, Debug)]
pub struct SetupReport {
    pub messages: Vec<String>,
    pub installed_exe: Option<PathBuf>,
}
#[derive(Clone, Debug)]
pub struct DependencyStatus {
    pub available: bool,
    pub version: String,
    pub detail: String,
}
#[derive(Clone, Debug)]
pub struct DependencyReport {
    pub powershell: DependencyStatus,
    pub ffmpeg: DependencyStatus,
    pub ffprobe: DependencyStatus,
    pub winget: DependencyStatus,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct InstallRecord {
    language: String,
    product: String,
    file_name: String,
    sha256: String,
    version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rollback: Option<InstallRollback>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct InstallRollback {
    name: String,
    sha256: String,
}
#[derive(Serialize, Deserialize)]
struct InstallIntent {
    previous: Option<InstallRecord>,
    next: InstallRecord,
}

#[repr(C)]
struct Guid {
    a: u32,
    b: u16,
    c: u16,
    d: [u8; 8],
}
const LOCAL_APP_DATA: Guid = Guid {
    a: 0xf1b32785,
    b: 0x6fba,
    c: 0x4fcf,
    d: [0x9d, 0x55, 0x7b, 0x8e, 0x7f, 0x15, 0x70, 0x91],
};
const DESKTOP: Guid = Guid {
    a: 0xb4bfcc3a,
    b: 0xdb2c,
    c: 0x424c,
    d: [0xb0, 0x29, 0x7f, 0xe9, 0x9a, 0x87, 0xc6, 0x41],
};
const PROGRAMS: Guid = Guid {
    a: 0xa77f5d77,
    b: 0x2e2b,
    c: 0x44c3,
    d: [0xa6, 0xa2, 0xab, 0xa6, 0x01, 0x05, 0x4a, 0x51],
};
#[link(name = "shell32")]
unsafe extern "system" {
    fn SHGetKnownFolderPath(
        folder: *const Guid,
        flags: u32,
        token: isize,
        path: *mut *mut u16,
    ) -> i32;
}
#[link(name = "ole32")]
unsafe extern "system" {
    fn CoTaskMemFree(pointer: *mut c_void);
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDriveTypeW(path: *const u16) -> u32;
    fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> isize;
    fn SetInformationJobObject(
        job: isize,
        class: u32,
        information: *const c_void,
        length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> isize;
    fn Thread32First(snapshot: isize, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: isize, entry: *mut ThreadEntry) -> i32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn ResumeThread(thread: isize) -> u32;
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
fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}
fn error(context: &str, problem: impl std::fmt::Display) -> String {
    format!("{context}: {problem}")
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
fn known_folder(id: &Guid) -> Result<PathBuf> {
    let mut pointer = std::ptr::null_mut();
    let status = unsafe { SHGetKnownFolderPath(id, 0, 0, &mut pointer) };
    if status < 0 || pointer.is_null() {
        return Err(format!(
            "Read current-user Windows folder (0x{:08X}).",
            status as u32
        ));
    }
    let mut length = 0;
    unsafe {
        while *pointer.add(length) != 0 {
            length += 1;
        }
    }
    let value =
        unsafe { std::ffi::OsString::from_wide(std::slice::from_raw_parts(pointer, length)) };
    unsafe {
        CoTaskMemFree(pointer.cast());
    }
    Ok(PathBuf::from(value))
}
pub fn default_paths() -> Result<SetupPaths> {
    let programs = known_folder(&LOCAL_APP_DATA)?.join("Programs");
    let install_dir = programs.join(APP_NAME);
    Ok(SetupPaths {
        install_dir,
        desktop_shortcut: known_folder(&DESKTOP)?.join(format!("{APP_NAME}.lnk")),
        start_menu_shortcut: known_folder(&PROGRAMS)?.join(format!("{APP_NAME}.lnk")),
    })
}
fn root_path(path: &Path) -> PathBuf {
    path.components()
        .take_while(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
        .collect()
}
fn ordinary_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path).map_err(|e| error("Read installation file", e))?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err("Installation files must be ordinary files, not links or junctions.".into());
    }
    Ok(())
}
fn validate_destination(path: &Path) -> Result<()> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err("Choose an absolute installation folder below a local drive root.".into());
    }
    if !matches!(path.components().next(),Some(Component::Prefix(prefix)) if matches!(prefix.kind(),std::path::Prefix::Disk(_)|std::path::Prefix::VerbatimDisk(_)))
    {
        return Err("Installation requires a local drive, not a network or device path.".into());
    }
    for component in path.components() {
        match component {
            Component::ParentDir | Component::CurDir => {
                return Err(
                    "The installation path must not contain '.' or '..' components.".into(),
                );
            }
            Component::Normal(name) => {
                let text = name
                    .to_str()
                    .ok_or("The installation path must contain valid Unicode text.")?;
                let stem = text.split('.').next().unwrap_or("").to_ascii_uppercase();
                let reserved = [
                    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6",
                    "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7",
                    "LPT8", "LPT9",
                ];
                if text.ends_with([' ', '.'])
                    || text.chars().any(|c| c < ' ' || "<>:\"|?*".contains(c))
                    || reserved.contains(&stem.as_str())
                {
                    return Err(
                        "The installation path contains a reserved or ambiguous Windows name."
                            .into(),
                    );
                }
            }
            _ => {}
        }
    }
    if unsafe { GetDriveTypeW(wide(root_path(path).as_os_str()).as_ptr()) } != 3 {
        return Err("Install to a local fixed drive. Network and removable drives remain suitable for portable use.".into());
    }
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                if metadata.file_attributes() & REPARSE != 0 {
                    return Err(
                        "The installation folder must not contain links or junctions.".into(),
                    );
                }
                if !metadata.is_dir() {
                    return Err("An installation path component is a file.".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(error("Read installation folder", e)),
        }
    }
    Ok(())
}
struct Hasher {
    provider: isize,
    hash: isize,
}
impl Hasher {
    fn new() -> Result<Self> {
        let mut state = Self {
            provider: 0,
            hash: 0,
        };
        let id = wide(OsStr::new("SHA256"));
        if unsafe {
            BCryptOpenAlgorithmProvider(&mut state.provider, id.as_ptr(), std::ptr::null(), 0)
        } < 0
        {
            return Err("Windows SHA-256 provider is unavailable.".into());
        }
        if unsafe {
            BCryptCreateHash(
                state.provider,
                &mut state.hash,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
                0,
            )
        } < 0
        {
            return Err("Cannot create the Windows SHA-256 verifier.".into());
        }
        Ok(state)
    }
    fn add(&mut self, bytes: &[u8]) -> Result<()> {
        if unsafe { BCryptHashData(self.hash, bytes.as_ptr(), bytes.len() as u32, 0) } < 0 {
            return Err("Windows SHA-256 verification failed.".into());
        }
        Ok(())
    }
    fn finish(&mut self) -> Result<String> {
        let mut bytes = [0u8; 32];
        if unsafe { BCryptFinishHash(self.hash, bytes.as_mut_ptr(), 32, 0) } < 0 {
            return Err("Cannot finish Windows SHA-256 verification.".into());
        }
        Ok(bytes.iter().map(|byte| format!("{byte:02X}")).collect())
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
fn hash_reader(reader: &mut impl Read) -> Result<String> {
    let mut hash = Hasher::new()?;
    let mut block = [0u8; 64 * 1024];
    loop {
        let count = reader
            .read(&mut block)
            .map_err(|e| error("Read app for verification", e))?;
        if count == 0 {
            break;
        }
        hash.add(&block[..count])?;
    }
    hash.finish()
}
/// Publish only the verified file written through the owned temporary handle.
pub(crate) fn stage_installer(
    path: &Path,
    digest: &str,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    let mut temp = TemporaryFile::create(path.with_extension(format!("{}.partial", stamp())))?;
    write(temp.writer())?;
    temp.flush()?;
    std::io::Seek::rewind(temp.writer()).map_err(|e| error("Read downloaded installer", e))?;
    if !hash_reader(temp.writer())?.eq_ignore_ascii_case(digest) {
        return Err("The installer failed SHA-256 verification. It will not be installed.".into());
    }
    temp.publish(path, false)
}

pub(crate) fn file_hash(path: &Path) -> Result<String> {
    ordinary_file(path)?;
    let mut file = fs::File::open(path).map_err(|e| error("Open app for verification", e))?;
    hash_reader(&mut file)
}
fn read_record(folder: &Path) -> Result<InstallRecord> {
    let path = folder.join(RECORD_NAME);
    ordinary_file(&path)?;
    if fs::metadata(&path)
        .map_err(|e| error("Read installation record", e))?
        .len()
        > 16 * 1024
    {
        return Err("The installation record is too large.".into());
    }
    let text = fs::read_to_string(path).map_err(|e| error("Read installation record", e))?;
    let record: InstallRecord =
        serde_json::from_str(&text).map_err(|e| error("Read installation record", e))?;
    if record.language != "en-GB"
        || !matches!(
            record.product.as_str(),
            APP_NAME | PREVIOUS_APP_NAME | LEGACY_APP_NAME
        )
        || record.file_name != EXE_NAME
        || record.sha256.len() != 64
        || !record.sha256.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err("The existing installation record does not belong to this app.".into());
    }
    Ok(record)
}
fn install_lock(folder: &Path) -> Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(0x00200000)
        .open(folder.join("EncBy.install.lock"))
        .map_err(|e| {
            error(
                "Another installation operation is active or the install folder is unavailable",
                e,
            )
        })
}

fn write_install_json(
    folder: &Path,
    target: &str,
    value: &impl Serialize,
    replace: bool,
) -> Result<()> {
    let mut temporary =
        TemporaryFile::create(folder.join(format!("EncBy-{}.installing.json", stamp())))?;
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|e| error("Format installation data", e))?;
    temporary
        .writer()
        .write_all(&bytes)
        .map_err(|e| error("Write installation data", e))?;
    temporary.flush()?;
    temporary.publish(&folder.join(target), replace)
}

fn settle_install(folder: &Path) -> Result<()> {
    let pending = folder.join(INTENT_NAME);
    let Some(bytes) = crate::preferences::read_document_bytes(&pending, 64 * 1024)? else {
        return Ok(());
    };
    let intent: InstallIntent =
        serde_json::from_slice(&bytes).map_err(|e| error("Read unfinished installation", e))?;
    let target = folder.join(EXE_NAME);
    let record_path = folder.join(RECORD_NAME);
    let actual = if target.exists() {
        Some(file_hash(&target)?)
    } else {
        None
    };
    let current = if record_path.exists() {
        Some(read_record(folder)?)
    } else {
        None
    };
    let matching_record = |a: Option<&InstallRecord>, b: Option<&InstallRecord>| match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.sha256.eq_ignore_ascii_case(&b.sha256)
                && a.version == b.version
                && a.product == b.product
                && match (&a.rollback, &b.rollback) {
                    (None, None) => true,
                    (Some(a), Some(b)) => {
                        a.name.eq_ignore_ascii_case(&b.name)
                            && a.sha256.eq_ignore_ascii_case(&b.sha256)
                    }
                    _ => false,
                }
        }
        _ => false,
    };
    if intent.next.language != "en-GB"
        || !matches!(
            intent.next.product.as_str(),
            APP_NAME | PREVIOUS_APP_NAME | LEGACY_APP_NAME
        )
        || intent.next.file_name != EXE_NAME
        || intent.next.sha256.len() != 64
        || !intent
            .next
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(
            "The unfinished installation record is invalid. Existing files were retained.".into(),
        );
    }
    let previous_bytes_match = match (&actual, &intent.previous) {
        (None, None) => true,
        (Some(hash), Some(previous)) => hash.eq_ignore_ascii_case(&previous.sha256),
        _ => false,
    };
    let previous_receipt_matches = matching_record(current.as_ref(), intent.previous.as_ref());
    if actual
        .as_ref()
        .is_some_and(|hash| hash.eq_ignore_ascii_case(&intent.next.sha256))
    {
        let rollback_verified = intent.next.rollback.as_ref().is_none_or(|rollback| {
            owned_rollback_name(&rollback.name)
                && file_hash(&folder.join(&rollback.name))
                    .is_ok_and(|hash| hash.eq_ignore_ascii_case(&rollback.sha256))
        });
        if rollback_verified {
            if !matching_record(current.as_ref(), Some(&intent.next)) {
                if !previous_receipt_matches {
                    return Err(
                        "The installation receipt changed. Existing files were retained.".into(),
                    );
                }
                write_install_json(folder, RECORD_NAME, &intent.next, current.is_some())?;
            }
            owned_installation(folder)?;
            retire_install_rollback(folder, intent.previous.as_ref(), Some(&intent.next));
        } else if !previous_bytes_match || !previous_receipt_matches {
            return Err("The replacement rollback copy could not be verified. Existing files were retained.".into());
        }
        // Identical installed bytes with the previous receipt can keep that
        // known-good version if the new rollback was never saved.
    } else {
        if !previous_bytes_match || !previous_receipt_matches {
            return Err("The unfinished installation differs from both verified versions. Existing files were retained.".into());
        }
        retire_install_rollback(folder, Some(&intent.next), intent.previous.as_ref());
    }
    fs::remove_file(pending).map_err(|e| error("Finish installation recovery record", e))
}

fn owned_rollback_name(name: &str) -> bool {
    name.strip_prefix("EncBy.previous-")
        .and_then(|name| name.strip_suffix(".exe"))
        .and_then(|id| id.split_once('-'))
        .is_some_and(|(time, pid)| time.parse::<u128>().is_ok() && pid.parse::<u32>().is_ok())
}

fn retire_install_rollback(
    folder: &Path,
    previous: Option<&InstallRecord>,
    next: Option<&InstallRecord>,
) {
    let Some(previous) = previous.and_then(|record| record.rollback.as_ref()) else {
        return;
    };
    if next
        .and_then(|record| record.rollback.as_ref())
        .is_some_and(|rollback| rollback.name.eq_ignore_ascii_case(&previous.name))
        || !owned_rollback_name(&previous.name)
    {
        return;
    }
    let path = folder.join(&previous.name);
    let Ok(mut file) = fs::OpenOptions::new()
        .access_mode(0x8001_0000)
        .share_mode(1)
        .custom_flags(0x0020_0000)
        .open(&path)
    else {
        return;
    };
    if TemporaryIdentity::read(&file).is_ok()
        && hash_reader(&mut file).is_ok_and(|hash| hash.eq_ignore_ascii_case(&previous.sha256))
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                file: isize,
                class: u32,
                information: *const c_void,
                size: u32,
            ) -> i32;
        }
        let delete = 1u8;
        unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as isize,
                4,
                (&delete as *const u8).cast(),
                1,
            );
        }
    }
}

fn owned_installation(folder: &Path) -> Result<InstallRecord> {
    validate_destination(folder)?;
    let record = read_record(folder)?;
    if !file_hash(&folder.join(EXE_NAME))?.eq_ignore_ascii_case(&record.sha256) {
        return Err("The existing EXE differs from its installation record. It has been preserved; select another installation folder.".into());
    }
    Ok(record)
}
pub fn installed_status(destination: &Path) -> Result<String> {
    validate_destination(destination)?;
    if destination
        .join(MSI_MARKER)
        .try_exists()
        .map_err(|e| error("Check installer ownership", e))?
    {
        ordinary_file(&destination.join(MSI_MARKER))?;
        ordinary_file(&destination.join(EXE_NAME))?;
        return Ok("Windows Installer manages this copy. Use the EncBy MSI to update it or Windows Settings > Apps > Installed apps to remove it.".into());
    }
    if !destination.join(EXE_NAME).exists() && !destination.join(RECORD_NAME).exists() {
        return Ok("Not installed in this folder. The current copy remains portable.".into());
    }
    let record = owned_installation(destination)?;
    let current = std::env::current_exe().map_err(|e| error("Read current app location", e))?;
    let running =
        fs::canonicalize(&current).ok() == fs::canonicalize(destination.join(EXE_NAME)).ok();
    Ok(format!(
        "Verified app installation: version {}. {}",
        record.version,
        if running {
            "This installed copy is running."
        } else {
            "The current copy is running from another folder."
        }
    ))
}
fn publish(temp: &Path, target: &Path, replace: bool) -> Result<()> {
    let flags = 0x8 | if replace { 0x1 } else { 0 };
    if unsafe {
        MoveFileExW(
            wide(temp.as_os_str()).as_ptr(),
            wide(target.as_os_str()).as_ptr(),
            flags,
        )
    } == 0
    {
        return Err(error(
            "Publish installation file; close other installed instances before retrying",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct TemporaryIdentity {
    file_id: [u32; 3],
    created: [u32; 2],
    bytes: u64,
    modified: u64,
}
impl TemporaryIdentity {
    fn read(file: &fs::File) -> Result<Self> {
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
            .map_err(|e| error("Read setup temporary identity", e))?;
        if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
            return Err("Setup temporary files must be ordinary files.".into());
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
                "A stable setup temporary identity is unavailable; cleanup was refused.".into(),
            );
        }
        Ok(Self {
            file_id: [info.volume, info.index_high, info.index_low],
            created: info.created,
            bytes: metadata.len(),
            modified: metadata.last_write_time(),
        })
    }
    fn same_file(&self, other: &Self) -> bool {
        self.file_id == other.file_id && self.created == other.created
    }
}
/// Ownership starts only after create_new succeeds. Keeping the writer open
/// prevents external modification while a partial copy is being cleaned up.
struct TemporaryFile {
    path: PathBuf,
    file: Option<fs::File>,
    identity: Option<TemporaryIdentity>,
}
impl TemporaryFile {
    fn create(path: PathBuf) -> Result<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(1 | 4)
            .custom_flags(0x0020_0000)
            .open(&path)
            .map_err(|e| error("Create owned setup temporary", e))?;
        let identity = TemporaryIdentity::read(&file)?;
        Ok(Self {
            path,
            file: Some(file),
            identity: Some(identity),
        })
    }
    fn writer(&mut self) -> &mut fs::File {
        self.file
            .as_mut()
            .expect("An unpublished temporary retains its created handle")
    }
    fn copy_from(&mut self, input: &mut impl Read) -> Result<()> {
        std::io::copy(input, self.writer()).map_err(|e| error("Copy app", e))?;
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        self.writer()
            .sync_all()
            .map_err(|e| error("Save setup temporary", e))?;
        self.identity = Some(TemporaryIdentity::read(self.writer())?);
        Ok(())
    }
    fn publish(&mut self, target: &Path, replace: bool) -> Result<()> {
        let expected = TemporaryIdentity::read(
            self.file
                .as_ref()
                .ok_or("The setup temporary handle is missing")?,
        )?;
        let candidate = fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2 | 4)
            .custom_flags(0x0020_0000)
            .open(&self.path)
            .map_err(|e| error("Recheck setup publication source", e))?;
        if TemporaryIdentity::read(&candidate)? != expected {
            return Err("The setup temporary changed before publication; it was preserved.".into());
        }
        publish(&self.path, target, replace)?;
        self.disarm();
        Ok(())
    }
    fn disarm(&mut self) {
        self.identity = None;
        self.file = None;
    }
    fn persist(mut self) -> PathBuf {
        self.disarm();
        self.path.clone()
    }
    fn remove_owned(&self) -> Result<()> {
        let Some(recorded) = &self.identity else {
            return Ok(());
        };
        // A failed write may have produced only a prefix. Its still-held writer
        // identifies exactly that created object; never adopt a pathname.
        let expected = if let Some(file) = &self.file {
            let current = TemporaryIdentity::read(file)?;
            if !recorded.same_file(&current) {
                return Err("The setup temporary identity changed; it was retained.".into());
            }
            current
        } else {
            recorded.clone()
        };
        let file = fs::OpenOptions::new()
            .access_mode(0x8001_0000)
            .share_mode(1 | 2)
            .custom_flags(0x0020_0000)
            .open(&self.path)
            .map_err(|e| error("Protect owned setup temporary for cleanup", e))?;
        if TemporaryIdentity::read(&file)? != expected {
            return Err("The setup temporary was replaced or changed; it was retained.".into());
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                file: isize,
                class: u32,
                information: *const c_void,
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
                "Remove owned setup temporary",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
}
impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = self.remove_owned();
    }
}
fn verified_copy(source: &Path, target: &Path, expected: &str) -> Result<TemporaryFile> {
    ordinary_file(source)?;
    let mut input = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(source)
        .map_err(|e| error("Protect source app during installation", e))?;
    let mut output = TemporaryFile::create(target.into())?;
    output.copy_from(&mut input)?;
    output.flush()?;
    output
        .writer()
        .seek(SeekFrom::Start(0))
        .map_err(|e| error("Read back setup temporary", e))?;
    if !hash_reader(output.writer())?.eq_ignore_ascii_case(expected) {
        return Err("The copied EXE failed SHA-256 readback verification.".into());
    }
    Ok(output)
}
fn install_file(source: &Path, destination: &Path, version: &str) -> Result<SetupReport> {
    // Never overwrite a Windows Installer copy or take ownership of a legacy deployment.
    if destination
        .join(MSI_MARKER)
        .try_exists()
        .map_err(|e| error("Check installer ownership", e))?
    {
        return Err(
            "This copy is managed by Windows Installer. Use the newer EncBy MSI to update it."
                .into(),
        );
    }
    if destination
        .join("Video Compression.install.json")
        .try_exists()
        .map_err(|e| error("Check legacy installation", e))?
    {
        return Err("This folder holds an earlier installation. Choose a new folder to keep that copy available for rollback.".into());
    }
    validate_destination(destination)?;
    ordinary_file(source)?;
    fs::create_dir_all(destination).map_err(|e| error("Create installation folder", e))?;
    let _lock = install_lock(destination)?;
    settle_install(destination)?;
    let source_hash = file_hash(source)?;
    let target = destination.join(EXE_NAME);
    let existing = if target.exists() || destination.join(RECORD_NAME).exists() {
        Some(owned_installation(destination)?)
    } else {
        None
    };
    // Ask for write access before creating a backup: Windows refuses this for a
    // loaded image. Never terminate or rename another running app instance.
    if existing.is_some()
        && !matches!((fs::canonicalize(source), fs::canonicalize(&target)), (Ok(from), Ok(to)) if from == to)
    {
        fs::OpenOptions::new().read(true).write(true).share_mode(1).open(&target).map_err(|e|error("The installed EXE is open or cannot be updated. Close its other instance and retry",e))?;
    }
    // The installation receipt and target bytes have both been verified.
    // A second portable copy must not displace the last distinct rollback.
    if existing
        .as_ref()
        .is_some_and(|record| record.sha256.eq_ignore_ascii_case(&source_hash))
    {
        return Ok(SetupReport {
            messages: vec![
                "This version is already installed. Existing backups are unchanged.".into(),
            ],
            installed_exe: Some(target),
        });
    }
    fs::create_dir_all(destination).map_err(|e| error("Create installation folder", e))?;
    validate_destination(destination)?;
    let id = stamp();
    let mut temporary = verified_copy(
        source,
        &destination.join(format!("EncBy-{id}.installing.exe")),
        &source_hash,
    )?;
    let mut record_temp =
        TemporaryFile::create(destination.join(format!("EncBy-{id}.installing.json")))?;
    let mut record = InstallRecord {
        language: "en-GB".into(),
        product: APP_NAME.into(),
        file_name: EXE_NAME.into(),
        sha256: source_hash.clone(),
        version: version.into(),
        rollback: None,
    };
    let backup = if let Some(previous) = &existing {
        owned_installation(destination)?;
        let backup = destination.join(format!("EncBy.previous-{id}.exe"));
        Some(verified_copy(&target, &backup, &previous.sha256)?)
    } else {
        None
    };
    if let (Some(copy), Some(previous)) = (&backup, &existing) {
        record.rollback = Some(InstallRollback {
            name: copy
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            sha256: previous.sha256.clone(),
        });
    }
    record_temp
        .writer()
        .write_all(
            &serde_json::to_vec_pretty(&record)
                .map_err(|e| error("Format installation record", e))?,
        )
        .map_err(|e| error("Write installation record", e))?;
    record_temp.flush()?;
    write_install_json(
        destination,
        INTENT_NAME,
        &InstallIntent {
            previous: existing.clone(),
            next: record.clone(),
        },
        false,
    )?;
    let backup = backup.map(TemporaryFile::persist);
    // A new unrelated destination file must never be replaced between planning
    // and publication. Updates are limited to the hash-verified owned EXE.
    if existing.is_some() {
        owned_installation(destination)?;
    }
    temporary.publish(&target, existing.is_some())?;
    if let Err(problem) = record_temp.publish(&destination.join(RECORD_NAME), existing.is_some()) {
        let rollback = if let Some(backup) = &backup {
            let rollback_path = destination.join(format!("EncBy-{id}.rollback.exe"));

            verified_copy(backup, &rollback_path, &existing.as_ref().unwrap().sha256)
                .and_then(|mut rollback| rollback.publish(&target, true))
        } else if file_hash(&target).ok().as_deref() == Some(source_hash.as_str()) {
            fs::remove_file(&target).map_err(|e| error("Remove unregistered new app", e))
        } else {
            Err("The unregistered EXE changed and was preserved.".into())
        };
        return Err(format!(
            "{problem} {}",
            match rollback {
                Ok(()) => "The EXE change was rolled back.".into(),
                Err(e) => format!("Rollback also needs attention: {e}"),
            }
        ));
    }
    owned_installation(destination)?;
    retire_install_rollback(destination, existing.as_ref(), Some(&record));
    fs::remove_file(destination.join(INTENT_NAME))
        .map_err(|e| error("Finish installation recovery record", e))?;
    let mut messages = vec![
        "Installed for the current Windows user. The original portable copy has been retained."
            .into(),
        "The EXE and installation record passed SHA-256 readback verification.".into(),
    ];
    if let Some(backup) = backup {
        messages.push(format!(
            "Previous installed EXE retained as {}.",
            backup.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    Ok(SetupReport {
        messages,
        installed_exe: Some(target),
    })
}
pub fn install(options: &InstallOptions) -> Result<SetupReport> {
    let source = std::env::current_exe().map_err(|e| error("Read current EXE location", e))?;
    let mut report = install_file(&source, &options.destination, env!("CARGO_PKG_VERSION"))?;
    match manage_shortcuts(
        &options.destination,
        options.desktop_shortcut,
        options.start_menu_shortcut,
    ) {
        Ok(shortcuts) => report.messages.extend(shortcuts.messages),
        Err(problem) => report.messages.push(format!(
            "The app is installed, but a shortcut could not be changed: {problem}"
        )),
    }
    Ok(report)
}
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for block in bytes.chunks(3) {
        let value = ((block[0] as u32) << 16)
            | ((block.get(1).copied().unwrap_or(0) as u32) << 8)
            | block.get(2).copied().unwrap_or(0) as u32;
        text.push(ALPHABET[((value >> 18) & 63) as usize] as char);
        text.push(ALPHABET[((value >> 12) & 63) as usize] as char);
        text.push(if block.len() > 1 {
            ALPHABET[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        text.push(if block.len() > 2 {
            ALPHABET[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    text
}
#[repr(C)]
#[derive(Default)]
struct JobBasicLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    minimum_working_set: usize,
    maximum_working_set: usize,
    active_processes: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}
#[repr(C)]
#[derive(Default)]
struct JobLimits {
    basic: JobBasicLimits,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process: usize,
    peak_job: usize,
}
#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    id: u32,
    owner: u32,
    priority: i32,
    delta: i32,
    flags: u32,
}
struct SetupHandle(isize);
impl Drop for SetupHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Create the helper suspended so it cannot escape the private job by spawning
/// a child before assignment. Closing the job stops its descendants even when
/// a package-manager shim has already exited and left output pipes open.
fn spawn_setup_helper(command: &mut Command) -> Result<(Child, SetupHandle)> {
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle == 0 {
        return Err(error(
            "Create setup process job",
            std::io::Error::last_os_error(),
        ));
    }
    let job = SetupHandle(handle);
    let limits = JobLimits {
        basic: JobBasicLimits {
            flags: 0x2000,
            ..Default::default()
        },
        ..Default::default()
    };
    if unsafe {
        SetInformationJobObject(
            job.0,
            9,
            (&limits as *const JobLimits).cast(),
            std::mem::size_of::<JobLimits>() as u32,
        )
    } == 0
    {
        return Err(error(
            "Configure setup process job",
            std::io::Error::last_os_error(),
        ));
    }
    command.creation_flags(NO_WINDOW | 0x4);
    let mut child = command
        .spawn()
        .map_err(|e| error("Start setup helper", e))?;
    let resume = (|| -> Result<()> {
        if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as isize) } == 0 {
            return Err(error(
                "Assign setup helper to its process job",
                std::io::Error::last_os_error(),
            ));
        }
        let snapshot = unsafe { CreateToolhelp32Snapshot(0x4, 0) };
        if snapshot == -1 {
            return Err(error(
                "Inspect suspended setup thread",
                std::io::Error::last_os_error(),
            ));
        }
        let snapshot = SetupHandle(snapshot);
        let mut entry = ThreadEntry {
            size: std::mem::size_of::<ThreadEntry>() as u32,
            usage: 0,
            id: 0,
            owner: 0,
            priority: 0,
            delta: 0,
            flags: 0,
        };
        let mut found = unsafe { Thread32First(snapshot.0, &mut entry) };
        while found != 0 {
            if entry.owner == child.id() {
                let thread = unsafe { OpenThread(0x2, 0, entry.id) };
                if thread == 0 {
                    return Err(error(
                        "Open suspended setup thread",
                        std::io::Error::last_os_error(),
                    ));
                }
                let thread = SetupHandle(thread);
                if unsafe { ResumeThread(thread.0) } == u32::MAX {
                    return Err(error(
                        "Resume setup helper",
                        std::io::Error::last_os_error(),
                    ));
                }
                return Ok(());
            }
            entry.size = std::mem::size_of::<ThreadEntry>() as u32;
            found = unsafe { Thread32Next(snapshot.0, &mut entry) };
        }
        Err("The suspended setup helper's primary thread could not be found.".into())
    })();
    if let Err(problem) = resume {
        drop(job);
        let _ = child.kill();
        let _ = child.wait();
        return Err(problem);
    }
    Ok((child, job))
}

fn capture(mut command: Command, timeout: Duration) -> Result<String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, job) = spawn_setup_helper(&mut command)?;
    fn drain(mut reader: impl Read) -> String {
        let mut result = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let keep = count.min((1024 * 1024usize).saturating_sub(result.len()));
                    result.extend_from_slice(&buffer[..keep]);
                }
            }
        }
        String::from_utf8_lossy(&result).into_owned()
    }
    let output = child.stdout.take().ok_or("No setup helper output")?;
    let diagnostic = child.stderr.take().ok_or("No setup helper diagnostics")?;
    let out = thread::spawn(move || drain(output));
    let err = thread::spawn(move || drain(diagnostic));
    let started = Instant::now();
    let mut status = None;
    let status = loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(value) => status = value,
                Err(e) => {
                    drop(job);
                    let _ = child.wait();
                    let _ = out.join();
                    let _ = err.join();
                    return Err(error("Wait for setup helper", e));
                }
            }
        }
        if out.is_finished()
            && err.is_finished()
            && let Some(status) = status
        {
            break status;
        }
        if started.elapsed() > timeout {
            drop(job);
            let _ = child.wait();
            let _ = out.join();
            let _ = err.join();
            return Err("The setup helper timed out and its process tree was stopped. Existing files have been preserved.".into());
        }
        thread::sleep(Duration::from_millis(25));
    };
    drop(job);
    let output = out.join().unwrap_or_default();
    let diagnostic = err.join().unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "Setup helper failed: {}",
            diagnostic.trim().chars().take(3000).collect::<String>()
        ));
    }
    Ok(output.trim_start_matches('\u{feff}').trim().into())
}
fn shortcut_operation(target: &Path, shortcut: &Path, create: bool) -> Result<String> {
    shortcut_operation_marker(target, shortcut, create, SHORTCUT_MARKER)
}
fn shortcut_operation_marker(
    target: &Path,
    shortcut: &Path,
    create: bool,
    marker: &str,
) -> Result<String> {
    // Known Folder paths may intentionally be redirected by Windows. Do not
    // substitute USERPROFILE\\Desktop or assume the Desktop is on C:.
    let parent = shortcut
        .parent()
        .ok_or("The shortcut has no parent folder.")?;
    if !parent.is_dir() {
        return Err("The Windows shortcut folder is unavailable.".into());
    }
    if fs::symlink_metadata(shortcut)
        .is_ok_and(|m| m.file_attributes() & REPARSE != 0 || !m.is_file())
    {
        return Err("A shortcut path is a link, junction or folder; it was preserved.".into());
    }
    let data=base64(serde_json::to_string(&json!({"Target":target,"Shortcut":shortcut,"Create":create,"Marker":marker,"LegacyMarker":LEGACY_SHORTCUT_MARKER,"PreviousMarker":PREVIOUS_SHORTCUT_MARKER})).map_err(|e|error("Prepare shortcut options",e))?.as_bytes());
    let script=r#"$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue'
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
try {
$options=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('__DATA__'))|ConvertFrom-Json
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
namespace VideoCompressionSetup {
 [ComImport,Guid("00021401-0000-0000-C000-000000000046")] class ShellLink {}
 [ComImport,Guid("000214F9-0000-0000-C000-000000000046"),InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
 interface IShellLinkW {
  void GetPath([Out,MarshalAs(UnmanagedType.LPWStr)] StringBuilder text,int count,IntPtr data,uint flags);
  void GetIDList(out IntPtr list); void SetIDList(IntPtr list);
  void GetDescription([Out,MarshalAs(UnmanagedType.LPWStr)] StringBuilder text,int count);
  void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string text);
  void GetWorkingDirectory([Out,MarshalAs(UnmanagedType.LPWStr)] StringBuilder text,int count);
  void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string text);
  void GetArguments([Out,MarshalAs(UnmanagedType.LPWStr)] StringBuilder text,int count);
  void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string text);
  void GetHotkey(out short key); void SetHotkey(short key); void GetShowCmd(out int command); void SetShowCmd(int command);
  void GetIconLocation([Out,MarshalAs(UnmanagedType.LPWStr)] StringBuilder text,int count,out int index);
  void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string text,int index);
  void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string text,uint reserved);
  void Resolve(IntPtr window,uint flags); void SetPath([MarshalAs(UnmanagedType.LPWStr)] string text);
 }
 public sealed class ShortcutData {public string Target;public string Description;public string Arguments;}
 public static class Links {
  public static void Replace(string temporary,string target) {System.IO.File.Replace(temporary,target,null);}
  public static ShortcutData Read(string file) {
   IShellLinkW link=(IShellLinkW)new ShellLink();
   try {((IPersistFile)link).Load(file,0);var path=new StringBuilder(32768);var description=new StringBuilder(1024);var arguments=new StringBuilder(32768);
    link.GetPath(path,path.Capacity,IntPtr.Zero,4);link.GetDescription(description,description.Capacity);link.GetArguments(arguments,arguments.Capacity);
    return new ShortcutData {Target=path.ToString(),Description=description.ToString(),Arguments=arguments.ToString()};
   }finally{Marshal.FinalReleaseComObject(link);}
  }
  public static void Write(string file,string target,string description) {
   IShellLinkW link=(IShellLinkW)new ShellLink();
   try {link.SetPath(target);link.SetArguments("");link.SetWorkingDirectory(System.IO.Path.GetDirectoryName(target));link.SetIconLocation(target,0);link.SetDescription(description);link.SetShowCmd(1);((IPersistFile)link).Save(file,true);}
   finally{Marshal.FinalReleaseComObject(link);}
  }
 }
}
'@
$existing=$null
if(Test-Path -LiteralPath $options.Shortcut){
  $existing=[VideoCompressionSetup.Links]::Read($options.Shortcut)
  $owned=([String]::Equals([IO.Path]::GetFullPath($existing.Target),[IO.Path]::GetFullPath($options.Target),[StringComparison]::OrdinalIgnoreCase) -and ($existing.Description -ceq $options.Marker -or $existing.Description -ceq $options.LegacyMarker -or $existing.Description -ceq $options.PreviousMarker) -and [String]::IsNullOrWhiteSpace($existing.Arguments))
  if(-not $owned){if($options.Create){throw 'An unrelated or manually created shortcut already uses this name. It was preserved.'};[Console]::Write('Unrelated shortcut preserved.');exit 0}
}
if(-not $options.Create){if($null -ne $existing){Remove-Item -LiteralPath $options.Shortcut -Force;[Console]::Write('Owned shortcut removed.')}else{[Console]::Write('No app shortcut to remove.')};exit 0}
$temporary=Join-Path ([IO.Path]::GetDirectoryName($options.Shortcut)) ('EncBy-'+[Guid]::NewGuid().ToString('N')+'.lnk')
try {
  [VideoCompressionSetup.Links]::Write($temporary,$options.Target,$options.Marker)
  $check=[VideoCompressionSetup.Links]::Read($temporary)
  if(-not [String]::Equals([IO.Path]::GetFullPath($check.Target),[IO.Path]::GetFullPath($options.Target),[StringComparison]::OrdinalIgnoreCase) -or $check.Description -cne $options.Marker -or -not [String]::IsNullOrWhiteSpace($check.Arguments)){throw 'Shortcut verification failed.'}
  if($null -ne $existing){
    $again=[VideoCompressionSetup.Links]::Read($options.Shortcut)
    if(-not [String]::Equals([IO.Path]::GetFullPath($again.Target),[IO.Path]::GetFullPath($options.Target),[StringComparison]::OrdinalIgnoreCase) -or ($again.Description -cne $options.Marker -and $again.Description -cne $options.LegacyMarker -and $again.Description -cne $options.PreviousMarker) -or -not [String]::IsNullOrWhiteSpace($again.Arguments)){throw 'Shortcut changed during setup and was preserved.'}
    [VideoCompressionSetup.Links]::Replace($temporary,$options.Shortcut)
  }else{[IO.File]::Move($temporary,$options.Shortcut)}
  [Console]::Write('App shortcut created and verified.')
} finally {if(Test-Path -LiteralPath $temporary){Remove-Item -LiteralPath $temporary -Force}}
} catch {[Console]::Error.WriteLine($_.Exception.Message);exit 1}
"#.replace("__DATA__",&data);
    let encoded = base64(
        &script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let mut command = Command::new(
        PathBuf::from(windows)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
    );
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-OutputFormat",
        "Text",
        "-EncodedCommand",
        &encoded,
    ]);
    capture(command, Duration::from_secs(30))
}
fn manage_shortcut_location(target: &Path, path: &Path, create: bool) -> Result<String> {
    // Publish/verify the new shortcut first. A conflict retains the old link.
    let message = shortcut_operation(target, path, create)?;
    let parent = path.parent().ok_or("The shortcut folder is unavailable.")?;
    let mut messages = vec![message];
    for name in [PREVIOUS_APP_NAME, LEGACY_APP_NAME] {
        let old_path = parent.join(format!("{name}.lnk"));
        if old_path != path && old_path.exists() {
            let old = shortcut_operation(target, &old_path, false)?;
            messages.push(format!("{name} shortcut: {old}"));
        }
    }
    Ok(messages.join(" "))
}

pub fn manage_shortcuts(
    destination: &Path,
    desktop: bool,
    start_menu: bool,
) -> Result<SetupReport> {
    validate_destination(destination)?;
    let _lock = install_lock(destination)?;
    settle_install(destination)?;
    owned_installation(destination)?;
    let paths = default_paths()?;
    let target = destination.join(EXE_NAME);
    let mut messages = Vec::new();
    for (label, path, create) in [
        ("Desktop", paths.desktop_shortcut, desktop),
        ("Start menu", paths.start_menu_shortcut, start_menu),
    ] {
        match manage_shortcut_location(&target, &path, create) {
            Ok(message) => messages.push(format!("{label}: {message}")),
            Err(problem) => messages.push(format!("{label}: {problem}")),
        }
    }
    Ok(SetupReport {
        messages,
        installed_exe: Some(target),
    })
}
pub fn remove_owned_shortcuts(destination: &Path) -> Result<SetupReport> {
    manage_shortcuts(destination, false, false)
}
fn check_tool(name: &str, args: &[&str]) -> Result<String> {
    let mut command = Command::new(crate::backend::executable(name));
    command.args(args);
    capture(command, Duration::from_secs(15))
}
fn available(version: String, detail: impl Into<String>) -> DependencyStatus {
    DependencyStatus {
        available: true,
        version,
        detail: detail.into(),
    }
}
fn unavailable(problem: String) -> DependencyStatus {
    DependencyStatus {
        available: false,
        version: String::new(),
        detail: problem,
    }
}
fn with_location(mut status: DependencyStatus, name: &str) -> DependencyStatus {
    let command = crate::backend::executable(name);
    status.detail.push_str(&format!(
        " Selected command: {}{}.",
        if command.is_absolute() {
            ""
        } else {
            "PATH lookup: "
        },
        command.display()
    ));
    status
}
pub fn check_dependencies() -> DependencyReport {
    let powershell = match check_tool(
        "pwsh",
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Write($PSVersionTable.PSVersion.ToString())",
        ],
    ) {
        Ok(version) => {
            let numbers: Vec<u32> = version
                .trim()
                .split('.')
                .take(2)
                .map(|part| part.parse().unwrap_or(0))
                .collect();
            if numbers.first().copied().unwrap_or(0) > 7
                || (numbers.first() == Some(&7) && numbers.get(1).copied().unwrap_or(0) >= 2)
            {
                available(
                    version,
                    "PowerShell 7.2 or later is ready for the bundled engine.",
                )
            } else {
                unavailable(format!(
                    "PowerShell {version} found; the bundled engine requires version 7.2 or later."
                ))
            }
        }
        Err(e) => unavailable(e),
    };
    let ffmpeg = match check_tool("ffmpeg", &["-hide_banner", "-version"]) {
        Ok(version) => match check_tool("ffmpeg", &["-hide_banner", "-encoders"]) {
            Ok(encoders) if encoders.split_whitespace().any(|token| token == "libx265") => {
                available(
                    version.lines().next().unwrap_or("FFmpeg").into(),
                    "FFmpeg with the required libx265 HEVC encoder is ready.",
                )
            }
            Ok(_) => unavailable(
                "FFmpeg is present but its build does not include the required libx265 encoder."
                    .into(),
            ),
            Err(e) => unavailable(e),
        },
        Err(e) => unavailable(e),
    };
    let ffprobe = match check_tool("ffprobe", &["-hide_banner", "-version"]) {
        Ok(version) => available(
            version.lines().next().unwrap_or("FFprobe").into(),
            "Media stream analysis is available.",
        ),
        Err(e) => unavailable(e),
    };
    let winget = match check_tool("winget", &["--version"]) {
        Ok(version) => available(
            version,
            "Windows Package Manager is available for optional dependency installation.",
        ),
        Err(e) => unavailable(e),
    };
    DependencyReport {
        powershell: with_location(powershell, "pwsh"),
        ffmpeg: with_location(ffmpeg, "ffmpeg"),
        ffprobe: with_location(ffprobe, "ffprobe"),
        winget: with_location(winget, "winget"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("setup-tests")
                .join(stamp());
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let root = self.0.canonicalize().unwrap();
            let allowed = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("setup-tests")
                .canonicalize()
                .unwrap();
            assert!(root.starts_with(allowed));
            fs::remove_dir_all(&root).unwrap();
        }
    }
    #[test]
    fn known_sha256_and_base64_vectors() {
        assert_eq!(
            hash_reader(&mut &b"abc"[..]).unwrap(),
            "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
        );
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"ab"), "YWI=");
    }
    #[test]
    fn temporary_collisions_preserve_pre_existing_copy_receipt_and_rollback_files() {
        let fixture = Fixture::new();
        let source = fixture.0.join("generated-source.bin");
        fs::write(&source, b"generated app").unwrap();
        let expected = file_hash(&source).unwrap();
        for name in [
            "generated-copy.tmp",
            "generated-receipt.tmp",
            "generated-rollback.tmp",
        ] {
            let path = fixture.0.join(name);
            fs::write(&path, b"unrelated existing bytes").unwrap();
            assert!(TemporaryFile::create(path.clone()).is_err());
            assert!(verified_copy(&source, &path, &expected).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"unrelated existing bytes");
        }
        assert_eq!(fs::read(source).unwrap(), b"generated app");
    }
    #[test]
    fn temporary_cleanup_preserves_a_replacement_and_the_renamed_created_file() {
        let fixture = Fixture::new();
        let path = fixture.0.join("generated-owned.tmp");
        let moved = fixture.0.join("generated-moved.tmp");
        let mut guard = TemporaryFile::create(path.clone()).unwrap();
        guard.writer().write_all(b"owned bytes").unwrap();
        guard.flush().unwrap();
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, b"foreign replacement").unwrap();
        drop(guard);
        assert_eq!(fs::read(path).unwrap(), b"foreign replacement");
        assert_eq!(fs::read(moved).unwrap(), b"owned bytes");
    }
    #[test]
    fn failed_copy_verification_clears_only_the_created_temporary() {
        let fixture = Fixture::new();
        let source = fixture.0.join("generated-source.bin");
        let target = fixture.0.join("generated-copy.tmp");
        fs::write(&source, b"source remains unchanged").unwrap();
        assert!(verified_copy(&source, &target, &"0".repeat(64)).is_err());
        assert!(!target.exists());
        assert_eq!(fs::read(source).unwrap(), b"source remains unchanged");
    }
    #[test]
    fn partial_copy_failure_clears_its_owned_prefix() {
        struct FailingReader(bool);
        impl Read for FailingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.0 {
                    return Err(std::io::Error::other("generated read failure"));
                }
                self.0 = true;
                buffer[..6].copy_from_slice(b"prefix");
                Ok(6)
            }
        }
        let fixture = Fixture::new();
        let path = fixture.0.join("generated-prefix.tmp");
        {
            let mut guard = TemporaryFile::create(path.clone()).unwrap();
            assert!(guard.copy_from(&mut FailingReader(false)).is_err());
        }
        assert!(!path.exists());
    }
    #[test]
    fn shortcut_rebranding_preserves_foreign_links_and_removes_only_exact_managed_legacy() {
        let fixture = Fixture::new();
        let target = fixture.0.join("generated.exe");
        fs::write(&target, b"generated fixture").unwrap();
        let legacy = fixture.0.join(format!("{LEGACY_APP_NAME}.lnk"));
        let current = fixture.0.join(format!("{APP_NAME}.lnk"));
        let previous = fixture.0.join(format!("{PREVIOUS_APP_NAME}.lnk"));
        shortcut_operation_marker(&target, &previous, true, PREVIOUS_SHORTCUT_MARKER).unwrap();
        shortcut_operation_marker(&target, &legacy, true, LEGACY_SHORTCUT_MARKER).unwrap();
        assert!(legacy.exists());
        manage_shortcut_location(&target, &current, true).unwrap();
        assert!(current.exists());
        assert!(!legacy.exists());
        assert!(!previous.exists());
        let foreign = fixture.0.join("other.exe");
        fs::write(&foreign, b"other fixture").unwrap();
        shortcut_operation(&foreign, &legacy, true).unwrap();
        let before = fs::read(&legacy).unwrap();
        manage_shortcut_location(&target, &current, false).unwrap();
        assert!(!current.exists());
        assert_eq!(fs::read(&legacy).unwrap(), before);
    }
    #[test]
    fn rebranding_accepts_existing_verified_installation_records() {
        for name in [LEGACY_APP_NAME, PREVIOUS_APP_NAME] {
            verify_upgrade(name);
        }
    }
    #[test]
    fn in_app_updates_respect_msi_and_legacy_ownership() {
        let fixture = Fixture::new();
        let source = fixture.0.join("new.exe");
        fs::write(&source, b"new").unwrap();
        for marker in ["EncBy.msi-managed", "Video Compression.install.json"] {
            let dir = fixture.0.join(format!("existing-{marker}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(marker), b"marker").unwrap();
            fs::write(dir.join("EncBy.exe"), b"preserved").unwrap();
            if marker == MSI_MARKER {
                assert!(
                    installed_status(&dir)
                        .unwrap()
                        .contains("Windows Installer")
                );
            }
            assert!(install_file(&source, &dir, "new").is_err());
            assert_eq!(fs::read(dir.join("EncBy.exe")).unwrap(), b"preserved");
        }
    }

    fn verify_upgrade(name: &str) {
        let fixture = Fixture::new();
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        fs::write(&source, b"legacy generated application").unwrap();
        install_file(&source, &destination, "legacy").unwrap();
        let mut record = read_record(&destination).unwrap();
        record.product = name.into();
        fs::write(
            destination.join(RECORD_NAME),
            serde_json::to_vec_pretty(&record).unwrap(),
        )
        .unwrap();
        owned_installation(&destination).unwrap();
        fs::write(&source, b"new generated application").unwrap();
        install_file(&source, &destination, "new").unwrap();
        assert_eq!(read_record(&destination).unwrap().product, APP_NAME);
    }
    #[test]
    fn install_update_has_verified_record_and_backup() {
        let fixture = Fixture::new();
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        fs::write(&source, b"original app fixture").unwrap();
        let report = install_file(&source, &destination, "1.0-test").unwrap();
        assert!(report.installed_exe.unwrap().is_file());
        assert!(source.is_file());
        owned_installation(&destination).unwrap();
        let text = fs::read_to_string(destination.join(RECORD_NAME)).unwrap();
        assert!(text.contains("en-GB"));
        assert!(!text.contains("Users"));
        assert!(!text.contains("installed"));
        fs::write(&source, b"updated app fixture").unwrap();
        install_file(&source, &destination, "2.0-test").unwrap();
        assert_eq!(
            fs::read(destination.join(EXE_NAME)).unwrap(),
            b"updated app fixture"
        );
        let backups: Vec<_> = fs::read_dir(&destination)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("EncBy.previous-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read(backups[0].path()).unwrap(),
            b"original app fixture"
        );
    }
    #[test]
    fn a_valid_lowercase_receipt_digest_allows_a_verified_update() {
        let fixture = Fixture::new();
        let source = fixture.0.join("generated-portable.bin");
        let destination = fixture.0.join("generated-install");
        fs::write(&source, b"original generated app").unwrap();
        install_file(&source, &destination, "original").unwrap();
        let mut record = read_record(&destination).unwrap();
        record.sha256 = record.sha256.to_ascii_lowercase();
        fs::write(
            destination.join(RECORD_NAME),
            serde_json::to_vec_pretty(&record).unwrap(),
        )
        .unwrap();
        owned_installation(&destination).unwrap();
        fs::write(&source, b"updated generated app").unwrap();
        install_file(&source, &destination, "updated").unwrap();
        assert_eq!(
            fs::read(destination.join(EXE_NAME)).unwrap(),
            b"updated generated app"
        );
        owned_installation(&destination).unwrap();
        let backups: Vec<_> = fs::read_dir(&destination)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("EncBy.previous-")
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read(backups[0].path()).unwrap(),
            b"original generated app"
        );
        assert_eq!(fs::read(source).unwrap(), b"updated generated app");
    }
    #[test]
    fn unrelated_and_modified_destinations_are_preserved() {
        let fixture = Fixture::new();
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        fs::write(&source, b"app").unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join(EXE_NAME), b"unrelated").unwrap();
        assert!(install_file(&source, &destination, "test").is_err());
        assert_eq!(fs::read(destination.join(EXE_NAME)).unwrap(), b"unrelated");
        fs::remove_file(destination.join(EXE_NAME)).unwrap();
        install_file(&source, &destination, "test").unwrap();
        fs::write(destination.join(EXE_NAME), b"modified").unwrap();
        assert!(install_file(&source, &destination, "test").is_err());
        assert_eq!(fs::read(destination.join(EXE_NAME)).unwrap(), b"modified");
    }
    #[test]
    fn paths_and_open_destination_are_rejected() {
        let fixture = Fixture::new();
        assert!(validate_destination(Path::new("relative")).is_err());
        assert!(validate_destination(&fixture.0.join("NUL")).is_err());
        assert!(validate_destination(&fixture.0.join("bad.")).is_err());
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        fs::write(&source, b"app").unwrap();
        install_file(&source, &destination, "test").unwrap();
        let _guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(destination.join(EXE_NAME))
            .unwrap();
        assert!(install_file(&source, &destination, "update").is_err());
    }
    #[test]
    fn interrupted_executable_publication_completes_matching_receipt_and_rotates_verified_rollback()
    {
        let fixture = Fixture::new();
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        fs::write(&source, b"original").unwrap();
        install_file(&source, &destination, "original").unwrap();
        fs::write(&source, b"next").unwrap();
        install_file(&source, &destination, "next").unwrap();
        let previous = owned_installation(&destination).unwrap();
        let old_backup = destination.join(&previous.rollback.as_ref().unwrap().name);
        let rollback_name = "EncBy.previous-12345-67.exe";
        fs::copy(destination.join(EXE_NAME), destination.join(rollback_name)).unwrap();
        fs::write(&source, b"newest").unwrap();
        let mut next = previous.clone();
        next.version = "newest".into();
        next.sha256 = file_hash(&source).unwrap();
        next.rollback = Some(InstallRollback {
            name: rollback_name.into(),
            sha256: previous.sha256.clone(),
        });
        write_install_json(
            &destination,
            INTENT_NAME,
            &InstallIntent {
                previous: Some(previous),
                next,
            },
            false,
        )
        .unwrap();
        fs::copy(&source, destination.join(EXE_NAME)).unwrap();
        assert!(owned_installation(&destination).is_err());
        settle_install(&destination).unwrap();
        assert_eq!(owned_installation(&destination).unwrap().version, "newest");
        assert_eq!(fs::read(destination.join(rollback_name)).unwrap(), b"next");
        assert!(!old_backup.exists());
        assert!(!destination.join(INTENT_NAME).exists());
    }

    #[test]
    fn reinstalling_identical_bytes_preserves_the_last_distinct_rollback() {
        let fixture = Fixture::new();
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        for bytes in [b"A", b"B"] {
            fs::write(&source, bytes).unwrap();
            install_file(&source, &destination, "same version").unwrap();
        }
        let receipt = fs::read(destination.join(RECORD_NAME)).unwrap();
        let backup = destination.join(
            owned_installation(&destination)
                .unwrap()
                .rollback
                .unwrap()
                .name,
        );
        let other = fixture.0.join("another.exe");
        fs::copy(&source, &other).unwrap();
        for file in [other, destination.join(EXE_NAME)] {
            install_file(&file, &destination, "same version").unwrap();
            assert_eq!(fs::read(destination.join(RECORD_NAME)).unwrap(), receipt);
            assert_eq!(fs::read(&backup).unwrap(), b"A");
            assert_eq!(fs::read(destination.join(EXE_NAME)).unwrap(), b"B");
        }
    }

    #[test]
    fn same_version_install_recovery_keeps_the_rollback_referenced_by_the_receipt() {
        let fixture = Fixture::new();
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        fs::write(&source, b"previous").unwrap();
        install_file(&source, &destination, "previous").unwrap();
        fs::write(&source, b"current").unwrap();
        install_file(&source, &destination, "current").unwrap();

        let previous = owned_installation(&destination).unwrap();
        let old_backup = destination.join(&previous.rollback.as_ref().unwrap().name);
        let backup_name = "EncBy.previous-12345-67.exe";
        let mut next = previous.clone();
        next.rollback = Some(InstallRollback {
            name: backup_name.into(),
            sha256: next.sha256.clone(),
        });
        let intent = InstallIntent {
            previous: Some(previous),
            next,
        };
        write_install_json(&destination, INTENT_NAME, &intent, false).unwrap();

        settle_install(&destination).unwrap();
        assert!(old_backup.is_file());
        assert!(!destination.join(INTENT_NAME).exists());
        assert_ne!(
            owned_installation(&destination)
                .unwrap()
                .rollback
                .unwrap()
                .name,
            backup_name
        );

        fs::copy(destination.join(EXE_NAME), destination.join(backup_name)).unwrap();
        write_install_json(&destination, INTENT_NAME, &intent, false).unwrap();
        settle_install(&destination).unwrap();

        let active = owned_installation(&destination).unwrap().rollback.unwrap();
        assert_eq!(active.name, backup_name);
        assert_eq!(fs::read(destination.join(backup_name)).unwrap(), b"current");
        assert!(!old_backup.exists());
    }

    #[test]
    fn receipt_publication_failure_rolls_back_the_exe() {
        let fixture = Fixture::new();
        let source = fixture.0.join("portable.exe");
        let destination = fixture.0.join("installed");
        fs::write(&source, b"original fixture").unwrap();
        install_file(&source, &destination, "original").unwrap();
        let receipt = destination.join(RECORD_NAME);
        let original_receipt = fs::read(&receipt).unwrap();
        let guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&receipt)
            .unwrap();
        fs::write(&source, b"updated fixture").unwrap();
        let problem = install_file(&source, &destination, "update").unwrap_err();
        assert!(problem.contains("rolled back"), "{problem}");
        drop(guard);
        assert_eq!(
            fs::read(destination.join(EXE_NAME)).unwrap(),
            b"original fixture"
        );
        assert_eq!(fs::read(&receipt).unwrap(), original_receipt);
        owned_installation(&destination).unwrap();
        assert!(fs::read_dir(&destination).unwrap().flatten().all(|entry| {
            !entry.file_name().to_string_lossy().contains(".installing.")
                && !entry.file_name().to_string_lossy().contains(".rollback.")
        }));
    }
    #[test]
    fn shortcuts_are_scoped_and_preserve_unrelated_links() {
        let fixture = Fixture::new();
        let app = fixture.0.join("Video's $app (日本語).exe");
        let shortcut = fixture.0.join("Test shortcut.lnk");
        fs::write(&app, b"shortcut fixture").unwrap();
        shortcut_operation(&app, &shortcut, true).unwrap();
        assert!(shortcut.is_file());
        shortcut_operation(&app, &shortcut, true).unwrap();
        shortcut_operation(&app, &shortcut, false).unwrap();
        assert!(!shortcut.exists());
        // A shortcut owned by another target must survive both create and remove.
        let other = fixture.0.join("other.exe");
        fs::write(&other, b"other").unwrap();
        shortcut_operation(&other, &shortcut, true).unwrap();
        let before = fs::read(&shortcut).unwrap();
        assert!(shortcut_operation(&app, &shortcut, true).is_err());
        shortcut_operation(&app, &shortcut, false).unwrap();
        assert_eq!(fs::read(&shortcut).unwrap(), before);
    }
}

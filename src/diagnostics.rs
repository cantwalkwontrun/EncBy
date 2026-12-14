// Language: en-GB
//! Best-effort local diagnostics for failures that close the interface.
//!
//! Nothing here changes worker control or sends information over the network.
use serde_json::{Value, json};
use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Mutex, Once, TryLockError};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const RETAIN_LOG_BYTES: u64 = MAX_LOG_BYTES / 2;
const MAX_MESSAGE_BYTES: usize = 32 * 1024;
const MAX_BACKTRACE_BYTES: usize = 64 * 1024;
const REPARSE_POINT: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const LOG_NAME: &str = "diagnostics-en-GB.jsonl";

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
    fn GetFileInformationByHandle(file: isize, information: *mut std::ffi::c_void) -> i32;
}

static LOG_LOCK: Mutex<()> = Mutex::new(());
static HOOK_INSTALLED: Once = Once::new();

/// Install once during startup. The existing hook still receives each panic.
pub fn install_hook() {
    // Rust does not allow changing a hook from a panicking thread.
    if std::thread::panicking() {
        return;
    }
    HOOK_INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |information| {
            let message = information.to_string();
            let backtrace = Backtrace::force_capture().to_string();
            write_record("panic", &message, Some(&backtrace));
            previous(information);
        }));
    });
}

/// Record a local diagnostic. An unavailable or busy log never interrupts work.
pub fn record(stage: &str, message: &str) {
    write_record(stage, message, None);
}

fn write_record(stage: &str, message: &str, backtrace: Option<&str>) {
    // A panic can arrive while another thread is logging. Never wait on it, or
    // recursively panic because a previous writer poisoned the mutex.
    let _guard = match LOG_LOCK.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    let mut entry = json!({
        "Language": "en-GB",
        "Version": env!("CARGO_PKG_VERSION"),
        "TimestampUtcEpochSeconds": timestamp,
        "Stage": limited(stage, 1024),
        "Message": limited(message, MAX_MESSAGE_BYTES),
    });
    if let Some(backtrace) = backtrace {
        entry["Backtrace"] = Value::String(limited(backtrace, MAX_BACKTRACE_BYTES));
    }
    for directory in directories() {
        if append_entry(&directory, &entry).is_ok() {
            break;
        }
    }
}

fn directories() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    // This override allows isolated synthetic crash tests. Relative paths are
    // deliberately ignored rather than interpreting them against user media.
    if let Some(path) = std::env::var_os("VIDEO_COMPRESSION_DIAGNOSTIC_DIR") {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            candidates.push(path);
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        if local.is_absolute() {
            candidates.push(local.join(crate::APP_NAME).join("diagnostics"));
        }
    }
    let temporary = std::env::temp_dir();
    if temporary.is_absolute() {
        candidates.push(temporary.join(crate::APP_NAME).join("diagnostics"));
    }
    candidates
}

fn limited(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit.saturating_sub(" [truncated]".len());
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let mut result = text.get(..end).unwrap_or_default().to_owned();
    result.push_str(" [truncated]");
    result
}

fn pin_directories(directory: &Path) -> io::Result<Vec<File>> {
    if !directory.is_absolute()
        || directory.as_os_str().encode_wide().any(|unit| unit == 0)
        || directory
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        || matches!(directory.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_)))
    {
        return Err(io::Error::other(
            "Diagnostic directories must be absolute ordinary paths.",
        ));
    }
    let mut ancestors: Vec<_> = directory.ancestors().collect();
    ancestors.reverse();
    let mut pins = Vec::new();
    for ancestor in ancestors {
        let open = || {
            OpenOptions::new()
                .access_mode(0)
                .share_mode(1)
                .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
                .open(ancestor)
        };
        let pin = match open() {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Create one level at a time while its parent remains pinned.
                match fs::create_dir(ancestor) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                open()?
            }
            Err(error) => return Err(error),
        };
        let metadata = pin.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & REPARSE_POINT != 0 {
            return Err(io::Error::other(
                "Diagnostic directories must not use links or junctions.",
            ));
        }
        pins.push(pin);
    }
    Ok(pins)
}

fn verify_log_handle(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE_POINT != 0 {
        return Err(io::Error::other(
            "The diagnostic log must be an ordinary file.",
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
        return Err(io::Error::last_os_error());
    }
    if information.links != 1 {
        return Err(io::Error::other(
            "The diagnostic log must not have other hardlink names.",
        ));
    }
    Ok(())
}

fn append_entry(directory: &Path, entry: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(entry).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_LOG_BYTES {
        return Err(io::Error::other("Diagnostic entry is too large."));
    }
    // Retain the exact ordinary directory handles until writing is complete.
    // No pathname-only check may be used before opening the final log.
    let _pins = pin_directories(directory)?;
    let path = directory.join(LOG_NAME);
    // Exclude other writers during compaction and append, including another app
    // instance. A competing writer simply uses the fallback location or skips.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(&path)?;
    // Hardlinks are not reparse points. Refuse them before any append, recovery
    // or compaction could alter the contents of another name for this file.
    verify_log_handle(&file)?;
    let length = file.metadata()?.len();
    if length.saturating_add(bytes.len() as u64) > MAX_LOG_BYTES {
        // Keep recent whole JSON lines in the same file. No backup collection
        // accumulates, and even an unexpectedly large existing log is bounded.
        let offset = length.saturating_sub(RETAIN_LOG_BYTES);
        file.seek(SeekFrom::Start(offset))?;
        let mut recent = Vec::new();
        (&mut file)
            .take(RETAIN_LOG_BYTES)
            .read_to_end(&mut recent)?;
        if offset > 0 {
            if let Some(newline) = recent.iter().position(|byte| *byte == b'\n') {
                recent.drain(..=newline);
            } else {
                recent.clear();
            }
        }
        // A process termination can leave a partial final line. Do not join it
        // to the next entry or retain it as though it were complete JSON.
        if let Some(newline) = recent.iter().rposition(|byte| *byte == b'\n') {
            recent.truncate(newline + 1);
        } else {
            recent.clear();
        }
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&recent)?;
    } else {
        if length > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0_u8; 1];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                let offset = length.saturating_sub(RETAIN_LOG_BYTES);
                file.seek(SeekFrom::Start(offset))?;
                let mut tail = Vec::new();
                (&mut file).take(RETAIN_LOG_BYTES).read_to_end(&mut tail)?;
                let complete_length = tail
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map(|newline| offset + newline as u64 + 1)
                    .unwrap_or(0);
                file.set_len(complete_length)?;
            }
        }
        file.seek(SeekFrom::End(0))?;
    }
    file.write_all(&bytes)?;
    file.sync_data()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_directory(label: &str) -> io::Result<PathBuf> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "video-compression-diagnostic-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&directory)?;
        Ok(directory)
    }

    #[test]
    fn diagnostic_hardlink_target_is_preserved() -> io::Result<()> {
        let directory = test_directory("hardlink")?;
        let target = directory.join("unrelated-synthetic-file.txt");
        let path = directory.join(LOG_NAME);
        // A partial line also exercises the recovery path that previously
        // truncated the hardlinked target before appending diagnostics.
        let original = b"Synthetic content that must remain unchanged.";
        fs::write(&target, original)?;
        fs::hard_link(&target, &path)?;
        let result = append_entry(
            &directory,
            &json!({"Language":"en-GB","Message":"Synthetic entry"}),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&target)?, original);
        assert_eq!(fs::read(&path)?, original);
        fs::remove_file(path)?;
        fs::remove_file(target)?;
        fs::remove_dir(directory)
    }

    #[test]
    fn diagnostic_junction_is_rejected_without_writing_target() -> io::Result<()> {
        use std::os::windows::process::CommandExt;
        let directory = test_directory("junction")?;
        let target = directory.join("target");
        let junction = directory.join("junction");
        fs::create_dir(&target)?;
        let output = std::process::Command::new("cmd.exe")
            .creation_flags(0x0800_0000)
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()?;
        assert!(
            output.status.success(),
            "Cannot create the synthetic junction: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            append_entry(
                &junction,
                &json!({"Language":"en-GB","Message":"Synthetic entry"})
            )
            .is_err()
        );
        assert!(!target.join(LOG_NAME).exists());
        fs::remove_dir(junction)?;
        fs::remove_dir(target)?;
        fs::remove_dir(directory)
    }

    #[test]
    fn diagnostic_directory_pins_prevent_path_replacement() -> io::Result<()> {
        let directory = test_directory("pins")?;
        let nested = directory.join("one").join("two");
        let renamed = directory.join("replacement");
        let pins = pin_directories(&nested)?;
        assert!(fs::rename(nested.parent().unwrap(), &renamed).is_err());
        drop(pins);
        fs::rename(nested.parent().unwrap(), &renamed)?;
        fs::remove_dir(renamed.join("two"))?;
        fs::remove_dir(renamed)?;
        fs::remove_dir(directory)
    }

    #[test]
    fn diagnostic_log_is_valid_utf8_bounded_and_keeps_latest_entry() -> io::Result<()> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "video-compression-diagnostic-test-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir(&directory)?;
        let path = directory.join(LOG_NAME);
        let line =
            serde_json::to_vec(&json!({"Language":"en-GB","Message":"Old synthetic entry £"}))
                .map_err(io::Error::other)?;
        let mut old = Vec::new();
        while old.len() as u64 <= MAX_LOG_BYTES {
            old.extend_from_slice(&line);
            old.push(b'\n');
        }
        fs::write(&path, old)?;
        let entry = json!({"Language":"en-GB","Version":env!("CARGO_PKG_VERSION"),"TimestampUtcEpochSeconds":0,"Stage":"test","Message":limited(&"£".repeat(MAX_MESSAGE_BYTES),MAX_MESSAGE_BYTES)});
        append_entry(&directory, &entry)?;
        let saved = fs::read_to_string(&path)?;
        assert!(saved.len() as u64 <= MAX_LOG_BYTES);
        let mut latest = Value::Null;
        for line in saved.lines() {
            latest = serde_json::from_str(line).map_err(io::Error::other)?;
        }
        assert_eq!(latest, entry);
        assert_eq!(latest["Language"], "en-GB");
        assert!(
            latest["Message"]
                .as_str()
                .is_some_and(|message| message.len() <= MAX_MESSAGE_BYTES
                    && message.ends_with(" [truncated]"))
        );
        OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"{\"incomplete\":")?;
        append_entry(&directory, &entry)?;
        let recovered = fs::read_to_string(&path)?;
        for line in recovered.lines() {
            let _: Value = serde_json::from_str(line).map_err(io::Error::other)?;
        }
        fs::remove_file(path)?;
        fs::remove_dir(directory)
    }
}

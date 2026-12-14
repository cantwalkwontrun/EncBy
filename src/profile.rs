// Language: en-GB
//! Promote a verified snapshot once. Never merge two working queues or move media.
use std::{
    collections::BTreeMap,
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    },
};

const LEGACY: &str = "VideoCompression";
const READY: &str = ".encby-profile-v1";
const WELCOME: &str = ".welcome-pending";
type Result<T> = std::result::Result<T, String>;
type Snapshot = BTreeMap<PathBuf, Option<String>>;

fn legacy_running() -> Result<bool> {
    // A running older executable may still be writing checkpoints to the previous directory.
    unsafe {
        let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if handle == INVALID_HANDLE_VALUE {
            return Err("Could not check for running legacy copies. Try again.".into());
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = Process32FirstW(handle, &mut entry);
        while found != 0 {
            let n = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..n]);
            if entry.th32ProcessID != std::process::id()
                && [
                    "Video Compression.exe",
                    "video-compression.exe",
                    "Media Foundry.exe",
                ]
                .iter()
                .any(|old| name.eq_ignore_ascii_case(old))
            {
                CloseHandle(handle);
                return Ok(true);
            }
            found = Process32NextW(handle, &mut entry);
        }
        let reason = io::Error::last_os_error();
        CloseHandle(handle);
        if reason.raw_os_error() != Some(18) {
            return Err(format!("Cannot check running applications. {reason}"));
        }
    }
    Ok(false)
}

fn failure(e: io::Error) -> String {
    format!("Could not prepare EncBy app data. {e}")
}
fn snapshot(root: &Path) -> Result<Snapshot> {
    let mut items = Snapshot::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(relative) = dirs.pop() {
        let dir = root.join(&relative);
        let _pins = crate::preferences::pin_directories(&dir, false)?
            .ok_or("Profile changed during migration.")?;
        for entry in fs::read_dir(dir).map_err(failure)? {
            let entry = entry.map_err(failure)?;
            let name = relative.join(entry.file_name());
            let info = entry.metadata().map_err(failure)?;
            if info.file_attributes() & 0x400 != 0 {
                return Err("A linked folder or file in the existing profile needs review before migration.".into());
            }
            if info.is_dir() {
                dirs.push(name.clone());
                items.insert(name, None);
            } else {
                items.insert(name, Some(crate::setup::file_hash(&entry.path())?));
            }
        }
    }
    Ok(items)
}

pub(crate) fn publish(local: &Path, busy: impl Fn() -> Result<bool>) -> Result<bool> {
    let _local = crate::preferences::pin_directories(local, true)?;
    let old = local.join(LEGACY);
    let new = local.join(crate::APP_NAME);
    let existing = crate::preferences::pin_directories(&new, false)?;
    if existing.is_some() && new.join(READY).try_exists().map_err(failure)? {
        return new.join(WELCOME).try_exists().map_err(failure);
    }
    let old_pins = crate::preferences::pin_directories(&old, false)?;
    if existing.is_some() {
        if old_pins.is_some() {
            return Err("Both EncBy and VideoCompression contain unrecognised profile locations. Keep both folders intact and review them before continuing.".into());
        }
        return Ok(!new
            .join("settings-en-GB.json")
            .try_exists()
            .map_err(failure)?
            && !new.join("batches").try_exists().map_err(failure)?
            && !new.join(".welcome-done").try_exists().map_err(failure)?);
    }
    if old_pins.is_some() && busy()? {
        return Err("Exit the previous app from its notification icon before migrating settings and saved batches.".into());
    }
    let source = if old_pins.is_some() {
        snapshot(&old)?
    } else {
        Snapshot::new()
    };
    let welcome = !source.contains_key(Path::new("settings-en-GB.json"))
        && !source.contains_key(Path::new("batches"));
    let temp = local.join(format!(
        ".EncBy-migration-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir(&temp).map_err(failure)?;
    let result = (|| {
        let pins = crate::preferences::pin_directories(&temp, false)?
            .ok_or("Migration folder disappeared.")?;
        for (name, hash) in &source {
            let target = temp.join(name);
            if hash.is_some() {
                let mut input = fs::File::open(old.join(name)).map_err(failure)?;
                let mut output = fs::File::create_new(target).map_err(failure)?;
                io::copy(&mut input, &mut output).map_err(failure)?;
                output.sync_all().map_err(failure)?;
            } else {
                fs::create_dir(target).map_err(failure)?;
            }
        }
        if snapshot(&temp)? != source
            || (old_pins.is_some() && (busy()? || snapshot(&old)? != source))
        {
            return Err("The previous profile changed during migration. Close older versions and try again.".into());
        }
        if welcome {
            fs::File::create_new(temp.join(WELCOME)).map_err(failure)?;
        }
        fs::File::create_new(temp.join(READY))
            .map_err(failure)?
            .sync_all()
            .map_err(failure)?;
        drop(pins);
        // On Windows a directory rename cannot replace an existing destination.
        fs::rename(&temp, &new).map_err(failure)?;
        Ok(welcome)
    })();
    if result.is_err() {
        // Remove only the files created for this snapshot. Never recursively remove a profile.
        for (name, hash) in source.iter().rev() {
            if hash.is_none() {
                let _ = fs::remove_dir(temp.join(name));
            } else {
                let _ = fs::remove_file(temp.join(name));
            }
        }
        for marker in [WELCOME, READY] {
            let _ = fs::remove_file(temp.join(marker));
        }
        let _ = fs::remove_dir(temp);
    }
    result
}

pub(crate) fn prepare() -> Result<bool> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("Windows local app data is unavailable.")?;
    publish(Path::new(&base), legacy_running)
}

pub(crate) fn finished() -> Result<()> {
    let root = crate::preferences::data_root()?;
    let _guard =
        crate::preferences::pin_directories(&root, false)?.ok_or("Profile unavailable.")?;
    if root.join(WELCOME).try_exists().map_err(failure)? {
        fs::remove_file(root.join(WELCOME)).map_err(failure)?;
    } else if !root.join(READY).exists() && !root.join(".welcome-done").exists() {
        fs::File::create_new(root.join(".welcome-done")).map_err(failure)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "encby-promotion-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn legacy(&self) -> PathBuf {
            let legacy = self.0.join(LEGACY);
            fs::create_dir_all(legacy.join("batches/example")).unwrap();
            fs::write(legacy.join("settings-en-GB.json"), b"old preferences").unwrap();
            fs::write(
                legacy.join("batches/example/checkpoint.json"),
                b"old checkpoint",
            )
            .unwrap();
            legacy
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn fresh_user_gets_wizard_until_finished() {
        let root = Temp::new();
        assert!(publish(&root.0, || Ok(false)).unwrap());
        assert!(publish(&root.0, || Ok(false)).unwrap());
        let profile = root.0.join(crate::APP_NAME);
        assert!(!profile.join("settings-en-GB.json").exists());
        fs::remove_file(profile.join(WELCOME)).unwrap();
        assert!(!publish(&root.0, || Ok(false)).unwrap());
    }
    #[test]
    fn checkpoint_is_copied_once_and_reruns_keep_new_edits() {
        let root = Temp::new();
        let old = root.legacy();
        let original = snapshot(&old).unwrap();
        assert!(!publish(&root.0, || Ok(false)).unwrap());
        let new = root.0.join(crate::APP_NAME);
        let mut copied = snapshot(&new).unwrap();
        assert!(copied.remove(Path::new(READY)).is_some());
        assert_eq!(copied, original);
        let file = new.join("settings-en-GB.json");
        fs::write(&file, b"newer").unwrap();
        assert!(!publish(&root.0, || Ok(false)).unwrap());
        assert_eq!(fs::read(file).unwrap(), b"newer");
        assert_eq!(snapshot(&old).unwrap(), original);
    }
    #[test]
    fn busy_and_changed_profiles_cannot_publish_partial_copies() {
        let root = Temp::new();
        let old = root.legacy();
        assert!(publish(&root.0, || Ok(true)).is_err());
        let count = std::cell::Cell::new(0);
        assert!(
            publish(&root.0, || {
                if count.replace(1) == 1 {
                    fs::write(old.join("settings-en-GB.json"), b"late edit").unwrap();
                }
                Ok(false)
            })
            .is_err()
        );
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
        assert!(!publish(&root.0, || Ok(false)).unwrap());
    }
    #[test]
    fn conflicting_profiles_preserve_both_copies() {
        let root = Temp::new();
        root.legacy();
        let new = root.0.join(crate::APP_NAME);
        fs::create_dir(&new).unwrap();
        fs::write(new.join("settings-en-GB.json"), b"independent").unwrap();
        let before = snapshot(&root.0).unwrap();
        assert!(publish(&root.0, || Ok(false)).is_err());
        assert_eq!(snapshot(&root.0).unwrap(), before);
    }
}

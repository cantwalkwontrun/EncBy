// Language: en-GB
//! Remove only empty output folders whose creation and identity were recorded.
use serde::{Deserialize, Serialize};
use std::os::windows::{
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::{
    cmp,
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

type Result<T> = std::result::Result<T, String>;
const REPARSE: u32 = 0x400;
const RECORD_LIMIT: u64 = 64 * 1024;
const CANDIDATE_LIMIT: usize = 100_000;
/// Media return success and optional directory cleanup are reported separately.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CleanupReport {
    pub removed: usize,
    pub stale_records_retired: usize,
    pub retained_nonempty: usize,
    pub retained_busy: usize,
    pub retained_changed: usize,
    pub unreadable_records: usize,
    pub untracked: bool,
    pub interrupted: bool,
}
impl CleanupReport {
    pub(crate) fn requires_review(&self) -> bool {
        self.retained_busy > 0
            || self.retained_changed > 0
            || self.unreadable_records > 0
            || self.interrupted
    }
    pub(crate) fn summary(&self) -> String {
        let mut parts = vec![format!(
            "Folder cleanup: {} empty app-created folders removed",
            self.removed
        )];
        if self.stale_records_retired > 0 {
            parts.push(format!(
                "{} stale ownership records retired",
                self.stale_records_retired
            ));
        }
        if self.retained_nonempty > 0 {
            parts.push(format!(
                "{} folders retained because they contain other items",
                self.retained_nonempty
            ));
        }
        if self.retained_busy > 0 {
            parts.push(format!("{} folders or records retained because access is unavailable; retry cleanup after other work closes",self.retained_busy));
        }
        if self.retained_changed > 0 {
            parts.push(format!(
                "{} folders retained because their identity changed",
                self.retained_changed
            ));
        }
        if self.unreadable_records > 0 {
            parts.push(format!(
                "{} ownership records could not be verified and were retained",
                self.unreadable_records
            ));
        }
        if self.untracked {
            parts.push("Folders without verified creation records are retained".into());
        }
        if self.interrupted {
            parts.push(
                "Cleanup was interrupted and can be retried without moving media again".into(),
            );
        }
        parts.join(". ") + "."
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Record {
    language: String,
    schema: u32,
    output_root: PathBuf,
    path: PathBuf,
    volume_serial: u32,
    file_index_high: u32,
    file_index_low: u32,
    creation_time_high: u32,
    creation_time_low: u32,
}
#[repr(C)]
#[derive(Default)]
struct FileInformation {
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
#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "GetFileInformationByHandle"]
    fn directory_information(file: isize, info: *mut std::ffi::c_void) -> i32;
    #[link_name = "SetFileInformationByHandle"]
    fn set_directory_information(
        file: isize,
        class: u32,
        info: *const std::ffi::c_void,
        size: u32,
    ) -> i32;
    fn CompareStringOrdinal(
        first: *const u16,
        first_length: i32,
        second: *const u16,
        second_length: i32,
        ignore_case: i32,
    ) -> i32;
}
fn info(file: &File) -> Result<FileInformation> {
    let mut result = FileInformation::default();
    if unsafe {
        directory_information(
            file.as_raw_handle() as isize,
            (&mut result as *mut FileInformation).cast(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(result)
}
fn ordinary_record(file: &File) -> Result<()> {
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let data = info(file)?;
    if !meta.is_file()
        || meta.file_attributes() & REPARSE != 0
        || data.links != 1
        || (data.index_low == 0 && data.index_high == 0)
    {
        return Err("Invalid ownership record".into());
    }
    Ok(())
}
fn equal(first: &Path, second: &Path) -> bool {
    crate::backend::sample_path_equal(first, second).unwrap_or(false)
}
fn strictly_below(child: &Path, root: &Path) -> bool {
    !equal(child, root)
        && child
            .ancestors()
            .skip(1)
            .any(|ancestor| equal(ancestor, root))
}
fn valid_record(record: &Record) -> bool {
    record.language == "en-GB"
        && record.schema == 1
        && (record.file_index_high != 0 || record.file_index_low != 0)
        && (record.creation_time_high != 0 || record.creation_time_low != 0)
        && equal(&record.path, &record.path)
        && equal(&record.output_root, &record.output_root)
        && strictly_below(&record.path, &record.output_root)
}
/// Windows ordinal comparison avoids Unicode case-expansion collisions.
struct OrdinalPath(Vec<u16>);
impl PartialEq for OrdinalPath {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == cmp::Ordering::Equal
    }
}
impl Eq for OrdinalPath {}
impl Ord for OrdinalPath {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        match unsafe {
            CompareStringOrdinal(
                self.0.as_ptr(),
                self.0.len() as i32,
                other.0.as_ptr(),
                other.0.len() as i32,
                1,
            )
        } {
            1 => cmp::Ordering::Less,
            2 => cmp::Ordering::Equal,
            3 => cmp::Ordering::Greater,
            _ => self.0.cmp(&other.0),
        }
    }
}
impl PartialOrd for OrdinalPath {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}
fn path_key(path: &Path) -> Result<OrdinalPath> {
    Ok(OrdinalPath(
        crate::backend::sample_path_key(path)?
            .encode_utf16()
            .collect(),
    ))
}
fn output_ancestors(outputs: &[PathBuf]) -> Result<BTreeSet<OrdinalPath>> {
    let mut index = BTreeSet::new();
    for output in outputs {
        path_key(output)?;
        for ancestor in output.ancestors().skip(1) {
            index.insert(path_key(ancestor)?);
        }
    }
    Ok(index)
}
fn has_untracked_outputs(outputs: &[PathBuf], covered: &BTreeSet<OrdinalPath>) -> Result<bool> {
    let mut checked = BTreeSet::new();
    for output in outputs {
        let parent = output.parent().ok_or("Returned output has no parent")?;
        if !checked.insert(path_key(parent)?) {
            continue;
        }
        let mut tracked = false;
        for ancestor in parent.ancestors() {
            if covered.contains(&path_key(ancestor)?) {
                tracked = true;
                break;
            }
        }
        if !tracked {
            return Ok(true);
        }
    }
    Ok(false)
}
fn read_record(path: &Path, cancelled: &AtomicBool) -> Result<(Record, File)> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("Invalid ownership record name")?;
    let body = name
        .strip_prefix("owned-")
        .and_then(|v| v.strip_suffix(".json"))
        .ok_or("Invalid ownership record name")?;
    let (guid, digest) = body
        .rsplit_once('-')
        .ok_or("Invalid ownership record name")?;
    if guid.len() != 32
        || !guid.bytes().all(|v| v.is_ascii_hexdigit())
        || digest.len() != 64
        || !digest.bytes().all(|v| v.is_ascii_hexdigit())
    {
        return Err("Invalid ownership record name".into());
    }
    let mut file = OpenOptions::new()
        .access_mode(0x8001_0000)
        .share_mode(1)
        .custom_flags(0x0020_0000)
        .open(path)
        .map_err(|e| e.to_string())?;
    ordinary_record(&file)?;
    if file.metadata().map_err(|e| e.to_string())?.len() > RECORD_LIMIT {
        return Err("Ownership record too large".into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if !crate::backend::hash_reader(&mut bytes.as_slice(), cancelled, |_| {})?
        .eq_ignore_ascii_case(digest)
    {
        return Err("Ownership record checksum mismatch".into());
    }
    let record = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok((record, file))
}
fn retire_record(file: &File) -> Result<()> {
    let disposition = 1u8;
    if unsafe {
        set_directory_information(
            file.as_raw_handle() as isize,
            4,
            (&disposition as *const u8).cast(),
            1,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}
#[derive(Debug, PartialEq, Eq)]
enum Removal {
    Removed,
    Absent,
    Nonempty,
    Busy,
    Changed,
}
/// Pin the nearest existing ancestor, then recheck absence. Only evidence is
/// retired on this path; no directory or media is deleted.
fn confirmed_absent(path: &Path) -> Result<bool> {
    for ancestor in path.ancestors().skip(1) {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let _pins = crate::backend::sample_pin_directories(ancestor)?;
                return match fs::symlink_metadata(path) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
                    Ok(_) => Ok(false),
                    Err(error) => Err(error.to_string()),
                };
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(false)
}
/// Deletion uses the exact inspected handle; it never recursively removes media.
fn remove_if_owned_empty(record: &Record) -> Result<Removal> {
    match fs::symlink_metadata(&record.path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(if confirmed_absent(&record.path)? {
                Removal::Absent
            } else {
                Removal::Busy
            });
        }
        Err(_) => return Ok(Removal::Busy),
        Ok(_) => {}
    }
    let parent = record
        .path
        .parent()
        .ok_or("Owned output folder has no parent")?;
    let _parent_pins = match crate::backend::sample_pin_directories(parent) {
        Ok(pins) => pins,
        Err(_) => return Ok(Removal::Busy),
    };
    let file = match OpenOptions::new()
        .access_mode(0x0001_0080)
        .share_mode(7)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(&record.path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Removal::Absent),
        Err(_) => return Ok(Removal::Busy),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let actual = info(&file)?;
    if !meta.is_dir()
        || meta.file_attributes() & REPARSE != 0
        || actual.attributes & REPARSE != 0
        || actual.volume != record.volume_serial
        || actual.index_high != record.file_index_high
        || actual.index_low != record.file_index_low
        || actual.creation[0] != record.creation_time_low
        || actual.creation[1] != record.creation_time_high
    {
        return Ok(Removal::Changed);
    }
    let disposition = 1u8;
    if unsafe {
        set_directory_information(
            file.as_raw_handle() as isize,
            4,
            (&disposition as *const u8).cast(),
            1,
        )
    } == 0
    {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(145) => Ok(Removal::Nonempty),
            Some(5) | Some(32) | Some(33) => Ok(Removal::Busy),
            _ => Err(error.to_string()),
        };
    }
    Ok(Removal::Removed)
}
/// Only a successful verified move (or its validated receipt) grants directory
/// cleanup eligibility. The ordinal ancestor index is built once, then each
/// record is inspected once; only one candidate record handle is retained.
pub(crate) fn cleanup(
    work: &Path,
    returned_outputs: &[PathBuf],
    cancelled: &AtomicBool,
) -> Result<CleanupReport> {
    let mut report = CleanupReport::default();
    if returned_outputs.is_empty() {
        return Ok(report);
    }
    if cancelled.load(Ordering::Acquire) {
        report.interrupted = true;
        return Ok(report);
    }
    let ancestors = output_ancestors(returned_outputs)?;
    let ledger = work.join("owned-output-directories");
    match fs::symlink_metadata(&ledger) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            report.untracked = true;
            return Ok(report);
        }
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    let _pins = crate::backend::sample_pin_directories(&ledger)?;
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&ledger).map_err(|e| e.to_string())? {
        if cancelled.load(Ordering::Acquire) {
            report.interrupted = true;
            break;
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let (record, _file) = match read_record(&entry.path(), cancelled) {
            Ok(value) => value,
            Err(_) => {
                report.unreadable_records += 1;
                continue;
            }
        };
        if !valid_record(&record) {
            report.unreadable_records += 1;
            continue;
        }
        if ancestors.contains(&path_key(&record.path)?) {
            if candidates.len() >= CANDIDATE_LIMIT {
                return Err(
                    "Too many matching ownership records; empty folders were retained.".into(),
                );
            }
            candidates.push((record, entry.path()));
        }
    }
    let covered = candidates
        .iter()
        .map(|(record, _)| path_key(&record.path))
        .collect::<Result<BTreeSet<_>>>()?;
    report.untracked = has_untracked_outputs(returned_outputs, &covered)?;
    candidates.sort_by_key(|(record, _)| cmp::Reverse(record.path.components().count()));
    for (candidate, record_path) in &candidates {
        if cancelled.load(Ordering::Acquire) {
            report.interrupted = true;
            break;
        }
        // Reopen and fully revalidate the immutable record just before use.
        let (current, record_file) = match read_record(record_path, cancelled) {
            Ok(value) => value,
            Err(_) => {
                report.unreadable_records += 1;
                continue;
            }
        };
        if current != *candidate {
            report.unreadable_records += 1;
            continue;
        }
        match remove_if_owned_empty(candidate) {
            Ok(Removal::Removed) => {
                report.removed += 1;
                if retire_record(&record_file).is_err() {
                    report.retained_busy += 1;
                }
            }
            Ok(Removal::Absent) => {
                if retire_record(&record_file).is_ok() {
                    report.stale_records_retired += 1;
                } else {
                    report.retained_busy += 1;
                }
            }
            Ok(Removal::Nonempty) => report.retained_nonempty += 1,
            Ok(Removal::Busy) => report.retained_busy += 1,
            Ok(Removal::Changed) => report.retained_changed += 1,
            Err(_) => report.retained_busy += 1,
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        sync::atomic::AtomicU64,
        time::{SystemTime, UNIX_EPOCH},
    };
    static ID: AtomicU64 = AtomicU64::new(0);
    struct Fixture {
        root: PathBuf,
        work: PathBuf,
        output: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let id = ID.fetch_add(1, Ordering::Relaxed);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "generated-folder-cleanup-{}-{stamp}-{id}",
                std::process::id()
            ));
            let work = root.join("work");
            let output = root.join("output");
            fs::create_dir_all(work.join("owned-output-directories")).unwrap();
            fs::create_dir_all(&output).unwrap();
            Self { root, work, output }
        }
        fn record(&self, path: &Path, root: &Path, alter_identity: bool) -> PathBuf {
            let file = OpenOptions::new()
                .access_mode(0)
                .share_mode(7)
                .custom_flags(0x0200_0000 | 0x0020_0000)
                .open(path)
                .unwrap();
            let identity = info(&file).unwrap();
            let bytes=serde_json::to_vec(&json!({"Language":"en-GB","Schema":1,"OutputRoot":root,"Path":path,
                "VolumeSerial":identity.volume ^ u32::from(alter_identity),"FileIndexHigh":identity.index_high,"FileIndexLow":identity.index_low,
                "CreationTimeHigh":identity.creation[1],"CreationTimeLow":identity.creation[0]})).unwrap();
            let digest =
                crate::backend::hash_reader(&mut bytes.as_slice(), &AtomicBool::new(false), |_| {})
                    .unwrap();
            let id = ID.fetch_add(1, Ordering::Relaxed);
            let file = self
                .work
                .join("owned-output-directories")
                .join(format!("owned-{id:032x}-{digest}.json"));
            fs::write(&file, bytes).unwrap();
            file
        }
        fn clean(&self, outputs: &[PathBuf]) -> usize {
            cleanup(&self.work, outputs, &AtomicBool::new(false))
                .unwrap()
                .removed
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let parent = std::env::temp_dir();
            if self.root.parent() == Some(parent.as_path())
                && self
                    .root
                    .file_name()
                    .is_some_and(|v| v.to_string_lossy().starts_with("generated-folder-cleanup-"))
            {
                let _ = fs::remove_dir_all(&self.root);
            }
        }
    }
    #[test]
    fn removes_only_owned_empty_descendants_of_returned_output_deepest_first() {
        let f = Fixture::new();
        let root = f.output.join("root");
        let child = root.join("nested");
        let other = f.output.join("other");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(&other).unwrap();
        let root_record = f.record(&root, &f.output, false);
        let child_record = f.record(&child, &f.output, false);
        let other_record = f.record(&other, &f.output, false);
        assert_eq!(f.clean(&[child.join("returned.mkv")]), 2);
        assert!(!root.exists());
        assert!(f.output.is_dir() && other.is_dir());
        assert!(!root_record.exists() && !child_record.exists() && other_record.exists());
    }
    #[test]
    fn preserves_preexisting_parent_nonempty_and_unknown_directories() {
        let f = Fixture::new();
        let owned = f.output.join("owned");
        let unknown = owned.join("unknown");
        fs::create_dir_all(&unknown).unwrap();
        f.record(&f.output, &f.output, false);
        f.record(&owned, &f.output, false);
        assert_eq!(f.clean(&[unknown.join("returned.mkv")]), 0);
        assert!(f.output.is_dir() && owned.is_dir() && unknown.is_dir());
        fs::remove_dir(&unknown).unwrap();
        fs::write(owned.join("user-data"), b"retained").unwrap();
        assert_eq!(f.clean(&[owned.join("returned.mkv")]), 0);
        assert!(owned.join("user-data").exists());
    }
    #[test]
    fn identity_mismatch_tampering_and_cancellation_never_delete() {
        let f = Fixture::new();
        let a = f.output.join("a");
        let b = f.output.join("b");
        let c = f.output.join("c");
        for path in [&a, &b, &c] {
            fs::create_dir(path).unwrap();
        }
        f.record(&a, &f.output, true);
        let tampered = f.record(&b, &f.output, false);
        fs::write(tampered, b"modified").unwrap();
        f.record(&c, &f.output, false);
        assert_eq!(
            f.clean(&[a.join("returned.mkv"), b.join("returned.mkv")]),
            0
        );
        assert!(a.is_dir() && b.is_dir());
        assert_eq!(
            cleanup(&f.work, &[c.join("returned.mkv")], &AtomicBool::new(true))
                .unwrap()
                .removed,
            0
        );
        assert!(c.is_dir());
    }
    #[test]
    fn ledger_without_an_app_return_cannot_authorise_cleanup() {
        let f = Fixture::new();
        let child = f.output.join("owned");
        fs::create_dir(&child).unwrap();
        f.record(&child, &f.output, false);
        assert_eq!(f.clean(&[]), 0);
        assert!(child.is_dir());
    }
    #[test]
    fn reports_retention_reasons_and_retry_clears_a_busy_folder() {
        let f = Fixture::new();
        let busy = f.output.join("busy");
        let full = f.output.join("full");
        let changed = f.output.join("changed");
        for path in [&busy, &full, &changed] {
            fs::create_dir(path).unwrap();
        }
        f.record(&busy, &f.output, false);
        f.record(&full, &f.output, false);
        f.record(&changed, &f.output, true);
        fs::write(full.join("retained-data"), b"retained").unwrap();
        let pin = OpenOptions::new()
            .access_mode(1)
            .share_mode(3)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(&busy)
            .unwrap();
        let outputs = [
            busy.join("returned.mkv"),
            full.join("returned.mkv"),
            changed.join("returned.mkv"),
        ];
        let report = cleanup(&f.work, &outputs, &AtomicBool::new(false)).unwrap();
        assert_eq!(report.removed, 0);
        assert_eq!(report.retained_busy, 1);
        assert_eq!(report.retained_nonempty, 1);
        assert_eq!(report.retained_changed, 1);
        assert!(report.requires_review());
        assert!(report.summary().contains("retry cleanup"));
        drop(pin);
        let retry = cleanup(&f.work, &outputs, &AtomicBool::new(false)).unwrap();
        assert_eq!(retry.removed, 1);
        assert!(!busy.exists());
        assert!(full.join("retained-data").exists() && changed.is_dir());
    }
    #[test]
    fn absent_matching_directory_retires_only_its_verified_record() {
        let f = Fixture::new();
        let absent = f.output.join("absent");
        let other = f.output.join("unrelated");
        fs::create_dir(&absent).unwrap();
        fs::create_dir(&other).unwrap();
        let old = f.record(&absent, &f.output, false);
        let retained = f.record(&other, &f.output, false);
        fs::remove_dir(&absent).unwrap();
        let report = cleanup(
            &f.work,
            &[absent.join("returned.mkv")],
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(report.removed, 0);
        assert_eq!(report.stale_records_retired, 1);
        assert!(!old.exists());
        assert!(retained.exists() && other.is_dir());
    }
    #[test]
    fn ordinal_ancestor_index_deduplicates_large_batches_without_unicode_collisions() {
        let root = PathBuf::from(r"F:\generated\Series");
        let outputs = (0..20_000)
            .map(|i| root.join(format!("nested/{i}.mkv")))
            .collect::<Vec<_>>();
        let index = output_ancestors(&outputs).unwrap();
        assert!(index.len() < 10);
        assert!(index.contains(&path_key(Path::new(r"f:\GENERATED\series\NESTED")).unwrap()));
        assert_ne!(
            path_key(Path::new(r"F:\generated\Straße"))
                .unwrap()
                .cmp(&path_key(Path::new(r"F:\generated\STRASSE")).unwrap()),
            cmp::Ordering::Equal
        );
        assert!(output_ancestors(&[PathBuf::from("relative.mkv")]).is_err());
    }

    #[test]
    fn mixed_tracked_and_untracked_return_is_explicitly_reported() {
        let f = Fixture::new();
        let tracked = f.output.join("tracked");
        let untracked = f.output.join("preexisting");
        fs::create_dir(&tracked).unwrap();
        fs::create_dir(&untracked).unwrap();
        f.record(&tracked, &f.output, false);
        let report = cleanup(
            &f.work,
            &[tracked.join("returned.mkv"), untracked.join("returned.mkv")],
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(report.removed, 1);
        assert!(report.untracked);
        assert!(untracked.is_dir());
        assert!(
            report
                .summary()
                .contains("without verified creation records")
        );
    }
}

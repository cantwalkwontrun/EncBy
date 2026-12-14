// Language: en-GB
use crate::bulk_io::BulkFile;
use crate::model::{
    BatchVerificationPhase, BatchVerificationProgress, Event, MediaItem, RunKind, SelectedSources,
    Settings,
};
use serde_json::{Value, json};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    process::CommandExt,
};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const NO_WINDOW: u32 = 0x08000000;
const REPARSE: u32 = 0x400;
const ENGINE_SOURCE: &[u8] = include_bytes!("../assets/Compress-VideoLibrary.ps1");
const LICENCE_HTML: &[u8] = include_bytes!("../assets/Third-party licences.html");
#[path = "move_recovery.rs"]
pub(crate) mod move_recovery;
type Result<T> = std::result::Result<T, String>;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        path: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
    fn GetDriveTypeW(path: *const u16) -> u32;
    fn CompareStringOrdinal(
        first: *const u16,
        first_length: i32,
        second: *const u16,
        second_length: i32,
        ignore_case: i32,
    ) -> i32;
}
#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        window: isize,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
    ) -> isize;
}
fn wide(path: &std::ffi::OsStr) -> Vec<u16> {
    path.encode_wide().chain(Some(0)).collect()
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
fn err(context: &str, error: impl std::fmt::Display) -> String {
    format!("{context}: {error}")
}
fn command(exe: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(exe);
    cmd.creation_flags(NO_WINDOW);
    cmd
}
pub(crate) fn executable(name: &str) -> PathBuf {
    // The Chocolatey command is a managed launcher. Prefer the installed native
    // media executable so a CLR-startup failure cannot abort an encode or probe.
    if matches!(name, "ffmpeg" | "ffprobe") {
        let native = PathBuf::from(format!(
            r"C:\ProgramData\chocolatey\lib\ffmpeg\tools\ffmpeg\bin\{name}.exe"
        ));
        if fs::symlink_metadata(&native)
            .is_ok_and(|m| m.is_file() && m.file_attributes() & REPARSE == 0)
        {
            return native;
        }
    }
    let fixed = match name {
        "pwsh" => PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        _ => PathBuf::from(format!(r"C:\ProgramData\chocolatey\bin\{name}.exe")),
    };
    if fixed.is_file() {
        return fixed;
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let relative = match name {
            "pwsh" => Some(r"Microsoft\WindowsApps\pwsh.exe"),
            "ffmpeg" => Some(r"Microsoft\WinGet\Links\ffmpeg.exe"),
            "ffprobe" => Some(r"Microsoft\WinGet\Links\ffprobe.exe"),
            "winget" => Some(r"Microsoft\WindowsApps\winget.exe"),
            _ => None,
        };
        if let Some(relative) = relative {
            let candidate = PathBuf::from(local).join(relative);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(name)
}
fn prepare_engine(folder: &Path) -> Result<(PathBuf, fs::File)> {
    let path = folder.join("engine.ps1");
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| err("Prepare bundled engine", e))?;
    writer
        .write_all(ENGINE_SOURCE)
        .map_err(|e| err("Write bundled engine", e))?;
    writer
        .sync_all()
        .map_err(|e| err("Save bundled engine", e))?;
    drop(writer);
    // Pin the verified script against modification/deletion until its worker exits.
    // PowerShell can read it, and an adjacent external script is never consulted.
    let mut guard = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .map_err(|e| err("Protect bundled engine", e))?;
    let mut readback = Vec::new();
    guard
        .read_to_end(&mut readback)
        .map_err(|e| err("Verify bundled engine", e))?;
    if readback != ENGINE_SOURCE {
        return Err("The prepared engine differs from the bundled copy.".into());
    }
    Ok((path, guard))
}
fn source_path(settings: &Settings) -> Result<PathBuf> {
    let path = PathBuf::from(settings.source.trim());
    if !path.is_absolute() {
        return Err("Choose an existing absolute source file or folder.".into());
    }
    let metadata = fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "Choose an existing absolute source file or folder.".into()
        } else {
            err("Read source", error)
        }
    })?;
    if metadata.file_attributes() & REPARSE != 0 {
        return Err("Choose an ordinary source, not a link or junction.".into());
    }
    Ok(path)
}
fn selected_path_text(path: &Path) -> Result<String> {
    sample_path_key(path)
}

#[cfg(test)]
mod selected_path_tests {
    use super::*;

    #[test]
    fn reviewed_originals_keep_settings_and_use_their_common_folder() {
        let item = |path: &str| MediaItem {
            path: PathBuf::from(path),
            ..Default::default()
        };
        let mut items = [
            item(r"Y:\generated\First\one.mp4"),
            item(r"y:\Generated\Second\two.mp4"),
        ];
        let settings = Settings {
            source: String::new(),
            work: r"E:\generated\jobs".into(),
            container: "mkv".into(),
            ..Default::default()
        };
        let derived = reviewed_original_settings(&settings, &items).unwrap();
        assert_eq!(
            derived,
            Settings {
                source: r"Y:\generated".into(),
                output_scope: "source-root".into(),
                ..settings.clone()
            }
        );
        items[1] = item(r"Z:\generated\two.mp4");
        assert!(reviewed_original_settings(&settings, &items).is_err());
    }

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("selected-path-tests")
                .join(stamp());
            fs::create_dir_all(root.join("source/nested")).unwrap();
            Self(root)
        }
        fn settings(&self) -> Settings {
            Settings {
                source: self.0.join("source").to_string_lossy().into_owned(),
                work: self.0.join("staging").to_string_lossy().into_owned(),
                ..Default::default()
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let expected = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("selected-path-tests");
            if let (Ok(root), Ok(parent)) = (self.0.canonicalize(), expected.canonicalize())
                && root.starts_with(&parent)
                && root != parent
            {
                let _ = fs::remove_dir_all(root);
            }
        }
    }
    #[test]
    fn selected_paths_reject_empty_outside_root_parent_components_and_relative_paths() {
        let fixture = Fixture::new();
        let settings = fixture.settings();
        let first = fixture.0.join("source/nested/first.mp4");
        fs::write(&first, b"generated").unwrap();
        assert!(validate_selected_paths(&settings, Vec::new()).is_err());
        assert!(
            validate_selected_paths(&settings, vec![fixture.0.join("source-other/first.mp4")])
                .is_err()
        );
        assert!(
            validate_selected_paths(
                &settings,
                vec![fixture.0.join("source/nested/../first.mp4")]
            )
            .is_err()
        );
        assert!(validate_selected_paths(&settings, vec![PathBuf::from("relative.mp4")]).is_err());
        assert_eq!(
            validate_selected_paths(&settings, vec![first.clone()]).unwrap(),
            vec![first]
        );
    }
    #[test]
    fn selected_file_scope_is_exact_and_windows_case_insensitive() {
        let fixture = Fixture::new();
        let first = fixture.0.join("source/first.mp4");
        let second = fixture.0.join("source/second.mp4");
        fs::write(&first, b"generated").unwrap();
        fs::write(&second, b"generated").unwrap();
        let settings = Settings {
            source: first.to_string_lossy().into_owned(),
            ..fixture.settings()
        };
        let upper = PathBuf::from(first.to_string_lossy().to_uppercase());
        assert!(validate_selected_paths(&settings, vec![upper]).is_ok());
        assert!(validate_selected_paths(&settings, vec![second]).is_err());
        // Ordinal comparison must not merge different Windows filenames merely
        // because Unicode full uppercasing expands one of their letters.
        assert!(!selection_ordinal_equal(
            &"Straße".encode_utf16().collect::<Vec<_>>(),
            &"STRASSE".encode_utf16().collect::<Vec<_>>()
        ));
    }
    #[test]
    fn explicit_scan_never_discovers_unselected_siblings() {
        let fixture = Fixture::new();
        let settings = fixture.settings();
        let first = fixture.0.join("source/first.mp4");
        let second = fixture.0.join("source/second.mp4");
        let unselected = fixture.0.join("source/other.mp4");
        for path in [&first, &second, &unselected] {
            fs::write(path, b"synthetic data").unwrap();
        }
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancelled = AtomicBool::new(false);
        let items = scan_sources(
            &settings,
            Some(SelectedSources::Videos(vec![first.clone(), second.clone()])),
            &tx,
            &cancelled,
        )
        .unwrap();
        let actual: Vec<_> = items.into_iter().map(|item| item.path).collect();
        assert!(actual.contains(&first));
        assert!(actual.contains(&second));
        assert!(!actual.contains(&unselected));
        let missing = fixture.0.join("source/missing.mp4");
        let (events, read) = std::sync::mpsc::channel();
        let mixed = scan_sources(
            &settings,
            Some(SelectedSources::Videos(vec![missing, second.clone()])),
            &events,
            &cancelled,
        )
        .unwrap();
        assert_eq!(mixed.len(), 1);
        assert_eq!(mixed[0].path, second);
        assert!(
            read.try_iter()
                .any(|event| matches!(event,Event::Log(reason) if reason.contains("missing.mp4")))
        );
        assert!(
            scan_sources(
                &settings,
                Some(SelectedSources::Videos(vec![
                    fixture.0.join("source/nested")
                ])),
                &tx,
                &cancelled
            )
            .is_err()
        );
        assert!(
            scan_sources(
                &settings,
                Some(SelectedSources::Videos(vec![
                    fixture.0.join("source/missing.mp4")
                ])),
                &tx,
                &cancelled
            )
            .is_err()
        );
        cancelled.store(true, Ordering::SeqCst);
        assert!(
            scan_sources(
                &settings,
                Some(SelectedSources::Videos(vec![first])),
                &tx,
                &cancelled
            )
            .is_err()
        );
    }
    #[test]
    fn integrity_can_inspect_partial_downloads_without_sending_them_to_the_compression_queue() {
        let fixture = Fixture::new();
        let settings = fixture.settings();
        let complete = fixture.0.join("source/complete.mp4");
        let partial = fixture.0.join("source/unfinished.mp4.part");
        for path in [&complete, &partial] {
            fs::write(path, b"generated probe fixture").unwrap();
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let inspected = scan_sources_for(
            &settings,
            None,
            &sender,
            &AtomicBool::new(false),
            ScanPurpose::Integrity,
        )
        .unwrap();
        assert_eq!(inspected.len(), 2);
        assert!(inspected.iter().any(|item| item.path == partial));
        let queued = receiver
            .try_iter()
            .find_map(|event| match event {
                Event::ScanFinished(items) => Some(items),
                _ => None,
            })
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].path, complete);
        let compression = scan_sources(&settings, None, &sender, &AtomicBool::new(false)).unwrap();
        assert_eq!(compression.len(), 1);
        assert_eq!(compression[0].path, complete);
    }
    #[test]
    fn explorer_drop_scans_explicit_files_and_recurses_only_into_selected_folders() {
        let fixture = Fixture::new();
        let settings = fixture.settings();
        let root = fixture.0.join("source");
        let folder = root.join("nested");
        let deep = folder.join("subfolder");
        fs::create_dir_all(&deep).unwrap();
        let nested = deep.join("clip.mkv");
        let direct = root.join("selected.mp4");
        let sibling = root.join("not-selected.mp4");
        let partial = root.join("unfinished.mp4.part");
        for path in [&nested, &direct, &sibling, &partial] {
            fs::write(path, b"generated").unwrap();
        }
        let (sender, receiver) = mpsc::channel();
        let cancelled = AtomicBool::new(false);
        let selection = read_dropped_sources(
            vec![folder.clone(), direct.clone(), partial.clone()],
            &sender,
            &cancelled,
        )
        .unwrap();
        assert!(
            matches!(&selection, SelectedSources::Mixed { folders, videos }
            if folders == &[folder] && videos == std::slice::from_ref(&direct))
        );
        assert!(receiver.try_iter().any(
            |event| matches!(event, Event::Log(message) if message.contains("unfinished.mp4.part"))
        ));
        let items = scan_sources(&settings, Some(selection.clone()), &sender, &cancelled).unwrap();
        assert_eq!(
            items.into_iter().map(|item| item.path).collect::<Vec<_>>(),
            [nested.clone(), direct.clone()]
        );

        // A selected video cannot become permission to scan an entire folder
        // if the entry changes type between the drop and the background scan.
        fs::rename(&direct, root.join("retained-original.mp4")).unwrap();
        fs::create_dir(&direct).unwrap();
        fs::write(direct.join("never-admitted.mp4"), b"generated").unwrap();
        let items = scan_sources(&settings, Some(selection), &sender, &cancelled).unwrap();
        assert_eq!(
            items.into_iter().map(|item| item.path).collect::<Vec<_>>(),
            [nested]
        );
        assert!(read_dropped_sources(vec![partial], &sender, &cancelled).is_err());
    }

    #[test]
    fn selected_sibling_folders_scan_recursively_without_other_siblings_and_keep_their_names() {
        let fixture = Fixture::new();
        let mut settings = fixture.settings();
        settings.output_scope = "selected-folders".into();
        let source = fixture.0.join("source");
        for directory in ["one/nested", "two", "other"] {
            fs::create_dir_all(source.join(directory)).unwrap();
        }
        let first = source.join("one/nested/first.mp4");
        let second = source.join("two/second.mkv");
        let other = source.join("other/unselected.mp4");
        for path in [&first, &second, &other] {
            fs::write(path, b"synthetic data").unwrap();
        }
        let (tx, _) = std::sync::mpsc::channel();
        let items = scan_sources(
            &settings,
            Some(SelectedSources::Folders(vec![
                source.join("one"),
                source.join("two"),
            ])),
            &tx,
            &AtomicBool::new(false),
        )
        .unwrap();
        // A saved batch supplies exact video paths even if its output layout
        // came from a folder selection. A replaced video must not turn into
        // permission to discover an entire directory at the same location.
        assert!(
            scan_sources(
                &settings,
                Some(SelectedSources::Videos(vec![source.join("one")])),
                &tx,
                &AtomicBool::new(false)
            )
            .is_err()
        );
        assert!(
            scan_sources(
                &settings,
                Some(SelectedSources::Folders(vec![first.clone()])),
                &tx,
                &AtomicBool::new(false)
            )
            .is_err()
        );
        let paths: Vec<_> = items.into_iter().map(|item| item.path).collect();
        assert!(paths.contains(&first));
        assert!(paths.contains(&second));
        assert!(!paths.contains(&other));
        settings.replace_originals = false;
        settings.output = fixture.0.join("destination").to_string_lossy().into_owned();
        assert!(validate_new_batch_destination(&settings).is_ok());
        assert_eq!(
            effective_output_root(&settings, &source).unwrap(),
            fixture.0.join("destination")
        );
        assert_eq!(
            resume_output_at(&settings, &first, &source).unwrap(),
            fixture.0.join("destination/one/nested/first.mp4")
        );
        let saved = serde_json::to_vec(&settings).unwrap();
        assert_eq!(
            serde_json::from_slice::<Settings>(&saved)
                .unwrap()
                .output_scope,
            "selected-folders"
        );
    }
    #[test]
    fn selected_inputs_defer_file_checks_to_authoritative_background_recovery() {
        let fixture = Fixture::new();
        let settings = fixture.settings();
        let missing = fixture.0.join("source/nested/moved.mp4");
        assert!(!missing.exists());
        assert_eq!(
            validate_selected_paths(&settings, vec![missing.clone()]).unwrap(),
            vec![missing]
        );
        // Checking every path and ancestor on the UI thread can block a large
        // network queue. The engine rejects this directory before admitting work.
        let directory = fixture.0.join("source/nested");
        assert!(directory.is_dir());
        assert_eq!(
            validate_selected_paths(&settings, vec![directory.clone()]).unwrap(),
            vec![directory]
        );
        let serialised = serde_json::to_value(settings).unwrap();
        assert!(serialised.get("selected_paths").is_none());
    }
    #[test]
    fn run_preflight_rejects_overlapping_output_storage_in_both_directions() {
        let fixture = Fixture::new();
        let mut settings = fixture.settings();
        settings.output_scope = "legacy".into();
        settings.output = fixture
            .0
            .join("staging/output")
            .to_string_lossy()
            .into_owned();
        assert!(
            validate_run_locations(&settings, RunKind::Sample)
                .unwrap_err()
                .contains("Output and job storage")
        );
        settings.output = fixture.0.join("staging").to_string_lossy().to_uppercase();
        assert!(
            validate_run_locations(&settings, RunKind::Sample)
                .unwrap_err()
                .contains("Output and job storage")
        );
        settings.output = fixture.0.to_string_lossy().into_owned();
        assert!(
            validate_run_locations(&settings, RunKind::Sample)
                .unwrap_err()
                .contains("Output and job storage")
        );
        settings.output = fixture
            .0
            .join("staging-output")
            .to_string_lossy()
            .into_owned();
        assert!(validate_run_locations(&settings, RunKind::Sample).is_ok());
        assert!(!fixture.0.join("staging").exists());
    }
    #[test]
    fn grouped_output_allows_shared_parent_but_rejects_actual_overlap() {
        let fixture = Fixture::new();
        let mut settings = fixture.settings();
        settings.work = fixture.0.join("work").to_string_lossy().into_owned();
        settings.output = fixture.0.to_string_lossy().into_owned();
        // Use a source outside the selected output parent to avoid source overlap.
        settings.source = fixture
            .0
            .join("input/source")
            .to_string_lossy()
            .into_owned();
        fs::create_dir_all(&settings.source).unwrap();
        assert!(validate_run_locations(&settings, RunKind::Sample).is_ok());
        settings.work = fixture.0.join("source/jobs").to_string_lossy().into_owned();
        assert!(validate_run_locations(&settings, RunKind::Sample).is_err());
    }
    #[test]
    fn run_preflight_preserves_missing_original_recovery_and_rejects_source_overlap() {
        let fixture = Fixture::new();
        let mut settings = fixture.settings();
        settings.source = fixture
            .0
            .join("source/temporarily-moved.mp4")
            .to_string_lossy()
            .into_owned();
        assert!(validate_run_locations(&settings, RunKind::Sample).is_ok());
        settings.work = fixture.0.join("source").to_string_lossy().into_owned();
        assert!(
            validate_run_locations(&settings, RunKind::Sample)
                .unwrap_err()
                .contains("Source and job storage")
        );
        settings.work = fixture.0.join("staging").to_string_lossy().into_owned();
        settings.output = fixture
            .0
            .join("source/output")
            .to_string_lossy()
            .into_owned();
        assert!(
            validate_run_locations(&settings, RunKind::Sample)
                .unwrap_err()
                .contains("Output must be separate")
        );
        settings.output = format!(r"\\?\{}", fixture.0.join("source").display());
        assert!(
            validate_run_locations(&settings, RunKind::Sample)
                .unwrap_err()
                .contains("Output must be separate")
        );
        settings.output = format!(r"\\?\{}", fixture.0.join("staging").display());
        assert!(
            validate_run_locations(&settings, RunKind::Sample)
                .unwrap_err()
                .contains("Output and job storage")
        );
    }
    #[test]
    fn returns_ignore_hidden_copy_destination_but_samples_require_a_safe_destination() {
        let fixture = Fixture::new();
        let mut settings = fixture.settings();
        settings.output = fixture.0.to_string_lossy().into_owned();
        settings.output_scope = "source-root".into();
        settings.replace_originals = true;
        assert!(validate_run_locations(&settings, RunKind::Library).is_ok());
        assert!(validate_run_locations(&settings, RunKind::Sample).is_err());
        settings.replace_originals = false;
        assert!(validate_run_locations(&settings, RunKind::Library).is_err());
    }
    #[test]
    fn progress_records_preserve_split_utf8_and_consume_each_line_once() {
        let root = Fixture::new();
        let path = root.0.join("progress.jsonl");
        let record = json!({"Event":"VideoResult","Result":{"SourcePath":"café.mkv","Status":"Skipped","QueueComplete":true}});
        let line = serde_json::to_vec(&record).unwrap();
        let split = line
            .windows(2)
            .position(|part| part == "é".as_bytes())
            .unwrap()
            + 1;
        let (tx, rx) = mpsc::channel();
        let mut offset = 0;
        let mut partial = Vec::new();
        fs::write(&path, &line[..split]).unwrap();
        read_progress(&path, &mut offset, &mut partial, &tx, RunKind::Library);
        assert!(rx.try_recv().is_err());
        let mut tail = line[split..].to_vec();
        tail.extend_from_slice(b"\r\n");
        tail.extend_from_slice(&line);
        tail.push(b'\n');
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&tail)
            .unwrap();
        read_progress(&path, &mut offset, &mut partial, &tx, RunKind::Library);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert!(
            events.iter().all(
                |event| matches!(event,Event::VideoResult(row) if row["SourcePath"]=="café.mkv")
            )
        );
        assert!(partial.is_empty());
    }
    #[test]
    fn topology_compares_verbatim_dos_and_unc_spellings_as_the_same_tree() {
        assert!(
            run_trees_overlap(
                Path::new(r"F:\generated\source"),
                Path::new(r"\\?\F:\generated\source\output")
            )
            .unwrap()
        );
        assert!(
            run_trees_overlap(
                Path::new(r"\\server\share\source"),
                Path::new(r"\\?\UNC\server\share\source\output")
            )
            .unwrap()
        );
        assert!(
            !run_trees_overlap(
                Path::new(r"F:\generated\source"),
                Path::new(r"\\?\F:\generated\source-other")
            )
            .unwrap()
        );
        assert!(
            sample_path_equal(
                Path::new(r"F:\generated\source"),
                Path::new(r"\\?\F:\generated\source")
            )
            .unwrap()
        );
        assert!(
            sample_path_equal(
                Path::new(r"F:\generated\source"),
                Path::new(r"F:\\generated//source\\")
            )
            .unwrap()
        );
        for path in [
            r"\\.\F:\generated",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\generated",
            r"\\?\Volume{generated}\source",
            r"F:\generated\source.\output",
            r"F:\generated\source \output",
            r"F:\generated\source:stream",
        ] {
            assert!(
                sample_path_key(Path::new(path)).is_err(),
                "Unsafe path was accepted: {path}"
            );
        }
    }
}
fn selection_ordinal_equal(first: &[u16], second: &[u16]) -> bool {
    let (Ok(first_length), Ok(second_length)) =
        (i32::try_from(first.len()), i32::try_from(second.len()))
    else {
        return false;
    };
    unsafe {
        CompareStringOrdinal(
            first.as_ptr(),
            first_length,
            second.as_ptr(),
            second_length,
            1,
        ) == 2
    }
}
fn validate_selected_scope<'a>(
    settings: &Settings,
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<()> {
    let mut paths = paths.into_iter().peekable();
    if paths.peek().is_none() {
        return Err("Select at least one video before processing.".into());
    }
    let source = Path::new(settings.source.trim());
    let source_text = selected_path_text(source)?;
    let source_key: Vec<u16> = source_text.encode_utf16().collect();
    let source_prefix: Vec<u16> = format!("{}\\", source_text.trim_end_matches('\\'))
        .encode_utf16()
        .collect();
    let directory = source.is_dir();
    for path in paths {
        let key: Vec<u16> = selected_path_text(path)?.encode_utf16().collect();
        let contained = if directory {
            selected_child(&key, &source_prefix)
        } else {
            selection_ordinal_equal(&key, &source_key)
        };
        if !contained {
            return Err(
                "Every selected video must belong to the current source file or folder.".into(),
            );
        }
    }
    // The background engine checks every file and ancestor before admitting new work.
    Ok(())
}

fn selected_child(path: &[u16], folder_prefix: &[u16]) -> bool {
    path.len() > folder_prefix.len()
        && selection_ordinal_equal(&path[..folder_prefix.len()], folder_prefix)
}

pub(crate) fn reviewed_original_settings(
    current: &Settings,
    items: &[MediaItem],
) -> Result<Settings> {
    let paths = items
        .iter()
        .map(|item| selected_path_text(&item.path))
        .collect::<Result<Vec<_>>>()?;
    let first = paths
        .first()
        .ok_or("Check at least one original to process.")?;
    let keys: Vec<Vec<u16>> = paths
        .iter()
        .map(|path| path.encode_utf16().collect())
        .collect();
    let source = Path::new(first)
        .ancestors()
        .skip(1)
        .filter(|folder| folder.is_absolute())
        .find(|folder| {
            let prefix: Vec<u16> = format!("{}\\", folder.to_string_lossy().trim_end_matches('\\'))
                .encode_utf16().collect();
            keys.iter().all(|path| selected_child(path, &prefix))
        })
        .ok_or("The checked originals span different drives or network shares. Select videos from one location.")?;
    Ok(Settings {
        source: source.to_string_lossy().into_owned(),
        output_scope: "source-root".into(),
        ..current.clone()
    })
}

fn validate_selected_paths(settings: &Settings, paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    validate_selected_scope(settings, &paths)?;
    Ok(paths)
}
fn output_root(settings: &Settings) -> Result<PathBuf> {
    let source = source_path(settings)?;
    let root = if source.is_file() {
        source.parent().ok_or("Source has no parent folder")?
    } else {
        &source
    };
    effective_output_root(settings, root)
}
#[cfg(test)]
mod output_layout_tests {
    use super::*;
    #[test]
    fn explicit_parent_adds_source_root_once_without_name_guessing() {
        let source = Path::new(r"F:\generated\Series");
        let mut settings = Settings {
            output: r"F:\output".into(),
            ..Default::default()
        };
        assert_eq!(
            effective_output_root(&settings, source).unwrap(),
            Path::new(r"F:\output\Series")
        );
        settings.output = r"F:\output\Series".into();
        assert_eq!(
            effective_output_root(&settings, source).unwrap(),
            Path::new(r"F:\output\Series\Series")
        );
        settings.output.clear();
        assert_eq!(
            effective_output_root(&settings, source).unwrap(),
            Path::new(r"F:\generated\Series - Compressed")
        );
        settings.output = r"F:\output".into();
        settings.output_scope = "legacy".into();
        assert_eq!(
            effective_output_root(&settings, source).unwrap(),
            Path::new(r"F:\output")
        );
    }
    #[test]
    fn cleanup_removes_only_owned_empty_directories_and_keeps_published_content() {
        let root = std::env::temp_dir().join(format!("generated-output-ownership-{}", stamp()));
        fs::create_dir(&root).unwrap();
        let previous = root.join("pre-existing");
        fs::create_dir(&previous).unwrap();
        {
            let _owner = OutputDirectories::create(&previous.join("empty/nested")).unwrap();
        }
        assert!(previous.is_dir());
        assert!(!previous.join("empty").exists());
        {
            let _owner = OutputDirectories::create(&previous.join("published")).unwrap();
            fs::write(previous.join("published/proof.txt"), b"generated proof").unwrap();
        }
        assert_eq!(
            fs::read(previous.join("published/proof.txt")).unwrap(),
            b"generated proof"
        );
        fs::remove_file(previous.join("published/proof.txt")).unwrap();
        fs::remove_dir(previous.join("published")).unwrap();
        fs::remove_dir(previous).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn new_separate_copy_batch_requires_a_selected_destination() {
        let mut settings = Settings {
            replace_originals: false,
            output_scope: "source-root".into(),
            ..Default::default()
        };
        settings.output.clear();
        assert!(validate_new_batch_destination(&settings).is_err());
        settings.output = r"F:\generated\output".into();
        assert!(validate_new_batch_destination(&settings).is_ok());
        settings.output.clear();
        settings.output_scope = "legacy".into();
        assert!(validate_new_batch_destination(&settings).is_err());
        settings.output = r"F:\generated\output".into();
        assert!(validate_new_batch_destination(&settings).is_err());
        settings.replace_originals = true;
        assert!(validate_new_batch_destination(&settings).is_ok());
        settings.output.clear();
        settings.output_scope = "source-root".into();
        assert!(validate_new_batch_destination(&settings).is_ok());
    }
    #[test]
    fn mismatched_encoder_crop_and_audio_copy_controls_are_rejected() {
        let mut advanced = crate::model::AdvancedEncoding {
            video_codec: "av1".into(),
            ..Default::default()
        };
        assert!(encoder_arguments("libx265", 20, "medium", &advanced, None).is_err());
        advanced = Default::default();
        advanced.crop_left = 1920;
        assert!(
            advanced_video_filters(
                &advanced,
                &json!({"width":1920,"height":1080}),
                0,
                "original"
            )
            .is_err()
        );
        advanced = Default::default();
        advanced.audio_channels = "mono".into();
        assert!(audio_encoder_arguments(&advanced).is_err());
    }
}
/// The selected output is a parent for new copy jobs. Saved legacy snapshots
/// retain their old layout, and an omitted output always keeps the sibling rule.
pub(crate) fn effective_output_root(settings: &Settings, source_base: &Path) -> Result<PathBuf> {
    if !settings.output.trim().is_empty() {
        let output = PathBuf::from(settings.output.trim());
        return if settings.output_scope == "source-root" {
            Ok(output.join(
                source_base
                    .file_name()
                    .ok_or("Choose a source below the drive root.")?,
            ))
        } else if matches!(
            settings.output_scope.as_str(),
            "legacy" | "selected-folders"
        ) {
            Ok(output)
        } else {
            Err("The output folder layout is invalid.".into())
        };
    }
    let root = source_base;
    let name = root
        .file_name()
        .ok_or("Choose a source below the drive root")?
        .to_string_lossy();
    Ok(root.with_file_name(format!("{name} - Compressed")))
}
pub(crate) fn verbatim_codec_path(path: &Path) -> Result<PathBuf> {
    sample_path_key(path)?;
    let text = path.to_string_lossy();
    if text.starts_with(r"\\?\") {
        Ok(path.to_path_buf())
    } else if let Some(unc) = text.strip_prefix(r"\\") {
        Ok(PathBuf::from(format!(r"\\?\UNC\{unc}")))
    } else {
        Ok(PathBuf::from(format!(r"\\?\{text}")))
    }
}
fn run_trees_overlap(first: &Path, second: &Path) -> Result<bool> {
    let text = |path: &Path| {
        sample_path_key(path).map_err(|_| {
            "Source, output and job storage require absolute paths without '.' or '..'.".to_string()
        })
    };
    let first: Vec<u16> = text(first)?.encode_utf16().collect();
    let second: Vec<u16> = text(second)?.encode_utf16().collect();
    let within = |child: &[u16], parent: &[u16]| {
        child.len() > parent.len()
            && child[parent.len()] == b'\\' as u16
            && selection_ordinal_equal(&child[..parent.len()], parent)
    };
    Ok(selection_ordinal_equal(&first, &second)
        || within(&first, &second)
        || within(&second, &first))
}
fn validate_run_locations(settings: &Settings, kind: RunKind) -> Result<()> {
    let source = Path::new(settings.source.trim());
    let work = Path::new(settings.work.trim());
    if run_trees_overlap(source, work)? {
        return Err(
            "Source and job storage must be separate folders. Change Job Storage in App Settings."
                .into(),
        );
    }
    if kind == RunKind::Library && settings.replace_originals {
        return Ok(());
    }
    let source_base = if source.is_dir() {
        source
    } else {
        source.parent().ok_or("The source has no parent folder.")?
    };
    // A journalled single-file original can be temporarily absent. Derive the
    // default output lexically so recovery still runs before file admission.
    let output = effective_output_root(settings, source_base)?;
    if run_trees_overlap(&output, work)? {
        return Err("Output and job storage must be separate folders. Neither can contain the other. Choose a different output or job storage folder.".into());
    }
    if run_trees_overlap(&output, source_base)? {
        return Err(
            "Output must be separate from the source folder. Choose another output folder.".into(),
        );
    }
    Ok(())
}
fn root_path(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                result.push(part.as_os_str())
            }
            _ => break,
        }
    }
    result
}
/// Pins destination ancestors and owns only directories atomically created by
/// this operation. Dropping attempts non-recursive deletion by exact handle;
/// Windows refuses non-empty directories, including a published media output.
pub(crate) struct OutputDirectories {
    handles: Vec<(fs::File, bool)>,
}
impl OutputDirectories {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle};
        sample_path_key(path)?;
        #[repr(C)]
        struct Unicode {
            length: u16,
            maximum: u16,
            buffer: *const u16,
        }
        #[repr(C)]
        struct Attributes {
            length: u32,
            root: isize,
            name: *const Unicode,
            attributes: u32,
            descriptor: isize,
            quality: isize,
        }
        #[repr(C)]
        struct IoStatus {
            status: isize,
            information: usize,
        }
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtCreateFile(
                handle: *mut isize,
                access: u32,
                attributes: *const Attributes,
                io: *mut IoStatus,
                allocation: *const i64,
                file_attributes: u32,
                share: u32,
                disposition: u32,
                options: u32,
                extended: *const u8,
                extended_length: u32,
            ) -> i32;
        }
        let open = |path: &Path| {
            fs::OpenOptions::new()
                .access_mode(0)
                .share_mode(7)
                .custom_flags(0x02200000)
                .open(path)
                .map_err(|error| err("Protect output folder", error))
        };
        let mut owner = Self {
            handles: Vec::new(),
        };
        let mut current = root_path(path);
        let root = open(&current)?;
        if !root.metadata().map_err(|error| error.to_string())?.is_dir() {
            return Err("The output root is not a folder.".into());
        }
        owner.handles.push((root, false));
        for component in path.components() {
            let std::path::Component::Normal(name) = component else {
                continue;
            };
            let text: Vec<u16> = name.encode_wide().collect();
            let length = u16::try_from(text.len() * 2)
                .map_err(|_| "An output folder component is too long.")?;
            let unicode = Unicode {
                length,
                maximum: length,
                buffer: text.as_ptr(),
            };
            let attributes = Attributes {
                length: std::mem::size_of::<Attributes>() as u32,
                root: owner.handles.last().unwrap().0.as_raw_handle() as isize,
                name: &unicode,
                attributes: 0x40,
                descriptor: 0,
                quality: 0,
            };
            let mut handle = 0isize;
            let mut io = IoStatus {
                status: 0,
                information: 0,
            };
            let status = unsafe {
                NtCreateFile(
                    &mut handle,
                    0x110080,
                    &attributes,
                    &mut io,
                    std::ptr::null(),
                    0x10,
                    3,
                    2,
                    0x200021,
                    std::ptr::null(),
                    0,
                )
            };
            current.push(name);
            let created = status >= 0;
            let file = if created {
                unsafe { fs::File::from_raw_handle(handle as *mut std::ffi::c_void) }
            } else if status == 0xc0000035u32 as i32 {
                open(&current)?
            } else {
                return Err(format!(
                    "Cannot create the output directory safely ({status})."
                ));
            };
            owner.handles.push((file, created));
            let metadata = owner
                .handles
                .last()
                .unwrap()
                .0
                .metadata()
                .map_err(|error| error.to_string())?;
            if !metadata.is_dir() || metadata.file_attributes() & REPARSE != 0 {
                return Err("Output folders cannot contain links or junctions.".into());
            }
        }
        Ok(owner)
    }
}
impl Drop for OutputDirectories {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetFileInformationByHandle(
                handle: isize,
                class: u32,
                data: *const std::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        for (file, created) in self.handles.drain(..).rev() {
            if created {
                let delete = 1u8;
                unsafe {
                    SetFileInformationByHandle(
                        file.as_raw_handle() as isize,
                        4,
                        &delete as *const u8 as *const std::ffi::c_void,
                        1,
                    );
                }
            }
        }
    }
}
fn drive(path: &Path) -> Value {
    let root = root_path(path);
    let w = wide(root.as_os_str());
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    let success =
        unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut available, &mut total, &mut free) } != 0;
    let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
    json!({"Root":root,"FreeBytes":if success {Some(available)} else {None},"TotalBytes":if success {Some(total)} else {None},
        "Kind":match kind { 2=>"Removable",3=>"Local",4=>"Network",5=>"Optical",_=>"Unavailable" }})
}
fn local_work(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || unsafe { GetDriveTypeW(wide(root_path(path).as_os_str()).as_ptr()) } != 3
    {
        return Err("Working storage must be an absolute folder on a local fixed drive.".into());
    }
    for ancestor in path.ancestors() {
        if ancestor.exists()
            && fs::symlink_metadata(ancestor)
                .map_err(|e| err("Read working path", e))?
                .file_attributes()
                & REPARSE
                != 0
        {
            return Err("Working storage must not contain links or junctions.".into());
        }
    }
    fs::create_dir_all(path).map_err(|e| err("Create working folder", e))
}
fn run_folder(work: &Path, category: &str) -> Result<PathBuf> {
    local_work(work)?;
    let folder = work.join(category).join(stamp());
    local_work(&folder)?;
    Ok(folder)
}
fn report_root_path() -> Result<PathBuf> {
    let path = if let Some(path) = std::env::var_os("VIDEO_COMPRESSION_REPORT_ROOT") {
        PathBuf::from(path)
    } else {
        PathBuf::from(
            std::env::var_os("LOCALAPPDATA").ok_or("The local app-data folder is unavailable")?,
        )
        .join(crate::APP_NAME)
        .join("reports")
    };
    Ok(path)
}
pub fn reports_folder() -> Result<PathBuf> {
    let path = report_root_path()?;
    local_work(&path)?;
    Ok(path)
}
fn checkpoint_history(work: &Path) -> Result<PathBuf> {
    // Keep the existing on-disk namespace so older recovery history remains
    // discoverable. Namespace folding is not a path-identity comparison.
    let key = sample_path_key(work)?.to_uppercase();
    let namespace = sample_hash(
        &mut std::io::Cursor::new(key.as_bytes()),
        &AtomicBool::new(false),
    )?;
    let folder = reports_folder()?.join("checkpoints").join(namespace);
    local_work(&folder)?;
    Ok(folder)
}
fn merge_cleanup(
    target: &mut crate::workspace_cleanup::CleanupReport,
    other: crate::workspace_cleanup::CleanupReport,
) {
    target.removed_files += other.removed_files;
    target.freed_bytes += other.freed_bytes;
    target.retained.extend(other.retained);
}
fn copy_report_verified(source: &Path, target: &Path) -> Result<()> {
    if fs::symlink_metadata(source)
        .map_err(|error| err("Inspect run report", error))?
        .file_attributes()
        & REPARSE
        != 0
    {
        return Err("Run reports cannot be links or junctions.".into());
    }
    let mut input = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(source)
        .map_err(|error| err("Read run report", error))?;
    if target.exists() {
        if fs::symlink_metadata(target)
            .map_err(|error| error.to_string())?
            .file_attributes()
            & REPARSE
            != 0
        {
            return Err("Archived reports cannot be links or junctions.".into());
        }
    } else {
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)
            .map_err(|error| err("Create archived report", error))?;
        let mut writer = BulkFile::new(&mut writer);
        std::io::copy(&mut BulkFile::new(&mut input), &mut writer)
            .map_err(|error| err("Archive report", error))?;
        writer
            .sync_all()
            .map_err(|error| err("Save archived report", error))?;
        input
            .seek(SeekFrom::Start(0))
            .map_err(|error| error.to_string())?;
    }
    let mut readback = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(target)
        .map_err(|error| err("Verify archived report", error))?;
    let mut input = BulkFile::new(&mut input);
    let mut readback = BulkFile::new(&mut readback);
    let mut first = [0u8; 65536];
    let mut second = [0u8; 65536];
    loop {
        let count = input.read(&mut first).map_err(|error| error.to_string())?;
        if count == 0 {
            let mut extra = [0u8; 1];
            if readback
                .read(&mut extra)
                .map_err(|error| error.to_string())?
                != 0
            {
                return Err("Archived report length differs; runtime files retained.".into());
            }
            break;
        }
        readback
            .read_exact(&mut second[..count])
            .map_err(|error| err("Verify archived report bytes", error))?;
        if first[..count] != second[..count] {
            return Err("Archived report differs; runtime files retained.".into());
        }
    }
    Ok(())
}
fn save_run_kind(path: &Path, report: &mut Value, kind: RunKind) -> Result<()> {
    if !report.is_object() {
        return Err("The engine summary is not an object; runtime evidence was retained.".into());
    }
    if fs::symlink_metadata(path)
        .map_err(|error| err("Inspect final summary", error))?
        .file_attributes()
        & REPARSE
        != 0
    {
        return Err("The final summary cannot be a link or junction.".into());
    }
    report["RunKind"] = json!(match kind {
        #[cfg(test)]
        RunKind::Preview => "Preview",
        RunKind::Sample => "Sample",
        RunKind::Library => "Library",
    });
    report["SampleLimit"] = if kind == RunKind::Sample {
        json!(1)
    } else {
        Value::Null
    };
    let bytes = serde_json::to_vec_pretty(report)
        .map_err(|error| err("Prepare final run metadata", error))?;
    let temporary = path.with_extension("metadata.json");
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(1)
        .open(&temporary)
        .map_err(|error| err("Create final run metadata", error))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| err("Save final run metadata", error))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| error.to_string())?;
    let mut readback = Vec::new();
    file.read_to_end(&mut readback)
        .map_err(|error| error.to_string())?;
    if readback != bytes {
        return Err("Final run metadata failed readback verification.".into());
    }
    drop(file);
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
    }
    if unsafe {
        MoveFileExW(
            wide(temporary.as_os_str()).as_ptr(),
            wide(path.as_os_str()).as_ptr(),
            0x1 | 0x8,
        )
    } == 0
    {
        return Err(err(
            "Publish final run metadata",
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}
fn archive_run(folder: &Path, work: &Path, report: &Value) -> Result<PathBuf> {
    local_work(work)?;
    local_work(folder)?;
    if folder.parent() != Some(work.join("app-runs").as_path()) {
        return Err("Run reports must come from this job-storage location.".into());
    }
    let root = report_root_path()?;
    let overlaps = |path: &Path| {
        let first = root
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase();
        let second = path
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase();
        first == second
            || first.starts_with(&(second.clone() + "\\"))
            || second.starts_with(&(first + "\\"))
    };
    if root == work
        || root.starts_with(work.join("jobs"))
        || root.starts_with(work.join("app-runs"))
        || report["OutputRoot"]
            .as_str()
            .is_some_and(|path| overlaps(Path::new(path)))
    {
        return Err(
            "Job reports must remain outside temporary job directories and video output.".into(),
        );
    }
    local_work(&root)?;
    let name = folder.file_name().ok_or("The run folder has no name")?;
    let target = root.join(name);
    local_work(&target)?;
    copy_report_verified(
        &folder.join("summary-en-GB.json"),
        &target.join("summary-en-GB.json"),
    )?;
    // Successful jobs need only a small final report. Failed/stopped jobs also
    // retain their human-readable diagnostic log, outside video output/storage.
    if report["Status"].as_str() != Some("Complete") {
        let log = folder.join("compression-en-GB.log");
        if log.is_file() {
            copy_report_verified(&log, &target.join("compression-en-GB.log"))?;
        }
    }
    Ok(target.join("summary-en-GB.json"))
}
pub fn cleanup_workspace(work: &Path) -> Result<crate::workspace_cleanup::CleanupReport> {
    cleanup_workspace_cancellable(work, &AtomicBool::new(false))
}
fn terminal_run_report(report: &Value) -> bool {
    report["Language"] == "en-GB"
        && [
            "Complete",
            "CompleteWithErrors",
            "Stopped",
            "Failed",
            "Preview",
        ]
        .contains(&report["Status"].as_str().unwrap_or(""))
}
fn cleanup_workspace_cancellable(
    work: &Path,
    cancelled: &AtomicBool,
) -> Result<crate::workspace_cleanup::CleanupReport> {
    local_work(work)?;
    let history = checkpoint_history(work)?;
    let mut result = crate::workspace_cleanup::archive_finished(work, &history, cancelled)?;
    merge_cleanup(
        &mut result,
        crate::workspace_cleanup::clean_inactive_cancellable(work, cancelled)?,
    );
    merge_cleanup(
        &mut result,
        crate::workspace_cleanup::archive_finished(work, &history, cancelled)?,
    );
    let runs = work.join("app-runs");
    if runs.is_dir() {
        for item in fs::read_dir(&runs).map_err(|error| err("Read inactive runs", error))? {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Cleanup stopped safely.".into());
            }
            let folder = item.map_err(|error| error.to_string())?.path();
            let summary = folder.join("summary-en-GB.json");
            let report = fs::read_to_string(&summary)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok());
            if let Some(report) = report.filter(terminal_run_report) {
                match archive_run(&folder, work, &report)
                    .and_then(|_| crate::workspace_cleanup::clean_run(&folder, work))
                {
                    Ok(cleaned) => {
                        result.removed_files += cleaned.removed_files;
                        result.freed_bytes += cleaned.freed_bytes;
                        result.retained.extend(cleaned.retained);
                    }
                    Err(error) => result
                        .retained
                        .push(format!("{}: {error}", folder.display())),
                }
            } else {
                result.retained.push(format!(
                    "{}: no final report; runtime files retained.",
                    folder.display()
                ));
            }
        }
    }
    // Archive a legacy global human-readable log before removing old progress
    // files. The exclusive-lock helper refuses cleanup if any engine is active.
    let legacy = work.join("compression-en-GB.log");
    let archived_legacy = if legacy.is_file() {
        let archive = reports_folder()?.join(format!("legacy-{}", stamp()));
        local_work(&archive)?;
        let target = archive.join("compression-en-GB.log");
        copy_report_verified(&legacy, &target)?;
        Some(target)
    } else {
        None
    };
    let legacy = crate::workspace_cleanup::clean_legacy_logs(work, archived_legacy.as_deref())?;
    result.removed_files += legacy.removed_files;
    result.freed_bytes += legacy.freed_bytes;
    result.retained.extend(legacy.retained);
    Ok(result)
}
fn write_control(path: &Path, pause: bool, stop: bool) -> Result<()> {
    publish_control(
        path,
        &json!({"Language":"en-GB","Pause":pause,"Stop":stop,"StopAfterCurrentVideo":false,
        "CpuBudgetRevision":crate::cpu_budget::revision(),"CpuLimitPercent":crate::cpu_budget::limit(),"CpuBackgroundProcessing":crate::cpu_budget::background_enabled(),
        "CpuBackgroundCodecThreads":crate::cpu_budget::background_encoder_threads()}),
    )
}
fn publish_control(path: &Path, value: &Value) -> Result<()> {
    let temp = path.with_extension("new");
    fs::write(&temp, value.to_string()).map_err(|e| err("Write control request", e))?;
    // The engine opens this small file with sharing enabled. Replace is atomic on Windows.
    if path.exists() {
        let pw = wide(path.as_os_str());
        let tw = wide(temp.as_os_str());
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
        }
        if unsafe { MoveFileExW(tw.as_ptr(), pw.as_ptr(), 0x1 | 0x8) } == 0 {
            return Err(err(
                "Replace control request",
                std::io::Error::last_os_error(),
            ));
        }
    } else {
        fs::rename(&temp, path).map_err(|e| err("Publish control request", e))?;
    }
    Ok(())
}
// Dropping std::process::Child does not wait. Never release the busy state while
// the authoritative engine could still be moving or restoring originals.
struct EngineChild {
    child: Child,
    control: PathBuf,
    control_gate: Arc<Mutex<Option<PathBuf>>>,
    cancelled: Arc<AtomicBool>,
    finished: bool,
}
impl Drop for EngineChild {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.cancelled.store(true, Ordering::SeqCst);
        loop {
            {
                // Share pause/stop/budget publication's gate. Never hold it
                // while waiting for the authoritative runner to restore data.
                let _gate = self
                    .control_gate
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = write_control(&self.control, false, true);
            }
            if let Ok(Some(_)) = self.child.try_wait() {
                self.finished = true;
                break;
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}
fn capture(cmd: Command, cancelled: &AtomicBool) -> Result<String> {
    capture_with_budget(cmd, cancelled, true)
}
fn capture_with_budget(mut cmd: Command, cancelled: &AtomicBool, budgeted: bool) -> Result<String> {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let (mut child, process_guard) = if budgeted {
        crate::media_engine::spawn_managed(&mut cmd)?
    } else {
        crate::media_engine::spawn_unbudgeted(&mut cmd)?
    };
    let out = child.stdout.take().ok_or("No media tool output")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("No media tool diagnostic output")?;
    let stdout_thread = thread::spawn(move || drain_analysis_diagnostics(out));
    let stderr_thread = thread::spawn(move || drain_analysis_diagnostics(stderr));
    let mut parent_status = None;
    let mut failure = None;
    let status = loop {
        if cancelled.load(Ordering::SeqCst) {
            failure = Some("Stopped read-only operation.".to_string());
            process_guard.terminate();
            let _ = child.kill();
            break child.wait();
        }
        if parent_status.is_none() {
            match child.try_wait() {
                Ok(status) => parent_status = status,
                Err(e) => {
                    process_guard.terminate();
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(e);
                }
            }
        }
        if let Some(status) = parent_status {
            if !status.success() {
                process_guard.terminate();
                break Ok(status);
            }
            if stdout_thread.is_finished() && stderr_thread.is_finished() {
                break Ok(status);
            }
        }
        thread::sleep(Duration::from_millis(80));
    };
    let out = stdout_thread.join();
    let stderr = stderr_thread.join();
    if let Some(failure) = failure {
        return Err(failure);
    }
    let out = out
        .map_err(|_| "Media output reader failed".to_string())?
        .map_err(|e| err("Read media output", e))?;
    let stderr = stderr
        .map_err(|_| "Media diagnostic reader failed".to_string())?
        .map_err(|e| err("Read media diagnostics", e))?;
    let status = status.map_err(|e| err("Wait for media tool", e))?;
    if !status.success() {
        return Err(format!(
            "Media tool failed ({}): {}",
            status,
            stderr
                .chars()
                .rev()
                .take(4000)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
        ));
    }
    Ok(if out.trim().is_empty() { stderr } else { out })
}
const ANALYSIS_DIAGNOSTIC_LIMIT: usize = 64 * 1024;
const ANALYSIS_PROGRESS_LINE_LIMIT: usize = 4096;

// Both FFmpeg keys contain microseconds, including the misleading older
// out_time_ms spelling. Ignore malformed/negative values and retain the maximum
// timestamp so reordered progress blocks cannot make the progress bar go back.
fn analysis_timestamp(line: &[u8]) -> Option<u64> {
    let line = std::str::from_utf8(line).ok()?.trim();
    let value = line
        .strip_prefix("out_time_us=")
        .or_else(|| line.strip_prefix("out_time_ms="))?;
    value.parse::<u64>().ok()
}
fn drain_analysis_progress(mut pipe: impl Read, seconds: Arc<AtomicU64>) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    let mut line = Vec::new();
    let mut overlong = false;
    loop {
        let count = pipe.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        for &byte in &chunk[..count] {
            if byte == b'\n' {
                if !overlong && let Some(value) = analysis_timestamp(&line) {
                    seconds.fetch_max(value, Ordering::Relaxed);
                }
                line.clear();
                overlong = false;
            } else if line.len() < ANALYSIS_PROGRESS_LINE_LIMIT {
                line.push(byte);
            } else {
                overlong = true;
            }
        }
    }
    if !overlong && let Some(value) = analysis_timestamp(&line) {
        seconds.fetch_max(value, Ordering::Relaxed);
    }
    Ok(())
}
fn drain_analysis_diagnostics(mut pipe: impl Read) -> std::io::Result<String> {
    let mut tail = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut omitted = false;
    loop {
        let count = pipe.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        tail.extend_from_slice(&chunk[..count]);
        if tail.len() > ANALYSIS_DIAGNOSTIC_LIMIT {
            tail.drain(..tail.len() - ANALYSIS_DIAGNOSTIC_LIMIT);
            omitted = true;
        }
    }
    Ok(format!(
        "{}{}",
        if omitted {
            "[Earlier diagnostics omitted]\n"
        } else {
            ""
        },
        String::from_utf8_lossy(&tail)
    )
    .trim()
    .to_string())
}
struct AnalysisPass<'a> {
    tx: &'a Sender<Event>,
    name: &'a str,
    index: usize,
    total: f64,
    started: Instant,
    eta: std::cell::RefCell<crate::eta::Estimator>,
}
fn analysis_fraction(seconds: f64, total: f64) -> Option<f64> {
    if seconds.is_finite() && total.is_finite() && total > 0.0 {
        Some((seconds.max(0.0) / total).clamp(0.0, 0.999))
    } else {
        None
    }
}
fn emit_analysis_progress(
    pass: &AnalysisPass<'_>,
    seconds: f64,
    pass_elapsed: f64,
    status: &str,
    message: &str,
    finished: bool,
) {
    let fraction = if finished {
        Some(1.0)
    } else {
        analysis_fraction(seconds, pass.total)
    };
    let overall = fraction.map(|fraction| (pass.index as f64 + fraction) / 2.0);
    let elapsed = pass.started.elapsed().as_secs_f64();
    // VMAF commonly runs much more slowly than SSIM. Its speed is unknown
    // during the first pass, so no overall ETA is shown until VMAF runs.
    let estimate = if finished {
        None
    } else {
        pass.eta.borrow_mut().update_for_context(
            crate::cpu_budget::revision(),
            pass_elapsed,
            seconds,
            pass.total,
        )
    };
    let file_eta = if finished {
        Some(0)
    } else {
        estimate.map(|value| value.seconds.ceil() as u64)
    };
    let overall_eta = if pass.index == 1 { file_eta } else { None };
    let _=pass.tx.send(Event::AnalysisProgress(json!({"Event":"AnalysisProgress","Operation":"Measuring quality",
        "Phase":pass.name,"PhaseIndex":pass.index,"PhaseCount":2,"FileSeconds":seconds.max(0.0),
        "TotalSeconds":if pass.total>0.0 {Some(pass.total)}else{None},"FilePercent":fraction.map(|value|value*100.0),
        "BatchPercent":overall.map(|value|value*100.0),"ElapsedSeconds":elapsed,"EtaSeconds":overall_eta,
        "FileSecondsRemaining":file_eta,"BatchSecondsRemaining":overall_eta,
        "FileEtaLowerSeconds":estimate.map(|value|value.lower_seconds),"FileEtaUpperSeconds":estimate.map(|value|value.upper_seconds),
        "BatchEtaLowerSeconds":if pass.index==1 {estimate.map(|value|value.lower_seconds)}else{None},
        "BatchEtaUpperSeconds":if pass.index==1 {estimate.map(|value|value.upper_seconds)}else{None},
        "EtaConfidence":estimate.map(|value|value.confidence),
        "Status":status,"Message":message})));
}
struct AnalysisCapture {
    code: i32,
    diagnostics: String,
    seconds: f64,
}
fn capture_analysis(
    mut cmd: Command,
    cancelled: &AtomicBool,
    pass: &AnalysisPass<'_>,
) -> Result<AnalysisCapture> {
    if cancelled.load(Ordering::SeqCst) {
        return Err("Stopped sample quality measurement.".into());
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let (mut child, process_guard) = crate::media_engine::spawn_managed(&mut cmd)?;
    // Piped handles exist after a successful spawn. On every later failure,
    // stop the held process tree and join both drains before releasing busy.
    let out = child.stdout.take().expect("Piped analysis output");
    let diagnostic = child.stderr.take().expect("Piped analysis diagnostics");
    let seconds = Arc::new(AtomicU64::new(0));
    let reader_seconds = seconds.clone();
    let out_thread = thread::spawn(move || drain_analysis_progress(out, reader_seconds));
    let err_thread = thread::spawn(move || drain_analysis_diagnostics(diagnostic));
    let started = Instant::now();
    let mut last_emit = Instant::now();
    let mut failure = None;
    let mut parent_status = None;
    emit_analysis_progress(
        pass,
        0.0,
        0.0,
        "Running",
        &format!("Measuring {}", pass.name),
        false,
    );
    let status = loop {
        if cancelled.load(Ordering::SeqCst) {
            failure = Some("Stopped sample quality measurement.".into());
            process_guard.terminate();
            let _ = child.kill();
            break child.wait();
        }
        if last_emit.elapsed() >= Duration::from_millis(100) {
            emit_analysis_progress(
                pass,
                seconds.load(Ordering::Relaxed) as f64 / 1_000_000.0,
                started.elapsed().as_secs_f64(),
                "Running",
                &format!("Measuring {}", pass.name),
                false,
            );
            last_emit = Instant::now();
        }
        if parent_status.is_none() {
            match child.try_wait() {
                Ok(status) => parent_status = status,
                Err(error) => {
                    process_guard.terminate();
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(error);
                }
            }
        }
        if let Some(status) = parent_status {
            if !status.success() {
                process_guard.terminate();
                break Ok(status);
            }
            // A shim may exit while its descendant still holds both pipes.
            // Keep Stop and progress active until every output drain finishes.
            if out_thread.is_finished() && err_thread.is_finished() {
                break Ok(status);
            }
        }
        thread::sleep(Duration::from_millis(40));
    };
    let output_result = out_thread.join();
    let diagnostic_result = err_thread.join();
    if let Some(error) = failure {
        return Err(error);
    }
    output_result
        .map_err(|_| "The quality progress reader failed".to_string())?
        .map_err(|error| err("Read quality progress", error))?;
    let diagnostics = diagnostic_result
        .map_err(|_| "The quality diagnostic reader failed".to_string())?
        .map_err(|error| err("Read quality diagnostics", error))?;
    let status = status.map_err(|error| err("Wait for quality measurement", error))?;
    Ok(AnalysisCapture {
        code: status.code().unwrap_or(-1),
        diagnostics,
        seconds: seconds.load(Ordering::Relaxed) as f64 / 1_000_000.0,
    })
}
fn analysis_duration(metadata: &Value) -> f64 {
    let duration = value_number(&metadata["format"]["duration"]);
    if duration.is_finite() && duration > 0.0 {
        return duration;
    }
    metadata["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|stream| stream["codec_type"] == "video")
        .map(|stream| value_number(&stream["duration"]))
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .fold(0.0, f64::max)
}
fn analysis_score(text: &str, marker: &str) -> Option<f64> {
    text.rsplit_once(marker)?
        .1
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|score| score.is_finite())
}
fn analysis_diagnostic_failure(text: &str) -> Option<&str> {
    text.lines().find(|line| {
        let lower = line.trim().to_ascii_lowercase();
        lower.starts_with("error ")
            || lower.starts_with("conversion failed")
            || lower.starts_with('[')
                && lower.contains("] ")
                && [
                    "error while decoding",
                    "corrupt decoded frame",
                    "invalid data found",
                    "error submitting",
                    "error processing",
                    "concealing ",
                    "invalid nal",
                    "missing reference",
                    "invalid level prefix",
                ]
                .iter()
                .any(|message| lower.contains(message))
    })
}
fn analysis_complete_coverage(seconds: f64, total: f64) -> bool {
    seconds.is_finite()
        && total.is_finite()
        && total > 0.0
        && seconds + (total * 0.01).clamp(0.5, 2.0) >= total
}
fn probe(path: &Path, cancelled: &AtomicBool) -> Result<Value> {
    // Directory discovery needs the same protocol restriction, output bounds
    // and timeout as the subsequent integrity check on damaged inputs.
    crate::health::inspect(path, cancelled).map(|(metadata, _)| metadata)
}
fn value_number(v: &Value) -> f64 {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0.0)
}
pub(crate) fn candidate_status(item: &MediaItem, settings: &Settings) -> String {
    if item.status.starts_with("Probe failed") {
        return item.status.clone();
    }
    if (item.interlaced || item.status.starts_with("Interlaced:"))
        && !settings.advanced_encoding.deinterlace
    {
        return "Interlaced: individual review required".into();
    }
    let extension = item
        .path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    if settings.container == "original"
        && !["mp4", "mkv", "mov", "m4v"].contains(&extension.as_str())
    {
        "Unsupported container".into()
    } else if ["smpte2084", "arib-std-b67"].contains(&item.colour.as_str()) {
        "HDR: skipped".into()
    } else {
        use crate::model::{VideoProcessing, frame_rate_reduction, is_mp4_input};
        match settings.video_processing(
            &item.codec,
            is_mp4_input(&item.path, &item.format_name),
            u64::from(item.height),
            frame_rate_reduction(item.fps, &settings.max_frame_rate),
        ) {
            VideoProcessing::SkipEfficient => {
                "Efficient codec: skipped (enable re-encoding)".into()
            }
            VideoProcessing::CopyToMatroska => "Copy tracks to MKV · pending verification".into(),
            VideoProcessing::Encode => "Candidate for encoding · pending verification".into(),
        }
    }
}
fn media_metadata(path: PathBuf, size: u64, p: &Value) -> MediaItem {
    let streams = p["streams"].as_array().cloned().unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .cloned()
        .unwrap_or(Value::Null);
    let codec = video["codec_name"]
        .as_str()
        .unwrap_or("Unknown")
        .to_string();
    let colour = video["color_transfer"]
        .as_str()
        .unwrap_or("Unspecified")
        .to_string();
    let mut item = MediaItem {
        path,
        format_name: p["format"]["format_name"]
            .as_str()
            .unwrap_or_default()
            .into(),
        interlaced: crate::model::is_interlaced(&video),
        size_bytes: size,
        duration_seconds: value_number(&p["format"]["duration"]),
        width: video["width"].as_u64().unwrap_or(0) as u32,
        height: video["height"].as_u64().unwrap_or(0) as u32,
        codec,
        fps: crate::model::source_frame_rate(&video)
            .map(|(n, d)| n as f64 / d as f64)
            .unwrap_or(0.0),
        audio: streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .map(|s| {
                format!(
                    "{} {}ch",
                    s["codec_name"].as_str().unwrap_or("?"),
                    s["channels"].as_u64().unwrap_or(0)
                )
            })
            .collect::<Vec<_>>()
            .join(", "),
        colour,
        status: String::new(),
    };
    if item.interlaced {
        item.status = "Interlaced: individual review required".into();
    }
    item
}
fn media(path: PathBuf, size: u64, p: &Value, settings: &Settings) -> MediaItem {
    let mut item = media_metadata(path, size, p);
    item.status = candidate_status(&item, settings);
    item
}

pub(crate) fn inspect_analysis_file(path: PathBuf, cancelled: &AtomicBool) -> Result<MediaItem> {
    sample_path_key(&path)?;
    let stamp = crate::media_engine::input_stamp(&path)?;
    let size = fs::metadata(&path)
        .map_err(|error| err("Read video size", error))?
        .len();
    let metadata = probe(&path, cancelled)?;
    crate::media_engine::recheck_input_stamps(std::slice::from_ref(&stamp))?;
    Ok(media_metadata(path, size, &metadata))
}
pub(crate) const VIDEO_INPUT_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "mov", "m4v", "avi", "wmv", "webm", "ts", "m2ts", "mpeg", "mpg", "vob", "flv",
    "mts", "3gp", "ogv", "f4v", "3g2", "asf", "m2v", "mpe", "qt",
];
pub(crate) fn has_video_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            VIDEO_INPUT_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}
fn read_dropped_sources(
    paths: Vec<PathBuf>,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<SelectedSources> {
    let mut folders = Vec::new();
    let mut videos = Vec::new();
    for path in paths {
        if cancelled.load(Ordering::Acquire) {
            return Err("Source selection stopped.".into());
        }
        let kind = (|| -> Result<bool> {
            selected_path_text(&path)?;
            let metadata =
                fs::symlink_metadata(&path).map_err(|error| err("Read dropped item", error))?;
            if metadata.file_attributes() & REPARSE != 0 {
                return Err("Links and junctions cannot be used as a source.".into());
            }
            if metadata.is_dir() {
                return Ok(true);
            }
            if metadata.is_file() && has_video_extension(&path) {
                return Ok(false);
            }
            Err("Choose a supported, finished video or folder.".into())
        })();
        match kind {
            Ok(true) => folders.push(path),
            Ok(false) => videos.push(path),
            Err(reason) => {
                let _ = tx.send(Event::Log(format!(
                    "Skipped dropped item {} · {reason}",
                    path.display()
                )));
            }
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Err("Source selection stopped.".into());
    }
    match (folders.is_empty(), videos.is_empty()) {
        (false, false) => Ok(SelectedSources::Mixed { folders, videos }),
        (false, true) => Ok(SelectedSources::Folders(folders)),
        (true, false) => Ok(SelectedSources::Videos(videos)),
        (true, true) => {
            Err("No supported videos or folders were dropped. See the log for details.".into())
        }
    }
}

fn is_integrity_video_candidate(path: &Path) -> bool {
    if has_video_extension(path) {
        return true;
    }
    let suffix = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    ["part", "!qb", "partial", "crdownload", "tmp"]
        .iter()
        .any(|known| suffix.eq_ignore_ascii_case(known))
        && path
            .file_stem()
            .is_some_and(|stem| has_video_extension(Path::new(stem)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanPurpose {
    Compression,
    Integrity,
}
impl ScanPurpose {
    fn accepts(self, path: &Path) -> bool {
        match self {
            Self::Compression => has_video_extension(path),
            Self::Integrity => is_integrity_video_candidate(path),
        }
    }
}

fn scan(settings: &Settings, tx: &Sender<Event>, cancelled: &AtomicBool) -> Result<Vec<MediaItem>> {
    scan_sources(settings, None, tx, cancelled)
}
fn scan_sources(
    settings: &Settings,
    selected: Option<SelectedSources>,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<Vec<MediaItem>> {
    scan_sources_for(settings, selected, tx, cancelled, ScanPurpose::Compression)
}

fn scan_sources_for(
    settings: &Settings,
    selected: Option<SelectedSources>,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    purpose: ScanPurpose,
) -> Result<Vec<MediaItem>> {
    let source = source_path(settings)?;
    let work = PathBuf::from(settings.work.trim());
    let output = if settings.replace_originals {
        None
    } else {
        Some(output_root(settings)?)
    };
    let mut scan_update = Instant::now();
    let initial_directory = if source.is_dir() {
        source.as_path()
    } else {
        source.parent().unwrap_or(&source)
    };
    let _=tx.send(Event::Progress(json!({"Event":"ScanProgress","Phase":"Discovery","Operation":"Counting source files","Directory":initial_directory,"File":"","Percent":0,"BatchPercent":0})));
    let mut unreadable = 0usize;
    let mut skipped_links = 0u64;
    let mut record_unavailable = |path: &Path, reason: &str| {
        unreadable += 1;
        let _ = tx.send(Event::Log(format!(
            "Skipped during discovery: {} — {reason}",
            path.display()
        )));
    };
    let mut pending = if let Some(selection) = selected {
        validate_selected_scope(settings, selection.paths())?;
        let (folders, videos) = selection.groups();
        let paths = folders
            .iter()
            .map(|path| (path, true))
            .chain(videos.iter().map(|path| (path, false)));
        let mut safe = Vec::new();
        for (path, folder) in paths {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Scan stopped.".into());
            }
            let relative = path
                .strip_prefix(&source)
                .map_err(|_| "A selected location is outside the source.")?;
            let mut current = source.clone();
            let check = (|| -> Result<()> {
                for component in relative
                    .components()
                    .take(relative.components().count().saturating_sub(1))
                {
                    current.push(component.as_os_str());
                    let ancestor = fs::symlink_metadata(&current)
                        .map_err(|error| err("Read selected folder", error))?;
                    if !ancestor.is_dir() || ancestor.file_attributes() & REPARSE != 0 {
                        return Err(
                            "Selected locations cannot pass through a link or junction.".into()
                        );
                    }
                }
                let metadata = fs::symlink_metadata(path)
                    .map_err(|error| err("Read selected location", error))?;
                if metadata.file_attributes() & REPARSE != 0 {
                    return Err("The selected location is a link or junction.".into());
                }
                let matches = if folder {
                    metadata.is_dir()
                } else {
                    metadata.is_file() && purpose.accepts(path)
                };
                if !matches {
                    return Err(match (folder,purpose) {
                        (true,_) => "Choose an ordinary folder.",
                        (false,ScanPurpose::Compression) => "Choose a finished video for compression. Integrity & Repair can inspect incomplete downloads.",
                        (false,ScanPurpose::Integrity) => "Choose a supported video or a partial download with a recognised video extension.",
                    }.into());
                }
                Ok(())
            })();
            match check {
                Ok(()) => safe.push(path.clone()),
                Err(error) => record_unavailable(path, &error),
            }
        }
        if safe.is_empty() {
            return Err("None of the selected locations could be scanned. See the log for each path and reason.".into());
        }
        safe
    } else {
        vec![source.clone()]
    };
    let (mut total, mut count, mut videos, mut video_bytes) = (0u64, 0u64, Vec::new(), 0u64);
    while let Some(path) = pending.pop() {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Scan stopped.".into());
        }
        if path == work || output.as_ref() == Some(&path) {
            continue;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(value) => value,
            Err(error) if path == source => return Err(err("Read source", error)),
            Err(error) => {
                record_unavailable(&path, &error.to_string());
                continue;
            }
        };
        if metadata.file_attributes() & REPARSE != 0 {
            skipped_links += 1;
            continue;
        }
        if scan_update.elapsed() >= Duration::from_millis(100) {
            let directory = if metadata.is_dir() {
                path.as_path()
            } else {
                path.parent().unwrap_or(&path)
            };
            let _ = tx.send(Event::State(format!("Counting source: {count} files")));
            let _=tx.send(Event::Progress(json!({"Event":"ScanProgress","Phase":"Discovery","Operation":"Counting source files","Directory":directory,"File":"","Percent":0,"BatchPercent":0})));
            scan_update = Instant::now();
        }
        if metadata.is_dir() {
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) if path == source => return Err(err("Read source folder", error)),
                Err(error) => {
                    record_unavailable(&path, &error.to_string());
                    continue;
                }
            };
            for item in entries {
                if cancelled.load(Ordering::SeqCst) {
                    return Err("Scan stopped.".into());
                }
                match item {
                    Ok(child) => pending.push(child.path()),
                    Err(error) => record_unavailable(&path, &error.to_string()),
                }
            }
        } else if metadata.is_file() {
            count += 1;
            total = total.saturating_add(metadata.len());
            if purpose.accepts(&path) {
                video_bytes = video_bytes.saturating_add(metadata.len());
                videos.push((path, metadata.len(), metadata.last_write_time()));
            }
        }
    }
    let _=tx.send(Event::Inventory(json!({"Language":"en-GB","TotalSourceBytes":total,"TotalFiles":count,"VideoBytes":video_bytes,"VideoFiles":videos.len(),"IgnoredFiles":count-videos.len() as u64,"SkippedLinks":skipped_links,"UnavailableEntries":unreadable,
        "SourceDrive":drive(&source),"WorkDrive":drive(&work),"OutputDrive":drive(output.as_deref().unwrap_or(&source))})));
    videos.sort_by(|a, b| a.0.cmp(&b.0));
    let mut result = Vec::new();
    for (index, (path, size, _written)) in videos.iter().enumerate() {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Scan stopped.".into());
        }
        let _ = tx.send(Event::State(format!(
            "Analysing video {} of {}",
            index + 1,
            videos.len()
        )));
        let directory = path.parent().unwrap_or(path);
        let _=tx.send(Event::Progress(json!({"Event":"ScanProgress","Phase":"Scan","Operation":"Reading video metadata","Directory":directory,"File":path,"Percent":0,"BatchPercent":100.0*index as f64/videos.len() as f64})));
        match probe(path, cancelled) {
            Ok(p) => result.push(media(path.clone(), *size, &p, settings)),
            Err(e) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(e);
                }
                let _ = tx.send(Event::Log(format!("{}: {e}", path.display())));
                result.push(MediaItem {
                    path: path.clone(),
                    size_bytes: *size,
                    status: "Probe failed: see log".into(),
                    ..Default::default()
                });
            }
        }
        let _=tx.send(Event::Progress(json!({"Event":"ScanProgress","Phase":"Scan","Operation":"Reading video metadata","Directory":directory,"File":path,"Percent":100,"BatchPercent":100.0*(index+1) as f64/videos.len() as f64})));
    }
    // Integrity also inspects unfinished downloads. Only normal compression inputs
    // may populate the shared compression queue and its durable scan snapshot.
    let mut queue = Vec::new();
    let mut stamps = Vec::new();
    for (item, (_, bytes, written)) in result.iter().zip(&videos) {
        if has_video_extension(&item.path) {
            queue.push(item.clone());
            stamps.push(Some(crate::batch_resume::SourceStamp {
                bytes: *bytes,
                written: *written,
            }));
        }
    }
    if let Err(error) = crate::batch_resume::cache_scanned_queue(&settings.source, &queue, &stamps)
    {
        let _ = tx.send(Event::Log(format!(
            "Scanned queue snapshot could not be saved: {error}"
        )));
    }
    let _ = tx.send(Event::ScanFinished(queue));
    Ok(result)
}

// Reopening never grants destructive approval from a saved preference. Only a
// complete Keep checkpoint, protected and verified against both current files,
// can restore the sample for another explicit review in the UI.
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
struct SampleHasher {
    provider: isize,
    hash: isize,
}
impl Drop for SampleHasher {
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
fn sample_hash(reader: &mut impl Read, cancelled: &AtomicBool) -> Result<String> {
    hash_reader(reader, cancelled, |_| {})
}
/// Hash a stream without buffering its contents. Callers own the input pin and
/// total length; progress reports cumulative bytes and never approves a partial
/// read, a read failure or cancellation.
pub(crate) fn hash_reader(
    reader: &mut impl Read,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("Content verification stopped safely.".into());
    }
    progress(0);
    if cancelled.load(Ordering::Acquire) {
        return Err("Content verification stopped safely.".into());
    }
    let mut state = SampleHasher {
        provider: 0,
        hash: 0,
    };
    let id = wide(std::ffi::OsStr::new("SHA256"));
    if unsafe { BCryptOpenAlgorithmProvider(&mut state.provider, id.as_ptr(), std::ptr::null(), 0) }
        < 0
        || unsafe {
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
        return Err("Windows could not prepare the SHA-256 verifier.".into());
    }
    let mut bytes = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("Content verification stopped safely.".into());
        }
        let count = match reader.read(&mut bytes) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(err("Read content for verification", error)),
        };
        if cancelled.load(Ordering::Acquire) {
            return Err("Content verification stopped safely.".into());
        }
        if count == 0 {
            break;
        }
        if unsafe { BCryptHashData(state.hash, bytes.as_ptr(), count as u32, 0) } < 0 {
            return Err("SHA-256 verification failed.".into());
        }
        total = total
            .checked_add(count as u64)
            .ok_or("The verified content length exceeds the supported range.")?;
        progress(total);
    }
    if cancelled.load(Ordering::Acquire) {
        return Err("Content verification stopped safely.".into());
    }
    let mut digest = [0u8; 32];
    if unsafe { BCryptFinishHash(state.hash, digest.as_mut_ptr(), 32, 0) } < 0 {
        return Err("Cannot finish SHA-256 verification.".into());
    }
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}
fn sample_valid_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod content_hash_tests {
    use super::*;
    #[test]
    fn streaming_hash_matches_known_vectors_with_short_reads_and_interruption() {
        struct ShortReader {
            input: std::io::Cursor<Vec<u8>>,
            interrupted: bool,
        }
        impl Read for ShortReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                self.input.read(&mut buffer[..1])
            }
        }
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            hash_reader(&mut &b""[..], &cancelled, |_| {}).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut reader = ShortReader {
            input: std::io::Cursor::new(b"abc".to_vec()),
            interrupted: false,
        };
        let mut progress = Vec::new();
        assert_eq!(
            hash_reader(&mut reader, &cancelled, |bytes| progress.push(bytes)).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(progress, vec![0, 1, 2, 3]);
    }
    #[test]
    fn streaming_hash_cancellation_never_approves_a_partial_read() {
        let cancelled = AtomicBool::new(false);
        let mut reader = std::io::Cursor::new(vec![0u8; 2 * 1024 * 1024]);
        let mut progress = Vec::new();
        let result = hash_reader(&mut reader, &cancelled, |bytes| {
            progress.push(bytes);
            if bytes > 0 {
                cancelled.store(true, Ordering::Release);
            }
        });
        assert!(result.unwrap_err().contains("stopped"));
        assert_eq!(reader.position(), 1024 * 1024);
        assert_eq!(progress, vec![0, 1024 * 1024]);
        let mut unstarted = &b"unchanged"[..];
        assert!(
            hash_reader(&mut unstarted, &cancelled, |_| panic!(
                "Cancelled work must not begin"
            ))
            .is_err()
        );
        assert_eq!(unstarted, b"unchanged");
    }
    #[test]
    fn streaming_hash_reports_read_failure_instead_of_returning_a_prefix_digest() {
        struct FailingReader(bool);
        impl Read for FailingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                if self.0 {
                    return Err(std::io::Error::other("Generated read failure"));
                }
                self.0 = true;
                buffer[0] = b'a';
                Ok(1)
            }
        }
        let mut progress = Vec::new();
        let error = hash_reader(
            &mut FailingReader(false),
            &AtomicBool::new(false),
            |bytes| progress.push(bytes),
        )
        .unwrap_err();
        assert!(error.contains("Generated read failure"));
        assert_eq!(progress, vec![0, 1]);
    }
}
pub(crate) fn sample_path_key(path: &Path) -> Result<String> {
    let unsafe_path = || {
        "Locations require absolute ordinary DOS or UNC paths without relative components, alternate streams or ambiguous names.".to_string()
    };
    let text = path.to_str().ok_or_else(unsafe_path)?.replace('/', "\\");
    // Verbatim DOS/UNC spellings name the same objects as ordinary paths. Other
    // device namespaces cannot safely participate in lexical containment checks.
    let text = if let Some(tail) = text.strip_prefix(r"\\?\") {
        if tail
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC\\"))
        {
            format!(r"\\{}", &tail[4..])
        } else if tail.as_bytes().get(1) == Some(&b':')
            && tail.as_bytes().get(2) == Some(&b'\\')
            && tail.as_bytes()[0].is_ascii_alphabetic()
        {
            tail.to_owned()
        } else {
            return Err(unsafe_path());
        }
    } else {
        text
    };
    let normal = Path::new(&text);
    let invalid_name = |name: &std::ffi::OsStr| {
        let name = name.to_string_lossy();
        name.ends_with(['.', ' '])
            || name
                .chars()
                .any(|value| matches!(value, ':' | '\0' | '?' | '*' | '"' | '<' | '>' | '|'))
    };
    if !normal.is_absolute()
        || text.contains('\0')
        || text.split('\\').any(|part| part == "." || part == "..")
        || normal.components().any(|part| match part {
            std::path::Component::Prefix(prefix) => match prefix.kind() {
                std::path::Prefix::Disk(_) => false,
                std::path::Prefix::UNC(server, share) => {
                    invalid_name(server) || invalid_name(share)
                }
                _ => true,
            },
            std::path::Component::CurDir | std::path::Component::ParentDir => true,
            std::path::Component::Normal(name) => invalid_name(name),
            _ => false,
        })
    {
        return Err(unsafe_path());
    }
    let normalised: PathBuf = normal.components().collect();
    Ok(normalised
        .to_str()
        .ok_or_else(unsafe_path)?
        .trim_end_matches('\\')
        .to_owned())
}
pub(crate) fn sample_path_equal(first: &Path, second: &Path) -> Result<bool> {
    Ok(selection_ordinal_equal(
        &sample_path_key(first)?.encode_utf16().collect::<Vec<_>>(),
        &sample_path_key(second)?.encode_utf16().collect::<Vec<_>>(),
    ))
}
pub(crate) fn sample_pin_directories(path: &Path) -> Result<Vec<fs::File>> {
    sample_path_key(path)?;
    let mut paths: Vec<_> = path.ancestors().collect();
    paths.reverse();
    let mut pins = Vec::new();
    for ancestor in paths {
        let file = fs::OpenOptions::new()
            .access_mode(1)
            .share_mode(3)
            .custom_flags(0x02000000 | 0x00200000)
            .open(ancestor)
            .map_err(|error| err("Protect sample folder", error))?;
        let metadata = file
            .metadata()
            .map_err(|error| err("Inspect sample folder", error))?;
        if !metadata.is_dir() || metadata.file_attributes() & REPARSE != 0 {
            return Err("Sample recovery cannot follow links or junctions.".into());
        }
        pins.push(file);
    }
    Ok(pins)
}
fn sample_open_file(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(0x00200000)
        .open(path)
        .map_err(|error| err("Protect sample file", error))?;
    let metadata = file
        .metadata()
        .map_err(|error| err("Inspect sample file", error))?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err("Sample recovery requires ordinary files, without links or junctions.".into());
    }
    Ok(file)
}
pub(crate) fn sample_expected_settings(settings: &Settings) -> Result<(Value, String)> {
    if !settings.min_saving_percent.is_finite()
        || settings.min_saving_percent < 0.0
        || settings.min_saving_percent > 100.0
    {
        return Err("Minimum saving must be a finite percentage between 0 and 100.".into());
    }
    // A serialised struct preserves the bundled engine's ordered JSON identity.
    // Default container/resolution keys must be omitted, as in that engine.
    #[derive(serde::Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct Encoding<'a> {
        version: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        encoder: Option<&'a str>,
        #[serde(rename = "GPUQuality", skip_serializing_if = "Option::is_none")]
        gpu_quality: Option<u8>,
        #[serde(rename = "GPUPreset", skip_serializing_if = "Option::is_none")]
        gpu_preset: Option<&'a str>,
        #[serde(rename = "CRF", skip_serializing_if = "Option::is_none")]
        crf: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        preset: Option<&'a str>,
        min_saving_percent: f64,
        include_efficient_codecs: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        container: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_height: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_frame_rate: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        advanced_encoding: Option<&'a crate::model::AdvancedEncoding>,
        #[serde(skip_serializing_if = "Option::is_none")]
        omit_auxiliary_data_tracks: Option<bool>,
    }
    validate_processing_settings(settings)?;
    let gpu = settings.encoder != "cpu";
    let encoding = Encoding {
        version: 1,
        encoder: gpu.then_some(settings.encoder.as_str()),
        gpu_quality: gpu.then_some(settings.gpu_quality),
        gpu_preset: gpu.then_some(settings.gpu_preset.as_str()),
        crf: (!gpu).then_some(settings.crf),
        preset: (!gpu).then_some(settings.preset.as_str()),
        min_saving_percent: settings.min_saving_percent,
        include_efficient_codecs: settings.include_efficient_codecs,
        container: (settings.container != "original").then_some(settings.container.as_str()),
        max_height: (settings.max_height > 0).then_some(settings.max_height),
        max_frame_rate: (settings.max_frame_rate != "original")
            .then_some(settings.max_frame_rate.as_str()),
        advanced_encoding: (settings.advanced_encoding != Default::default())
            .then_some(&settings.advanced_encoding),
        omit_auxiliary_data_tracks: settings.omit_auxiliary_data_tracks.then_some(true),
    };
    let text =
        serde_json::to_vec(&encoding).map_err(|error| err("Read encoding settings", error))?;
    let hash = sample_hash(&mut text.as_slice(), &AtomicBool::new(false))?;
    Ok((
        serde_json::from_slice(&text).map_err(|error| error.to_string())?,
        hash,
    ))
}
pub(crate) fn validate_processing_settings(settings: &Settings) -> Result<()> {
    settings.validate_encoding()?;
    if !["original", "mp4", "mkv"].contains(&settings.container.as_str()) {
        return Err("Choose a supported output container.".into());
    }
    if !crate::model::valid_frame_rate(&settings.max_frame_rate) {
        return Err("Choose a supported maximum frame rate.".into());
    }
    if settings.gpu_quality > 51
        || !["p1", "p2", "p3", "p4", "p5", "p6", "p7"].contains(&settings.gpu_preset.as_str())
    {
        return Err("Choose NVIDIA quality between 0 and 51 and a preset from P1 to P7.".into());
    }
    if !["sequential", "concurrent"].contains(&settings.processing_mode.as_str())
        || !(2..=4).contains(&settings.max_concurrent_files)
    {
        return Err(
            "Choose sequential or concurrent processing with two to four concurrent files.".into(),
        );
    }
    Ok(())
}
fn processing_engine_arguments(settings: &Settings) -> Vec<String> {
    let mut arguments = vec![
        "-Encoder".into(),
        settings.encoder.clone(),
        "-GPUQuality".into(),
        settings.gpu_quality.to_string(),
        "-GPUPreset".into(),
        settings.gpu_preset.clone(),
        "-ProcessingMode".into(),
        settings.processing_mode.clone(),
        "-MaxConcurrentFiles".into(),
        settings.max_concurrent_files.to_string(),
        "-OutputScope".into(),
        settings.output_scope.clone(),
        "-AdvancedEncodingJson".into(),
        serde_json::to_string(&settings.advanced_encoding)
            .expect("Encoding settings are serialisable"),
    ];
    if settings.omit_auxiliary_data_tracks {
        arguments.push("-OmitAuxiliaryDataTracks".into());
    }
    arguments
}
pub(crate) fn sample_input_thread_arguments(
    command: &mut Command,
    background_threads: Option<usize>,
) {
    if let Some(threads) = background_threads {
        let threads = threads.min(2).to_string();
        command.args(["-filter_threads", &threads, "-threads:v:0", &threads]);
    }
}
pub(crate) fn video_encoder_arguments(
    settings: &Settings,
    pixel_format: &str,
    background_threads: Option<usize>,
) -> Result<Vec<String>> {
    validate_processing_settings(settings)?;
    encoder_arguments_with_threads(
        settings.encoder_name(),
        if settings.encoder == "cpu" {
            settings.crf
        } else {
            settings.gpu_quality
        },
        if settings.encoder == "nvidia" {
            &settings.gpu_preset
        } else {
            &settings.preset
        },
        &settings.advanced_encoding,
        Some(pixel_format),
        background_threads,
    )
}
pub(crate) fn encoder_arguments(
    encoder: &str,
    quality: u8,
    preset: &str,
    advanced: &crate::model::AdvancedEncoding,
    pixel_format: Option<&str>,
) -> Result<Vec<String>> {
    encoder_arguments_with_threads(encoder, quality, preset, advanced, pixel_format, None)
}
fn encoder_arguments_with_threads(
    encoder: &str,
    quality: u8,
    preset: &str,
    advanced: &crate::model::AdvancedEncoding,
    pixel_format: Option<&str>,
    background_threads: Option<usize>,
) -> Result<Vec<String>> {
    advanced.validate()?;
    let codec = if encoder == "libx264" || encoder.starts_with("h264_") {
        "h264"
    } else if encoder == "libx265" || encoder.starts_with("hevc_") {
        "hevc"
    } else if encoder == "libaom-av1" || encoder.starts_with("av1_") {
        "av1"
    } else {
        return Err("The video encoder is unsupported.".into());
    };
    if advanced.video_codec != codec {
        return Err(
            "The selected codec and encoder do not match. Review the encoding profile.".into(),
        );
    }
    if quality > 51 {
        return Err("Picture quality must be between 0 and 51.".into());
    }
    if advanced.multipass && (encoder != "libx264" || advanced.rate_control != "bitrate") {
        return Err("Two-pass encoding requires CPU H.264 with average bitrate.".into());
    }
    let software = ["libx264", "libx265", "libaom-av1"].contains(&encoder);
    if software
        && ![
            "ultrafast",
            "superfast",
            "veryfast",
            "faster",
            "fast",
            "medium",
            "slow",
            "slower",
            "veryslow",
        ]
        .contains(&preset)
    {
        return Err("The CPU encoding speed is unsupported.".into());
    }
    if encoder.ends_with("_nvenc") && !["p1", "p2", "p3", "p4", "p5", "p6", "p7"].contains(&preset)
    {
        return Err("The NVIDIA encoding speed is unsupported.".into());
    }
    let mut args = vec!["-c:v:0".into(), encoder.into()];
    let mut add = |values: &[&str]| args.extend(values.iter().map(|value| (*value).to_owned()));
    let q = quality.to_string();
    let bitrate = format!("{}k", advanced.video_bitrate_kbps);
    let threads = background_threads.unwrap_or(8).to_string();
    if encoder == "libaom-av1" {
        let speed = match preset {
            "ultrafast" | "superfast" | "veryfast" => "8",
            "faster" | "fast" => "6",
            "medium" => "4",
            "slow" => "2",
            _ => "1",
        };
        add(&[
            "-cpu-used:v:0",
            speed,
            "-row-mt:v:0",
            "1",
            "-threads:v:0",
            &threads,
        ]);
    } else if software {
        add(&["-preset:v:0", preset]);
    } else if encoder.ends_with("_nvenc") {
        add(&[
            "-preset:v:0",
            preset,
            "-tune:v:0",
            "hq",
            "-rc:v:0",
            "vbr",
            "-multipass:v:0",
            "fullres",
        ]);
    } else if encoder.ends_with("_amf") {
        add(&["-quality:v:0", "balanced"]);
    } else if !encoder.ends_with("_qsv") {
        return Err("The video encoder is unsupported.".into());
    }
    if let Some(count) = background_threads {
        match encoder {
            "libx265" => add(&[
                "-x265-params:v:0",
                &format!("pools={count}:frame-threads={}", count.min(2)),
            ]),
            "libx264" => add(&["-threads:v:0", &threads]),
            _ => {}
        }
    }
    if advanced.rate_control == "bitrate" {
        add(&["-b:v:0", &bitrate]);
    } else if software {
        add(&["-crf:v:0", &q]);
        if encoder == "libaom-av1" {
            add(&["-b:v:0", "0"]);
        }
    } else if encoder.ends_with("_nvenc") {
        add(&["-cq:v:0", &q, "-b:v:0", "0"]);
    } else if encoder.ends_with("_qsv") {
        add(&["-global_quality:v:0", &q]);
    } else {
        add(&["-rc:v:0", "cqp", "-qp_i:v:0", &q, "-qp_p:v:0", &q]);
    }
    if let Some(pixel) = pixel_format {
        let normal = pixel.replace("yuvj", "yuv");
        let selected = if !software || codec == "av1" {
            match normal.as_str(){"yuv420p"=>if encoder.ends_with("_qsv")||encoder.ends_with("_amf"){"nv12"}else{"yuv420p"},
                "yuv420p10le" if codec!="h264"=>if software{"yuv420p10le"}else{"p010le"},
                _=>return Err("This codec/backend cannot preserve the source chroma and bit depth. Choose a compatible CPU codec.".into())}
        } else if codec == "h264" && normal.contains("12le") {
            return Err("H.264 cannot preserve this 12-bit source. Choose HEVC.".into());
        } else {
            normal.as_str()
        };
        add(&["-pix_fmt:v:0", selected]);
        if encoder == "hevc_nvenc" {
            add(&[
                "-profile:v:0",
                if normal == "yuv420p10le" {
                    "main10"
                } else {
                    "main"
                },
            ]);
        }
    }
    Ok(args)
}
pub(crate) fn audio_encoder_arguments(
    advanced: &crate::model::AdvancedEncoding,
) -> Result<Vec<String>> {
    advanced.validate()?;
    if advanced.audio_mode == "copy" {
        if advanced.audio_channels != "original" {
            return Err("Choose AAC or Opus before changing audio channels.".into());
        }
        return Ok(Vec::new());
    }
    let mut args = vec![
        "-c:a".into(),
        if advanced.audio_mode == "opus" {
            "libopus"
        } else {
            "aac"
        }
        .into(),
        "-b:a".into(),
        format!("{}k", advanced.audio_bitrate_kbps),
    ];
    match advanced.audio_channels.as_str() {
        "mono" => args.extend(["-ac".into(), "1".into()]),
        "stereo" => args.extend(["-ac".into(), "2".into()]),
        _ => {}
    }
    if advanced.audio_mode == "opus" {
        args.extend(["-ar".into(), "48000".into()]);
    }
    Ok(args)
}
pub(crate) fn advanced_video_filters(
    advanced: &crate::model::AdvancedEncoding,
    video: &Value,
    max_height: u32,
    frame_rate: &str,
) -> Result<Vec<String>> {
    advanced.validate()?;
    let mut filters = Vec::new();
    let width = video["width"].as_u64().unwrap_or(0);
    let height = video["height"].as_u64().unwrap_or(0);
    let horizontal = advanced.crop_left as u64 + advanced.crop_right as u64;
    let vertical = advanced.crop_top as u64 + advanced.crop_bottom as u64;
    if width < 2 || height < 2 || horizontal + 2 > width || vertical + 2 > height {
        return Err("Crop values leave fewer than two pixels of video. Review this source.".into());
    }
    if advanced.deinterlace {
        filters.push("bwdif=mode=send_frame:parity=auto:deint=all".into());
    }
    if horizontal > 0 || vertical > 0 {
        filters.push(format!(
            "crop={}:{}:{}:{}",
            width - horizontal,
            height - vertical,
            advanced.crop_left,
            advanced.crop_top
        ));
    }
    match advanced.denoise.as_str() {
        "light" => filters.push("hqdn3d=1.5:1.5:6:6".into()),
        "medium" => filters.push("hqdn3d=3:3:6:6".into()),
        _ => {}
    }
    if max_height > 0 && height - vertical > max_height as u64 {
        filters.push(format!("scale=-2:{max_height}:flags=lanczos"));
    }
    let mut progressive = video.clone();
    if advanced.deinterlace {
        progressive["field_order"] = json!("progressive");
    }
    if let Some(filter) = crate::model::frame_rate_filter(&progressive, frame_rate)? {
        filters.push(filter);
    }
    Ok(filters)
}
fn sample_source_selected(source: &Path, selected: &Path, selected_is_file: bool) -> Result<bool> {
    if selected_is_file {
        return sample_path_equal(source, selected);
    }
    let source_key: Vec<_> = sample_path_key(source)?.encode_utf16().collect();
    let selected_prefix: Vec<_> = format!("{}\\", sample_path_key(selected)?)
        .encode_utf16()
        .collect();
    Ok(source_key.len() > selected_prefix.len()
        && selection_ordinal_equal(&source_key[..selected_prefix.len()], &selected_prefix))
}
#[derive(Debug)]
struct VerifiedSample {
    summary: Value,
    original_probe: Value,
    output_probe: Value,
    _original_file: fs::File,
    _output_file: fs::File,
    _original_folders: Vec<fs::File>,
    _output_folders: Vec<fs::File>,
}
#[derive(Clone)]
struct SampleTicket {
    settings: Settings,
    original: PathBuf,
    compressed: PathBuf,
}
impl SampleTicket {
    fn from_summary(settings: &Settings, summary: &Value) -> Option<Self> {
        let result = summary["Results"]
            .as_array()?
            .iter()
            .find(|result| result["SourcePath"].is_string() && result["OutputPath"].is_string())?;
        Some(Self {
            settings: settings.clone(),
            original: PathBuf::from(result["SourcePath"].as_str()?),
            compressed: PathBuf::from(result["OutputPath"].as_str()?),
        })
    }
    fn matches(&self, original: &Path, compressed: &Path) -> bool {
        sample_path_equal(&self.original, original).unwrap_or(false)
            && sample_path_equal(&self.compressed, compressed).unwrap_or(false)
    }
}
fn sample_validate_checkpoint(
    settings: &Settings,
    selected: &Path,
    selected_is_file: bool,
    journal: &Value,
    cancelled: &AtomicBool,
) -> Result<VerifiedSample> {
    let original = PathBuf::from(
        journal["SourcePath"]
            .as_str()
            .ok_or("The saved sample has no source path.")?,
    );
    let compressed = PathBuf::from(
        journal["OutputPath"]
            .as_str()
            .ok_or("The saved sample has no output path.")?,
    );
    if !sample_source_selected(&original, selected, selected_is_file)? {
        return Err("The saved sample does not belong to the selected source.".into());
    }
    if settings
        .excluded_paths
        .iter()
        .any(|path| sample_path_equal(&original, Path::new(path)).unwrap_or(false))
    {
        return Err("The saved sample is on the avoid list.".into());
    }
    let base = if selected_is_file {
        selected
            .parent()
            .ok_or("The selected file has no parent folder.")?
    } else {
        selected
    };
    let relative = original
        .components()
        .skip(base.components().count())
        .collect::<PathBuf>();
    let mut expected = output_root(settings)?.join(relative);
    if settings.container != "original" {
        expected.set_extension(&settings.container);
    }
    let mut legacy = settings.clone();
    legacy.output_scope = "legacy".into();
    let mut previous = effective_output_root(&legacy, base)?.join(
        original
            .components()
            .skip(base.components().count())
            .collect::<PathBuf>(),
    );
    if settings.container != "original" {
        previous.set_extension(&settings.container);
    }
    if (!sample_path_equal(&expected, &compressed)? && !sample_path_equal(&previous, &compressed)?)
        || sample_path_equal(&original, &compressed)?
    {
        return Err(
            "The saved sample does not match the selected output folder or container.".into(),
        );
    }
    let _original_folders = sample_pin_directories(
        original
            .parent()
            .ok_or("The sample source has no parent folder.")?,
    )?;
    let _output_folders = sample_pin_directories(
        compressed
            .parent()
            .ok_or("The sample output has no parent folder.")?,
    )?;
    let mut original_file = sample_open_file(&original)?;
    let mut output_file = sample_open_file(&compressed)?;
    let original_metadata = original_file
        .metadata()
        .map_err(|error| error.to_string())?;
    let ticks = original_metadata
        .last_write_time()
        .checked_add(504_911_232_000_000_000)
        .ok_or("The source timestamp is invalid.")?;
    if journal["SourceLength"].as_u64() != Some(original_metadata.len())
        || journal["SourceWriteTicks"].as_u64() != Some(ticks)
    {
        return Err("The source size or timestamp changed since this sample was created. Create a new sample.".into());
    }
    for (file, length_key, hash_key) in [
        (&mut original_file, "SourceLength", "SourceHash"),
        (&mut output_file, "OutputLength", "OutputHash"),
    ] {
        let hash = journal[hash_key]
            .as_str()
            .filter(|hash| sample_valid_hash(hash))
            .ok_or("The sample checkpoint has no valid SHA-256 record.")?;
        if journal[length_key].as_u64()
            != Some(file.metadata().map_err(|error| error.to_string())?.len())
            || !sample_hash(&mut BulkFile::new(file), cancelled)?.eq_ignore_ascii_case(hash)
        {
            return Err("The saved original or sample has changed. Recovery was refused; both files have been preserved.".into());
        }
    }
    let original_probe = probe(&original, cancelled)?;
    let output_probe = probe(&compressed, cancelled)?;
    let dimensions = |metadata: &Value| -> Option<(u64, u64)> {
        metadata["streams"]
            .as_array()?
            .iter()
            .find(|stream| {
                stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1
            })
            .and_then(|stream| Some((stream["width"].as_u64()?, stream["height"].as_u64()?)))
    };
    let (width, height) = dimensions(&output_probe)
        .filter(|(width, height)| *width > 0 && *height > 0)
        .ok_or("The saved sample has no usable video stream.")?;
    let (source_width, source_height) =
        dimensions(&original_probe).ok_or("The original no longer has a usable video stream.")?;
    let duration = value_number(&original_probe["format"]["duration"]);
    let output_duration = value_number(&output_probe["format"]["duration"]);
    if !duration.is_finite()
        || duration <= 0.0
        || !output_duration.is_finite()
        || (duration - output_duration).abs() > (duration * 0.01).clamp(0.5, 2.0)
    {
        return Err(
            "The saved sample is not a complete video matching the original duration.".into(),
        );
    }
    let cropped_width = source_width
        .checked_sub(
            settings.advanced_encoding.crop_left as u64
                + settings.advanced_encoding.crop_right as u64,
        )
        .ok_or("The sample crop is invalid.")?;
    let cropped_height = source_height
        .checked_sub(
            settings.advanced_encoding.crop_top as u64
                + settings.advanced_encoding.crop_bottom as u64,
        )
        .ok_or("The sample crop is invalid.")?;
    if (settings.max_height == 0 || cropped_height <= settings.max_height as u64)
        && (width != cropped_width || height != cropped_height)
        || settings.max_height > 0 && height > settings.max_height as u64
    {
        return Err("The saved sample dimensions do not match the selected resolution.".into());
    }
    let video = |metadata: &Value| {
        metadata["streams"]
            .as_array()
            .and_then(|streams| {
                streams.iter().find(|stream| {
                    stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1
                })
            })
            .cloned()
    };
    let mut source_video = video(&original_probe).ok_or("The original has no video stream.")?;
    if settings.advanced_encoding.deinterlace {
        source_video["field_order"] = json!("progressive");
    }
    let output_video = video(&output_probe).ok_or("The sample has no video stream.")?;
    let copied = journal["ContainerCopy"] == true;
    let expected_codec = if copied {
        let source_codec = source_video["codec_name"]
            .as_str()
            .ok_or("The source video codec is unknown.")?;
        let mp4 = crate::model::is_mp4_input(
            &original,
            original_probe["format"]["format_name"]
                .as_str()
                .unwrap_or_default(),
        );
        let reduce =
            crate::model::frame_rate_filter(&source_video, &settings.max_frame_rate)?.is_some();
        if settings.video_processing(source_codec, mp4, source_height, reduce)
            != crate::model::VideoProcessing::CopyToMatroska
        {
            return Err(
                "The saved track copy does not match the selected processing settings.".into(),
            );
        }
        source_codec
    } else {
        &settings.advanced_encoding.video_codec
    };
    if output_video["codec_name"].as_str() != Some(expected_codec) {
        return Err("The saved sample does not contain the expected video codec.".into());
    }
    crate::model::validate_frame_rate_output(
        &source_video,
        &output_video,
        &settings.max_frame_rate,
    )?;
    let summary = json!({"Language":"en-GB","WorkflowVersion":2,"Status":"Complete","Restored":true,"SourcePath":settings.source,"OutputRoot":output_root(settings)?,
        "Results":[{"SourcePath":original,"OutputPath":compressed,"OriginalBytes":journal["SourceLength"],"OutputBytes":journal["OutputLength"],
        "SavingPercent":journal["SavingPercent"],"OutputHash":journal["OutputHash"],"ContainerCopy":copied,"DurationSeconds":duration,"Status":"Complete","Reason":"Existing full sample verified for fresh review"}]});
    Ok(VerifiedSample {
        summary,
        original_probe,
        output_probe,
        _original_file: original_file,
        _output_file: output_file,
        _original_folders,
        _output_folders,
    })
}
fn sample_matches_requested_files(
    journal: &Value,
    original: Option<&Path>,
    output: Option<&Path>,
) -> bool {
    [("SourcePath", original), ("OutputPath", output)]
        .into_iter()
        .all(|(key, requested)| {
            requested.is_none_or(|requested| {
                journal[key].as_str().is_some_and(|path| {
                    sample_path_equal(Path::new(path), requested).unwrap_or(false)
                })
            })
        })
}

fn restore_existing_sample(
    settings: &Settings,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    original: Option<&Path>,
    output: Option<&Path>,
) -> Result<Option<VerifiedSample>> {
    let work = PathBuf::from(settings.work.trim());
    sample_path_key(&work)?;
    if unsafe { GetDriveTypeW(wide(root_path(&work).as_os_str()).as_ptr()) } != 3 {
        return Err("Job storage must be on a local fixed drive.".into());
    }
    let jobs = work.join("jobs");
    let history = checkpoint_history(&work)?;
    let selected = source_path(settings)?;
    let selected_is_file = selected.is_file();
    let (expected_settings, expected_hash) = sample_expected_settings(settings)?;
    let mut candidates = Vec::new();
    let mut checkpoints = Vec::new();
    let hasher = CheckpointHasher::new()?;
    let mut identity = ArchiveIdentity::default();
    for root in [&jobs, &history] {
        if !root.exists() {
            continue;
        }
        let _folders = sample_pin_directories(root)?;
        for entry in
            fs::read_dir(root).map_err(|error| err("Read saved sample checkpoints", error))?
        {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Sample verification stopped safely.".into());
            }
            let entry = entry.map_err(|error| err("Read saved sample entry", error))?;
            let name = entry.file_name();
            let text = name.to_string_lossy();
            let metadata = fs::symlink_metadata(entry.path()).map_err(|error| error.to_string())?;
            if metadata.file_attributes() & REPARSE != 0 {
                continue;
            }
            if root == &jobs && sample_valid_hash(&text) && metadata.is_dir() {
                checkpoints.push(entry.path().join("job.json"));
            } else if root == &history
                && crate::workspace_cleanup::history_record_name(&text)
                && metadata.is_file()
            {
                checkpoints.push(entry.path());
            }
            if checkpoints.len() > 100_000 {
                return Err("Too many saved checkpoints to restore automatically.".into());
            }
        }
    }
    for checkpoint in checkpoints {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Sample verification stopped safely.".into());
        }
        let _folders = sample_pin_directories(
            checkpoint
                .parent()
                .ok_or("Saved checkpoint parent is missing")?,
        )?;
        if !checkpoint.exists() {
            continue;
        }
        let mut file = sample_open_file(&checkpoint)?;
        if file.metadata().map_err(|error| error.to_string())?.len() > 1024 * 1024 {
            continue;
        }
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|error| err("Read saved sample checkpoint", error))?;
        let archive = checkpoint.parent() == Some(history.as_path());
        let name = checkpoint
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("Invalid sample checkpoint name.")?;
        let Ok(journal) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if journal["Language"] != "en-GB"
            || journal["WorkflowVersion"] != 2
            || journal["Mode"] != "Keep"
            || journal["State"] != "Complete"
            || journal["OriginalDeleted"] == true
            || journal["LocalOriginalOnly"] == true
            || journal["Settings"] != expected_settings
            || !journal["SettingsHash"]
                .as_str()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&expected_hash))
        {
            continue;
        }
        let Some(source) = journal["SourcePath"].as_str() else {
            continue;
        };
        if !sample_matches_requested_files(&journal, original, output) {
            continue;
        }
        if !sample_source_selected(Path::new(source), &selected, selected_is_file).unwrap_or(false)
        {
            continue;
        }
        if archive
            && !hasher
                .hash(text.as_bytes(), cancelled)?
                .eq_ignore_ascii_case(&name[65..129])
        {
            continue;
        }
        let updated = if archive {
            let Some(time) = identity.verified_time(&journal, &name[..64], &hasher, cancelled)?
            else {
                continue;
            };
            time
        } else {
            let job_id = checkpoint
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .ok_or("Invalid sample job identity.")?;
            if !identity.active_matches(&journal, job_id, &hasher, cancelled)? {
                continue;
            }
            journal["UpdatedUtc"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        candidates.push((checkpoint, journal, updated));
    }
    candidates.sort_by(|first, second| {
        first.1["SourcePath"]
            .as_str()
            .cmp(&second.1["SourcePath"].as_str())
            .then_with(|| second.2.cmp(&first.2))
    });
    let mut last_error = None;
    for (index, (checkpoint, journal, _)) in candidates.iter().enumerate() {
        let _ = tx.send(Event::State(format!(
            "Verifying saved full sample {} of {}",
            index + 1,
            candidates.len()
        )));
        // Pin the immutable history record throughout verification; sample
        // loading still checks both current files before granting a ticket.
        let _folders = sample_pin_directories(
            checkpoint
                .parent()
                .ok_or("Saved checkpoint parent is missing")?,
        )?;
        let mut file = sample_open_file(checkpoint)?;
        let mut current = String::new();
        if file.metadata().map_err(|error| error.to_string())?.len() > 1024 * 1024 {
            continue;
        }
        file.read_to_string(&mut current)
            .map_err(|error| err("Recheck saved sample checkpoint", error))?;
        if checkpoint.parent() == Some(history.as_path()) {
            let name = checkpoint
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Invalid sample checkpoint name.")?;
            if !hasher
                .hash(current.as_bytes(), cancelled)?
                .eq_ignore_ascii_case(&name[65..129])
            {
                continue;
            }
        }
        if serde_json::from_str::<Value>(&current).ok().as_ref() != Some(journal) {
            continue;
        }
        match sample_validate_checkpoint(settings, &selected, selected_is_file, journal, cancelled)
        {
            Ok(summary) => return Ok(Some(summary)),
            Err(error) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }
    Ok(None)
}

fn verified_batch_lifecycle(events: &[Event], total: usize) -> Result<bool> {
    let (mut started, mut current, mut finished, mut handoff, mut engine_progress) =
        (false, false, false, false, false);
    let mut checked = 0;
    for event in events {
        match event {
            Event::BatchVerification(progress) => {
                if progress.total != total {
                    return Err("Generated batch verification changed its queue total.".into());
                }
                match progress.phase {
                    BatchVerificationPhase::Started => {
                        if started || finished || progress.checked != 0 {
                            return Err(
                                "Generated batch verification did not start at zero.".into()
                            );
                        }
                        started = true;
                    }
                    BatchVerificationPhase::ItemStarted => {
                        if !started
                            || current
                            || finished
                            || checked >= total
                            || progress.checked != checked
                        {
                            return Err("Generated batch verification announced an unchecked item as complete.".into());
                        }
                        current = true;
                    }
                    BatchVerificationPhase::ItemChecked => {
                        if !current || finished || progress.checked != checked + 1 {
                            return Err(
                                "Generated batch verification completed items out of order.".into(),
                            );
                        }
                        checked += 1;
                        current = false;
                    }
                    BatchVerificationPhase::Finished => {
                        if !started
                            || current
                            || finished
                            || checked != total
                            || progress.checked != total
                        {
                            return Err("Generated batch verification finished before all decisions completed.".into());
                        }
                        finished = true;
                    }
                }
            }
            Event::State(state) if state == "Processing queued videos" => {
                if !finished || handoff {
                    return Err("Generated compression handoff preceded verification completion or repeated.".into());
                }
                handoff = true;
            }
            Event::Progress(value) if value["Event"] == "ResumeVerification" => {
                if !current || finished {
                    return Err("Generated saved-media reads escaped their current item.".into());
                }
            }
            Event::Progress(_) => {
                if !finished || !handoff {
                    return Err(
                        "Generated compression progress preceded its processing status.".into(),
                    );
                }
                engine_progress = true;
            }
            _ => {}
        }
    }
    if !started || current || !finished || checked != total || handoff != engine_progress {
        return Err("Generated batch verification or processing handoff was incomplete.".into());
    }
    Ok(handoff)
}

fn selected_compression_retry_self_test(
    settings: Settings,
    items: Vec<MediaItem>,
) -> Result<Value> {
    use crate::batch_resume::{Lease, SourceStamp, recovery::CompressionRetry};
    if settings.replace_originals || settings.move_originals || settings.container != "mkv" {
        return Err("The selected retry fixture must use separate Matroska output.".into());
    }
    let mut lease = Lease::begin(settings.clone(), items.clone())?;
    let selected = &items[1].path;
    let held = json!({"SourcePath":items[2].path,"Status":"Failed","Reason":"Generated unchecked hold","QueueComplete":false});
    let completed = json!({"SourcePath":items[3].path,"Status":"Skipped","Reason":"Recorded fixture completion","QueueComplete":true});
    lease.batch.remember_result(&json!({"SourcePath":selected,"Status":"Failed","Reason":"Generated selected hold","QueueComplete":false}));
    lease.batch.remember_result(&held);
    lease.batch.remember_result(&completed);
    // A legacy missing stamp at a non-zero index exercises the scoped planner.
    lease.batch.source_stamps[0] = SourceStamp::read(&items[0].path);
    lease.save("Needs Attention")?;
    let id = lease.batch.id.clone();
    let row = crate::health::HealthRow {
        path: selected.clone(),
        status: crate::health::CLEAN.into(),
        ..Default::default()
    };
    let retry = CompressionRetry::for_selection(&[&row], std::slice::from_ref(&lease.batch))
        .ok_or("The clean selected fixture could not be retried.")?;
    drop(lease);
    let mut controller = Controller::new();
    controller.retry_saved_compression(retry)?;
    let events = wait_test(&mut controller)?;
    let summary = events
        .iter()
        .find_map(|event| match event {
            Event::EngineFinished {
                exit_code: 0,
                summary,
                ..
            } => Some(summary),
            _ => None,
        })
        .ok_or("The selected compression retry did not finish.")?;
    let saved = crate::batch_resume::saved(&id)?;
    let results = saved_result_index(&saved.results);
    let entries = summary["Results"]
        .as_array()
        .ok_or("The retry summary is missing its results.")?;
    let output = entries
        .first()
        .and_then(|row| row["OutputPath"].as_str())
        .map(Path::new)
        .ok_or("The selected retry output is missing.")?;
    if summary["Status"] != "Complete"
        || summary["Counts"]["Encoded"] != 1
        || entries.len() != 1
        || entries[0]["SourcePath"] != json!(selected)
        || !terminal_batch_result(&entries[0])
        || !output.is_file()
        || !saved.pending()
        || saved.settings != settings
        || results.contains_key(&crate::queue_selection::key(&items[0].path))
        || results.get(&crate::queue_selection::key(&items[2].path)) != Some(&&held)
        || results.get(&crate::queue_selection::key(&items[3].path)) != Some(&&completed)
        || !saved.source_stamps[0]
            .as_ref()
            .is_some_and(|stamp| stamp.matches(&items[0].path))
        || !saved.source_stamps[1]
            .as_ref()
            .is_some_and(|stamp| stamp.matches(selected))
    {
        return Err("The selected retry changed unrelated saved work or failed to record the selected result.".into());
    }
    Ok(
        json!({"Language":"en-GB","Status":"Passed","Mode":"retry-selected",
        "SelectedEncoded":1,"UncheckedWorkPreserved":true,"SavedSettingsPreserved":true,
        "SourceStampsVerified":true,"Output":output,"ActualMediaUsed":false}),
    )
}

pub fn saved_batch_self_test() -> Result<Value> {
    let root = PathBuf::from(
        std::env::var_os("VIDEO_COMPRESSION_BATCH_RESUME_TEST_ROOT")
            .ok_or("The explicit batch test requires an isolated root.")?,
    );
    let mode = std::env::var("VIDEO_COMPRESSION_BATCH_RESUME_TEST_MODE")
        .map_err(|_| "The explicit batch test requires a mode.")?;
    if !root.is_absolute()
        || ![
            "seed",
            "pause-close",
            "crash",
            "resume",
            "fresh-export",
            "recheck",
            "omit-data-resume",
            "retry-selected",
        ]
        .contains(&mode.as_str())
    {
        return Err("Invalid isolated batch test root or mode.".into());
    }
    let preferences = std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT")
        .map(PathBuf::from)
        .ok_or("The batch test requires isolated preferences.")?;
    let reports = std::env::var_os("VIDEO_COMPRESSION_REPORT_ROOT")
        .map(PathBuf::from)
        .ok_or("The batch test requires isolated reports.")?;
    if !sample_path_equal(&preferences, &root.join("preferences"))?
        || !sample_path_equal(&reports, &root.join("reports"))?
    {
        return Err(
            "Batch test preferences and reports must remain inside the generated root.".into(),
        );
    }
    let marker: Value = serde_json::from_slice(
        &fs::read(root.join("audit-owned-en-GB.json")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if marker["Language"] != "en-GB"
        || marker["Kind"] != "generated-batch-resume"
        || marker["AllowGeneratedMediaOnly"] != true
    {
        return Err("The batch test root is not an explicitly generated fixture.".into());
    }
    let request: Value = serde_json::from_slice(
        &fs::read(root.join("request-en-GB.json")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let settings: Settings =
        serde_json::from_value(request["Settings"].clone()).map_err(|error| error.to_string())?;
    let items: Vec<MediaItem> =
        serde_json::from_value(request["Items"].clone()).map_err(|error| error.to_string())?;
    let expected_count = match mode.as_str() {
        "retry-selected" => 4,
        "omit-data-resume" => 3,
        _ => 2,
    };
    if items.len() != expected_count
        || !sample_path_equal(Path::new(&settings.source), &root.join("source"))?
        || !sample_path_equal(Path::new(&settings.work), &root.join("jobs"))?
        || !sample_path_equal(Path::new(&settings.output), &root.join("output"))?
        || items
            .iter()
            .any(|item| !item.path.starts_with(root.join("source")))
    {
        return Err("The test queue escapes its generated fixture.".into());
    }
    let seed_path = root.join("seed-en-GB.json");
    let mut seed = json!({"Language":"en-GB","Mode":mode,"MaximumEncoded":if mode=="pause-close"{2}else{1},"MinimumEncoded":if mode=="crash"{0}else if mode=="pause-close"{2}else{1}});
    let cancelled = AtomicBool::new(false);
    if mode == "omit-data-resume" {
        return auxiliary_data_resume_self_test(settings, items, &request);
    }
    if mode == "retry-selected" {
        return selected_compression_retry_self_test(settings, items);
    }
    if mode == "seed" {
        let mut lease = crate::batch_resume::Lease::begin(settings.clone(), items.clone())?;
        lease.batch.source_stamps = items
            .iter()
            .map(|item| crate::batch_resume::SourceStamp::read(&item.path))
            .collect();
        lease.save("Running")?;
        let mut controller = Controller::new();
        controller.start_selected(settings, vec![items[0].path.clone()])?;
        let events = wait_test(&mut controller)?;
        let result = events
            .iter()
            .find_map(|event| {
                if let Event::EngineFinished {
                    exit_code: 0,
                    summary,
                    ..
                } = event
                {
                    Some(summary)
                } else {
                    None
                }
            })
            .ok_or("The generated first video did not complete.")?;
        if result["Counts"]["Encoded"] != 1 || result["Counts"]["Failed"] != 0 {
            return Err("The generated seed video did not produce one valid result.".into());
        }
        lease.save("Paused")?;
        seed["Id"] = json!(lease.batch.id);
        seed["SavedElapsedMillis"] = json!(lease.batch.elapsed_millis);
        seed["FirstOutput"] = result["Results"][0]["OutputPath"].clone();
        seed["FirstOutputHash"] = result["Results"][0]["OutputHash"].clone();
        // Deliberately omit result caching: authoritative journals must recover a lost completion event.
    } else if mode == "fresh-export" {
        // This explicit generated-only case exercises the real new-batch and
        // resume controllers, not merely the individual matching helper.
        let completed = |events: &[Event]| -> Result<Value> {
            events
                .iter()
                .find_map(|event| match event {
                    Event::EngineFinished {
                        kind: RunKind::Library,
                        summary,
                        ..
                    } => Some(summary.clone()),
                    _ => None,
                })
                .ok_or("The generated batch produced no terminal summary.".into())
        };
        let mut controller = Controller::new();
        controller.start_saved_batch(settings.clone(), items.clone())?;
        let summary = completed(&wait_test(&mut controller)?)?;
        if summary["Status"] != "Complete"
            || summary["Counts"]["Failed"] != 0
            || summary["Counts"]["Encoded"] != 2
        {
            return Err(format!(
                "The fresh generated destination did not encode both originals: {summary}"
            ));
        }
        let outputs = summary["Results"]
            .as_array()
            .ok_or("Generated output results are missing.")?
            .iter()
            .map(|result| {
                Ok((
                    PathBuf::from(
                        result["OutputPath"]
                            .as_str()
                            .ok_or("Generated output location is missing.")?,
                    ),
                    result["OutputHash"]
                        .as_str()
                        .ok_or("Generated output hash is missing.")?
                        .to_owned(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        if outputs.len() != 2 {
            return Err("The fresh generated export lost a queue item.".into());
        }
        // Another new batch cannot overwrite the same outputs merely because
        // different encoding settings were explicitly selected.
        let mut changed = settings.clone();
        changed.crf = if changed.crf == 28 { 27 } else { 28 };
        controller.start_saved_batch(changed, items.clone())?;
        let same_destination = completed(&wait_test(&mut controller)?)?;
        if same_destination["Counts"]["Failed"] != 2 {
            return Err("The generated existing destinations were not protected.".into());
        }
        for (path, expected) in &outputs {
            if !sample_hash(&mut sample_open_file(path)?, &cancelled)?
                .eq_ignore_ascii_case(expected)
            {
                return Err(
                    "A generated completed output changed during a blocked overwrite.".into(),
                );
            }
        }
        // A saved queue remains immutable: another source's completed context
        // must never be silently substituted during resume.
        let mut strict = settings.clone();
        strict.output = root
            .join("immutable-resume-output")
            .to_string_lossy()
            .into_owned();
        let mut lease = crate::batch_resume::Lease::begin(strict, items.clone())?;
        lease.save("Paused")?;
        let strict_id = lease.batch.id.clone();
        drop(lease);
        controller.resume_saved_batch(strict_id, None)?;
        let resumed = completed(&wait_test(&mut controller)?)?;
        if resumed["Counts"]["Failed"] != 2 || root.join("immutable-resume-output").exists() {
            return Err("The generated immutable resume changed its recorded context.".into());
        }
        for source in request["SourceHashes"]
            .as_array()
            .ok_or("Generated source identities are missing.")?
        {
            let path = Path::new(
                source["Path"]
                    .as_str()
                    .ok_or("Generated source identity is invalid.")?,
            );
            if !sample_hash(&mut sample_open_file(path)?, &cancelled)?
                .eq_ignore_ascii_case(source["SHA256"].as_str().unwrap_or(""))
            {
                return Err(
                    "A generated original changed during the new/resumed batch checks.".into(),
                );
            }
        }
        let report = json!({"Language":"en-GB","Status":"Passed","Mode":"fresh-export","FreshDestinationEncoded":2,
            "SameDestinationProtected":true,"ResumeContextImmutable":true,"OriginalsUnchanged":true,"ActualMediaUsed":false});
        fs::write(
            root.join("fresh-export-verification-en-GB.json"),
            serde_json::to_vec_pretty(&report).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        return Ok(report);
    } else if mode == "pause-close" || mode == "crash" {
        let mut controller = Controller::new();
        controller.start_saved_batch(settings, items.clone())?;
        let started = Instant::now();
        let mut pause_sent = false;
        let mut stopped = false;
        let mut paused = false;
        loop {
            if mode == "pause-close" && controller.can_pause() && !pause_sent {
                controller.pause()?;
                pause_sent = true;
            }
            for event in controller.poll() {
                match event {
                    Event::BatchSaved(batch) => {
                        seed["Id"] = json!(batch.id);
                        seed["SavedElapsedMillis"] = json!(batch.elapsed_millis);
                    }
                    Event::Progress(value) if value["Event"] == "Paused" => {
                        paused = true;
                        if !stopped {
                            controller.stop()?;
                            stopped = true;
                        }
                    }
                    Event::VideoResult(value)
                        if mode == "crash"
                            && value["QueueComplete"] == true
                            && value["Status"] != "Skipped" =>
                    {
                        seed["FirstOutput"] = value["OutputPath"].clone();
                        seed["FirstOutputHash"] = value["OutputHash"].clone();
                        fs::write(
                            &seed_path,
                            serde_json::to_vec_pretty(&seed).map_err(|error| error.to_string())?,
                        )
                        .map_err(|error| error.to_string())?;
                        // This explicitly invoked fixture exits without running Rust destructors.
                        std::process::exit(23);
                    }
                    Event::Failed(error) => return Err(error),
                    _ => {}
                }
            }
            if !controller.is_busy() {
                break;
            }
            if started.elapsed() > Duration::from_secs(90) {
                controller.stop()?;
                return Err(
                    "The isolated pause/crash check timed out; safe stop requested.".into(),
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !paused || !stopped {
            return Err("The generated batch did not reach a paused safe stop.".into());
        }
        seed["PausedBeforeClose"] = json!(true);
    } else if mode == "recheck" {
        let mut controller = Controller::new();
        controller.start_saved_batch(settings, items.clone())?;
        let events = wait_test(&mut controller)?;
        let handoff = verified_batch_lifecycle(&events, items.len())?;
        let summary = events
            .iter()
            .find_map(|event| {
                if let Event::EngineFinished {
                    exit_code: 0,
                    summary,
                    ..
                } = event
                {
                    Some(summary)
                } else {
                    None
                }
            })
            .ok_or("The generated completed-output recheck did not finish.")?;
        if handoff
            || summary["Status"] != "Complete"
            || summary["Counts"]["Failed"] != 0
            || summary["Counts"]["Encoded"].as_u64().unwrap_or(0) != 0
            || summary["Results"].as_array().is_none_or(|rows| {
                rows.len() != items.len() || rows.iter().any(|row| row["QueueComplete"] != true)
            })
        {
            return Err(
                "The generated completed-output recheck started unnecessary work or lost results."
                    .into(),
            );
        }
        let report = json!({"Language":"en-GB","Status":"Passed","Mode":"recheck","QueueResults":items.len(),
            "EncodedDuringResume":0,"VerificationLifecycleVerified":true,"ProcessingHandoffSeen":false,"NoWorkLifecycleVerified":true,"ActualMediaUsed":false});
        fs::write(
            root.join("recheck-verification-en-GB.json"),
            serde_json::to_vec_pretty(&report).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        return Ok(report);
    } else {
        seed = serde_json::from_slice(&fs::read(&seed_path).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
        let id = seed["Id"]
            .as_str()
            .ok_or("The generated saved batch has no identity.")?;
        let mut controller = Controller::new();
        controller.resume_saved_batch(id.into(), None)?;
        let events = wait_test(&mut controller)?;
        let handoff = verified_batch_lifecycle(&events, items.len())?;
        let summary = events
            .iter()
            .find_map(|event| {
                if let Event::EngineFinished {
                    exit_code: 0,
                    summary,
                    ..
                } = event
                {
                    Some(summary)
                } else {
                    None
                }
            })
            .ok_or("The generated saved batch did not finish.")?;
        let encoded = summary["Counts"]["Encoded"].as_u64().unwrap_or(0);
        if summary["Status"] != "Complete"
            || summary["Counts"]["Failed"] != 0
            || encoded > seed["MaximumEncoded"].as_u64().unwrap_or(0)
            || encoded < seed["MinimumEncoded"].as_u64().unwrap_or(0)
        {
            return Err(format!(
                "Unexpected generated continuation result: {summary}"
            ));
        }
        if summary["Results"]
            .as_array()
            .is_none_or(|results| results.len() != 2)
        {
            return Err("The generated continuation lost queued results.".into());
        }
        if let Some(output) = seed["FirstOutput"].as_str() {
            let mut file = sample_open_file(Path::new(output))?;
            if !sample_hash(&mut file, &cancelled)?
                .eq_ignore_ascii_case(seed["FirstOutputHash"].as_str().unwrap_or(""))
            {
                return Err(
                    "The already completed generated output changed during continuation.".into(),
                );
            }
        }
        let record = crate::batch_resume::saved(id)?;
        if record.settings.processing_mode == "sequential" && seed["Mode"] != "gui-pause-close" {
            let actual: Vec<_> = summary["Results"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["SourcePath"].as_str().map(PathBuf::from))
                .collect();
            if actual != record.paths() {
                return Err("The generated sequential batch changed its saved queue order.".into());
            }
        }
        if record.pending()
            || record.elapsed_millis < seed["SavedElapsedMillis"].as_u64().unwrap_or(0)
        {
            return Err("The generated batch completion or elapsed time was not committed.".into());
        }
        for source in request["SourceHashes"]
            .as_array()
            .ok_or("Generated source identities are missing.")?
        {
            let path = Path::new(
                source["Path"]
                    .as_str()
                    .ok_or("A generated source path is invalid.")?,
            );
            if !record.settings.replace_originals {
                let mut file = sample_open_file(path)?;
                if !sample_hash(&mut file, &cancelled)?
                    .eq_ignore_ascii_case(source["SHA256"].as_str().unwrap_or(""))
                {
                    return Err("A generated original changed during continuation.".into());
                }
            } else if !resume_output(&record, path)?.is_file() {
                return Err(
                    "A generated replacement was not returned to its selected container.".into(),
                );
            }
        }
        let messages: Vec<_> = events
            .iter()
            .filter_map(|event| {
                if let Event::Log(line) = event {
                    Some(line.as_str())
                } else {
                    None
                }
            })
            .collect();
        // A manifest hit preserves the original item's reason. The verification
        // events identify reused files regardless of how that reason is worded.
        let mut logged_paths: Vec<_> = messages
            .iter()
            .filter_map(|line| {
                line.strip_prefix("REUSED: ")?
                    .split_once(" | ")
                    .map(|(path, _)| path)
            })
            .collect();
        let mut expected_paths: Vec<_> = events
            .iter()
            .take_while(|event| {
                !matches!(
                    event,
                    Event::BatchVerification(BatchVerificationProgress {
                        phase: BatchVerificationPhase::Finished,
                        ..
                    })
                )
            })
            .filter_map(|event| match event {
                Event::VideoResult(row)
                    if matches!(row["Status"].as_str(), Some("Kept" | "Replaced")) =>
                {
                    row["SourcePath"].as_str()
                }
                _ => None,
            })
            .collect();
        logged_paths.sort_unstable();
        expected_paths.sort_unstable();
        let reused_logs = logged_paths.len();
        if logged_paths != expected_paths
            || logged_paths.windows(2).any(|paths| paths[0] == paths[1])
            || messages
                .iter()
                .filter(|line| {
                    line.starts_with("Batch checks:")
                        || line.starts_with("Saved queue restored from its checksummed manifest.")
                })
                .count()
                != 1
        {
            return Err("The generated continuation did not log each verified result once and one reconciliation summary.".into());
        }
        let report = json!({"Language":"en-GB","Status":"Passed","Mode":seed["Mode"],"QueueResults":2,"EncodedDuringResume":encoded,
            "CompletedOutputPreserved":true,"OriginalHandlingVerified":true,"ElapsedContinued":true,"CompletionCommitted":true,
            "ReconciliationLogsVerified":true,"ReusedLogEntries":reused_logs,"VerificationLifecycleVerified":true,
            "ProcessingHandoffSeen":handoff,"ActualMediaUsed":false});
        fs::write(
            root.join("verification-en-GB.json"),
            serde_json::to_vec_pretty(&report).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        return Ok(report);
    }
    fs::write(
        seed_path,
        serde_json::to_vec_pretty(&seed).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    Ok(json!({"Language":"en-GB","Status":"Prepared","Mode":mode,"Saved":true}))
}

fn validate_new_batch_destination(settings: &Settings) -> Result<()> {
    if !settings.replace_originals
        && (!matches!(
            settings.output_scope.as_str(),
            "source-root" | "selected-folders"
        ) || settings.output.trim().is_empty())
    {
        return Err("Choose an output folder before starting a separate-copy batch.".into());
    }
    Ok(())
}

enum SavedBatchRequest {
    New(Settings, Vec<MediaItem>),
    Resume {
        id: String,
        omit_data_settings: Option<Settings>,
    },
    Retry(crate::batch_resume::recovery::CompressionRetry),
}

fn auxiliary_data_resume_self_test(
    settings: Settings,
    items: Vec<MediaItem>,
    request: &Value,
) -> Result<Value> {
    if !settings.omit_auxiliary_data_tracks
        || settings.replace_originals
        || settings.processing_mode != "sequential"
    {
        return Err("The generated data-track retry requires sequential separate copies with omission enabled.".into());
    }
    let original_settings = Settings {
        omit_auxiliary_data_tracks: false,
        ..settings.clone()
    };
    let mut lease = crate::batch_resume::Lease::begin(original_settings.clone(), items.clone())?;
    lease.batch.source_stamps = items
        .iter()
        .map(|item| crate::batch_resume::SourceStamp::read(&item.path))
        .collect();
    lease.save("Paused")?;
    let id = lease.batch.id.clone();

    let mut controller = Controller::new();
    let paths: Vec<_> = items.iter().map(|item| item.path.clone()).collect();
    controller.start_selected(original_settings, paths[..2].to_vec())?;
    let seed = wait_test(&mut controller)?;
    let summary = |events: Vec<Event>| -> Result<Value> {
        events
            .into_iter()
            .find_map(|event| match event {
                Event::EngineFinished {
                    exit_code: 0,
                    summary,
                    ..
                } => Some(summary),
                _ => None,
            })
            .ok_or_else(|| "The generated data-track batch did not complete.".into())
    };
    let seed = summary(seed)?;
    if seed["Counts"]["Encoded"] != 1
        || seed["Counts"]["Skipped"] != 1
        || seed["Counts"]["Failed"] != 0
    {
        return Err(
            "The generated first run must skip the data track and encode the next video.".into(),
        );
    }
    let skipped = &seed["Results"][0];
    let completed = &seed["Results"][1];
    if skipped["SourcePath"] != json!(paths[0])
        || !skipped_for_auxiliary_data(skipped)
        || completed["SourcePath"] != json!(paths[1])
        || completed["Status"] != "Kept"
    {
        return Err(
            "The generated first run did not produce the expected skip and completed output."
                .into(),
        );
    }
    lease.batch.remember_result(skipped);
    lease.save_completion(skipped)?;
    // Leave the kept result in the authoritative job journal only, as if the
    // application had closed before that completion reached the saved queue.
    drop(lease);

    controller.resume_saved_batch(id.clone(), Some(settings))?;
    let events = wait_test(&mut controller)?;
    let handoff = verified_batch_lifecycle(&events, paths.len())?;
    let resumed = summary(events)?;
    let rows = resumed["Results"]
        .as_array()
        .ok_or("No generated retry results were returned.")?;
    let encoded: Vec<_> = rows
        .iter()
        .filter(|row| {
            row["Status"] == "Kept"
                && !row["Reason"].as_str().is_some_and(|reason| {
                    reason.starts_with("Previously completed output verified;")
                })
        })
        .filter_map(|row| row["SourcePath"].as_str().map(PathBuf::from))
        .collect();
    let reused = rows.iter().any(|row| {
        row["SourcePath"] == json!(paths[1])
            && row["OutputHash"] == completed["OutputHash"]
            && row["Reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("Previously completed output verified;"))
    });
    let checkpoint = crate::batch_resume::saved(&id)?;
    if !handoff
        || resumed["Counts"]["Encoded"] != 2
        || resumed["Counts"]["Failed"] != 0
        || encoded != [paths[0].clone(), paths[2].clone()]
        || !reused
        || checkpoint.pending()
        || !checkpoint.settings.omit_auxiliary_data_tracks
    {
        return Err(
            "The retry did not encode the rechecked video first and reuse the completed output."
                .into(),
        );
    }
    let cancelled = AtomicBool::new(false);
    let originals = request["SourceHashes"]
        .as_array()
        .ok_or("Generated source hashes are missing.")?;
    if originals.len() != paths.len() {
        return Err("The generated source hashes do not cover the queue.".into());
    }
    for path in &paths {
        let expected = originals
            .iter()
            .find(|row| row["Path"] == json!(path))
            .and_then(|row| row["SHA256"].as_str())
            .ok_or("A generated source hash is missing.")?;
        if !sample_hash(&mut sample_open_file(path)?, &cancelled)?.eq_ignore_ascii_case(expected) {
            return Err("A generated original changed during the data-track retry.".into());
        }
    }
    Ok(
        json!({"Language":"en-GB","Status":"Passed","Mode":"omit-data-resume","RetriedFirst":true,
        "EncodedDuringResume":2,"ReusedCompletedOutput":true,"OriginalsPreserved":true,"ActualMediaUsed":false}),
    )
}

fn saved_pause_state(value: &Value) -> Option<&'static str> {
    match value["Event"].as_str() {
        Some("Paused") => Some("Paused"),
        Some("Resumed") => Some("Running"),
        _ => None,
    }
}

fn resume_source_base(batch: &crate::batch_resume::SavedBatch) -> Result<&Path> {
    let source = Path::new(&batch.settings.source);
    if let [item] = batch.items.as_slice()
        && sample_path_equal(&item.path, source)?
    {
        source
            .parent()
            .ok_or_else(|| "The saved source has no parent folder.".into())
    } else {
        Ok(source)
    }
}
fn resume_output_at(settings: &Settings, path: &Path, base: &Path) -> Result<PathBuf> {
    let outside = "A saved video lies outside its source folder.";
    // Compare complete components with the same ordinal rules as selection.
    // Never trim by byte length or accept a similarly named sibling.
    let source = sample_path_key(path)?;
    let root_name = sample_path_key(base)?;
    let mut components = Path::new(&source).components();
    for expected in Path::new(&root_name).components() {
        let actual = components.next().ok_or(outside)?;
        if !selection_ordinal_equal(
            &actual.as_os_str().encode_wide().collect::<Vec<_>>(),
            &expected.as_os_str().encode_wide().collect::<Vec<_>>(),
        ) {
            return Err(outside.into());
        }
    }
    let relative = components.as_path();
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(outside.into());
    }
    let root = if settings.replace_originals {
        base.to_path_buf()
    } else {
        effective_output_root(settings, base)?
    };
    let mut output = root.join(relative);
    if settings.container != "original" {
        output.set_extension(&settings.container);
    }
    Ok(output)
}
fn journal_output(path: &Path, normal: PathBuf, journal: &Value) -> PathBuf {
    if let Some(distinct) = crate::return_outputs::distinct_output(path, &normal)
        && journal["OutputPath"]
            .as_str()
            .is_some_and(|saved| sample_path_equal(Path::new(saved), &distinct).unwrap_or(false))
    {
        return distinct;
    }
    normal
}

fn resume_output(batch: &crate::batch_resume::SavedBatch, path: &Path) -> Result<PathBuf> {
    resume_output_at(&batch.settings, path, resume_source_base(batch)?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JournalSelection {
    Fresh,
    Resume,
    Manifest,
    Return,
}
impl JournalSelection {
    fn restores_saved_results(self) -> bool {
        matches!(self, Self::Resume | Self::Manifest)
    }
}
#[derive(Default, Debug)]
struct ResumeJournalScan {
    outputs: std::collections::BTreeMap<String, Vec<Value>>,
    records: std::collections::BTreeMap<String, Value>,
    held: std::collections::BTreeMap<String, String>,
}
// Archived records already fit in memory. Reuse the provider and hash their
// original bytes, without allocating the streaming media verifier's buffer.
#[path = "archive_identity.rs"]
mod archive_identity;
use archive_identity::ArchiveIdentity;

struct CheckpointHasher {
    provider: isize,
}
impl Drop for CheckpointHasher {
    fn drop(&mut self) {
        unsafe {
            if self.provider != 0 {
                BCryptCloseAlgorithmProvider(self.provider, 0);
            }
        }
    }
}
impl CheckpointHasher {
    fn new() -> Result<Self> {
        let mut value = Self { provider: 0 };
        let name = wide(std::ffi::OsStr::new("SHA256"));
        if unsafe {
            BCryptOpenAlgorithmProvider(&mut value.provider, name.as_ptr(), std::ptr::null(), 0)
        } < 0
        {
            return Err("Windows could not prepare checkpoint identity verification.".into());
        }
        Ok(value)
    }
    fn hash(&self, bytes: &[u8], cancelled: &AtomicBool) -> Result<String> {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Batch verification stopped safely.".into());
        }
        let length =
            u32::try_from(bytes.len()).map_err(|_| "A checkpoint exceeds its supported length.")?;
        // The operation owns only the hash; the shared provider remains alive.
        let mut operation = SampleHasher {
            provider: 0,
            hash: 0,
        };
        let mut result = [0u8; 32];
        if unsafe {
            BCryptCreateHash(
                self.provider,
                &mut operation.hash,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                0,
                0,
            )
        } < 0
            || unsafe { BCryptHashData(operation.hash, bytes.as_ptr(), length, 0) } < 0
            || unsafe { BCryptFinishHash(operation.hash, result.as_mut_ptr(), 32, 0) } < 0
        {
            return Err("Checkpoint identity verification failed.".into());
        }
        if cancelled.load(Ordering::SeqCst) {
            return Err("Batch verification stopped safely.".into());
        }
        Ok(result.iter().map(|byte| format!("{byte:02x}")).collect())
    }
}

fn resume_journals(
    batch: &crate::batch_resume::SavedBatch,
    cancelled: &AtomicBool,
    selection: JournalSelection,
    tx: &Sender<Event>,
) -> Result<ResumeJournalScan> {
    collect_resume_journals(
        batch,
        cancelled,
        selection,
        tx,
        [
            (Path::new(&batch.settings.work).join("jobs"), false),
            (checkpoint_history(Path::new(&batch.settings.work))?, true),
        ],
    )
}

fn collect_resume_journals(
    batch: &crate::batch_resume::SavedBatch,
    cancelled: &AtomicBool,
    selection: JournalSelection,
    tx: &Sender<Event>,
    roots: [(PathBuf, bool); 2],
) -> Result<ResumeJournalScan> {
    use std::collections::{BTreeMap, BTreeSet};
    let recorded: BTreeSet<_> = if selection.restores_saved_results() {
        batch
            .results
            .iter()
            .filter(|row| terminal_batch_result(row))
            .filter_map(|row| row["SourcePath"].as_str())
            .map(|path| crate::queue_selection::key(Path::new(path)))
            .collect()
    } else {
        BTreeSet::new()
    };
    let wanted: BTreeMap<_, _> = batch
        .items
        .iter()
        .map(|item| (crate::queue_selection::key(&item.path), item.path.as_path()))
        .filter(|(key, _)| !recorded.contains(key))
        .collect();
    if wanted.is_empty() {
        return Ok(ResumeJournalScan::default());
    }
    let mode = if !batch.settings.replace_originals {
        "Keep"
    } else if batch.settings.move_originals {
        "Move"
    } else {
        "Replace"
    };
    let signature = if selection == JournalSelection::Return {
        None
    } else {
        Some(sample_expected_settings(&batch.settings)?.1)
    };
    let mut expected = BTreeMap::new();
    if selection != JournalSelection::Return {
        let base = resume_source_base(batch)?;
        let mut legacy = batch.settings.clone();
        legacy.output_scope = "legacy".into();
        for (key, path) in &wanted {
            let mut outputs = vec![resume_output_at(&batch.settings, path, base)?];
            if matches!(
                selection,
                JournalSelection::Resume | JournalSelection::Manifest
            ) && mode == "Keep"
                && batch.settings.output_scope == "source-root"
            {
                outputs.push(resume_output_at(&legacy, path, base)?);
            }
            if batch.settings.container != "original" {
                for index in 0..outputs.len() {
                    if let Some(distinct) =
                        crate::return_outputs::distinct_output(path, &outputs[index])
                    {
                        outputs.push(distinct);
                    }
                }
            }
            expected.insert(key.clone(), outputs);
        }
    }
    let mut scan = ResumeJournalScan::default();
    let mut ranks = BTreeMap::<String, (u8, String, bool)>::new();
    let mut known = BTreeMap::<String, BTreeSet<String>>::new();
    let mut unreadable = BTreeSet::new();
    let mut unreadable_count = 0usize;
    let hasher = CheckpointHasher::new()?;
    // Completed manifest entries already have durable outcomes. Their exact
    // archive identifiers need no file read unless their output is a pending input.
    // ASCII uses the same invariant casing as the writer. Other spellings retain
    // the existing managed identity checks.
    let mut completed_history = BTreeSet::new();
    if selection.restores_saved_results() {
        for row in batch
            .results
            .iter()
            .filter(|row| terminal_batch_result(row))
        {
            if let (Some(source), Some(output)) =
                (row["SourcePath"].as_str(), row["OutputPath"].as_str())
                && source.is_ascii()
                && output.is_ascii()
                && !wanted.contains_key(&crate::queue_selection::key(Path::new(output)))
            {
                let text = format!(
                    "{}|{}|{mode}",
                    source.to_ascii_uppercase(),
                    output.to_ascii_uppercase()
                );
                completed_history.insert(hasher.hash(text.as_bytes(), cancelled)?);
            }
        }
    }
    let mut identity = ArchiveIdentity::default();
    for (root, history) in roots {
        if !root
            .try_exists()
            .map_err(|error| err("Check recovery storage", error))?
        {
            continue;
        }
        let _pins = sample_pin_directories(&root)?;
        for (index, entry) in fs::read_dir(&root)
            .map_err(|error| err("Read batch checkpoints", error))?
            .enumerate()
        {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Batch verification stopped safely.".into());
            }
            if index >= 100_000 {
                return Err("Too many batch checkpoints; recovery data is retained.".into());
            }
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if history {
                if !crate::workspace_cleanup::history_record_name(&name) {
                    continue;
                }
                if completed_history.contains(&name[..64].to_ascii_lowercase()) {
                    continue;
                }
                entry.path()
            } else {
                if !sample_valid_hash(&name) {
                    continue;
                }
                entry.path().join("job.json")
            };
            let bytes = match crate::preferences::read_document_bytes(&path, 256 * 1024) {
                Ok(Some(bytes)) => bytes,
                Ok(None) if !history => continue,
                Ok(None) | Err(_) if history => {
                    unreadable.insert(name[..64].to_ascii_lowercase());
                    unreadable_count += 1;
                    continue;
                }
                Err(error) => return Err(error),
                Ok(None) => continue,
            };
            // Never use a path in an unverified document to decide whether that
            // document matters to this batch or a return-to-source operation.
            if history
                && !hasher
                    .hash(&bytes, cancelled)?
                    .eq_ignore_ascii_case(&name[65..129])
            {
                unreadable.insert(name[..64].to_ascii_lowercase());
                unreadable_count += 1;
                continue;
            }
            let mut value:Value=match serde_json::from_slice(&bytes) {
                Ok(value)=>value,
                Err(_) if history=>{unreadable.insert(name[..64].to_ascii_lowercase());unreadable_count+=1;continue;},
                Err(_)=>return Err("An active batch checkpoint is unreadable; recovery data is retained and new work was not started.".into()),
            };
            if history
                && (value["Language"] != "en-GB"
                    || value["WorkflowVersion"] != 2
                    || value["LocalOriginalOnly"] == true
                    || !matches!(value["Mode"].as_str(), Some("Keep" | "Move" | "Replace"))
                    || !matches!(
                        value["State"].as_str(),
                        Some("Complete" | "Skipped" | "Restored")
                    )
                    || !value["OutputPath"]
                        .as_str()
                        .is_some_and(|path| sample_path_key(Path::new(path)).is_ok()))
            {
                unreadable.insert(name[..64].to_ascii_lowercase());
                unreadable_count += 1;
                continue;
            }
            if history {
                let Some(time) = identity.verified_time(&value, &name[..64], &hasher, cancelled)?
                else {
                    unreadable.insert(name[..64].to_ascii_lowercase());
                    unreadable_count += 1;
                    continue;
                };
                value["UpdatedUtc"] = json!(time);
            }
            let source=match value["SourcePath"].as_str().map(Path::new) {
                Some(source) if sample_path_key(source).is_ok()=>source,
                _ if history=>{unreadable.insert(name[..64].to_ascii_lowercase());unreadable_count+=1;continue;},
                _=>return Err("An active batch checkpoint has no valid source identity; recovery data is retained and new work was not started.".into()),
            };
            if !history
                && value["WorkflowVersion"] == 2
                && value["LocalOriginalOnly"] != true
                && matches!(value["State"].as_str(), Some("Complete" | "Skipped"))
                && !identity.active_matches(&value, &name, &hasher, cancelled)?
            {
                return Err("A finished working checkpoint disagrees with its job directory identity. Recovery records were retained for review.".into());
            }
            let key = crate::queue_selection::key(source);
            let output_key = value["OutputPath"]
                .as_str()
                .map(Path::new)
                .map(crate::queue_selection::key);
            if !history
                && value["Mode"] == "Move"
                && value["LocalOriginalOnly"] == true
                && let Some(target) = output_key
                    .as_ref()
                    .filter(|target| **target != key && wanted.contains_key(*target))
            {
                scan.held.insert(target.clone(), "This path is the destination of an interrupted move. Recover its original before processing this video.".into());
            }
            let prior_output = selection != JournalSelection::Return
                && value["State"] == "Complete"
                && output_key
                    .as_ref()
                    .is_some_and(|output| wanted.contains_key(output));
            if !wanted.contains_key(&key) && !prior_output {
                continue;
            }
            if value["Language"] != "en-GB" || value["WorkflowVersion"] != 2 {
                return Err("A saved video requires an unsupported recovery workflow.".into());
            }
            let identity = name[..64].to_ascii_lowercase();
            if let Some(output) = output_key.filter(|_| prior_output) {
                known
                    .entry(output.clone())
                    .or_default()
                    .insert(identity.clone());
                scan.outputs.entry(output).or_default().push(value.clone());
            }
            if !wanted.contains_key(&key) {
                continue;
            }
            known.entry(key.clone()).or_default().insert(identity);
            let same_output = expected.get(&key).is_some_and(|outputs| {
                outputs.iter().any(|output| {
                    value["OutputPath"].as_str().is_some_and(|saved| {
                        sample_path_equal(Path::new(saved), output).unwrap_or(false)
                    })
                })
            });
            let exact = selection != JournalSelection::Return
                && value["Mode"] == mode
                && same_output
                && value["SettingsHash"].as_str() == signature.as_deref();
            // A still-local original must reach authoritative recovery instead
            // of being hidden by an older completed export from another mode.
            let priority = if !history && value["LocalOriginalOnly"] == true {
                4
            } else if exact {
                3
            } else if same_output {
                2
            } else {
                1
            };
            let rank = (
                priority,
                value["UpdatedUtc"].as_str().unwrap_or("").to_owned(),
                !history,
            );
            if ranks.get(&key).is_none_or(|old| rank > *old) {
                ranks.insert(key.clone(), rank);
                scan.records.insert(key, value);
            }
        }
    }
    if unreadable_count > 0 {
        let reason = format!(
            "{unreadable_count} archived recovery record(s) could not be verified. A separate-copy output may be in any folder. Restore the affected history before starting new encoding or returning files."
        );
        let _ = tx.send(Event::Log(format!(
            "WARNING: {reason} First affected job ID: {}.",
            unreadable.first().unwrap()
        )));
        for key in wanted.into_keys() {
            if cancelled.load(Ordering::Acquire) {
                return Err("Batch verification stopped safely.".into());
            }
            let conflicting = known
                .get(&key)
                .is_some_and(|ids| !ids.is_disjoint(&unreadable));
            let terminal = scan.records.get(&key).is_some_and(|value| {
                value["LocalOriginalOnly"] != true
                    && sample_valid_hash(value["SourceHash"].as_str().unwrap_or(""))
                    && (value["State"] == "Skipped" && value["OriginalDeleted"] == false
                        || value["State"] == "Complete"
                            && sample_valid_hash(value["OutputHash"].as_str().unwrap_or(""))
                            && (value["Mode"] == "Keep" && value["OriginalDeleted"] == false
                                || matches!(value["Mode"].as_str(), Some("Move" | "Replace"))
                                    && value["OriginalDeleted"] == true))
            });
            // Exact terminal results are independently verified against the media
            // without mutation. A return would move files, so it stays blocked.
            let independent = terminal && ranks.get(&key).is_some_and(|rank| rank.0 == 3);
            if conflicting || !independent || selection == JournalSelection::Return {
                scan.held.insert(key, reason.clone());
            }
        }
    }
    Ok(scan)
}

fn verify_batch_file(
    path: &Path,
    length: u64,
    hash: &str,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    pins: &mut Vec<fs::File>,
) -> Result<()> {
    if !sample_valid_hash(hash) {
        return Err("The saved content hash is missing or invalid.".into());
    }
    let mut folders = sample_pin_directories(
        path.parent()
            .ok_or("A saved location has no parent folder.")?,
    )?;
    let mut file = sample_open_file(path)?;
    if file.metadata().map_err(|error| error.to_string())?.len() != length {
        return Err("The saved media length has changed; retained for review.".into());
    }
    let mut update = Instant::now() - Duration::from_secs(1);
    let actual = hash_reader(&mut BulkFile::new(&mut file), cancelled, |done| {
        if update.elapsed() >= Duration::from_millis(150) || done == length {
            update = Instant::now();
            let _=tx.send(Event::Progress(json!({"Event":"ResumeVerification","ProgressVersion":2,
                "Phase":"Verify","Operation":"Checking saved media","ProgressStep":"resume-verification","File":path,
                "PhasePercent":if length>0{100.0*done as f64/length as f64}else{0.0},"FilePercent":null,"BatchPercent":null,
                "VerifiedBytes":done,"TotalBytes":length,
                "UnknownRemainingPhases":["Remaining batch"],"CpuBudgetRevision":crate::cpu_budget::revision()})));
        }
    })?;
    if !actual.eq_ignore_ascii_case(hash) {
        return Err("The saved media content has changed; retained for review.".into());
    }
    pins.append(&mut folders);
    pins.push(file);
    Ok(())
}

fn verified_batch_result(
    batch: &crate::batch_resume::SavedBatch,
    path: &Path,
    journal: &Value,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    pins: &mut Vec<fs::File>,
) -> Result<Option<Value>> {
    let settings = &batch.settings;
    let mode = if !settings.replace_originals {
        "Keep"
    } else if settings.move_originals {
        "Move"
    } else {
        "Replace"
    };
    if journal["State"] != "Complete" && journal["State"] != "Skipped" {
        return Ok(None);
    }
    if journal["LocalOriginalOnly"].as_bool() == Some(true) {
        return Ok(None);
    }
    let mut output = journal_output(path, resume_output(batch, path)?, journal);
    if mode == "Keep" && settings.output_scope == "source-root" {
        let mut legacy = settings.clone();
        legacy.output_scope = "legacy".into();
        let old = journal_output(
            path,
            resume_output_at(&legacy, path, resume_source_base(batch)?)?,
            journal,
        );
        if journal["OutputPath"]
            .as_str()
            .is_some_and(|saved| sample_path_equal(Path::new(saved), &old).unwrap_or(false))
        {
            output = old;
        }
    }
    if journal["Mode"] != mode
        || !journal["OutputPath"]
            .as_str()
            .is_some_and(|saved| sample_path_equal(Path::new(saved), &output).unwrap_or(false))
    {
        return Err("The completed checkpoint uses a different destination or file-handling mode; review it before continuing.".into());
    }
    if !compatible_batch_encoding(settings, journal)? {
        return Err("The completed checkpoint used different encoding settings; it has been retained for review.".into());
    }
    let skipped = journal["State"] == "Skipped";
    let check_original = || -> Result<()> {
        if !skipped
            && mode != "Keep"
            && journal["OriginalDeleted"] == true
            && !sample_path_equal(path, &output)?
        {
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Ok(_) => return Err("An original is present where an earlier completed replacement removed it. Both copies were retained; review this source before processing it again.".into()),
                Err(error) => return Err(err("The current original could not be checked; both copies were retained",error)),
            }
        }
        Ok(())
    };
    check_original()?;
    let source_hash = journal["SourceHash"].as_str().unwrap_or_default();
    if skipped && !sample_valid_hash(source_hash) {
        return Ok(None);
    }
    if mode == "Keep" || skipped {
        verify_batch_file(
            path,
            journal["SourceLength"]
                .as_u64()
                .ok_or("The saved source length is missing.")?,
            source_hash,
            tx,
            cancelled,
            pins,
        )?;
    }
    if !skipped {
        if journal["OriginalDeleted"].as_bool().unwrap_or(false) != (mode != "Keep") {
            return Ok(None);
        }
        verify_batch_file(
            &output,
            journal["OutputLength"]
                .as_u64()
                .ok_or("The saved output length is missing.")?,
            journal["OutputHash"].as_str().unwrap_or_default(),
            tx,
            cancelled,
            pins,
        )?;
    }
    check_original()?;
    let reason = if skipped {
        match journal["Reason"]
            .as_str()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
        {
            Some(reason) => format!("Previously skipped: {reason}. Unchanged original verified."),
            None => {
                "Previously skipped; no reason was recorded. Unchanged original verified.".into()
            }
        }
    } else {
        "Previously completed output verified; no encoding required.".into()
    };
    Ok(Some(
        json!({"SourcePath":path,"OutputPath":if skipped{Value::Null}else{json!(output)},"SourceHash":journal["SourceHash"],
        "OutputHash":journal["OutputHash"],"OriginalBytes":journal["SourceLength"],"OutputBytes":journal["OutputLength"],
        "SavingPercent":journal["SavingPercent"],"Status":if skipped{"Skipped"}else if mode=="Keep"{"Kept"}else{"Replaced"},"QueueComplete":true,
        "Reason":reason}),
    ))
}

fn compatible_batch_encoding(settings: &Settings, journal: &Value) -> Result<bool> {
    let Some(saved_hash) = journal["SettingsHash"].as_str() else {
        return Ok(false);
    };
    let (_, requested_hash) = sample_expected_settings(settings)?;
    if saved_hash == requested_hash {
        return Ok(true);
    }
    if !settings.omit_auxiliary_data_tracks {
        return Ok(false);
    }
    // With omission off, the encoder rejected data tracks before staging.
    // A verified output made under those otherwise identical settings is reusable.
    let old = Settings {
        omit_auxiliary_data_tracks: false,
        ..settings.clone()
    };
    let (_, old_hash) = sample_expected_settings(&old)?;
    Ok(saved_hash == old_hash)
}

// Fresh exports may deliberately use another destination or settings.
// Reuse completion evidence for compatible settings in the same location.
// Resumed batches keep the stricter immutable-context reconciliation above.
fn fresh_batch_result(
    batch: &crate::batch_resume::SavedBatch,
    path: &Path,
    journal: &Value,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    pins: &mut Vec<fs::File>,
) -> Result<Option<Value>> {
    if !matches!(journal["State"].as_str(), Some("Complete" | "Skipped"))
        || journal["LocalOriginalOnly"] == true
    {
        return Ok(None);
    }
    let settings = &batch.settings;
    let mode = if !settings.replace_originals {
        "Keep"
    } else if settings.move_originals {
        "Move"
    } else {
        "Replace"
    };
    let output = journal_output(path, resume_output(batch, path)?, journal);
    let same_output = journal["OutputPath"]
        .as_str()
        .is_some_and(|saved| sample_path_equal(Path::new(saved), &output).unwrap_or(false));
    if journal["Mode"] == mode && same_output && compatible_batch_encoding(settings, journal)? {
        // A fresh destructive-mode request must not claim that a newly present
        // original was replaced by an older, still-valid output. Same-container
        // returns remain idempotent because their current bytes are the output.
        return verified_batch_result(batch, path, journal, tx, cancelled, pins);
    }
    if journal["State"] == "Complete" && same_output {
        return Err("A completed output already uses this destination with different settings or file handling. Choose another output folder; existing media has been retained.".into());
    }
    let source_hash = journal["SourceHash"].as_str().unwrap_or_default();
    if journal["State"] == "Skipped" && !sample_valid_hash(source_hash) {
        return Ok(None);
    }
    // These pins must close before a pending Move/Replace transaction opens its
    // own source handle. The engine repeats content checks before any removal.
    let mut original_pins = Vec::new();
    verify_batch_file(path,journal["SourceLength"].as_u64().ok_or("The recorded original length is missing.")?,
        source_hash,tx,cancelled,&mut original_pins).map_err(|error|{
            if journal["OriginalDeleted"]==true {
                format!("An earlier run replaced this source. The current original contents could not be verified for another encode. Review this item before continuing. {error}")
            }else{error}
        })?;
    Ok(None)
}

#[derive(Default)]
struct ResumePlan {
    pending: Vec<PathBuf>,
    restore_only: Vec<PathBuf>,
    results: Vec<Value>,
    held: u64,
    observed_stamps: Vec<(usize, crate::batch_resume::SourceStamp)>,
}
fn publish_reconciled_result(tx: &Sender<Event>, result: &Value) {
    let category = match result["Status"].as_str() {
        Some("Skipped") => "SKIPPED",
        Some("Failed") => "HELD FOR REVIEW",
        _ => "REUSED",
    };
    let path = result["SourcePath"].as_str().unwrap_or("Unspecified video");
    let reason = result["Reason"]
        .as_str()
        .unwrap_or("No reason was recorded.")
        .replace(['\r', '\n'], " ");
    let _ = tx.send(Event::Log(format!("{category}: {path} | {reason}")));
    let _ = tx.send(Event::VideoResult(result.clone()));
}
fn reconciliation_summary(plan: &ResumePlan) -> String {
    let reused = plan
        .results
        .iter()
        .filter(|result| matches!(result["Status"].as_str(), Some("Kept" | "Replaced")))
        .count();
    let skipped = plan
        .results
        .iter()
        .filter(|result| result["Status"] == "Skipped")
        .count();
    let total = plan.results.len() + plan.pending.len();
    format!(
        "Batch checks: Reused: {reused}, Skipped: {skipped}, Held for review: {}, Batch total: {total}",
        plan.held
    )
}
fn reconcile_batch(
    batch: &crate::batch_resume::SavedBatch,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    fresh: bool,
) -> Result<ResumePlan> {
    reconcile_batch_with_reader(batch, tx, cancelled, fresh, || {
        resume_journals(
            batch,
            cancelled,
            if fresh {
                JournalSelection::Fresh
            } else {
                JournalSelection::Resume
            },
            tx,
        )
    })
}
fn reconcile_batch_with_reader(
    batch: &crate::batch_resume::SavedBatch,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
    fresh: bool,
    read_journals: impl FnOnce() -> Result<ResumeJournalScan>,
) -> Result<ResumePlan> {
    let total = batch.items.len();
    let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
        phase: BatchVerificationPhase::Started,
        checked: 0,
        total,
    }));
    if cancelled.load(Ordering::SeqCst) {
        return Err("Batch verification stopped safely.".into());
    }
    local_work(Path::new(&batch.settings.work))?;
    let _work = crate::workspace_cleanup::recovery_workspace_lock(Path::new(&batch.settings.work))?;
    let journals = read_journals()?;
    let recorded = saved_result_index(&batch.results);
    let mut plan = ResumePlan::default();
    for (index, item) in batch.items.iter().enumerate() {
        // Hold verification guards for this item only; completed media are not
        // inputs to the remaining engine queue. Active jobs acquire their own guards.
        let mut item_pins = Vec::new();
        if cancelled.load(Ordering::SeqCst) {
            return Err("Batch verification stopped safely.".into());
        }
        let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
            phase: BatchVerificationPhase::ItemStarted,
            checked: index,
            total,
        }));
        let _ = tx.send(Event::BatchVerificationPath(item.path.clone()));
        let key = crate::queue_selection::key(&item.path);
        let prior = recorded.get(&key).copied();
        let journal = journals.records.get(&key);
        let restored = if fresh {
            None
        } else {
            restored_saved_result(prior)
        };
        if let Some(value) = restored.or_else(|| unsupported_selection_skip(&item.path, journal)) {
            publish_reconciled_result(tx, &value);
            plan.results.push(value);
            let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
                phase: BatchVerificationPhase::ItemChecked,
                checked: index + 1,
                total,
            }));
            continue;
        }
        if (batch.is_explicit_export() || !journals.outputs.contains_key(&key))
            && let Some(value) = previous_failure_hold(prior, journal)
                .filter(|_| !fresh || prior.is_some_and(|row| row["ReviewHold"] == true))
        {
            if !journals.held.contains_key(&key) && journal.is_some_and(local_original_needs_return)
            {
                plan.restore_only.push(item.path.clone());
            }
            plan.held += 1;
            publish_reconciled_result(tx, &value);
            plan.results.push(value);
            let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
                phase: BatchVerificationPhase::ItemChecked,
                checked: index + 1,
                total,
            }));
            continue;
        }
        let decision = (|| -> Result<Option<Value>> {
            if let Some(reason) = journals.held.get(&key) {
                return Err(reason.clone());
            }
            if let Some(journal) = journal {
                // Only relax reconciliation for inputs that are themselves previous
                // outputs. An ordinary source still requires its immutable job context.
                let result = if fresh
                    || (batch.is_explicit_export() && journals.outputs.contains_key(&key))
                {
                    fresh_batch_result(batch, &item.path, journal, tx, cancelled, &mut item_pins)
                } else {
                    verified_batch_result(batch, &item.path, journal, tx, cancelled, &mut item_pins)
                }?;
                if result.is_some() {
                    return Ok(result);
                }
                // The authoritative engine restores a journalled moved original before admission.
                if journal["Mode"] == "Move" && journal["LocalOriginalOnly"] == true {
                    return Ok(None);
                }
            }
            if let Some(outputs) = journals.outputs.get(&key)
                && ((!fresh && !batch.is_explicit_export()) || batch.settings.replace_originals)
            {
                return prior_output_result(batch, &item.path, outputs, tx, cancelled).map(Some);
            }
            if let Some(stamp) = &batch.source_stamps[index] {
                if !stamp.matches(&item.path) {
                    if let Some(journal) = journal.filter(|journal| {
                        journal["SourceHash"]
                            .as_str()
                            .is_some_and(sample_valid_hash)
                    }) {
                        let mut temporary_pins = Vec::new();
                        verify_batch_file(
                            &item.path,
                            journal["SourceLength"].as_u64().unwrap_or(0),
                            journal["SourceHash"].as_str().unwrap(),
                            tx,
                            cancelled,
                            &mut temporary_pins,
                        )?;
                    } else {
                        return Err("The source is unavailable or changed since this batch was saved. Review or rescan this item before retrying.".into());
                    }
                }
            } else {
                let stamp = crate::batch_resume::SourceStamp::read(&item.path).ok_or(
                    "The source is unavailable. The saved queue and recovery data are retained.",
                )?;
                if item.size_bytes > 0 && stamp.bytes != item.size_bytes {
                    return Err("The source size has changed since it was scanned. Review or rescan this item before retrying.".into());
                }
                plan.observed_stamps.push((index, stamp));
            }
            Ok(None)
        })();
        match decision {
            Ok(Some(result)) => {
                publish_reconciled_result(tx, &result);
                plan.results.push(result);
            }
            Ok(None) => plan.pending.push(item.path.clone()),
            Err(error) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(error);
                }
                let result = json!({"SourcePath":item.path,"Status":"Failed","QueueComplete":false,"Reason":error});
                publish_reconciled_result(tx, &result);
                plan.results.push(result);
                plan.held += 1;
            }
        }
        let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
            phase: BatchVerificationPhase::ItemChecked,
            checked: index + 1,
            total,
        }));
    }
    let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
        phase: BatchVerificationPhase::Finished,
        checked: total,
        total,
    }));
    let _ = tx.send(Event::Log(reconciliation_summary(&plan)));
    Ok(plan)
}

// A saved queue may itself contain outputs from an earlier batch. Never feed an
// exact previously completed output back to the encoder without checking it.
fn prior_output_result(
    batch: &crate::batch_resume::SavedBatch,
    path: &Path,
    journals: &[Value],
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<Value> {
    for journal in journals {
        if journal["Language"] != "en-GB"
            || journal["WorkflowVersion"] != 2
            || !compatible_batch_encoding(&batch.settings, journal)?
        {
            continue;
        }
        let published = match journal["Mode"].as_str() {
            Some("Keep") => journal["OriginalDeleted"] == false,
            Some("Move" | "Replace") => journal["OriginalDeleted"] == true,
            _ => false,
        };
        if !published || journal["LocalOriginalOnly"] == true {
            continue;
        }
        let (Some(length), Some(hash)) = (
            journal["OutputLength"].as_u64(),
            journal["OutputHash"].as_str(),
        ) else {
            continue;
        };
        let mut pins = Vec::new();
        match verify_batch_file(path, length, hash, tx, cancelled, &mut pins) {
            Ok(()) => {
                return Ok(
                    json!({"SourcePath":path,"Status":"Skipped","QueueComplete":true,
                "Reason":"Already compressed with these settings; the completed output was verified against its saved content hash."}),
                );
            }
            Err(error) if cancelled.load(Ordering::SeqCst) => return Err(error),
            Err(_) => continue,
        }
    }
    Err("This video matches the location of a previously compressed output, but its contents or encoding settings could not be verified. It was held for review to avoid encoding it again.".into())
}

fn repair_fallback_rows(rows: &[crate::health::HealthRow]) -> Vec<crate::health::HealthRow> {
    rows.iter()
        .filter(|row| {
            row.container_repair.state == crate::health::AttemptState::Failed
                && row.salvage.state != crate::health::AttemptState::Succeeded
                && row.salvage.state != crate::health::AttemptState::Stopped
                && row.can_auto_recover()
        })
        .cloned()
        .collect()
}

// Older approvals did not record the originating batch. On explicit review of
// that batch, verify both surviving files and the durable return transaction
// before adopting the replacement. Other saved batches are never modified.
fn reconcile_prior_review(
    settings: &Settings,
    id: &str,
    row: &crate::health::HealthRow,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<bool> {
    let (Some(backup), Some(target), Some(copy)) = (
        &row.original_backup,
        &row.approved_replacement,
        row.compressed_recovery(),
    ) else {
        return Ok(false);
    };
    let pair = &copy.pair;
    if row
        .recovery_batch
        .as_deref()
        .is_some_and(|bound| bound != id)
        || target != &pair.target_path
        || backup.parent() != pair.original_path.parent()
        || !backup.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.starts_with(".return-original-") && name.ends_with(".backup")
        })
        || sample_expected_settings(settings)?.1 != copy.settings_hash
    {
        return Ok(false);
    }
    crate::health::compression::check_requested_container(settings, pair)?;
    let receipts = Path::new(settings.work.trim())
        .join("health-runs")
        .join("approved-returns");
    let Some(crate::return_outputs::ApprovedOriginal::Backup(recorded_backup)) =
        crate::return_outputs::verified_approved_original(&receipts, pair, false, cancel)?
    else {
        return Ok(false);
    };
    if !sample_path_equal(backup, &recorded_backup)? {
        return Ok(false);
    }
    let Some(approval) = crate::batch_resume::recovery::Approval::prepare(
        Some(id),
        settings,
        pair,
        &copy.settings_hash,
        backup,
    )?
    else {
        return Ok(false);
    };
    approval.finish(tx)?;
    Ok(true)
}

fn merge_health_rows(
    report: &mut crate::health::HealthReport,
    update: crate::health::HealthReport,
) {
    let indexed: std::collections::BTreeMap<_, _> = report
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| (crate::queue_selection::key(&row.path), index))
        .collect();
    for row in update.rows {
        if let Some(&index) = indexed.get(&crate::queue_selection::key(&row.path)) {
            report.rows[index] = row;
        }
    }
    report.report_path = update.report_path;
    report.completed = update.completed;
    report.stopped = update.stopped;
}

fn recover_health_rows(
    settings: &Settings,
    mut report: crate::health::HealthReport,
    tx: &Sender<Event>,
    cancel: &AtomicBool,
) -> Result<()> {
    let candidates: Vec<_> = report
        .rows
        .iter()
        .filter(|row| {
            row.can_auto_recover()
                && row.container_repair.state != crate::health::AttemptState::Failed
        })
        .cloned()
        .collect();
    if !candidates.is_empty() && !cancel.load(Ordering::Acquire) {
        if !report.report_path.as_os_str().is_empty() {
            let _ = tx.send(Event::HealthStage(report.clone()));
        }
        let _ = tx.send(Event::State(
            "Recovering videos: trying container repair".into(),
        ));
        merge_health_rows(
            &mut report,
            crate::health::repair(settings, candidates, tx, cancel)?,
        );
        crate::health::save_report(&report, &settings.excluded_paths)?;
    }
    let pending = repair_fallback_rows(&report.rows);
    if !pending.is_empty() && !cancel.load(Ordering::Acquire) {
        if !report.report_path.as_os_str().is_empty() {
            let _ = tx.send(Event::HealthStage(report.clone()));
        }
        let _ = tx.send(Event::State(
            "Recovering videos: trying salvage copies".into(),
        ));
        merge_health_rows(
            &mut report,
            crate::health::salvage(settings, pending, false, tx, cancel)?,
        );
    }
    crate::health::compression::compress_recoveries(settings, &mut report, tx, cancel);
    report.stopped |= cancel.load(Ordering::Acquire);
    report.completed = !report.stopped;
    if !report.report_path.as_os_str().is_empty() {
        crate::health::save_report(&report, &settings.excluded_paths)?;
    }
    let _ = tx.send(Event::HealthFinished(report));
    Ok(())
}

pub(crate) fn encode_recovered_copy(
    settings: Settings,
    input: &Path,
    original: &Path,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<Value> {
    let mut engine = Controller::new();
    let mut cpu_revision = crate::cpu_budget::revision();
    let extension = original
        .extension()
        .and_then(|ext| ext.to_str())
        .ok_or("The original file has no recognised extension for recovery compression.")?;
    engine.start_engine_internal(
        settings,
        RunKind::Library,
        Some(vec![input.to_owned()]),
        None,
        false,
        Some(format!(".{}", extension.to_ascii_lowercase())),
    )?;
    let mut stop = SafeStopDelivery::Ready;
    let mut summary = None;
    let mut failure = None;
    loop {
        if cancelled.load(Ordering::Acquire) {
            stop.publish(Instant::now(), || engine.stop(), tx);
        }
        let current_revision = crate::cpu_budget::revision();
        if current_revision != cpu_revision {
            cpu_revision = current_revision;
            if let Err(error) = engine.sync_cpu_budget() {
                let _ = tx.send(Event::Log(error));
            }
        }
        for event in engine.poll() {
            match event {
                Event::EngineFinished { summary: value, .. } => summary = Some(value),
                Event::Failed(error) => failure = Some(error),
                Event::Log(_) => {
                    let _ = tx.send(event);
                }
                Event::Progress(value) if value["Event"] == "Progress" => {
                    // A single encoder's batch estimate cannot describe the
                    // remaining recovery copies or the parent operation.
                    let _ = tx.send(Event::Progress(json!({
                        "Event": "HealthProgress", "ProgressVersion": 2, "CpuBudgetRevision": value["CpuBudgetRevision"],
                        "File": original, "Phase": value["Phase"], "Operation": value["Operation"],
                        "ProgressStep": value["ProgressStep"], "Done": value["Done"], "Total": value["Total"],
                        "ActiveElapsedSeconds": value["ActiveElapsedSeconds"], "PhasePercent": value["PhasePercent"],
                        "PhaseSecondsRemaining": value["PhaseSecondsRemaining"],
                        "PhaseEtaLowerSeconds": value["PhaseEtaLowerSeconds"], "PhaseEtaUpperSeconds": value["PhaseEtaUpperSeconds"],
                        "UnknownRemainingPhases": ["Recovery compression and review"],
                    })));
                }
                _ => {}
            }
        }
        if !engine.is_busy() {
            break;
        }
        thread::sleep(Duration::from_millis(120));
    }
    if cancelled.load(Ordering::Acquire) {
        return Err(crate::health::STOPPED.into());
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let summary = summary.ok_or("The compression engine did not return a recovery result.")?;
    summary["Results"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|row| {
                row["SourcePath"]
                    .as_str()
                    .is_some_and(|path| sample_path_equal(Path::new(path), input).unwrap_or(false))
            })
        })
        .cloned()
        .ok_or_else(|| {
            summary["Error"]
                .as_str()
                .unwrap_or("The recovered copy was not processed.")
                .to_owned()
        })
}

pub(crate) fn inherit_saved_failure_holds(
    batch: &mut crate::batch_resume::SavedBatch,
    saved: &[crate::batch_resume::SavedBatch],
) {
    let selected: std::collections::BTreeSet<_> = batch
        .items
        .iter()
        .map(|item| crate::queue_selection::key(&item.path))
        .collect();
    let mut recorded: std::collections::BTreeSet<_> = batch
        .results
        .iter()
        .filter_map(|row| {
            row["SourcePath"]
                .as_str()
                .map(|path| crate::queue_selection::key(Path::new(path)))
        })
        .collect();
    for owner in saved
        .iter()
        .filter(|owner| owner.id != batch.id && owner.pending())
    {
        for row in owner
            .results
            .iter()
            .filter(|row| row["Status"] == "Failed" && row["InheritedReviewHold"] != true)
        {
            let Some(path) = row["SourcePath"].as_str() else {
                continue;
            };
            let key = crate::queue_selection::key(Path::new(path));
            if selected.contains(&key) && recorded.insert(key) {
                let mut held = row.clone();
                held["ReviewHold"] = json!(true);
                held["InheritedReviewHold"] = json!(true);
                held["ReviewOwner"] = json!(owner.id);
                batch.results.push(held);
            }
        }
    }
}

fn local_original_needs_return(journal: &Value) -> bool {
    journal["Mode"] == "Move" && journal["LocalOriginalOnly"] == true
}

fn unsupported_selection_skip(path: &Path, journal: Option<&Value>) -> Option<Value> {
    if has_video_extension(path) {
        return None;
    }
    // An old run might already own the original. The engine must recover that
    // transaction before finishing the selection without admitting a new encode.
    if journal.is_some_and(|record| {
        local_original_needs_return(record)
            || record["Mode"] == "Replace"
                && matches!(
                    record["State"].as_str(),
                    Some(
                        "Replacing"
                            | "Replaced"
                            | "BackupVerified"
                            | "ContainerPublishing"
                            | "ContainerPublished"
                            | "ContainerDeleting"
                    )
                )
    }) {
        return None;
    }
    Some(
        json!({"SourcePath":path,"Status":"Skipped","QueueComplete":true,
        "Reason":"Only finished video files are compressed. An incomplete download or unsupported filename was left untouched."}),
    )
}

fn previous_failure_hold(recorded: Option<&Value>, journal: Option<&Value>) -> Option<Value> {
    // Verified publications and interrupted returns use their existing recovery path.
    if journal.is_some_and(|value| {
        matches!(value["State"].as_str(), Some("Complete" | "Skipped"))
            || value["LocalOriginalOnly"] == true
                && value["OutputHash"].as_str().is_some_and(sample_valid_hash)
    }) {
        return None;
    }
    // A cleared batch releases its failure holds; old restoration journals do not
    // establish a new hold in a fresh batch.
    let mut row = recorded.filter(|row| row["Status"] == "Failed")?.clone();
    row["QueueComplete"] = json!(false);
    let reason = row["Reason"]
        .as_str()
        .unwrap_or("The previous attempt failed.");
    let reason = reason
        .strip_prefix("Held for Review & Fix or an explicit retry. Previous failure: ")
        .or_else(|| {
            reason.strip_prefix("Held until the saved batch is cleared. Previous failure: ")
        })
        .unwrap_or(reason);
    row["Reason"] = json!(format!(
        "Held until the saved batch is cleared. Previous failure: {reason}"
    ));
    row["ReviewHold"] = json!(true);
    Some(row)
}

fn manifest_resume_plan(
    batch: &crate::batch_resume::SavedBatch,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<ResumePlan> {
    local_work(Path::new(&batch.settings.work))?;
    let total = batch.items.len();
    let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
        phase: BatchVerificationPhase::Started,
        checked: 0,
        total,
    }));
    let recorded = saved_result_index(&batch.results);
    let mut plan = ResumePlan::default();
    let _work = crate::workspace_cleanup::recovery_workspace_lock(Path::new(&batch.settings.work))?;
    let journals = resume_journals(batch, cancelled, JournalSelection::Manifest, tx)?;
    for (index, item) in batch.items.iter().enumerate() {
        // Hold verification guards for this item only; completed media are not
        // inputs to the remaining engine queue. Active jobs acquire their own guards.
        let mut item_pins = Vec::new();
        if cancelled.load(Ordering::SeqCst) {
            return Err("Resume stopped safely.".into());
        }
        let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
            phase: BatchVerificationPhase::ItemStarted,
            checked: index,
            total,
        }));
        let _ = tx.send(Event::BatchVerificationPath(item.path.clone()));
        let key = crate::queue_selection::key(&item.path);
        if let Some(value) = restored_saved_result(recorded.get(&key).copied())
            .or_else(|| unsupported_selection_skip(&item.path, journals.records.get(&key)))
        {
            publish_reconciled_result(tx, &value);
            plan.results.push(value);
        } else if let Some(value) =
            previous_failure_hold(recorded.get(&key).copied(), journals.records.get(&key))
                .filter(|_| batch.is_explicit_export() || !journals.outputs.contains_key(&key))
        {
            if !journals.held.contains_key(&key)
                && journals
                    .records
                    .get(&key)
                    .is_some_and(local_original_needs_return)
            {
                plan.restore_only.push(item.path.clone());
            }
            plan.held += 1;
            publish_reconciled_result(tx, &value);
            plan.results.push(value);
        } else if !journals.held.contains_key(&key)
            && journals.records.get(&key).is_some_and(|journal| {
                journal["Mode"] == "Move" && journal["LocalOriginalOnly"] == true
            })
        {
            // An interrupted move takes precedence over archived output at this path.
            plan.pending.push(item.path.clone());
        } else if journals.held.contains_key(&key)
            || journals.outputs.contains_key(&key)
            || journals.records.contains_key(&key)
        {
            let decision = (|| -> Result<Option<Value>> {
                if let Some(reason) = journals.held.get(&key) {
                    return Err(reason.clone());
                }
                if batch.is_explicit_export() && journals.outputs.contains_key(&key) {
                    return match journals.records.get(&key) {
                        Some(record) => fresh_batch_result(
                            batch,
                            &item.path,
                            record,
                            tx,
                            cancelled,
                            &mut item_pins,
                        ),
                        None => Ok(None),
                    };
                }
                if let Some(outputs) = journals.outputs.get(&key) {
                    return prior_output_result(batch, &item.path, outputs, tx, cancelled)
                        .map(Some);
                }
                // Recover a journal commit made before the GUI received the result.
                match journals.records.get(&key) {
                    Some(record) => verified_batch_result(
                        batch,
                        &item.path,
                        record,
                        tx,
                        cancelled,
                        &mut item_pins,
                    ),
                    None => Ok(None),
                }
            })();
            let result = match decision {
                Ok(Some(value)) => Some(value),
                Ok(None) => {
                    plan.pending.push(item.path.clone());
                    None
                }
                Err(error) if cancelled.load(Ordering::SeqCst) => return Err(error),
                Err(error) => {
                    plan.held += 1;
                    Some(
                        json!({"SourcePath":item.path,"Status":"Failed","QueueComplete":false,"Reason":error}),
                    )
                }
            };
            if let Some(value) = result {
                publish_reconciled_result(tx, &value);
                plan.results.push(value);
            }
        } else {
            plan.pending.push(item.path.clone());
        }
        let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
            phase: BatchVerificationPhase::ItemChecked,
            checked: index + 1,
            total,
        }));
    }
    let _ = tx.send(Event::BatchVerification(BatchVerificationProgress {
        phase: BatchVerificationPhase::Finished,
        checked: total,
        total,
    }));
    let _ = tx.send(Event::Log(reconciliation_summary(&plan)));
    Ok(plan)
}

pub(crate) fn saved_result_index(results: &[Value]) -> std::collections::BTreeMap<String, &Value> {
    results
        .iter()
        .filter_map(|row| {
            let path = Path::new(row["SourcePath"].as_str()?);
            Some((crate::queue_selection::key(path), row))
        })
        .collect()
}

fn restored_saved_result(recorded: Option<&Value>) -> Option<Value> {
    let mut result = recorded.filter(|row| terminal_batch_result(row))?.clone();
    result["RecordedHistory"] = json!(true);
    Some(result)
}

pub(crate) fn terminal_batch_result(row: &Value) -> bool {
    row["QueueComplete"] == true
        && matches!(
            row["Status"].as_str(),
            Some("Kept" | "Replaced" | "Skipped")
        )
}

fn only_auxiliary_data_reasons<'a>(mut reasons: impl Iterator<Item = &'a str>) -> bool {
    fn is_auxiliary_data_reason(reason: &str) -> bool {
        let reason = reason.trim();
        let modern = reason.strip_prefix("Auxiliary data tracks require review (")
            .and_then(|text| text.strip_suffix("). Enable Omit Auxiliary Data Tracks under Compression > Encoding, or use Review Tracks for an individual copy."));
        let legacy = reason.strip_prefix("Not converted: auxiliary tracks were found: ")
            .and_then(|text| text.strip_suffix(". These are not picture, sound or subtitles. Select Review Tracks to inspect them and choose whether to omit them from a separate copy. The original is unchanged."));
        let Some(streams) = modern.or(legacy).and_then(|list| list.strip_suffix(')')) else {
            return false;
        };
        streams.split("), ").all(|stream| {
            stream
                .strip_prefix("stream ")
                .and_then(|text| text.split_once(" ("))
                .is_some_and(|(index, kind)| {
                    index.parse::<u32>().is_ok()
                        && (kind == "data"
                            || kind
                                .strip_prefix("data, ")
                                .is_some_and(|codec| !codec.contains(['(', ')'])))
                })
        })
    }
    reasons.next().is_some_and(is_auxiliary_data_reason) && reasons.all(is_auxiliary_data_reason)
}

pub(crate) fn skipped_for_auxiliary_data(row: &Value) -> bool {
    if row["Status"] != "Skipped" || row["QueueComplete"] != true {
        return false;
    }
    let mut reasons = ["Reasons", "SkipReasons"]
        .into_iter()
        .filter_map(|key| row[key].as_array())
        .flatten()
        .filter_map(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
        .peekable();
    if reasons.peek().is_none() {
        only_auxiliary_data_reasons(row["Reason"].as_str().into_iter())
    } else {
        only_auxiliary_data_reasons(reasons)
    }
}

pub(crate) fn enable_saved_batch_data_omission(
    batch: &mut crate::batch_resume::SavedBatch,
    current: &Settings,
) -> Result<usize> {
    if !current.enables_data_track_omission_for(&batch.settings) {
        return Err(
            "The saved batch settings have changed. Review them again before resuming.".into(),
        );
    }
    batch.settings.omit_auxiliary_data_tracks = true;
    let previous_count = batch.results.len();
    batch.results.retain(|row| !skipped_for_auxiliary_data(row));
    Ok(previous_count - batch.results.len())
}

fn batch_outcomes_complete(
    batch: &crate::batch_resume::SavedBatch,
    finished: &std::collections::BTreeSet<String>,
) -> bool {
    batch
        .items
        .iter()
        .all(|item| finished.contains(&crate::queue_selection::key(&item.path)))
}

// Only pending items enter the worker. Current safety holds have already been excluded.
// Previous failures require an explicit new attempt; ordinary resume holds them for review.
fn pending_source_manifest(batch: &crate::batch_resume::SavedBatch, pending: &[PathBuf]) -> Value {
    let keys: std::collections::BTreeSet<_> = pending
        .iter()
        .map(|path| crate::queue_selection::key(path))
        .collect();
    Value::Array(
        batch
            .items
            .iter()
            .zip(&batch.source_stamps)
            .filter(|(item, _)| keys.contains(&crate::queue_selection::key(&item.path)))
            .map(|(item, stamp)| json!({"SourcePath":item.path,"Stamp":stamp}))
            .collect(),
    )
}

enum SafeStopDelivery {
    Ready,
    RetryAt(Instant),
    Sent,
}
impl SafeStopDelivery {
    fn publish(&mut self, now: Instant, stop: impl FnOnce() -> Result<()>, tx: &Sender<Event>) {
        match self {
            Self::Sent => return,
            Self::RetryAt(next) if now < *next => return,
            _ => (),
        }
        match stop() {
            Ok(()) => *self = Self::Sent,
            Err(error) => {
                if matches!(self, Self::Ready) {
                    let _=tx.send(Event::Log(format!("WARNING: The worker has not received the safe-stop request. Retrying: {error}")));
                }
                *self = Self::RetryAt(now + Duration::from_secs(1));
            }
        }
    }
}

fn result_in_retry_scope(row: &Value, paths: Option<&std::collections::BTreeSet<String>>) -> bool {
    paths.is_none_or(|paths| {
        row["SourcePath"]
            .as_str()
            .is_some_and(|path| paths.contains(&crate::queue_selection::key(Path::new(path))))
    })
}

fn run_saved_batch(
    request: SavedBatchRequest,
    tx: Sender<Event>,
    cancelled: Arc<AtomicBool>,
    control: Arc<Mutex<Option<PathBuf>>>,
    ticket: Arc<Mutex<Option<SampleTicket>>>,
) -> Result<()> {
    let new_batch = matches!(&request, SavedBatchRequest::New(..));
    let (mut lease, retry_indices) = match request {
        SavedBatchRequest::New(settings, items) => {
            (crate::batch_resume::Lease::begin(settings, items)?, None)
        }
        SavedBatchRequest::Resume {
            id,
            omit_data_settings,
        } => {
            let mut lease = crate::batch_resume::Lease::resume(&id)?;
            if let Some(settings) = omit_data_settings {
                let count = enable_saved_batch_data_omission(&mut lease.batch, &settings)?;
                let _ = tx.send(Event::Log(format!("Resuming with auxiliary data track omission. Returned {count} previously skipped videos to the queue.")));
            }
            (lease, None)
        }
        SavedBatchRequest::Retry(retry) => {
            let (lease, indices) = retry.begin(&cancelled)?;
            (lease, Some(indices))
        }
    };
    // begin() already committed the new queue to both slots.
    if !new_batch {
        lease.save("Running")?;
        lease.save("Running")?;
    }
    let _ = tx.send(Event::BatchSaved(Box::new(lease.batch.clone())));
    if new_batch {
        let cached =
            crate::batch_resume::scanned_stamps(&lease.batch.settings.source, &lease.batch.items);
        let mut consumed = None;
        match cached {
            Ok(Some((stamps, bytes))) => {
                lease.batch.source_stamps = stamps;
                consumed = Some(bytes);
            }
            other => {
                if let Err(error) = other {
                    let _ = tx.send(Event::Log(format!("Scanned snapshot retained: {error}")));
                }
                for index in 0..lease.batch.items.len() {
                    if cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    lease.batch.source_stamps[index] =
                        crate::batch_resume::SourceStamp::read(&lease.batch.items[index].path);
                    lease.tick()?;
                }
            }
        }
        lease.save("Running")?;
        lease.save("Running")?;
        if let Some(bytes) = consumed
            && let Err(error) = crate::batch_resume::consume_scan_snapshot(&bytes)
        {
            let _ = tx.send(Event::Log(format!(
                "Consumed scan snapshot retained: {error}"
            )));
        }
    }
    let mut planning_batch = lease.batch.clone();
    let retry_paths = retry_indices.as_ref().map(|indices| {
        planning_batch.items = indices
            .iter()
            .map(|&index| lease.batch.items[index].clone())
            .collect();
        planning_batch.source_stamps = indices
            .iter()
            .map(|&index| lease.batch.source_stamps[index].clone())
            .collect();
        let selected: std::collections::BTreeSet<_> = planning_batch
            .items
            .iter()
            .map(|item| crate::queue_selection::key(&item.path))
            .collect();
        planning_batch
            .results
            .retain(|row| result_in_retry_scope(row, Some(&selected)));
        selected
    });
    let saved = lease.pending_and_archive_history(|error| {
        let _ = tx.send(Event::Log(format!(
            "Finished batch history retained: {error}"
        )));
    })?;
    if let Some(warning) = saved.warning {
        let _ = tx.send(Event::Log(warning));
    }
    inherit_saved_failure_holds(&mut planning_batch, &saved.batches);
    let plan = match if new_batch {
        reconcile_batch(&planning_batch, &tx, &cancelled, true)
    } else if planning_batch.source_stamps.iter().all(Option::is_some) {
        manifest_resume_plan(&planning_batch, &tx, &cancelled)
    } else {
        let _=tx.send(Event::Log("Some saved sources have incomplete metadata. Checking pending videos before continuing.".into()));
        reconcile_batch(&planning_batch, &tx, &cancelled, false)
    } {
        Ok(plan) => plan,
        Err(error) => {
            let stopped = cancelled.load(Ordering::SeqCst);
            lease.save(if stopped {
                "Stopped"
            } else {
                "Needs Attention"
            })?;
            let _ = tx.send(Event::BatchSaved(Box::new(lease.batch.clone())));
            if stopped {
                let _ = tx.send(Event::EngineFinished {
                    kind: RunKind::Library,
                    exit_code: 2,
                    summary: json!({"Status":"Stopped"}),
                });
                return Ok(());
            }
            return Err(error);
        }
    };
    // Commit newly reconciled results before admitting work. Otherwise a crash in
    // the encoder loses all the verification completed during this resume.
    let mut batch_results = crate::batch_resume::BatchResultSlots::new(&lease.batch);
    if !plan.observed_stamps.is_empty()
        || plan
            .results
            .iter()
            .any(|row| row["RecordedHistory"] != true)
    {
        for (index, stamp) in &plan.observed_stamps {
            let original_index = retry_indices
                .as_ref()
                .map_or(*index, |indices| indices[*index]);
            lease.batch.source_stamps[original_index] = Some(stamp.clone());
        }
        for row in plan
            .results
            .iter()
            .filter(|row| row["RecordedHistory"] != true && row["InheritedReviewHold"] != true)
        {
            batch_results.put(&mut lease.batch, row);
        }
        lease.save("Running")?;
    }
    let mut results = plan.results.clone();
    let mut terminal = None;
    let mut failure = None;
    let mut checkpoint_error = None;
    let mut result_slots = crate::batch_resume::ResultSlots::new(&results);
    let restore_only = plan.pending.is_empty() && !plan.restore_only.is_empty();
    let engine_paths = if restore_only {
        &plan.restore_only
    } else {
        &plan.pending
    };
    if !engine_paths.is_empty() && !cancelled.load(Ordering::SeqCst) {
        let mut engine = Controller::new();
        engine.control = control;
        engine.ticket = ticket;
        let expected = pending_source_manifest(&lease.batch, engine_paths);
        if let Err(error) = engine.start_engine_internal(
            lease.batch.settings.clone(),
            RunKind::Library,
            Some(engine_paths.clone()),
            Some(expected),
            restore_only,
            None,
        ) {
            lease.save("Needs Attention")?;
            let _ = tx.send(Event::BatchSaved(Box::new(lease.batch.clone())));
            return Err(error);
        }
        let _ = tx.send(Event::State(
            if restore_only {
                "Returning protected originals"
            } else {
                "Processing queued videos"
            }
            .into(),
        ));
        let mut stop = SafeStopDelivery::Ready;
        loop {
            if cancelled.load(Ordering::SeqCst) || checkpoint_error.is_some() {
                stop.publish(Instant::now(), || engine.stop(), &tx);
            }
            for event in engine.poll() {
                match event {
                    Event::EngineFinished {
                        kind: _,
                        exit_code,
                        summary,
                    } => terminal = Some((exit_code, summary)),
                    Event::Failed(error) => failure = Some(error),
                    Event::VideoResult(value)
                        if result_in_retry_scope(&value, retry_paths.as_ref()) =>
                    {
                        batch_results.put(&mut lease.batch, &value);
                        if checkpoint_error.is_none() {
                            let saved =
                                if value["Status"] == "Failed" || value["QueueComplete"] == true {
                                    lease.save_completion(&value)
                                } else {
                                    Ok(())
                                };
                            if let Err(error) = saved {
                                checkpoint_error = Some(error);
                            }
                        }
                        result_slots.put(&mut results, value.clone());
                        let _ = tx.send(Event::VideoResult(value));
                    }
                    Event::VideoResult(_) => {}
                    Event::Progress(ref value) if saved_pause_state(value).is_some() => {
                        if checkpoint_error.is_none()
                            && let Err(error) = lease.save(saved_pause_state(value).unwrap())
                        {
                            checkpoint_error = Some(error);
                        }
                        let _ = tx.send(event);
                    }
                    other => {
                        let _ = tx.send(other);
                    }
                }
            }
            if !engine.is_busy() {
                break;
            }
            if checkpoint_error.is_none()
                && let Err(error) = lease.tick()
            {
                checkpoint_error = Some(error);
            }
            thread::sleep(Duration::from_millis(120));
        }
    }
    if let Some(error) = checkpoint_error.or(failure) {
        let _ = lease.save("Needs Attention");
        let _ = tx.send(Event::BatchSaved(Box::new(lease.batch.clone())));
        return Err(error);
    }
    let (mut exit_code, mut summary) = terminal.unwrap_or_else(|| {
        (
            if cancelled.load(Ordering::SeqCst) {
                2
            } else {
                0
            },
            json!({
        "Language":"en-GB","Status":if cancelled.load(Ordering::SeqCst){"Stopped"}else{"Complete"},
        "SafetyStop":false,"SafetyCategory":"","Error":null,
        "Counts":{"Examined":planning_batch.items.len(),"Failed":0}}),
        )
    });
    if let Some(rows) = summary["Results"].as_array() {
        for row in rows
            .iter()
            .filter(|row| result_in_retry_scope(row, retry_paths.as_ref()))
        {
            result_slots.put(&mut results, row.clone());
        }
    }
    summary["Results"] = json!(results);
    let failed_paths: std::collections::BTreeSet<_> = results
        .iter()
        .filter(|value| value["Status"] == "Failed")
        .filter_map(|value| {
            value["SourcePath"]
                .as_str()
                .map(|path| crate::queue_selection::key(Path::new(path)))
        })
        .collect();
    let failed = summary["Counts"]["Failed"]
        .as_u64()
        .unwrap_or(0)
        .max(failed_paths.len() as u64);
    summary["Counts"]["Failed"] = json!(failed);
    // Restoration is accounted for but never a terminal result or a failure hold.
    let restored = results.iter().filter(|v| v["Status"] == "Restored").count();
    if restored > 0 && failed == 0 && summary["Status"] == "Complete" {
        summary["Status"] = json!("Stopped");
        summary["RestoredPending"] = json!(restored);
        let _ = tx.send(Event::Log(format!(
            "Restored {restored} original(s). Resume Batch will process them."
        )));
    }
    let stopped = cancelled.load(Ordering::SeqCst) || summary["Status"] == "Stopped";
    if !stopped && failed > 0 && summary["Status"] == "Complete" {
        summary["Status"] = json!("CompleteWithErrors");
    }
    let finished: std::collections::BTreeSet<_> = results
        .iter()
        .filter(|value| {
            value["QueueComplete"] == true
                && matches!(
                    value["Status"].as_str(),
                    Some("Kept" | "Replaced" | "Skipped")
                )
        })
        .filter_map(|value| {
            value["SourcePath"]
                .as_str()
                .map(|path| crate::queue_selection::key(Path::new(path)))
        })
        .collect();
    let run_complete = batch_outcomes_complete(&planning_batch, &finished);
    if !stopped && failed == 0 && summary["Status"] == "Complete" && !run_complete {
        summary["Status"] = json!("Incomplete");
        summary["Error"] = json!(
            "Some queued videos have no completed recovery result. Saved progress is retained; review the queue before retrying."
        );
        exit_code = 1;
    }
    for result in results
        .iter()
        .filter(|row| row["InheritedReviewHold"] != true && row["Status"] != "Restored")
    {
        batch_results.put(&mut lease.batch, result);
    }
    let batch_complete = if retry_indices.is_some() {
        // A completed selection can leave pending or held work in the same batch.
        let saved = saved_result_index(&lease.batch.results);
        lease.batch.items.iter().all(|item| {
            saved
                .get(&crate::queue_selection::key(&item.path))
                .is_some_and(|row| terminal_batch_result(row))
        })
    } else {
        run_complete
    };
    let state = if summary["SafetyStop"] == true {
        "Needs Attention"
    } else if summary["StopAfterCurrentVideo"] == true && failed == 0 && batch_complete {
        "Complete"
    } else if stopped {
        "Stopped"
    } else if exit_code == 0 && failed == 0 && summary["Status"] == "Complete" && batch_complete {
        "Complete"
    } else {
        "Needs Attention"
    };
    lease.save(state)?;
    if state == "Complete"
        && let Err(error) = lease.archive_finished(&lease.batch.id)
    {
        let _ = tx.send(Event::Log(format!(
            "Finished batch history retained: {error}"
        )));
    }
    if lease.batch.pending() {
        summary["SavedBatchId"] = json!(lease.batch.id);
    }
    let _ = tx.send(Event::BatchSaved(Box::new(lease.batch.clone())));
    let _ = tx.send(Event::EngineFinished {
        kind: RunKind::Library,
        exit_code,
        summary,
    });
    Ok(())
}

#[cfg(test)]
mod saved_batch_tests {
    use super::*;
    #[test]
    fn top_level_reselection_holds_saved_failures_until_the_owner_is_cleared() {
        let fixture = Fixture::new();
        let mut owner = fixture.batch.clone();
        owner.id = "held-owner".into();
        owner.state = "Needs Attention".into();
        owner.results = vec![
            json!({"SourcePath":owner.items[0].path,"Status":"Failed","QueueComplete":false,"Reason":"Decode failure"}),
        ];
        let second = fixture.root.join("source/two.mkv");
        fs::write(&second, b"second").unwrap();
        let mut fresh = fixture.batch.clone();
        fresh.results.clear();
        fresh.items.push(MediaItem {
            path: second.clone(),
            ..fresh.items[0].clone()
        });
        fresh
            .source_stamps
            .push(crate::batch_resume::SourceStamp::read(&second));
        let mut planning = fresh.clone();
        inherit_saved_failure_holds(&mut planning, &[owner.clone()]);
        let (tx, _) = mpsc::channel();
        let cancel = AtomicBool::new(false);
        let plan = reconcile_batch_with_reader(&planning, &tx, &cancel, true, || {
            Ok(ResumeJournalScan::default())
        })
        .unwrap();
        assert_eq!(plan.pending, vec![second]);
        assert_eq!(plan.held, 1);
        assert_eq!(plan.results[0]["InheritedReviewHold"], true);
        assert!(
            plan.results[0]["Reason"]
                .as_str()
                .unwrap()
                .contains("saved batch is cleared")
        );
        assert!(fresh.results.is_empty()); // The new checkpoint must not acquire the owner's failure.
        let mut cleared = fresh.clone();
        inherit_saved_failure_holds(&mut cleared, &[]);
        let retry = reconcile_batch_with_reader(&cleared, &tx, &cancel, true, || {
            Ok(ResumeJournalScan::default())
        })
        .unwrap();
        assert_eq!(retry.pending.len(), 2);
        assert_eq!(retry.held, 0);
        let mut restored = fresh;
        inherit_saved_failure_holds(&mut restored, &[owner]);
        assert_eq!(restored.results.len(), 1);
    }
    #[test]
    fn held_failure_inheritance_does_not_override_own_results_or_spread_between_batches() {
        let fixture = Fixture::new();
        let mut owner = fixture.batch.clone();
        owner.id = "held-owner".into();
        owner.state = "Needs Attention".into();
        owner.results =
            vec![json!({"SourcePath":owner.items[0].path,"Status":"Failed","Reason":"Failure"})];
        let mut fresh = fixture.batch.clone();
        inherit_saved_failure_holds(&mut fresh, &[owner.clone(), owner.clone()]);
        assert_eq!(fresh.results.len(), 1);
        let mut third = fixture.batch.clone();
        third.results.clear();
        fresh.id = "second-batch".into();
        inherit_saved_failure_holds(&mut third, &[fresh]);
        assert!(third.results.is_empty());
        third.results =
            vec![json!({"SourcePath":third.items[0].path,"Status":"Kept","QueueComplete":true})];
        inherit_saved_failure_holds(&mut third, &[owner.clone()]);
        assert_eq!(third.results[0]["Status"], "Kept");
        third.results.clear();
        owner.state = "Complete".into();
        inherit_saved_failure_holds(&mut third, &[owner]);
        assert!(third.results.is_empty());
    }
    #[test]
    fn ordinary_resume_holds_previous_failure_and_admits_untouched_video() {
        let mut fixture = Fixture::new();
        let first = fixture.batch.items[0].path.clone();
        fixture.batch.results = vec![
            json!({"SourcePath":first,"Status":"Failed","QueueComplete":false,"Reason":"Generated decode failure"}),
        ];
        let second = fixture.root.join("source/two.mkv");
        fs::write(&second, b"second").unwrap();
        fixture.batch.items.push(MediaItem {
            path: second.clone(),
            ..fixture.batch.items[0].clone()
        });
        fixture
            .batch
            .source_stamps
            .push(crate::batch_resume::SourceStamp::read(&second));
        let (tx, _) = mpsc::channel();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert_eq!(plan.pending, vec![second]);
        assert_eq!(plan.held, 1);
        assert_eq!(plan.results[0]["ReviewHold"], true);
        assert_eq!(plan.results[0]["QueueComplete"], false);
        assert!(
            plan.results[0]["Reason"]
                .as_str()
                .unwrap()
                .contains("Generated decode failure")
        );
    }
    #[test]
    fn failed_attempt_policy_preserves_return_recovery_and_does_not_repeat_its_reason() {
        let failed = json!({"SourcePath":r"C:\generated\one.mkv","Status":"Failed","QueueComplete":false,"Reason":"Decode failure"});
        let held = previous_failure_hold(Some(&failed), None).unwrap();
        assert_eq!(
            previous_failure_hold(Some(&held), None).unwrap()["Reason"],
            held["Reason"]
        );
        let returned = json!({"State":"Complete"});
        assert!(previous_failure_hold(Some(&failed), Some(&returned)).is_none());
        let pending =
            json!({"State":"MovePublishing","LocalOriginalOnly":true,"OutputHash":"a".repeat(64)});
        assert!(previous_failure_hold(Some(&failed), Some(&pending)).is_none());
        let restored = json!({"SourcePath":failed["SourcePath"],"State":"Restored","LastError":"Decode failure"});
        assert!(previous_failure_hold(None, Some(&restored)).is_none());
    }
    #[test]
    fn legacy_resume_holds_failed_items_but_explicit_new_attempt_can_retry() {
        let mut fixture = Fixture::new();
        fixture.batch.source_stamps[0] = None;
        fixture.batch.results = vec![
            json!({"SourcePath":fixture.batch.items[0].path,"Status":"Failed","QueueComplete":false,"Reason":"Generated failure"}),
        ];
        let (tx, _) = mpsc::channel();
        let cancel = AtomicBool::new(false);
        let held = reconcile_batch_with_reader(&fixture.batch, &tx, &cancel, false, || {
            Ok(ResumeJournalScan::default())
        })
        .unwrap();
        assert!(held.pending.is_empty());
        assert_eq!(held.results[0]["ReviewHold"], true);
        let retry = reconcile_batch_with_reader(&fixture.batch, &tx, &cancel, true, || {
            Ok(ResumeJournalScan::default())
        })
        .unwrap();
        assert_eq!(retry.pending, vec![fixture.batch.items[0].path.clone()]);
    }
    #[test]
    fn review_and_fix_does_not_repeat_successful_or_stopped_repairs() {
        use crate::health::{AttemptRecord, AttemptState, HealthRow};
        let rows = [
            AttemptState::Succeeded,
            AttemptState::Stopped,
            AttemptState::Unknown,
            AttemptState::Failed,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, state)| HealthRow {
            path: PathBuf::from(format!("generated-{index}.mkv")),
            container_repair: AttemptRecord {
                state,
                ..Default::default()
            },
            ..Default::default()
        })
        .collect::<Vec<_>>();
        let pending = repair_fallback_rows(&rows);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].path, rows[3].path);
    }
    #[test]
    fn review_and_fix_records_bounded_attempts_and_preserves_bad_input() {
        let fixture = Fixture::new();
        let original = fixture.batch.items[0].path.clone();
        let before = fs::read(&original).unwrap();
        let mut settings = fixture.batch.settings.clone();
        settings.reserve_gib = 0.0;
        let mut controller = Controller::new();
        controller
            .start_review_and_fix(settings, fixture.batch.items.clone())
            .unwrap();
        let started = Instant::now();
        let mut events = Vec::new();
        while controller.is_busy() && started.elapsed() < Duration::from_secs(45) {
            events.extend(controller.poll());
            thread::sleep(Duration::from_millis(10));
        }
        events.extend(controller.poll());
        assert!(!controller.is_busy(), "Generated repair test timed out");
        assert!(
            !events.iter().any(|event| matches!(event, Event::Failed(_))),
            "{events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::HealthStage(_)))
                .count(),
            2
        );
        let final_report = events
            .iter()
            .find_map(|event| {
                if let Event::HealthFinished(report) = event {
                    Some(report)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(final_report.rows.len(), 1);
        assert_eq!(
            final_report.rows[0].container_repair.state,
            crate::health::AttemptState::Failed
        );
        assert_eq!(
            final_report.rows[0].salvage.state,
            crate::health::AttemptState::Failed
        );
        assert_eq!(fs::read(&original).unwrap(), before);
    }
    #[test]
    fn completion_requires_every_saved_path_not_just_a_matching_count() {
        let batch = crate::batch_resume::SavedBatch {
            explicit_export: false,
            id: String::new(),
            settings: Settings::default(),
            items: vec![MediaItem {
                path: PathBuf::from(r"C:\generated\one.mp4"),
                ..Default::default()
            }],
            source_stamps: vec![None],
            results: vec![],
            state: "Running".into(),
            elapsed_millis: 0,
            generation: 0,
        };
        assert!(!batch_outcomes_complete(&batch, &Default::default()));
        assert!(!batch_outcomes_complete(
            &batch,
            &[crate::queue_selection::key(Path::new(r"C:\unrelated.mp4"))].into()
        ));
        assert!(batch_outcomes_complete(
            &batch,
            &[crate::queue_selection::key(&batch.items[0].path)].into()
        ));
    }
    #[test]
    fn manifest_resume_does_not_read_archives_for_confirmed_completed_paths() {
        let mut fixture = Fixture::new();
        let first = fixture.batch.items[0].path.clone();
        fixture.batch.results = vec![
            json!({"SourcePath":first,"OutputPath":fixture.root.join("output/one.mkv"),"Status":"Kept","QueueComplete":true}),
        ];
        let second = fixture.root.join("source/two.mkv");
        fs::write(&second, b"second").unwrap();
        fixture.batch.items.push(MediaItem {
            path: second,
            ..fixture.batch.items[0].clone()
        });
        fixture.batch.source_stamps.push(None);
        let history = fixture.root.join("history");
        fs::create_dir(&history).unwrap();
        let name = format!(
            "{}-{}.json",
            fixture_job_id(&fixture.journal),
            "a".repeat(64)
        );
        // A directory at this completed record's name cannot be read as a file.
        fs::create_dir(history.join(name)).unwrap();
        let (tx, _) = mpsc::channel();
        let scan = collect_resume_journals(
            &fixture.batch,
            &AtomicBool::new(false),
            JournalSelection::Manifest,
            &tx,
            history_roots(&fixture),
        )
        .unwrap();
        assert!(scan.held.is_empty());
        assert!(scan.records.is_empty());
    }
    #[test]
    fn manifest_resume_restores_recorded_history_without_opening_completed_media() {
        let mut fixture = Fixture::new();
        let item = &fixture.batch.items[0];
        fixture.batch.results = vec![
            json!({"SourcePath":item.path,"Status":"Kept","QueueComplete":true,"Reason":"Recorded"}),
        ];
        fs::remove_file(&item.path).unwrap();
        fs::remove_file(fixture.root.join("output/one.mkv")).unwrap();
        let (tx, rx) = mpsc::channel();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.results.len(), 1);
        assert_eq!(plan.results[0]["RecordedHistory"], true);
        assert!(rx.try_iter().any(|event| matches!(
            event,
            Event::BatchVerification(BatchVerificationProgress {
                phase: BatchVerificationPhase::Finished,
                ..
            })
        )));
    }
    #[test]
    fn prior_output_guard_verifies_bytes_and_settings_and_refuses_modified_or_invalid_history() {
        let fixture = Fixture::new();
        let source = &fixture.batch.items[0].path;
        fs::write(source, b"result").unwrap();
        fs::create_dir_all(fixture.root.join("history")).unwrap();
        let mut journal = fixture.journal.clone();
        journal["OutputPath"] = json!(source);
        let archive = history_record(&fixture, &journal);
        let key = crate::queue_selection::key(source);
        let cancelled = AtomicBool::new(false);
        let (tx, _) = mpsc::channel();
        let read = || {
            collect_resume_journals(
                &fixture.batch,
                &cancelled,
                JournalSelection::Manifest,
                &tx,
                history_roots(&fixture),
            )
        };
        let indexed = read().unwrap().outputs;
        assert_eq!(indexed[&key].len(), 1);
        let result =
            prior_output_result(&fixture.batch, source, &indexed[&key], &tx, &cancelled).unwrap();
        assert_eq!(result["Status"], "Skipped");
        assert_eq!(result["QueueComplete"], true);
        assert_eq!(fs::read(source).unwrap(), b"result");
        fs::write(source, b"resUlt").unwrap();
        assert!(
            prior_output_result(&fixture.batch, source, &indexed[&key], &tx, &cancelled).is_err()
        );
        fs::write(source, b"result").unwrap();
        let mut changed = fixture.batch.clone();
        changed.settings.crf = changed.settings.crf.saturating_add(1);
        assert!(prior_output_result(&changed, source, &indexed[&key], &tx, &cancelled).is_err());
        let mut altered = journal.clone();
        altered["OutputLength"] = json!(7);
        fs::write(&archive, serde_json::to_vec(&altered).unwrap()).unwrap();
        let invalid = read().unwrap();
        assert!(invalid.outputs.is_empty());
        assert!(invalid.held.contains_key(&key));
        assert_eq!(fs::read(source).unwrap(), b"result");
    }
    #[test]
    fn reviewed_case_variants_keep_relative_names_but_reject_siblings() {
        let settings = Settings {
            replace_originals: true,
            container: "mkv".into(),
            ..Default::default()
        };
        let root = Path::new(r"C:\Clips");
        assert_eq!(
            resume_output_at(&settings, Path::new(r"c:\clips\Sub\Film.mp4"), root).unwrap(),
            root.join(r"Sub\Film.mkv")
        );
        for invalid in [
            r"C:\Clips2\Film.mp4",
            r"C:\Clips\..\Other\Film.mp4",
            r"D:\Clips\Film.mp4",
        ] {
            assert!(resume_output_at(&settings, Path::new(invalid), root).is_err());
        }
    }
    #[test]
    fn explicit_export_of_old_output_remains_pending_across_both_resume_paths() {
        let mut fixture = Fixture::new();
        let source = fixture.batch.items[0].path.clone();
        fs::create_dir_all(fixture.root.join("history")).unwrap();
        fs::write(&source, b"result").unwrap();
        fixture.batch.source_stamps[0] = crate::batch_resume::SourceStamp::read(&source);
        let mut earlier = fixture.journal.clone();
        earlier["SourcePath"] = json!(fixture.root.join("earlier.mp4"));
        earlier["OutputPath"] = json!(source);
        let archived = history_record(&fixture, &earlier);
        let history = checkpoint_history(Path::new(&fixture.batch.settings.work)).unwrap();
        fs::create_dir_all(&history).unwrap();
        fs::copy(&archived, history.join(archived.file_name().unwrap())).unwrap();
        let (tx, _) = mpsc::channel();
        let cancel = AtomicBool::new(false);
        fixture.batch.explicit_export = true;
        for _ in 0..2 {
            for plan in [
                manifest_resume_plan(&fixture.batch, &tx, &cancel).unwrap(),
                reconcile_batch(&fixture.batch, &tx, &cancel, false).unwrap(),
            ] {
                assert_eq!(plan.pending, std::slice::from_ref(&source));
                assert_eq!(plan.held, 0);
            }
            fixture.batch.settings.crf += 1;
        }
        fixture.batch.settings.replace_originals = true;
        assert!(!fixture.batch.is_explicit_export());
        fs::remove_dir_all(history).unwrap();
    }
    #[test]
    fn manifest_resume_does_not_enqueue_verified_prior_output() {
        let fixture = Fixture::new();
        let source = &fixture.batch.items[0].path;
        fs::write(source, b"result").unwrap();
        fs::create_dir_all(fixture.root.join("history")).unwrap();
        let mut journal = fixture.journal.clone();
        journal["OutputPath"] = json!(source);
        let archived = history_record(&fixture, &journal);
        let history = checkpoint_history(Path::new(&fixture.batch.settings.work)).unwrap();
        fs::copy(&archived, history.join(archived.file_name().unwrap())).unwrap();
        let (tx, _) = mpsc::channel();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.held, 0);
        assert_eq!(plan.results.len(), 1);
        assert_eq!(plan.results[0]["Status"], "Skipped");
        assert_eq!(fs::read(source).unwrap(), b"result");
        drop(plan);
        fs::remove_dir_all(history).unwrap();
    }
    #[test]
    fn manifest_holds_previous_failures_without_mutating_their_diagnostic_record() {
        let mut fixture = Fixture::new();
        let path = fixture.batch.items[0].path.clone();
        fixture.batch.results.push(json!({"SourcePath":path,"Status":"Failed","QueueComplete":false,"Reason":"Temporary encoder failure"}));
        let (tx, rx) = mpsc::channel();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.held, 1);
        assert_eq!(plan.results.len(), 1);
        assert_eq!(plan.results[0]["ReviewHold"], true);
        assert!(
            rx.try_iter()
                .any(|event| matches!(event,Event::VideoResult(row) if row["ReviewHold"]==true))
        );
        let manifest = pending_source_manifest(&fixture.batch, &plan.pending);
        assert_eq!(manifest, json!([]));
        assert_eq!(
            fixture.batch.results[0]["Reason"],
            "Temporary encoder failure"
        );
        drop(plan);
        fixture.batch.results[0]["Status"] = json!("Queued");
        fixture.batch.results[0]["ReviewHold"] = json!(false);
        let retry_plan =
            manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert_eq!(retry_plan.pending, [path]);
        assert_eq!(retry_plan.held, 0);
        assert_eq!(
            pending_source_manifest(&fixture.batch, &retry_plan.pending)
                .as_array()
                .unwrap()
                .len(),
            1
        );
        drop(retry_plan);
        fs::remove_dir(checkpoint_history(Path::new(&fixture.batch.settings.work)).unwrap())
            .unwrap();
    }

    #[test]
    fn resume_with_missing_stamps_honours_terminal_history_and_holds_missing_pending_sources() {
        let mut fixture = Fixture::new();
        let skipped = fixture.batch.items[0].path.clone();
        let missing = fixture.root.join("source/missing.mkv");
        fixture.batch.items.push(MediaItem {
            path: missing.clone(),
            ..Default::default()
        });
        fixture.batch.source_stamps.push(None);
        fixture.batch.results.push(json!({
            "SourcePath": skipped, "Status": "Skipped", "QueueComplete": true,
            "Reason": "Already matches the preset"
        }));
        fs::remove_file(&skipped).unwrap();
        let (tx, _) = mpsc::channel();
        let cancel = AtomicBool::new(false);

        let plan = reconcile_batch(&fixture.batch, &tx, &cancel, false).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.results.len(), 2);
        assert_eq!(plan.results[0]["Status"], "Skipped");
        assert_eq!(plan.results[0]["RecordedHistory"], true);
        assert_eq!(plan.results[1]["SourcePath"], json!(missing));
        assert_eq!(plan.results[1]["Status"], "Failed");
        assert_eq!(plan.held, 1);

        let fresh = reconcile_batch_with_reader(&fixture.batch, &tx, &cancel, true, || {
            Ok(ResumeJournalScan::default())
        })
        .unwrap();
        assert_eq!(fresh.held, 2);
        assert!(
            fresh
                .results
                .iter()
                .all(|row| row["RecordedHistory"] != true)
        );
    }

    #[test]
    fn mixed_legacy_source_stamps_keep_existing_guards_and_snapshot_only_valid_sources() {
        let mut fixture = Fixture::new();
        let known = fixture.batch.items[0].path.clone();
        let legacy = fixture.root.join("source/legacy.mkv");
        let recovering = fixture.root.join("source/moved.mkv");
        let changed = fixture.root.join("source/changed.mkv");
        fs::write(&legacy, b"legacy").unwrap();
        fs::write(&changed, b"new file").unwrap();
        for (path, size) in [(&legacy, 6), (&recovering, 0), (&changed, 4)] {
            fixture.batch.items.push(MediaItem {
                path: path.clone(),
                size_bytes: size,
                ..Default::default()
            });
            fixture.batch.source_stamps.push(None);
        }
        let (tx, _) = mpsc::channel();
        let plan = reconcile_batch_with_reader(
            &fixture.batch,
            &tx,
            &AtomicBool::new(false),
            false,
            || {
                let mut journals = ResumeJournalScan::default();
                journals.records.insert(
                    crate::queue_selection::key(&recovering),
                    json!({"State":"Moved","Mode":"Move","LocalOriginalOnly":true}),
                );
                Ok(journals)
            },
        )
        .unwrap();
        assert_eq!(
            plan.pending,
            vec![known.clone(), legacy.clone(), recovering.clone()]
        );
        assert_eq!(plan.held, 1);
        assert_eq!(plan.results[0]["SourcePath"], json!(changed));
        assert_eq!(plan.observed_stamps.len(), 1);
        let (index, stamp) = &plan.observed_stamps[0];
        assert_eq!(*index, 1);
        assert!(stamp.matches(&legacy));
        fixture.batch.source_stamps[*index] = Some(stamp.clone());
        fs::write(&legacy, b"changed after verification").unwrap();
        assert!(!stamp.matches(&legacy));
        assert_eq!(
            pending_source_manifest(&fixture.batch, &plan.pending),
            json!([
                {"SourcePath":known,"Stamp":fixture.batch.source_stamps[0]},
                {"SourcePath":legacy,"Stamp":stamp},
                {"SourcePath":recovering,"Stamp":null}
            ])
        );
    }

    #[test]
    fn reconciled_completed_items_release_source_and_output_folders_while_plan_lives() {
        let fixture = Fixture::new();
        let (tx, _) = mpsc::channel();
        let plan = reconcile_batch_with_reader(
            &fixture.batch,
            &tx,
            &AtomicBool::new(false),
            false,
            || {
                let mut scan = ResumeJournalScan::default();
                scan.records.insert(
                    crate::queue_selection::key(&fixture.batch.items[0].path),
                    fixture.journal.clone(),
                );
                Ok(scan)
            },
        )
        .unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.results.len(), 1);
        for name in ["source", "output"] {
            let folder = fixture.root.join(name);
            let renamed = fixture.root.join(format!("released-{name}"));
            fs::rename(&folder, &renamed).unwrap();
            fs::rename(&renamed, &folder).unwrap();
        }
        assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"original");
    }
    #[test]
    fn manifest_recovers_a_committed_export_when_the_last_result_event_was_lost() {
        let mut fixture = Fixture::new();
        let destination = resume_output(&fixture.batch, &fixture.batch.items[0].path).unwrap();
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(&destination, b"result").unwrap();
        fixture.journal["OutputPath"] = json!(destination);
        fs::create_dir_all(fixture.root.join("history")).unwrap();
        let archive = history_record(&fixture, &fixture.journal);
        let history = checkpoint_history(Path::new(&fixture.batch.settings.work)).unwrap();
        fs::copy(&archive, history.join(archive.file_name().unwrap())).unwrap();
        let (tx, _) = mpsc::channel();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.results[0]["Status"], "Kept");
        // Keep the plan alive: it must not retain completed file/folder handles.
        let source_dir = fixture.root.join("source");
        let moved = fixture.root.join("released-source");
        fs::rename(&source_dir, &moved).unwrap();
        fs::rename(&moved, &source_dir).unwrap();
        let output_dir = destination.parent().unwrap();
        let moved_output = output_dir.with_file_name("released-output");
        fs::rename(output_dir, &moved_output).unwrap();
        fs::rename(&moved_output, output_dir).unwrap();
        drop(plan);
        fs::remove_dir_all(history).unwrap();
    }

    #[test]
    fn saved_failure_with_local_original_and_no_encode_schedules_restoration_only() {
        let mut fixture = Fixture::new();
        let source = fixture.batch.items[0].path.clone();
        fixture.batch.results = vec![
            json!({"SourcePath":source,"Status":"Failed","Reason":"Generated encoder failure"}),
        ];
        let entry = Path::new(&fixture.batch.settings.work)
            .join("jobs")
            .join("a".repeat(64));
        fs::create_dir_all(&entry).unwrap();
        fixture.journal["Mode"] = json!("Move");
        fixture.journal["State"] = json!("Moved");
        fixture.journal["LocalOriginalOnly"] = json!(true);
        fixture.journal["OutputHash"] = Value::Null;
        fs::write(
            entry.join("job.json"),
            serde_json::to_vec(&fixture.journal).unwrap(),
        )
        .unwrap();
        let (tx, _) = mpsc::channel();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.restore_only, vec![source]);
        assert_eq!(plan.held, 1);
    }

    #[test]
    fn manifest_keeps_active_original_recovery_ahead_of_verified_output_history() {
        let fixture = Fixture::new();
        let source = &fixture.batch.items[0].path;
        let entry = Path::new(&fixture.batch.settings.work)
            .join("jobs")
            .join("a".repeat(64));
        fs::create_dir_all(&entry).unwrap();
        let mut active = fixture.journal.clone();
        active["Mode"] = json!("Move");
        active["State"] = json!("Moved");
        active["LocalOriginalOnly"] = json!(true);
        fs::write(entry.join("job.json"), serde_json::to_vec(&active).unwrap()).unwrap();
        fs::create_dir_all(fixture.root.join("history")).unwrap();
        let mut old = fixture.journal.clone();
        old["SourcePath"] = json!(source.with_extension("mp4"));
        old["OutputPath"] = json!(source);
        let archive = history_record(&fixture, &old);
        let history = checkpoint_history(Path::new(&fixture.batch.settings.work)).unwrap();
        fs::copy(&archive, history.join(archive.file_name().unwrap())).unwrap();
        fs::write(source, b"result").unwrap();
        let (tx, _) = mpsc::channel();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert_eq!(plan.pending, vec![source.clone()]);
        assert!(plan.results.is_empty());
        assert_eq!(fs::read(source).unwrap(), b"result");
        drop(plan);
        active["SourcePath"] = json!(source.with_extension("mp4"));
        active["OutputPath"] = json!(source);
        fs::write(entry.join("job.json"), serde_json::to_vec(&active).unwrap()).unwrap();
        let plan = manifest_resume_plan(&fixture.batch, &tx, &AtomicBool::new(false)).unwrap();
        assert!(plan.pending.is_empty());
        assert_eq!(plan.held, 1);
        assert_eq!(plan.results[0]["Status"], "Failed");
        drop(plan);
        fs::remove_dir_all(history).unwrap();
    }
    #[test]
    fn prior_output_guard_includes_completed_active_journals() {
        let fixture = Fixture::new();
        let source = &fixture.batch.items[0].path;
        fs::write(source, b"result").unwrap();
        let jobs = fixture.root.join("active-jobs");
        let mut journal = fixture.journal.clone();
        journal["OutputPath"] = json!(source);
        let entry = jobs.join(fixture_job_id(&journal));
        fs::create_dir_all(&entry).unwrap();
        fs::write(
            entry.join("job.json"),
            serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        let key = crate::queue_selection::key(source);
        let cancelled = AtomicBool::new(false);
        let (tx, _) = mpsc::channel();
        let read = || {
            collect_resume_journals(
                &fixture.batch,
                &cancelled,
                JournalSelection::Manifest,
                &tx,
                [(jobs.clone(), false), (fixture.root.join("unused"), true)],
            )
        };
        let found = read().unwrap().outputs;
        assert_eq!(
            prior_output_result(&fixture.batch, source, &found[&key], &tx, &cancelled).unwrap()["Status"],
            "Skipped"
        );
        let mut renamed = journal.clone();
        renamed["OutputPath"] = json!(fixture.root.join("elsewhere.mkv"));
        fs::write(
            entry.join("job.json"),
            serde_json::to_vec(&renamed).unwrap(),
        )
        .unwrap();
        assert!(read().unwrap_err().contains("job directory identity"));
        fs::write(entry.join("job.json"), b"{invalid").unwrap();
        assert!(read().is_err());
    }
    #[test]
    fn prior_output_guard_ignores_other_paths_and_obeys_cancellation() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.root.join("history")).unwrap();
        history_record(&fixture, &fixture.journal);
        let cancelled = AtomicBool::new(false);
        let (tx, _) = mpsc::channel();
        let read = || {
            collect_resume_journals(
                &fixture.batch,
                &cancelled,
                JournalSelection::Manifest,
                &tx,
                history_roots(&fixture),
            )
        };
        assert!(read().unwrap().outputs.is_empty());
        cancelled.store(true, Ordering::SeqCst);
        assert!(read().is_err());
    }
    #[test]
    fn safe_stop_retries_a_locked_control_file_and_only_announces_failure_once() {
        let fixture = Fixture::new();
        let path = fixture.root.join("control.json");
        write_control(&path, false, false).unwrap();
        let controller = Controller::new();
        *controller.control.lock().unwrap() = Some(path.clone());
        let pin = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let mut delivery = SafeStopDelivery::Ready;
        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        delivery.publish(now, || controller.stop(), &tx);
        assert!(matches!(delivery, SafeStopDelivery::RetryAt(_)));
        delivery.publish(
            now + Duration::from_millis(100),
            || panic!("Should wait before retrying"),
            &tx,
        );
        delivery.publish(now + Duration::from_secs(1), || controller.stop(), &tx);
        assert_eq!(
            rx.try_iter().filter(|e| matches!(e, Event::Log(_))).count(),
            1
        );
        drop(pin);
        delivery.publish(now + Duration::from_secs(2), || controller.stop(), &tx);
        assert!(matches!(delivery, SafeStopDelivery::Sent));
        let control: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(control["Stop"], true);
        delivery.publish(
            now + Duration::from_secs(5),
            || panic!("Already published"),
            &tx,
        );
    }

    #[test]
    fn drain_control_survives_cpu_updates_and_resets_on_resume() {
        let fixture = Fixture::new();
        let path = fixture.root.join("control.json");
        write_control(&path, false, false).unwrap();
        let controller = Controller::new();
        *controller.control.lock().unwrap() = Some(path.clone());
        controller.stop_after_current_video().unwrap();
        controller.sync_cpu_budget().unwrap();
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["StopAfterCurrentVideo"], true);
        assert_eq!(value["Pause"], false);
        assert_eq!(value["Stop"], false);
        controller.resume().unwrap();
        let value: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(value["StopAfterCurrentVideo"], false);
    }
    #[test]
    fn saved_pause_state_uses_engine_events_instead_of_display_wording() {
        assert_eq!(
            saved_pause_state(&json!({"Event":"Paused"})),
            Some("Paused")
        );
        assert_eq!(
            saved_pause_state(&json!({"Event":"Resumed"})),
            Some("Running")
        );
        assert_eq!(
            saved_pause_state(
                &json!({"Event":"WorkProgress","Operation":"Paused safely at a completed step"})
            ),
            None
        );
    }
    struct Fixture {
        root: PathBuf,
        batch: crate::batch_resume::SavedBatch,
        journal: Value,
    }
    impl Fixture {
        fn new() -> Self {
            static SEQUENCE: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "saved-batch-media-{}-{}-{}",
                std::process::id(),
                stamp(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join("source")).unwrap();
            fs::create_dir(root.join("output")).unwrap();
            let source = root.join("source/one.mkv");
            let output = root.join("output/one.mkv");
            fs::write(&source, b"original").unwrap();
            fs::write(&output, b"result").unwrap();
            let settings = Settings {
                source: root.join("source").to_string_lossy().into_owned(),
                work: root.join("jobs").to_string_lossy().into_owned(),
                output: root.join("output").to_string_lossy().into_owned(),
                move_originals: false,
                replace_originals: false,
                ..Default::default()
            };
            let (_, settings_hash) = sample_expected_settings(&settings).unwrap();
            let cancelled = AtomicBool::new(false);
            let journal = json!({"Language":"en-GB","WorkflowVersion":2,"State":"Complete","Mode":"Keep","SourcePath":source,"OutputPath":output,
                "SourceLength":8,"SourceHash":sample_hash(&mut &b"original"[..],&cancelled).unwrap(),"OutputLength":6,
                "OutputHash":sample_hash(&mut &b"result"[..],&cancelled).unwrap(),"OriginalDeleted":false,"LocalOriginalOnly":false,"SettingsHash":settings_hash,"UpdatedUtc":"2026-01-01T00:00:00.0000000Z"});
            let batch = crate::batch_resume::SavedBatch {
                explicit_export: false,
                id: "00000000000000000000000000000001-00000001".into(),
                settings,
                items: vec![MediaItem {
                    path: source.clone(),
                    ..Default::default()
                }],
                source_stamps: vec![crate::batch_resume::SourceStamp::read(&source)],
                results: Vec::new(),
                state: "Stopped".into(),
                elapsed_millis: 0,
                generation: 2,
            };
            Self {
                root,
                batch,
                journal,
            }
        }
        fn verify(&self, cancelled: &AtomicBool) -> Result<Option<Value>> {
            let (tx, _) = mpsc::channel();
            verified_batch_result(
                &self.batch,
                &self.batch.items[0].path,
                &self.journal,
                &tx,
                cancelled,
                &mut Vec::new(),
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    fn verification_events(events: &[Event]) -> Vec<BatchVerificationProgress> {
        events
            .iter()
            .filter_map(|event| {
                if let Event::BatchVerification(progress) = event {
                    Some(progress.clone())
                } else {
                    None
                }
            })
            .collect()
    }
    fn verification(
        phase: BatchVerificationPhase,
        checked: usize,
        total: usize,
    ) -> BatchVerificationProgress {
        BatchVerificationProgress {
            phase,
            checked,
            total,
        }
    }
    #[test]
    fn last_saved_item_is_counted_only_after_its_content_checks_and_result() {
        let fixture = Fixture::new();
        let cancelled = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel();
        let mut first = None;
        let plan = reconcile_batch_with_reader(&fixture.batch, &tx, &cancelled, false, || {
            first = Some(
                rx.try_recv()
                    .expect("Verification must begin before journal discovery"),
            );
            let mut journals = ResumeJournalScan::default();
            journals.records.insert(
                crate::queue_selection::key(&fixture.batch.items[0].path),
                fixture.journal.clone(),
            );
            Ok(journals)
        })
        .unwrap();
        let events: Vec<_> = first.into_iter().chain(rx.try_iter()).collect();
        assert_eq!(
            verification_events(&events),
            vec![
                verification(BatchVerificationPhase::Started, 0, 1),
                verification(BatchVerificationPhase::ItemStarted, 0, 1),
                verification(BatchVerificationPhase::ItemChecked, 1, 1),
                verification(BatchVerificationPhase::Finished, 1, 1)
            ]
        );
        let checked=events.iter().position(|event|matches!(event,Event::BatchVerification(progress) if progress.phase==BatchVerificationPhase::ItemChecked)).unwrap();
        let reads: Vec<_> = events
            .iter()
            .enumerate()
            .filter_map(|(index, event)| {
                if let Event::Progress(value) = event {
                    (value["Event"] == "ResumeVerification").then_some(index)
                } else {
                    None
                }
            })
            .collect();
        assert!(!reads.is_empty() && reads.iter().all(|index| *index < checked));
        assert!(events[..checked].iter().any(
            |event| matches!(event,Event::VideoResult(value) if value["QueueComplete"]==true)
        ));
        assert!(plan.pending.is_empty());
        assert_eq!(plan.results.len(), 1);
        assert_eq!(plan.held, 0);
        assert!(
            !verified_batch_lifecycle(&events, 1).unwrap(),
            "Verified-only work must not announce a processing handoff"
        );
        assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"original");
    }
    #[test]
    fn verification_reports_exact_current_file_bytes_without_an_aggregate_percentage() {
        let fixture = Fixture::new();
        let cancelled = AtomicBool::new(false);
        let data = vec![19u8; 1024 * 1024 + 17];
        let path = fixture.root.join("source/byte-progress.mkv");
        fs::write(&path, &data).unwrap();
        let expected = sample_hash(&mut data.as_slice(), &cancelled).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut pins = Vec::new();
        verify_batch_file(
            &path,
            data.len() as u64,
            &expected,
            &tx,
            &cancelled,
            &mut pins,
        )
        .unwrap();
        let events: Vec<_> = rx
            .try_iter()
            .filter_map(|event| {
                if let Event::Progress(value) = event {
                    Some(value)
                } else {
                    None
                }
            })
            .collect();
        assert!(events.len() >= 2);
        assert_eq!(events[0]["VerifiedBytes"], 0);
        assert_eq!(events.last().unwrap()["VerifiedBytes"], data.len() as u64);
        assert!(
            events
                .iter()
                .all(|value| value["TotalBytes"] == data.len() as u64
                    && value["File"] == json!(path)
                    && value["BatchPercent"].is_null()
                    && value["FilePercent"].is_null())
        );
        assert!(
            events
                .windows(2)
                .all(|pair| pair[0]["VerifiedBytes"].as_u64().unwrap()
                    <= pair[1]["VerifiedBytes"].as_u64().unwrap())
        );
        assert_eq!(fs::read(&path).unwrap(), data);
    }
    #[test]
    fn held_and_pending_saved_items_advance_checks_without_becoming_completed_outputs() {
        let mut fixture = Fixture::new();
        let second = fixture.root.join("source/two.mkv");
        fs::write(&second, b"original").unwrap();
        fixture.batch.items.push(MediaItem {
            path: second.clone(),
            ..Default::default()
        });
        fixture
            .batch
            .source_stamps
            .push(crate::batch_resume::SourceStamp::read(&second));
        fs::write(&fixture.batch.items[0].path, b"changed!").unwrap();
        let cancelled = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel();
        let plan = reconcile_batch_with_reader(&fixture.batch, &tx, &cancelled, false, || {
            let mut journals = ResumeJournalScan::default();
            journals.records.insert(
                crate::queue_selection::key(&fixture.batch.items[0].path),
                fixture.journal.clone(),
            );
            Ok(journals)
        })
        .unwrap();
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            verification_events(&events),
            vec![
                verification(BatchVerificationPhase::Started, 0, 2),
                verification(BatchVerificationPhase::ItemStarted, 0, 2),
                verification(BatchVerificationPhase::ItemChecked, 1, 2),
                verification(BatchVerificationPhase::ItemStarted, 1, 2),
                verification(BatchVerificationPhase::ItemChecked, 2, 2),
                verification(BatchVerificationPhase::Finished, 2, 2)
            ]
        );
        assert_eq!(plan.held, 1);
        assert_eq!(plan.pending, vec![second.clone()]);
        assert_eq!(plan.results.len(), 1);
        assert_eq!(plan.results[0]["Status"], "Failed");
        assert_eq!(plan.results[0]["QueueComplete"], false);
        assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"changed!");
        assert_eq!(fs::read(second).unwrap(), b"original");
        assert!(!verified_batch_lifecycle(&events, 2).unwrap());
    }
    #[test]
    fn cancelled_or_unreadable_verification_never_announces_finished_checks() {
        let fixture = Fixture::new();
        let (tx, rx) = mpsc::channel();
        let cancelled = AtomicBool::new(true);
        assert!(
            reconcile_batch_with_reader(&fixture.batch, &tx, &cancelled, false, || panic!(
                "Cancelled checks must not read history"
            ))
            .is_err()
        );
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            verification_events(&events),
            vec![verification(BatchVerificationPhase::Started, 0, 1)]
        );
        let (tx, rx) = mpsc::channel();
        let cancelled = AtomicBool::new(false);
        assert!(
            reconcile_batch_with_reader(&fixture.batch, &tx, &cancelled, false, || Err(
                "Injected unreadable checkpoint".into()
            ))
            .is_err()
        );
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            verification_events(&events),
            vec![verification(BatchVerificationPhase::Started, 0, 1)]
        );
        assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"original");
    }
    #[test]
    fn generated_batch_lifecycle_rejects_the_old_preannouncement_and_stale_handoff_order() {
        let complete = || {
            vec![
                Event::BatchVerification(verification(BatchVerificationPhase::Started, 0, 1)),
                Event::BatchVerification(verification(BatchVerificationPhase::ItemStarted, 0, 1)),
                Event::BatchVerification(verification(BatchVerificationPhase::ItemChecked, 1, 1)),
                Event::BatchVerification(verification(BatchVerificationPhase::Finished, 1, 1)),
            ]
        };
        let mut events = complete();
        events.push(Event::State("Processing queued videos".into()));
        events.push(Event::Progress(json!({"Event":"BatchStarted"})));
        assert!(verified_batch_lifecycle(&events, 1).unwrap());
        let mut early = complete();
        early.insert(2, Event::State("Processing queued videos".into()));
        assert!(verified_batch_lifecycle(&early, 1).is_err());
        let mut stale = complete();
        stale.push(Event::Progress(json!({"Event":"BatchStarted"})));
        assert!(verified_batch_lifecycle(&stale, 1).is_err());
        let mut preannounced = complete();
        preannounced[1] =
            Event::BatchVerification(verification(BatchVerificationPhase::ItemStarted, 1, 1));
        assert!(verified_batch_lifecycle(&preannounced, 1).is_err());
    }
    #[test]
    fn reused_outputs_emit_one_named_reason_and_one_unchanged_result() {
        let fixture = Fixture::new();
        let result = fixture.verify(&AtomicBool::new(false)).unwrap().unwrap();
        let (tx, rx) = mpsc::channel();
        publish_reconciled_result(&tx, &result);
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0],Event::Log(line) if line.starts_with("REUSED:")
            &&line.contains(fixture.batch.items[0].path.to_str().unwrap())&&line.contains("no encoding required"))
        );
        assert!(
            matches!(&events[1],Event::VideoResult(actual) if actual==&result&&actual["QueueComplete"]==true)
        );
        assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"original");
    }
    #[test]
    fn prior_skip_reasons_are_preserved_and_missing_reasons_are_explicit() {
        let mut fixture = Fixture::new();
        fixture.journal["State"] = json!("Skipped");
        for reason in [json!("Insufficient saving"), Value::Null, json!("  ")] {
            fixture.journal["Reason"] = reason.clone();
            let result = fixture.verify(&AtomicBool::new(false)).unwrap().unwrap();
            let (tx, rx) = mpsc::channel();
            publish_reconciled_result(&tx, &result);
            let events: Vec<_> = rx.try_iter().collect();
            let expected = if reason == "Insufficient saving" {
                "Insufficient saving"
            } else {
                "no reason was recorded"
            };
            assert_eq!(result["Status"], "Skipped");
            assert!(result["Reason"].as_str().unwrap().contains(expected));
            assert!(
                matches!(&events[0],Event::Log(line) if line.starts_with("SKIPPED:")&&line.contains(expected))
            );
            assert_eq!(events.len(), 2);
            assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"original");
        }
    }
    #[test]
    fn held_results_identify_the_video_and_keep_multiline_details_on_one_log_line() {
        let result = json!({"SourcePath":r"C:\generated\held.mkv","Status":"Failed","QueueComplete":false,"Reason":"Output changed.\r\nReview required."});
        let (tx, rx) = mpsc::channel();
        publish_reconciled_result(&tx, &result);
        let events: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(&events[0],Event::Log(line) if line.starts_with("HELD FOR REVIEW:")&&line.contains("held.mkv")
            &&line.contains("Output changed.")&&!line.contains(['\r','\n']))
        );
        assert!(matches!(&events[1],Event::VideoResult(actual) if actual==&result));
        assert_eq!(events.len(), 2);
    }
    #[test]
    fn reconciliation_summary_distinguishes_reused_skipped_held_and_pending_videos() {
        let mut plan = ResumePlan::default();
        assert_eq!(
            reconciliation_summary(&plan),
            "Batch checks: Reused: 0, Skipped: 0, Held for review: 0, Batch total: 0"
        );
        plan.pending = vec!["pending-a".into(), "pending-b".into()];
        plan.held = 1;
        plan.results = ["Kept", "Replaced", "Skipped", "Failed"]
            .into_iter()
            .map(|status| json!({"Status":status}))
            .collect();
        assert_eq!(
            reconciliation_summary(&plan),
            "Batch checks: Reused: 2, Skipped: 1, Held for review: 1, Batch total: 6"
        );
    }
    #[test]
    fn completed_batch_outputs_require_content_hashes_even_with_equal_size_and_time() {
        let fixture = Fixture::new();
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            fixture.verify(&cancelled).unwrap().unwrap()["QueueComplete"],
            true
        );
        let output = fixture.root.join("output/one.mkv");
        let modified = fs::metadata(&output).unwrap().modified().unwrap();
        fs::write(&output, b"tamper").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&output)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert!(
            fixture
                .verify(&cancelled)
                .unwrap_err()
                .contains("content has changed")
        );
        assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"original");
    }
    #[test]
    fn saved_keep_results_also_require_the_current_original_to_match() {
        let fixture = Fixture::new();
        fs::write(&fixture.batch.items[0].path, b"changed!").unwrap();
        assert!(fixture.verify(&AtomicBool::new(false)).is_err());
        assert_eq!(
            fs::read(fixture.root.join("output/one.mkv")).unwrap(),
            b"result"
        );
    }
    #[test]
    fn a_verified_in_place_replacement_does_not_require_the_deleted_original() {
        let mut fixture = Fixture::new();
        fixture.batch.settings.replace_originals = true;
        fixture.journal["Mode"] = json!("Replace");
        fixture.journal["OutputPath"] = json!(fixture.batch.items[0].path);
        fixture.journal["OriginalDeleted"] = json!(true);
        fs::write(&fixture.batch.items[0].path, b"result").unwrap();
        let result = fixture.verify(&AtomicBool::new(false)).unwrap().unwrap();
        assert_eq!(result["Status"], "Replaced");
    }
    #[test]
    fn fresh_export_to_another_destination_verifies_original_and_does_not_reuse_old_output() {
        let mut fixture = Fixture::new();
        let original = fixture.batch.items[0].path.clone();
        fixture.batch.settings.output = fixture
            .root
            .join("another-output")
            .to_string_lossy()
            .into_owned();
        let (tx, _) = mpsc::channel();
        let mut pins = Vec::new();
        assert!(
            fresh_batch_result(
                &fixture.batch,
                &original,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut pins
            )
            .unwrap()
            .is_none()
        );
        assert!(
            pins.is_empty(),
            "Pending replacement must not inherit a source read lock"
        );
        assert!(
            fixture
                .verify(&AtomicBool::new(false))
                .unwrap_err()
                .contains("different destination"),
            "Saved resumes must stay immutable"
        );
        fs::write(&original, b"changed!").unwrap();
        assert!(
            fresh_batch_result(
                &fixture.batch,
                &original,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut pins
            )
            .is_err()
        );
        assert_eq!(
            fs::read(fixture.root.join("output/one.mkv")).unwrap(),
            b"result"
        );
    }
    #[test]
    fn saved_distinct_output_is_verified_without_reencoding_or_trusting_other_names() {
        let mut fixture = Fixture::new();
        let source = fixture.root.join("source/one.mp4");
        fs::rename(&fixture.batch.items[0].path, &source).unwrap();
        fixture.batch.items[0].path = source.clone();
        fixture.batch.settings.container = "mkv".into();
        let output = resume_output(&fixture.batch, &source)
            .unwrap()
            .with_file_name("one (mp4).mkv");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::write(&output, b"result").unwrap();
        fixture.journal["SourcePath"] = json!(source);
        fixture.journal["OutputPath"] = json!(output);
        fixture.journal["SettingsHash"] =
            json!(sample_expected_settings(&fixture.batch.settings).unwrap().1);
        let (tx, _) = mpsc::channel();
        let verify = |row: &Value| {
            verified_batch_result(
                &fixture.batch,
                &source,
                row,
                &tx,
                &AtomicBool::new(false),
                &mut Vec::new(),
            )
        };
        assert_eq!(
            verify(&fixture.journal).unwrap().unwrap()["OutputPath"],
            json!(output)
        );
        let mut wrong = fixture.journal.clone();
        wrong["OutputPath"] = json!(output.with_file_name("one (wmv).mkv"));
        assert!(verify(&wrong).is_err());
        fs::write(&output, b"edited").unwrap();
        assert!(verify(&fixture.journal).is_err());
    }

    #[test]
    fn fresh_same_destination_and_replaced_sources_are_still_protected() {
        let mut fixture = Fixture::new();
        let original = fixture.batch.items[0].path.clone();
        let (tx, _) = mpsc::channel();
        let output = resume_output(&fixture.batch, &original).unwrap();
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        fs::write(&output, b"result").unwrap();
        fixture.journal["OutputPath"] = json!(output);
        assert!(
            fresh_batch_result(
                &fixture.batch,
                &original,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut Vec::new()
            )
            .unwrap()
            .is_some()
        );
        fixture.batch.settings.crf = 24;
        assert!(
            fresh_batch_result(
                &fixture.batch,
                &original,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut Vec::new()
            )
            .unwrap_err()
            .contains("already uses this destination")
        );
        fixture.batch.settings.output = fixture
            .root
            .join("another-output")
            .to_string_lossy()
            .into_owned();
        fixture.journal["Mode"] = json!("Replace");
        fixture.journal["OriginalDeleted"] = json!(true);
        fs::write(&original, b"result").unwrap();
        assert!(
            fresh_batch_result(
                &fixture.batch,
                &original,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut Vec::new()
            )
            .unwrap_err()
            .contains("earlier run replaced")
        );
        assert_eq!(fs::read(&original).unwrap(), b"result");
    }
    #[test]
    fn a_fresh_retry_can_change_skipped_settings_but_a_resume_cannot() {
        let mut fixture = Fixture::new();
        fixture.journal["State"] = json!("Skipped");
        fixture.batch.settings.crf = 24;
        let (tx, _) = mpsc::channel();
        let path = &fixture.batch.items[0].path;
        assert!(
            fresh_batch_result(
                &fixture.batch,
                path,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut Vec::new()
            )
            .unwrap()
            .is_none()
        );
        assert!(
            fixture
                .verify(&AtomicBool::new(false))
                .unwrap_err()
                .contains("different encoding settings")
        );
    }
    #[test]
    fn saved_results_with_changed_settings_or_destinations_remain_for_review() {
        let mut fixture = Fixture::new();
        fixture.batch.settings.crf = 24;
        assert!(
            fixture
                .verify(&AtomicBool::new(false))
                .unwrap_err()
                .contains("settings")
        );
        fixture.batch.settings.crf = 20;
        fixture.journal["OutputPath"] = json!(fixture.root.join("unrelated.mkv"));
        assert!(fixture.verify(&AtomicBool::new(false)).is_err());
    }
    #[test]
    fn partial_encodes_and_unreturned_moved_originals_are_never_marked_complete() {
        let mut fixture = Fixture::new();
        fixture.journal["State"] = json!("Encoding");
        assert!(fixture.verify(&AtomicBool::new(false)).unwrap().is_none());
        fixture.journal["State"] = json!("Validated");
        assert!(fixture.verify(&AtomicBool::new(false)).unwrap().is_none());
        fixture.journal["State"] = json!("Complete");
        fixture.journal["LocalOriginalOnly"] = json!(true);
        assert!(fixture.verify(&AtomicBool::new(false)).unwrap().is_none());
    }
    #[test]
    fn legacy_partial_selection_skips_without_a_stamp_and_preserves_owned_recovery_work() {
        let path = Path::new(r"C:\generated\unfinished.mp4.part");
        let skip = unsupported_selection_skip(path, None).unwrap();
        assert_eq!(skip["Status"], "Skipped");
        assert_eq!(skip["QueueComplete"], true);
        assert!(
            unsupported_selection_skip(
                path,
                Some(&json!({"Mode":"Move","LocalOriginalOnly":true}))
            )
            .is_none()
        );
        assert!(
            unsupported_selection_skip(
                path,
                Some(&json!({"Mode":"Replace","State":"ContainerPublishing"}))
            )
            .is_none()
        );
        assert!(
            unsupported_selection_skip(Path::new(r"C:\generated\finished.MKV"), None).is_none()
        );
    }
    fn history_roots(fixture: &Fixture) -> [(PathBuf, bool); 2] {
        let active = fixture.root.join("active");
        let history = fixture.root.join("history");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&history).unwrap();
        [(active, false), (history, true)]
    }
    fn fixture_job_id(journal: &Value) -> String {
        let id = format!(
            "{}|{}|{}",
            journal["SourcePath"].as_str().unwrap().to_uppercase(),
            journal["OutputPath"].as_str().unwrap().to_uppercase(),
            journal["Mode"].as_str().unwrap()
        );
        sample_hash(&mut id.as_bytes(), &AtomicBool::new(false)).unwrap()
    }
    fn history_record(fixture: &Fixture, journal: &Value) -> PathBuf {
        let bytes = serde_json::to_vec(journal).unwrap();
        let cancelled = AtomicBool::new(false);
        let id = fixture_job_id(journal);
        let hash = sample_hash(&mut bytes.as_slice(), &cancelled).unwrap();
        let path = fixture
            .root
            .join("history")
            .join(format!("{id}-{hash}.json"));
        fs::write(&path, bytes).unwrap();
        path
    }
    fn malformed_history(fixture: &Fixture, source: &Path, target: &Path, mode: &str) -> PathBuf {
        let cancelled = AtomicBool::new(false);
        let bytes = b"{generated malformed archived metadata";
        let id = format!(
            "{}|{}|{mode}",
            sample_path_key(source).unwrap().to_uppercase(),
            sample_path_key(target).unwrap().to_uppercase()
        );
        let id = sample_hash(&mut id.as_bytes(), &cancelled).unwrap();
        let hash = sample_hash(&mut bytes.as_slice(), &cancelled).unwrap();
        let path = fixture
            .root
            .join("history")
            .join(format!("{id}-{hash}.json"));
        fs::write(&path, bytes).unwrap();
        path
    }
    fn legacy_context(fixture: &mut Fixture) {
        fixture.batch.settings.output_scope = "legacy".into();
        fixture.journal["SettingsHash"] =
            json!(sample_expected_settings(&fixture.batch.settings).unwrap().1);
    }
    #[test]
    fn resumed_batch_prefers_its_exact_older_checkpoint_over_newer_exports() {
        let mut fixture = Fixture::new();
        legacy_context(&mut fixture);
        let roots = history_roots(&fixture);
        fixture.journal["UpdatedUtc"] = json!("2026-01-01T00:00:00Z");
        history_record(&fixture, &fixture.journal);
        let mut other = fixture.journal.clone();
        other["OutputPath"] = json!(fixture.root.join("another-output/one.mkv"));
        other["SettingsHash"] = json!("b".repeat(64));
        other["UpdatedUtc"] = json!("2026-01-02T00:00:00Z");
        history_record(&fixture, &other);
        let (tx, _) = mpsc::channel();
        let scan = collect_resume_journals(
            &fixture.batch,
            &AtomicBool::new(false),
            JournalSelection::Resume,
            &tx,
            roots.clone(),
        )
        .unwrap();
        let key = crate::queue_selection::key(&fixture.batch.items[0].path);
        assert!(scan.held.is_empty());
        assert_eq!(
            scan.records[&key]["OutputPath"],
            fixture.journal["OutputPath"]
        );
        let result = verified_batch_result(
            &fixture.batch,
            &fixture.batch.items[0].path,
            &scan.records[&key],
            &tx,
            &AtomicBool::new(false),
            &mut Vec::new(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(result["Status"], "Kept");
        // Return deliberately follows the latest recorded pair, independently
        // of the current encoder, quality and destination controls.
        fixture.batch.settings.crf = 24;
        let returned = collect_resume_journals(
            &fixture.batch,
            &AtomicBool::new(false),
            JournalSelection::Return,
            &tx,
            roots,
        )
        .unwrap();
        assert_eq!(returned.records[&key]["OutputPath"], other["OutputPath"]);
    }
    #[test]
    fn an_active_only_original_is_not_hidden_by_older_completed_history() {
        let mut fixture = Fixture::new();
        legacy_context(&mut fixture);
        let roots = history_roots(&fixture);
        history_record(&fixture, &fixture.journal);
        let mut active = fixture.journal.clone();
        active["Mode"] = json!("Move");
        active["LocalOriginalOnly"] = json!(true);
        active["State"] = json!("Moved");
        active["UpdatedUtc"] = json!("2026-01-02T00:00:00Z");
        let folder = roots[0].0.join("a".repeat(64));
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join("job.json"),
            serde_json::to_vec(&active).unwrap(),
        )
        .unwrap();
        let (tx, _) = mpsc::channel();
        let scan = collect_resume_journals(
            &fixture.batch,
            &AtomicBool::new(false),
            JournalSelection::Resume,
            &tx,
            roots,
        )
        .unwrap();
        let key = crate::queue_selection::key(&fixture.batch.items[0].path);
        assert_eq!(scan.records[&key]["LocalOriginalOnly"], true);
        assert_eq!(scan.records[&key]["State"], "Moved");
    }
    #[test]
    fn uncertain_archives_hold_pending_and_return_work_but_allow_verified_read_only_results() {
        let mut fixture = Fixture::new();
        legacy_context(&mut fixture);
        let roots = history_roots(&fixture);
        let unrelated = fixture.root.join("unrelated/other.mp4");
        let broken = malformed_history(
            &fixture,
            &unrelated,
            &unrelated.with_extension("mkv"),
            "Move",
        );
        let before = fs::read(&broken).unwrap();
        let (tx, rx) = mpsc::channel();
        let cancelled = AtomicBool::new(false);
        let read = |selection| {
            collect_resume_journals(&fixture.batch, &cancelled, selection, &tx, roots.clone())
        };
        let fresh = reconcile_batch_with_reader(&fixture.batch, &tx, &cancelled, true, || {
            read(JournalSelection::Fresh)
        })
        .unwrap();
        assert_eq!(fresh.held, 1);
        assert!(fresh.pending.is_empty());
        history_record(&fixture, &fixture.journal);
        let resumed = reconcile_batch_with_reader(&fixture.batch, &tx, &cancelled, false, || {
            read(JournalSelection::Resume)
        })
        .unwrap();
        assert!(resumed.pending.is_empty());
        assert_eq!(resumed.held, 0);
        assert_eq!(resumed.results[0]["Status"], "Kept");
        let returned = read(JournalSelection::Return).unwrap();
        assert_eq!(returned.held.len(), 1);
        assert_eq!(fs::read(&broken).unwrap(), before);
        assert!(rx.try_iter().any(|event|matches!(event,Event::Log(text) if text.contains("WARNING")&&text.contains("separate-copy output"))));
    }
    #[test]
    fn malformed_related_archives_and_ambiguous_names_are_held_without_new_work() {
        let mut fixture = Fixture::new();
        legacy_context(&mut fixture);
        let roots = history_roots(&fixture);
        let original = &fixture.batch.items[0].path;
        let (tx, _) = mpsc::channel();
        for extension in VIDEO_INPUT_EXTENSIONS {
            let prior = original.with_extension(extension);
            let record = malformed_history(&fixture, &prior, original, "Move");
            let scan = collect_resume_journals(
                &fixture.batch,
                &AtomicBool::new(false),
                JournalSelection::Fresh,
                &tx,
                roots.clone(),
            )
            .unwrap();
            assert!(
                scan.held
                    .contains_key(&crate::queue_selection::key(original)),
                "Prior {extension} input ownership must not be ignored"
            );
            fs::remove_file(record).unwrap();
        }
        malformed_history(&fixture, original, original, "Replace");
        let scan = collect_resume_journals(
            &fixture.batch,
            &AtomicBool::new(false),
            JournalSelection::Fresh,
            &tx,
            roots.clone(),
        )
        .unwrap();
        assert!(
            scan.held
                .contains_key(&crate::queue_selection::key(original))
        );
        let mut unicode = fixture.batch.clone();
        unicode.items[0].path = fixture.root.join("source/日本語.mkv");
        let scan = collect_resume_journals(
            &unicode,
            &AtomicBool::new(false),
            JournalSelection::Fresh,
            &tx,
            roots,
        )
        .unwrap();
        assert!(
            scan.held
                .contains_key(&crate::queue_selection::key(&unicode.items[0].path))
        );
    }
    #[test]
    fn checkpoint_hashes_match_streaming_hashes_and_cancel_before_approval() {
        let hasher = CheckpointHasher::new().unwrap();
        let cancelled = AtomicBool::new(false);
        for text in [
            "",
            r"F:\GENERATED\ONE.AVI|F:\GENERATED\ONE.MKV|Move",
            r"\\?\UNC\SERVER\SHARE\ONE.TS|\\SERVER\SHARE\ONE.MP4|Replace",
        ] {
            assert_eq!(
                hasher.hash(text.as_bytes(), &cancelled).unwrap(),
                sample_hash(&mut text.as_bytes(), &cancelled).unwrap()
            );
        }
        assert!(hasher.hash(b"unchanged", &AtomicBool::new(true)).is_err());
    }
    #[test]
    fn oversized_opaque_archive_is_retained_and_new_work_is_held() {
        let mut fixture = Fixture::new();
        legacy_context(&mut fixture);
        let roots = history_roots(&fixture);
        let other = fixture.root.join("unrelated/other.ts");
        let path = malformed_history(&fixture, &other, &other, "Replace");
        let bytes = vec![b' '; 256 * 1024 + 1];
        fs::write(&path, &bytes).unwrap();
        let (tx, rx) = mpsc::channel();
        let scan = collect_resume_journals(
            &fixture.batch,
            &AtomicBool::new(false),
            JournalSelection::Fresh,
            &tx,
            roots,
        )
        .unwrap();
        assert!(scan.records.is_empty());
        assert_eq!(scan.held.len(), 1);
        assert_eq!(fs::metadata(&path).unwrap().len(), bytes.len() as u64);
        assert!(
            rx.try_iter()
                .any(|event| matches!(event,Event::Log(text) if text.contains("WARNING")))
        );
    }
    #[test]
    fn archived_json_without_a_source_identity_uses_the_same_ownership_guard() {
        for source in [Value::Null, json!(17), json!(""), json!("relative.mp4")] {
            let mut fixture = Fixture::new();
            legacy_context(&mut fixture);
            let roots = history_roots(&fixture);
            let original = &fixture.batch.items[0].path;
            let path = malformed_history(&fixture, original, original, "Move");
            let bytes = serde_json::to_vec(&json!({"SourcePath":source})).unwrap();
            fs::write(&path, &bytes).unwrap();
            let (tx, _) = mpsc::channel();
            let scan = collect_resume_journals(
                &fixture.batch,
                &AtomicBool::new(false),
                JournalSelection::Fresh,
                &tx,
                roots,
            )
            .unwrap();
            assert!(
                scan.held
                    .contains_key(&crate::queue_selection::key(original))
            );
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }
    #[test]
    fn checksummed_history_with_wrong_job_id_or_invalid_time_cannot_authorise_a_return() {
        let fixture = Fixture::new();
        let roots = history_roots(&fixture);
        let (tx, _) = mpsc::channel();
        let archive = history_record(&fixture, &fixture.journal);
        let name = archive.file_name().unwrap().to_str().unwrap();
        let renamed = roots[1]
            .0
            .join(format!("{}-{}.JSON", "0".repeat(64), &name[65..129]));
        fs::rename(&archive, &renamed).unwrap();
        let read = || {
            collect_resume_journals(
                &fixture.batch,
                &AtomicBool::new(false),
                JournalSelection::Return,
                &tx,
                roots.clone(),
            )
            .unwrap()
        };
        let scan = read();
        assert!(scan.records.is_empty());
        assert_eq!(scan.held.len(), 1);
        fs::remove_file(renamed).unwrap();
        let mut bad_date = fixture.journal.clone();
        bad_date["UpdatedUtc"] = json!("not a date");
        history_record(&fixture, &bad_date);
        let scan = read();
        assert!(scan.records.is_empty());
        assert_eq!(scan.held.len(), 1);
    }
    #[test]
    fn malformed_active_records_and_matching_checksum_corruption_remain_strict() {
        let mut fixture = Fixture::new();
        legacy_context(&mut fixture);
        let roots = history_roots(&fixture);
        let (tx, _) = mpsc::channel();
        let archived = history_record(&fixture, &fixture.journal);
        let mut changed = fixture.journal.clone();
        changed["SourcePath"] = json!(fixture.root.join("elsewhere/other.mp4"));
        changed["OutputPath"] = json!(fixture.root.join("elsewhere/other.mkv"));
        fs::write(&archived, serde_json::to_vec(&changed).unwrap()).unwrap();
        for selection in [
            JournalSelection::Fresh,
            JournalSelection::Resume,
            JournalSelection::Manifest,
            JournalSelection::Return,
        ] {
            let scan = collect_resume_journals(
                &fixture.batch,
                &AtomicBool::new(false),
                selection,
                &tx,
                roots.clone(),
            )
            .unwrap();
            assert!(scan.records.is_empty());
            assert_eq!(
                scan.held.len(),
                1,
                "A forged source must never hide a checksum mismatch"
            );
        }
        fs::write(&archived, serde_json::to_vec(&fixture.journal).unwrap()).unwrap();
        let folder = roots[0].0.join("a".repeat(64));
        fs::create_dir(&folder).unwrap();
        let active = folder.join("job.json");
        fs::write(&active, b"{unreadable active recovery").unwrap();
        assert!(
            collect_resume_journals(
                &fixture.batch,
                &AtomicBool::new(false),
                JournalSelection::Fresh,
                &tx,
                roots.clone()
            )
            .err()
            .unwrap()
            .contains("active batch checkpoint")
        );
        assert_eq!(fs::read(&active).unwrap(), b"{unreadable active recovery");
        fs::write(&active, b"{}").unwrap();
        assert!(
            collect_resume_journals(
                &fixture.batch,
                &AtomicBool::new(false),
                JournalSelection::Fresh,
                &tx,
                roots
            )
            .err()
            .unwrap()
            .contains("source identity")
        );
        assert_eq!(fs::read(&active).unwrap(), b"{}");
    }
    #[test]
    fn fresh_cross_container_reuse_holds_a_reintroduced_original_in_both_destructive_modes() {
        for moved in [false, true] {
            let mut fixture = Fixture::new();
            let old = fixture.batch.items[0].path.clone();
            let source = old.with_extension("mp4");
            fs::rename(&old, &source).unwrap();
            fs::write(&old, b"result").unwrap();
            fs::write(&source, b"new original content").unwrap();
            fixture.batch.items[0].path = source.clone();
            fixture.batch.settings.container = "mkv".into();
            fixture.batch.settings.replace_originals = true;
            fixture.batch.settings.move_originals = moved;
            fixture.journal["SourcePath"] = json!(source);
            fixture.journal["OutputPath"] = json!(old);
            fixture.journal["Mode"] = json!(if moved { "Move" } else { "Replace" });
            fixture.journal["OriginalDeleted"] = json!(true);
            fixture.journal["SettingsHash"] =
                json!(sample_expected_settings(&fixture.batch.settings).unwrap().1);
            let (tx, _) = mpsc::channel();
            let error = fresh_batch_result(
                &fixture.batch,
                &source,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut Vec::new(),
            )
            .err()
            .unwrap();
            assert!(
                error.contains("An original is present"),
                "Unexpected rejection: {error}"
            );
            assert_eq!(fs::read(&source).unwrap(), b"new original content");
            assert_eq!(fs::read(&old).unwrap(), b"result");
            // An absent old original and verified cross-container output are
            // still an idempotent completed result, rather than new encoding.
            fs::remove_file(&source).unwrap();
            assert_eq!(
                fresh_batch_result(
                    &fixture.batch,
                    &source,
                    &fixture.journal,
                    &tx,
                    &AtomicBool::new(false),
                    &mut Vec::new()
                )
                .unwrap()
                .unwrap()["Status"],
                "Replaced"
            );
        }
    }
    #[test]
    fn fresh_same_container_reuse_keeps_verified_returned_content_idempotent() {
        for moved in [false, true] {
            let mut fixture = Fixture::new();
            let source = fixture.batch.items[0].path.clone();
            fixture.batch.settings.replace_originals = true;
            fixture.batch.settings.move_originals = moved;
            fixture.journal["Mode"] = json!(if moved { "Move" } else { "Replace" });
            fixture.journal["OriginalDeleted"] = json!(true);
            fixture.journal["OutputPath"] = json!(source);
            fixture.journal["SettingsHash"] =
                json!(sample_expected_settings(&fixture.batch.settings).unwrap().1);
            fs::write(&source, b"result").unwrap();
            let (tx, _) = mpsc::channel();
            let result = fresh_batch_result(
                &fixture.batch,
                &source,
                &fixture.journal,
                &tx,
                &AtomicBool::new(false),
                &mut Vec::new(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(result["Status"], "Replaced");
            assert_eq!(result["QueueComplete"], true);
            assert_eq!(fs::read(&source).unwrap(), b"result");
        }
    }
    #[test]
    fn cancelling_batch_verification_preserves_both_copies_without_approving_a_result() {
        let fixture = Fixture::new();
        assert!(fixture.verify(&AtomicBool::new(true)).is_err());
        assert_eq!(fs::read(&fixture.batch.items[0].path).unwrap(), b"original");
        assert_eq!(
            fs::read(fixture.root.join("output/one.mkv")).unwrap(),
            b"result"
        );
    }
}

pub struct Controller {
    tx: Sender<Event>,
    rx: Receiver<Event>,
    busy: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    pending_events: bool,
    pub(crate) work_generation: u64,
    control: Arc<Mutex<Option<PathBuf>>>,
    ticket: Arc<Mutex<Option<SampleTicket>>>,
}
impl Controller {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            busy: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            pending_events: false,
            work_generation: 0,
            control: Arc::new(Mutex::new(None)),
            ticket: Arc::new(Mutex::new(None)),
        }
    }
    pub fn poll(&mut self) -> Vec<Event> {
        let mut events: Vec<_> = self.rx.try_iter().collect();
        if !self.busy.load(Ordering::SeqCst) {
            // The worker publishes every final event before clearing busy.
            // Drain again after observing completion: it may have finished
            // between the first channel read and this atomic observation.
            events.extend(self.rx.try_iter());
            self.pending_events = false;
        }
        events
    }
    pub fn is_busy(&self) -> bool {
        self.pending_events || self.busy.load(Ordering::SeqCst)
    }
    fn worker<F>(&mut self, job: F) -> Result<()>
    where
        F: FnOnce(Sender<Event>, Arc<AtomicBool>) -> Result<()> + Send + 'static,
    {
        if self.is_busy() {
            return Err("Another operation is already running.".into());
        }
        self.work_generation = self.work_generation.wrapping_add(1);
        self.pending_events = true;
        self.busy.store(true, Ordering::SeqCst);
        self.cancelled.store(false, Ordering::SeqCst);
        let tx = self.tx.clone();
        let busy = self.busy.clone();
        let cancelled = self.cancelled.clone();
        let spawned=thread::Builder::new().name("application-worker".into()).spawn(move||{let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||job(tx.clone(),cancelled.clone())));
            match result {Ok(Err(e))=>{let _=tx.send(Event::Failed(e));},Err(_)=>{let _=tx.send(Event::Failed("Application worker failed. Keep the working folder and review recovery logs.".into()));},_=>{}}
            busy.store(false,Ordering::SeqCst);
        });
        if let Err(error) = spawned {
            self.pending_events = false;
            self.busy.store(false, Ordering::SeqCst);
            return Err(format!(
                "The processing worker could not be started: {error}"
            ));
        }
        Ok(())
    }
    pub fn start_close_to_tray_probe(&mut self) -> Result<()> {
        if !std::env::args().any(|arg| arg == "--tray-gui-self-test")
            || std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_BUSY_TEST").is_none()
            || std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_TEST_ROOT").is_none()
        {
            return Err("An explicit isolated close-to-tray fixture is required.".into());
        }
        self.worker(|tx, cancelled| {
            let until = std::time::Instant::now() + Duration::from_secs(7);
            while std::time::Instant::now() < until {
                if cancelled.load(Ordering::SeqCst) {
                    return Err("Generated close-to-tray probe was cancelled.".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = tx.send(Event::Log(
                "Generated close-to-tray probe completed without cancellation".into(),
            ));
            Ok(())
        })
    }
    pub fn start_scan(&mut self, settings: Settings) -> Result<()> {
        self.worker(move |tx, c| scan(&settings, &tx, &c).map(|_| ()))
    }
    pub fn start_saved_batches_load(&mut self) -> Result<()> {
        self.worker(|tx, _| {
            let _ = tx.send(Event::SavedBatchesLoaded(crate::batch_resume::pending()));
            Ok(())
        })
    }
    pub fn start_saved_batch_clear(
        &mut self,
        expected: crate::batch_resume::SavedBatch,
    ) -> Result<()> {
        self.worker(move |tx, _| {
            crate::batch_resume::clear_saved_batch(&expected)?;
            let _ = tx.send(Event::SavedBatchCleared(expected.id));
            Ok(())
        })
    }
    pub fn prepare_source_drop(&mut self, paths: Vec<PathBuf>) -> Result<()> {
        self.worker(move |tx, cancelled| {
            let sources = read_dropped_sources(paths, &tx, &cancelled)?;
            let _ = tx.send(Event::SourceDropReady(sources));
            Ok(())
        })
    }
    pub fn start_selected_scan(
        &mut self,
        settings: Settings,
        selection: SelectedSources,
    ) -> Result<()> {
        self.worker(move |tx, c| scan_sources(&settings, Some(selection), &tx, &c).map(|_| ()))
    }
    pub fn restore_sample(&mut self, settings: Settings) -> Result<()> {
        self.restore_sample_for(settings, None)
    }
    pub fn restore_sample_for(
        &mut self,
        settings: Settings,
        original: Option<PathBuf>,
    ) -> Result<()> {
        if self.is_busy() {
            return Err("Another operation is already running.".into());
        }
        let signature =
            serde_json::to_string(&settings).map_err(|error| err("Read sample settings", error))?;
        let ticket = self.ticket.clone();
        *ticket.lock().unwrap() = None;
        self.worker(move|tx,c|{
            match restore_existing_sample(&settings,&tx,&c,original.as_deref(),None) {
                Ok(Some(verified))=>{let summary=verified.summary.clone();*ticket.lock().unwrap()=SampleTicket::from_summary(&settings,&summary);let _=tx.send(Event::SampleRestored{summary,settings_signature:signature});},
                Ok(None)=>{let message=if original.is_some() {"No completed full sample matches this video and its settings. Create a full sample to measure quality."} else {"No completed full sample matches these settings. Create a sample to review quality, or start processing without one."};let _=tx.send(Event::SampleRestoreUnavailable(message.into()));},
                Err(error)=>{let _=tx.send(Event::SampleRestoreUnavailable(error));},
            }Ok(())
        })
    }
    pub fn start_health_scan(&mut self, settings: Settings) -> Result<()> {
        self.start_health_scan_selected(settings, None)
    }
    pub fn start_health_scan_selected(
        &mut self,
        settings: Settings,
        paths: Option<SelectedSources>,
    ) -> Result<()> {
        self.worker(move |tx, c| {
            let report = match scan_sources_for(&settings, paths, &tx, &c, ScanPurpose::Integrity) {
                Ok(items) => crate::health::scan(&settings, items, &tx, &c)?,
                Err(error) => {
                    let _ = tx.send(Event::Log(format!(
                        "Integrity discovery did not finish: {error}"
                    )));
                    crate::health::discovery_failure(&settings, &error, c.load(Ordering::SeqCst))?
                }
            };
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }
    pub fn start_review_and_fix(
        &mut self,
        settings: Settings,
        items: Vec<MediaItem>,
    ) -> Result<()> {
        self.start_review_and_fix_for_batch(settings, items, None)
    }
    pub(crate) fn start_review_and_fix_for_batch(
        &mut self,
        settings: Settings,
        items: Vec<MediaItem>,
        batch: Option<String>,
    ) -> Result<()> {
        if items.is_empty() {
            return Err("Select videos to review and fix.".into());
        }
        self.worker(move |tx, cancel| {
            let (previous, previous_backups, recovery_warning) =
                match crate::health::load_recovery_records(&settings, &cancel) {
                    Ok(report) => (
                        report.rows,
                        report.retained_backup_rows,
                        report.recovery_warning,
                    ),
                    Err(error) if cancel.load(Ordering::Acquire) => return Err(error),
                    Err(error) => (
                        Vec::new(),
                        Vec::new(),
                        Some(format!("Saved copies could not be checked: {error}")),
                    ),
                };
            if let Some(warning) = &recovery_warning {
                let _ = tx.send(Event::Log(warning.clone()));
            }
            let mut previous: std::collections::BTreeMap<_, _> = previous
                .into_iter()
                .map(|row| (crate::queue_selection::key(&row.path), row))
                .collect();
            let mut reused = Vec::new();
            let mut pending = Vec::new();
            for item in items {
                if cancel.load(Ordering::Acquire) {
                    return Err(crate::health::STOPPED.into());
                }
                if let Some(row) = previous.remove(&crate::queue_selection::key(&item.path)) {
                    if let Some(id) = &batch {
                        match reconcile_prior_review(&settings, id, &row, &tx, &cancel) {
                            Ok(true) => {
                                reused.push(row);
                                continue;
                            }
                            Ok(false) => {}
                            Err(error) if cancel.load(Ordering::Acquire) => return Err(error),
                            Err(error) => {
                                let _ = tx.send(Event::Log(format!(
                                    "Prior replacement for {} remains held: {error}",
                                    row.path.display()
                                )));
                            }
                        }
                    }
                    if row.status == crate::health::RECOVERY_RECORD_PENDING
                        || crate::health::still_verified(&row, &cancel)
                    {
                        reused.push(row);
                        continue;
                    }
                }
                pending.push(item);
            }
            let mut report = if pending.is_empty() {
                crate::health::HealthReport {
                    language: "en-GB".into(),
                    ..Default::default()
                }
            } else {
                crate::health::scan(&settings, pending, &tx, &cancel)?
            };
            report.rows.extend(reused);
            if !previous_backups.is_empty() {
                let reviewed: std::collections::HashSet<_> = report
                    .rows
                    .iter()
                    .map(|row| crate::queue_selection::key(&row.path))
                    .collect();
                report.retained_backup_rows = previous_backups
                    .into_iter()
                    .filter(|row| reviewed.contains(&crate::queue_selection::key(&row.path)))
                    .collect();
            }
            if let Some(id) = batch {
                for row in &mut report.rows {
                    row.recovery_batch = Some(id.clone());
                }
            }
            report.recovery_warning = recovery_warning;
            report.operation = crate::health::AUTOMATIC_RECOVERY_OPERATION.into();
            recover_health_rows(&settings, report, &tx, &cancel)
        })
    }

    pub fn load_health_recoveries(&mut self, settings: Settings) -> Result<()> {
        self.worker(move |tx, cancel| {
            let report = crate::health::load_recovery_records(&settings, &cancel)?;
            if let Some(warning) = &report.recovery_warning {
                let _ = tx.send(Event::Log(warning.clone()));
            }
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }

    pub fn recheck_unavailable_health_files(
        &mut self,
        settings: Settings,
        items: Vec<MediaItem>,
    ) -> Result<()> {
        if items.is_empty() {
            return Err("No unavailable originals were selected.".into());
        }
        self.worker(move |tx, cancel| {
            let report = crate::health::scan_for(
                &settings,
                items,
                crate::health::RECHECK_OPERATION,
                &tx,
                &cancel,
            )?;
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }

    pub fn scan_located_health_file(&mut self, settings: Settings, path: PathBuf) -> Result<()> {
        self.worker(move |tx, cancel| {
            let items = vec![MediaItem {
                path,
                ..Default::default()
            }];
            let report = crate::health::scan_for(
                &settings,
                items,
                crate::health::LOCATED_SCAN_OPERATION,
                &tx,
                &cancel,
            )?;
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }

    pub fn validate_health_recovery(
        &mut self,
        settings: Settings,
        row: crate::health::HealthRow,
        output: PathBuf,
    ) -> Result<()> {
        self.worker(move |tx, cancel| {
            let row =
                crate::health::validate_legacy_recovery(&settings, row, &output, &tx, &cancel)?;
            let report = crate::health::HealthReport {
                language: "en-GB".into(),
                operation: "Validated recovery copy".into(),
                rows: vec![row],
                completed: true,
                ..Default::default()
            };
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }

    pub fn approve_health_replacement(
        &mut self,
        settings: Settings,
        row: crate::health::HealthRow,
        output: PathBuf,
        remove_backup: bool,
    ) -> Result<()> {
        self.update_health_replacement(move |tx, cancel| {
            crate::health::approve_recovered_video(
                &settings,
                row,
                &output,
                remove_backup,
                tx,
                cancel,
            )
        })
    }

    pub fn remove_health_original_backup(
        &mut self,
        settings: Settings,
        row: crate::health::HealthRow,
    ) -> Result<()> {
        self.update_health_replacement(move |tx, cancel| {
            crate::health::remove_recovery_original_backup(&settings, row, tx, cancel)
        })
    }

    fn update_health_replacement(
        &mut self,
        update: impl FnOnce(&Sender<Event>, &AtomicBool) -> Result<crate::health::HealthRow>
        + Send
        + 'static,
    ) -> Result<()> {
        self.worker(move |tx, cancel| {
            let row = update(&tx, &cancel)?;
            let report = crate::health::HealthReport {
                language: "en-GB".into(),
                operation: "Reviewed replacement".into(),
                rows: vec![row],
                completed: true,
                ..Default::default()
            };
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }

    pub fn start_health_recover(
        &mut self,
        settings: Settings,
        rows: Vec<crate::health::HealthRow>,
    ) -> Result<()> {
        if rows.is_empty() {
            return Err("Select videos that need recovery.".into());
        }
        self.worker(move |tx, cancel| {
            let report = crate::health::HealthReport {
                language: "en-GB".into(),
                operation: crate::health::AUTOMATIC_RECOVERY_OPERATION.into(),
                rows,
                ..Default::default()
            };
            recover_health_rows(&settings, report, &tx, &cancel)
        })
    }

    pub fn start_health_compression(
        &mut self,
        settings: Settings,
        rows: Vec<crate::health::HealthRow>,
    ) -> Result<()> {
        if !rows
            .iter()
            .any(|row| row.verified_compression_input().is_some())
        {
            return Err("Select at least one validated recovery copy.".into());
        }
        self.worker(move |tx, cancel| {
            let mut report = crate::health::HealthReport {
                language: "en-GB".into(),
                operation: crate::health::compression::OPERATION.into(),
                rows,
                ..Default::default()
            };
            crate::health::compression::compress_recoveries(&settings, &mut report, &tx, &cancel);
            report.stopped = cancel.load(Ordering::Acquire);
            report.completed = !report.stopped;
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }

    pub fn start_health_repair(
        &mut self,
        settings: Settings,
        rows: Vec<crate::health::HealthRow>,
    ) -> Result<()> {
        self.worker(move |tx, c| {
            let report = crate::health::repair(&settings, rows, &tx, &c)?;
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }
    pub fn start_health_salvage(
        &mut self,
        settings: Settings,
        rows: Vec<crate::health::HealthRow>,
        conceal_short_gaps: bool,
    ) -> Result<()> {
        self.worker(move |tx, c| {
            let report = crate::health::salvage(&settings, rows, conceal_short_gaps, &tx, &c)?;
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }
    pub(crate) fn start_health_frame_repair(
        &mut self,
        settings: Settings,
        row: crate::health::HealthRow,
    ) -> Result<()> {
        self.worker(move |tx, cancel| {
            let report = crate::health::frames::repair(&settings, row, &tx, &cancel)?;
            let _ = tx.send(Event::HealthFinished(report));
            Ok(())
        })
    }
    pub fn start_estimate(&mut self, settings: Settings, item: MediaItem) -> Result<()> {
        self.worker(move |tx, c| {
            let source = source_path(&settings)?;
            if !sample_source_selected(&item.path, &source, source.is_file())? {
                return Err(
                    "The estimate target must belong to the selected source. Scan again.".into(),
                );
            }
            if settings
                .excluded_paths
                .iter()
                .any(|path| sample_path_equal(&item.path, Path::new(path)).unwrap_or(false))
            {
                return Err("This file is on the compression avoid list.".into());
            }
            let estimate = crate::estimate::run(settings, item, &tx, &c)?;
            let _ = tx.send(Event::EstimateReady {
                report: estimate.report,
                preview: estimate.preview,
            });
            Ok(())
        })
    }
    pub fn start_cleanup(&mut self, work: PathBuf) -> Result<()> {
        local_work(&work)?;
        self.worker(move |tx, c| {
            let _ = tx.send(Event::State(
                "Verifying inactive temporary copies before cleanup".into(),
            ));
            let report = cleanup_workspace_cancellable(&work, &c)?;
            let _ = tx.send(Event::CleanupFinished(report));
            Ok(())
        })
    }
    pub fn start_saved_batch(&mut self, settings: Settings, items: Vec<MediaItem>) -> Result<()> {
        validate_new_batch_destination(&settings)?;
        validate_processing_settings(&settings)?;
        validate_run_locations(&settings, RunKind::Library)?;
        validate_selected_paths(
            &settings,
            items.iter().map(|item| item.path.clone()).collect(),
        )?;
        self.start_saved_batch_request(SavedBatchRequest::New(settings, items))
    }
    pub(crate) fn preview_verified_returns(
        &mut self,
        settings: Settings,
        paths: Vec<PathBuf>,
    ) -> Result<()> {
        if self.is_busy() {
            return Err("Another operation is already running.".into());
        }
        if paths.is_empty() || paths.len() > crate::return_dispatch::MAX_RETURN_ITEMS {
            return Err("Select between 1 and 20,000 videos for the return preview.".into());
        }
        // Selection containment is lexical here: recorded originals may already
        // be absent following a verified return. Execution verifies content.
        let paths = validate_selected_paths(&settings, paths)?;
        *self
            .control
            .lock()
            .map_err(|_| "The operation control is unavailable.")? = None;
        self.worker(move |tx, cancelled| {
            let _ = tx.send(Event::State(
                "Reading completed-output history for return".into(),
            ));
            let result = (|| {
                local_work(Path::new(settings.work.trim()))?;
                let _work = crate::workspace_cleanup::recovery_workspace_lock(Path::new(
                    settings.work.trim(),
                ))?;
                let batch = crate::batch_resume::SavedBatch {
                    explicit_export: false,
                    id: String::new(),
                    settings: settings.clone(),
                    items: paths
                        .iter()
                        .map(|path| MediaItem {
                            path: path.clone(),
                            ..Default::default()
                        })
                        .collect(),
                    source_stamps: vec![None; paths.len()],
                    results: Vec::new(),
                    state: "Stopped".into(),
                    elapsed_millis: 0,
                    generation: 0,
                };
                let journals = resume_journals(&batch, &cancelled, JournalSelection::Return, &tx)?;
                let mut discovery = crate::return_dispatch::discover(
                    &settings,
                    paths,
                    &journals.records,
                    &cancelled,
                )?;
                for row in &mut discovery.rows {
                    if let Some(reason) = journals
                        .held
                        .get(&crate::queue_selection::key(&row.original))
                    {
                        row.pair = None;
                        row.reason = reason.clone();
                    }
                }
                Ok(discovery)
            })();
            match result {
                Ok(discovery) => {
                    let _ = tx.send(Event::ReturnPreviewReady(discovery));
                }
                Err(_) if cancelled.load(Ordering::Acquire) => {
                    let _ = tx.send(Event::ReturnFinished(crate::return_dispatch::BatchReport {
                        items: Vec::new(),
                        stopped: true,
                        evidence_root: PathBuf::new(),
                        cleanup: None,
                        recovery_warnings: Vec::new(),
                    }));
                }
                Err(error) => return Err(error),
            }
            Ok(())
        })
    }
    pub(crate) fn preview_return_recovery(&mut self, settings: Settings) -> Result<()> {
        if self.is_busy() {
            return Err("Another operation is already running.".into());
        }
        *self
            .control
            .lock()
            .map_err(|_| "The operation control is unavailable.")? = None;
        self.worker(move |tx, cancelled| {
            local_work(Path::new(settings.work.trim()))?;
            let _work =
                crate::workspace_cleanup::recovery_workspace_lock(Path::new(settings.work.trim()))?;
            let receipts = reports_folder()?.join("returned-media/transactions");
            let discovery =
                crate::return_dispatch::discover_recovery(&settings, &receipts, &cancelled)?;
            let _ = tx.send(Event::ReturnPreviewReady(discovery));
            Ok(())
        })
    }
    pub(crate) fn retry_return_cleanup(&mut self, settings: Settings) -> Result<()> {
        if self.is_busy() {
            return Err("Another operation is already running.".into());
        }
        *self
            .control
            .lock()
            .map_err(|_| "The operation control is unavailable.")? = None;
        self.worker(move |tx, cancelled| {
            local_work(Path::new(settings.work.trim()))?;
            let _work =
                crate::workspace_cleanup::recovery_workspace_lock(Path::new(settings.work.trim()))?;
            let receipts = reports_folder()?.join("returned-media/transactions");
            let report = crate::return_dispatch::retry_recorded_cleanup(
                Path::new(settings.work.trim()),
                &receipts,
                &cancelled,
            )?;
            let _ = tx.send(Event::ReturnFinished(report));
            Ok(())
        })
    }
    pub(crate) fn start_verified_returns(
        &mut self,
        discovery: crate::return_dispatch::Discovery,
        indices: Vec<usize>,
        options: crate::return_outputs::ReturnOptions,
    ) -> Result<()> {
        if self.is_busy() {
            return Err("Another operation is already running.".into());
        }
        let pairs = crate::return_dispatch::selected_pairs(&discovery, &indices, options)?;
        *self
            .control
            .lock()
            .map_err(|_| "The operation control is unavailable.")? = None;
        self.worker(move |tx, cancelled| {
            local_work(&discovery.work_path)?;
            let _work = crate::workspace_cleanup::recovery_workspace_lock(&discovery.work_path)?;
            let returns = reports_folder()?.join("returned-media");
            local_work(&returns)?;
            let receipts = returns.join("transactions");
            local_work(&receipts)?;
            let batches = returns.join("batches");
            local_work(&batches)?;
            let evidence = batches.join(stamp());
            fs::create_dir(&evidence)
                .map_err(|error| err("Create return operation record", error))?;
            let report = crate::return_dispatch::execute(
                pairs,
                evidence,
                receipts,
                &discovery.work_path,
                options,
                &tx,
                &cancelled,
            )?;
            let _ = tx.send(Event::ReturnFinished(report));
            Ok(())
        })
    }
    pub fn resume_saved_batch(
        &mut self,
        id: String,
        omit_data_settings: Option<Settings>,
    ) -> Result<()> {
        self.start_saved_batch_request(SavedBatchRequest::Resume {
            id,
            omit_data_settings,
        })
    }

    pub(crate) fn retry_saved_compression(
        &mut self,
        retry: crate::batch_resume::recovery::CompressionRetry,
    ) -> Result<()> {
        self.start_saved_batch_request(SavedBatchRequest::Retry(retry))
    }

    fn start_saved_batch_request(&mut self, request: SavedBatchRequest) -> Result<()> {
        let control = self.control.clone();
        let ticket = self.ticket.clone();
        self.worker(move |tx, cancelled| run_saved_batch(request, tx, cancelled, control, ticket))
    }

    pub fn can_pause(&self) -> bool {
        self.control.lock().is_ok_and(|guard| guard.is_some())
    }
    pub fn start_engine(&mut self, settings: Settings, kind: RunKind) -> Result<()> {
        self.start_engine_internal(settings, kind, None, None, false, None)
    }
    pub fn start_selected(&mut self, settings: Settings, paths: Vec<PathBuf>) -> Result<()> {
        self.start_engine_internal(settings, RunKind::Library, Some(paths), None, false, None)
    }
    pub fn start_sample_selected(&mut self, settings: Settings, path: PathBuf) -> Result<()> {
        self.start_engine_internal(
            settings,
            RunKind::Sample,
            Some(vec![path]),
            None,
            false,
            None,
        )
    }
    fn start_engine_internal(
        &mut self,
        settings: Settings,
        kind: RunKind,
        paths: Option<Vec<PathBuf>>,
        expected: Option<Value>,
        restore_only: bool,
        recovered_extension: Option<String>,
    ) -> Result<()> {
        // A moved single-file source can be absent after interruption. The engine
        // restores journalled originals before it requires that path to exist.
        validate_processing_settings(&settings)?;
        validate_run_locations(&settings, kind)?;
        let source_reference = Path::new(settings.source.trim());
        if !source_reference.is_absolute() {
            return Err("Enter an absolute source file or folder path.".into());
        }
        if source_reference.exists() {
            source_path(&settings)?;
        }
        if self.is_busy() {
            return Err("Another operation is already running.".into());
        }
        let selected = paths
            .map(|paths| validate_selected_paths(&settings, paths))
            .transpose()?;
        let selected_bytes = selected
            .as_ref()
            .map(|paths| {
                let value = if let Some(expected) = &expected {
                    json!({"ManifestVersion":1,"Paths":paths,"ExpectedSources":expected})
                } else {
                    json!(paths)
                };
                serde_json::to_vec(&value).map_err(|error| err("Prepare selected videos", error))
            })
            .transpose()?;
        if selected_bytes
            .as_ref()
            .is_some_and(|bytes| bytes.len() > 64 * 1024 * 1024)
        {
            return Err("The selected video list exceeds the 64 MiB safety limit.".into());
        }
        let owner_created = crate::windows_native::current_process_times()
            .map_err(|error| err("Read application lifetime", error))?
            .created;
        let history = checkpoint_history(Path::new(&settings.work))?;
        let folder = run_folder(Path::new(&settings.work), "app-runs")?;
        let summary = folder.join("summary-en-GB.json");
        let control = folder.join("control.json");
        let (script, engine_guard) = prepare_engine(&folder)?;
        let exclusions = folder.join("excluded-paths-en-GB.json");
        let excluded_bytes =
            serde_json::to_vec(&settings.excluded_paths).map_err(|e| err("Read avoid list", e))?;
        let mut exclusion_writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&exclusions)
            .map_err(|e| err("Prepare avoid list", e))?;
        exclusion_writer
            .write_all(&excluded_bytes)
            .and_then(|_| exclusion_writer.sync_all())
            .map_err(|e| err("Save avoid list", e))?;
        drop(exclusion_writer);
        // Pin both runtime inputs until the engine exits. The UI cannot change
        // settings while a worker runs, and the engine validates this list too.
        let mut exclusion_guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&exclusions)
            .map_err(|e| err("Protect avoid list", e))?;
        let mut excluded_readback = Vec::new();
        exclusion_guard
            .read_to_end(&mut excluded_readback)
            .map_err(|e| err("Verify avoid list", e))?;
        if excluded_readback != excluded_bytes {
            return Err("The prepared avoid list changed before it could be protected.".into());
        }
        let selected_input = if let Some(bytes) = selected_bytes {
            let path = folder.join("selected-paths-en-GB.json");
            let mut writer = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|error| err("Prepare selected list", error))?;
            writer
                .write_all(&bytes)
                .and_then(|_| writer.sync_all())
                .map_err(|error| err("Save selected list", error))?;
            drop(writer);
            let mut guard = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&path)
                .map_err(|error| err("Protect selected list", error))?;
            let mut readback = Vec::new();
            guard
                .read_to_end(&mut readback)
                .map_err(|error| err("Verify selected list", error))?;
            if readback != bytes {
                return Err("The selected video list changed before it could be protected.".into());
            }
            Some((path, guard))
        } else {
            None
        };
        write_control(&control, false, false)?;
        *self.control.lock().unwrap() = Some(control.clone());
        if kind == RunKind::Library {
            *self.ticket.lock().unwrap() = None;
        }
        let shared_control = self.control.clone();
        let ticket = self.ticket.clone();
        self.worker(move|tx,cancelled|{
            let _engine_guard=engine_guard;
            let _exclusion_guard=exclusion_guard;
            let (selected_path,_selection_guard)=match selected_input {Some((path,guard))=>(Some(path),Some(guard)),None=>(None,None)};
            let progress=folder.join("progress-en-GB.jsonl");let mut offset=0;let mut partial=Vec::new();let mut archived=false;
            let mut cmd=command(executable("pwsh"));cmd.args(["-NoLogo","-NoProfile","-NonInteractive","-ExecutionPolicy","Bypass","-File"]).arg(script)
                .arg("-SourcePath").arg(&settings.source).arg("-WorkPath").arg(&settings.work).arg("-SummaryPath").arg(&summary).arg("-ControlPath").arg(&control)
                .arg("-RunDirectory").arg(&folder).arg("-CheckpointHistoryPath").arg(&history)
                .arg("-CRF").arg(settings.crf.to_string()).arg("-Preset").arg(&settings.preset).arg("-ReserveGB").arg(settings.reserve_gib.to_string())
                .args(processing_engine_arguments(&settings))
                .arg("-MaxBatchGB").arg(settings.max_batch_gib.to_string()).arg("-MinSavingPercent").arg(settings.min_saving_percent.to_string())
                .arg("-Container").arg(&settings.container)
                .arg("-MaxHeight").arg(settings.max_height.to_string())
                .arg("-MaxFrameRate").arg(&settings.max_frame_rate)
                .arg("-OwnerProcessId").arg(std::process::id().to_string()).arg("-OwnerStartFileTime").arg(owner_created.to_string())
                .arg("-ExcludePathFile").arg(&exclusions)
                .arg("-FfmpegPath").arg(executable("ffmpeg")).arg("-FfprobePath").arg(executable("ffprobe"));
            if let Some(path)=selected_path {cmd.arg("-SelectedPathFile").arg(path);}
            if let Some(extension)=recovered_extension {cmd.arg("-RecoveredOriginalExtension").arg(extension);}
            if restore_only {cmd.arg("-RestoreOnly");}
            if !settings.output.trim().is_empty(){cmd.arg("-OutputPath").arg(&settings.output);}
            if settings.include_efficient_codecs {cmd.arg("-IncludeEfficientCodecs");}
            match kind {#[cfg(test)] RunKind::Preview=>{cmd.arg("-DryRun");},RunKind::Sample=>{cmd.args(["-Limit","1"]);},RunKind::Library=>{if settings.replace_originals{cmd.arg("-ReplaceOriginal");if settings.move_originals{cmd.arg("-MoveOriginals");}}}}
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
            let result=(||->Result<()>{
                let child=crate::cpu_budget::spawn_recovery_runner(&mut cmd)?;
                let mut guard=EngineChild{child,control:control.clone(),control_gate:shared_control.clone(),cancelled:cancelled.clone(),finished:false};
                let stdout=guard.child.stdout.take().unwrap();let stderr=guard.child.stderr.take().unwrap();
                let t1=stream_lines(stdout,tx.clone());let t2=stream_lines(stderr,tx.clone());
                let status=loop {read_progress(&progress,&mut offset,&mut partial,&tx,kind);if let Some(s)=guard.child.try_wait().map_err(|e|err("Wait for compression engine",e))?{guard.finished=true;break s;}thread::sleep(Duration::from_millis(120));};
                let _=t1.join();let _=t2.join();read_progress(&progress,&mut offset,&mut partial,&tx,kind);
                let mut report:Value=fs::read_to_string(&summary).ok().and_then(|s|serde_json::from_str(&s).ok()).unwrap_or_else(||json!({"Language":"en-GB","Status":"Failed","Error":"No run summary; inspect log"}));
                if kind==RunKind::Sample && status.success() {*ticket.lock().unwrap()=SampleTicket::from_summary(&settings,&report);}
                match save_run_kind(&summary,&mut report,kind).and_then(|_|archive_run(&folder,Path::new(&settings.work),&report)) {
                    Ok(path)=>{archived=true;let _=tx.send(Event::Log(format!("Run report: {}",path.display())));},
                    Err(error)=>{let _=tx.send(Event::Log(format!("Runtime files retained because the final report could not be archived: {error}")));},
                }
                if settings.open_when_done && kind==RunKind::Library && status.success(){let target=if settings.replace_originals{let path=PathBuf::from(&settings.source);if path.is_dir(){path}else{path.parent().unwrap_or(&path).to_path_buf()}}else{output_root(&settings)?};let _=open_path(&target);}
                let _=tx.send(Event::EngineFinished{kind,exit_code:status.code().unwrap_or(1),summary:report});Ok(())
            })();*shared_control.lock().unwrap()=None;
            drop(_engine_guard);drop(_exclusion_guard);
            drop(_selection_guard);
            if archived {
                match crate::workspace_cleanup::archive_finished(Path::new(&settings.work),&history,&AtomicBool::new(false)) {
                    Ok(cleaned)=>{
                        let _=tx.send(Event::Log(format!("Cleared {} finished working records after saving local job history. {} entries require retention.",cleaned.removed_files,cleaned.retained.len())));
                        for reason in &cleaned.retained {
                            let detail=reason.split_whitespace().collect::<Vec<_>>().join(" ");
                            let _=tx.send(Event::Log(format!("WARNING: Finished working record retained: {detail}")));
                        }
                    },
                    Err(error)=>{let _=tx.send(Event::Log(format!("Finished working records retained: {error}")));},
                }
                match crate::workspace_cleanup::clean_run(&folder,Path::new(&settings.work)) {
                    Ok(cleaned)=>{let _=tx.send(Event::Log(format!("Released {} temporary runtime files ({} bytes). Finished records are kept with local job history.",cleaned.removed_files,cleaned.freed_bytes)));},
                    Err(error)=>{let _=tx.send(Event::Log(format!("Temporary runtime files retained: {error}")));},
                }
            }
            result
        })
    }
    pub fn stop_after_current_video(&self) -> Result<()> {
        let guard = self
            .control
            .lock()
            .map_err(|_| "The active control state is unavailable.")?;
        let path = guard
            .as_ref()
            .ok_or("The compression engine has not started yet.")?;
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("An immediate safe stop is already in progress.".into());
        }
        let mut value: Value =
            serde_json::from_slice(&fs::read(path).map_err(|error| error.to_string())?)
                .map_err(|error| error.to_string())?;
        value["Pause"] = json!(false);
        value["Stop"] = json!(false);
        value["StopAfterCurrentVideo"] = json!(true);
        publish_control(path, &value)?;
        let _ = self.tx.send(Event::State(
            "Stopping after active videos finish verification and return".into(),
        ));
        Ok(())
    }
    pub fn pause(&self) -> Result<()> {
        let guard = self.control.lock().unwrap();
        let path = guard
            .as_ref()
            .ok_or("Pause is available while the compression engine is running.")?;
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Stopping is already in progress; wait for safe completion.".into());
        }
        write_control(path, true, false)?;
        let _ = self
            .tx
            .send(Event::State("Pausing after the current step".into()));
        Ok(())
    }
    pub fn sync_cpu_budget(&self) -> Result<()> {
        let guard = self
            .control
            .lock()
            .map_err(|_| "The active control state is unavailable.".to_string())?;
        let Some(path) = guard.as_ref() else {
            return Ok(());
        };
        let mut value: Value = serde_json::from_slice(
            &fs::read(path).map_err(|e| err("Read current control state", e))?,
        )
        .map_err(|e| err("Read current control document", e))?;
        if !value["Pause"].is_boolean() || !value["Stop"].is_boolean() {
            return Err("The active control document has invalid pause or stop state; it was retained unchanged.".into());
        }
        let object = value
            .as_object_mut()
            .ok_or("The active control document is invalid.")?;
        object.insert(
            "CpuBudgetRevision".into(),
            json!(crate::cpu_budget::revision()),
        );
        object.insert("CpuLimitPercent".into(), json!(crate::cpu_budget::limit()));
        object.insert(
            "CpuBackgroundProcessing".into(),
            json!(crate::cpu_budget::background_enabled()),
        );
        object.insert(
            "CpuBackgroundCodecThreads".into(),
            json!(crate::cpu_budget::background_encoder_threads()),
        );
        publish_control(path, &value)
    }
    pub fn resume(&self) -> Result<()> {
        let guard = self.control.lock().unwrap();
        let path = guard.as_ref().ok_or("No paused compression run.")?;
        if self.cancelled.load(Ordering::SeqCst) {
            return Err("Stopping is already in progress; wait for safe completion.".into());
        }
        write_control(path, false, false)?;
        let _ = self.tx.send(Event::State("Resuming".into()));
        Ok(())
    }
    pub fn stop(&self) -> Result<()> {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(path) = self.control.lock().unwrap().as_ref() {
            write_control(path, false, true)?;
            let _ = self.tx.send(Event::State(
                "Stopping and restoring moved originals".into(),
            ));
        } else {
            let _ = self
                .tx
                .send(Event::State("Stopping the current operation safely".into()));
        }
        Ok(())
    }
    pub fn request_frames(
        &mut self,
        original: PathBuf,
        sample: PathBuf,
        seconds: f64,
        work: PathBuf,
    ) -> Result<()> {
        if !self
            .ticket
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|ticket| ticket.matches(&original, &sample))
        {
            return Err("Create a current sample before comparing frames.".into());
        }
        let folder = run_folder(&work, "app-previews")?;
        self.worker(move |tx, c| {
            let duration = value_number(&probe(&original, &c)?["format"]["duration"]);
            let seconds = seconds.max(0.0).min((duration - 0.1).max(0.0));
            let a = folder.join("original.png");
            let b = folder.join("compressed.png");
            for (input, output) in [(&original, &a), (&sample, &b)] {
                let mut cmd = command(executable("ffmpeg"));
                cmd.args(["-hide_banner", "-loglevel", "error", "-ss"])
                    .arg(seconds.to_string())
                    .arg("-i")
                    .arg(input)
                    .args(["-frames:v", "1", "-vf", "scale=640:-2", "-y"])
                    .arg(output);
                capture_with_budget(cmd, &c, false)?;
            }
            let _ = tx.send(Event::FramesReady {
                original: a,
                sample: b,
            });
            Ok(())
        })
    }
    pub fn analyse(&mut self, original: PathBuf, sample: PathBuf, work: PathBuf) -> Result<()> {
        let ticket = self
            .ticket
            .lock()
            .unwrap()
            .clone()
            .filter(|ticket| ticket.matches(&original, &sample))
            .ok_or("Create or load a current sample before measuring quality.")?;
        local_work(&work)?;
        self.worker(move|tx,c|{let _=tx.send(Event::State("Measuring sample quality (SSIM, then VMAF)".into()));
            let started=Instant::now();let _=tx.send(Event::AnalysisProgress(json!({"Event":"AnalysisProgress","Operation":"Measuring quality",
                "Phase":"Probing","PhaseIndex":0,"PhaseCount":2,"FilePercent":null,"BatchPercent":null,
                "FileSeconds":0.0,"TotalSeconds":null,"ElapsedSeconds":0.0,"EtaSeconds":null,
                "Status":"Running","Message":"Reading sample and original video details"})));
            // Revalidate the exact checkpoint, not any other sample in the
            // source tree. Keep its file and ancestor-directory guards alive
            // through both measurements, so writers cannot replace either
            // input after hashing or between the SSIM and VMAF passes.
            let verified=restore_existing_sample(&ticket.settings,&tx,&c,Some(&original),Some(&sample))?
                .ok_or("The completed sample checkpoint is missing or no longer matches these settings. Create or load a fresh sample.")?;
            let sample_probe=&verified.output_probe;let original_probe=&verified.original_probe;
            for metadata in [sample_probe,original_probe] {
                let streams=metadata["streams"].as_array().ok_or("The comparison input has no stream information")?;
                let videos=streams.iter().filter(|stream|stream["codec_type"]=="video").collect::<Vec<_>>();
                if videos.len()!=1||videos[0]["disposition"]["attached_pic"]==1 {return Err("Quality measurement requires one complete video stream in each verified input.".into());}
            }
            let dimensions=|metadata:&Value|->Option<(u64,u64)> {metadata["streams"].as_array()?.iter().find(|stream|stream["codec_type"]=="video"&&stream["disposition"]["attached_pic"]!=1).and_then(|stream|Some((stream["width"].as_u64()?,stream["height"].as_u64()?)))};
            let(width,height)=dimensions(sample_probe).filter(|(width,height)|*width>0&&*height>0).ok_or("The sample has no usable video dimensions")?;
            let source_video=original_probe["streams"].as_array().and_then(|streams|streams.iter().find(|stream|stream["codec_type"]=="video")).ok_or("The original has no video stream.")?;
            let advanced=&ticket.settings.advanced_encoding;
            let cropped=advanced.crop_left+advanced.crop_right+advanced.crop_top+advanced.crop_bottom>0;
            let reference_size=dimensions(original_probe).map(|(w,h)|(w.saturating_sub(advanced.crop_left as u64+advanced.crop_right as u64),h.saturating_sub(advanced.crop_top as u64+advanced.crop_bottom as u64)));
            let resized=reference_size!=Some((width,height));
            let mut progressive=source_video.clone();if advanced.deinterlace{progressive["field_order"]=json!("progressive");}
            let frame_filter=crate::model::frame_rate_filter(&progressive,&ticket.settings.max_frame_rate)?;
            // Align geometry/cadence only. Keep reference noise so the metrics
            // still include detail changed by the selected denoise operation.
            let mut reference_advanced=advanced.clone();reference_advanced.denoise="none".into();
            let mut reference_filters=advanced_video_filters(&reference_advanced,source_video,0,"original")?;
            if resized {reference_filters.push(format!("scale={width}:{height}:flags=lanczos"));}
            if let Some(filter)=&frame_filter {reference_filters.push(filter.clone());}
            let reference=if reference_filters.is_empty() {String::new()}else{reference_filters.join(",")+","};
            let total=analysis_duration(sample_probe);
            let original_duration=analysis_duration(original_probe);
            if total<=0.0||original_duration<=0.0||(total-original_duration).abs()>(original_duration*0.01).clamp(0.5,2.0) {
                return Err("The original and sample do not contain matching complete video durations. Create a fresh sample.".into());
            }
            let mut report=json!({"Language":"en-GB","Original":original,"Compressed":sample,"ReferenceResized":resized,"ReferenceCropped":cropped,"ReferenceDeinterlaced":advanced.deinterlace,"ReferenceDenoised":false,"ReferenceFrameRateReduced":frame_filter.is_some(),"ComparisonWidth":width,"ComparisonHeight":height,
                "Note":"The reference matches selected crop, deinterlacing, dimensions and frame-rate cap for aligned SSIM/VMAF frames. Scores do not measure removed picture areas, lost motion smoothness or all detail lost during resizing/deinterlacing. Reference denoising is disabled, so changes caused by denoising remain part of the measured difference. Review full-size playback as well."});
            for (index,(name,filter,marker)) in [("SSIM","ssim","All:"),("VMAF","libvmaf=n_threads=4","VMAF score: ")].into_iter().enumerate() {
                let pass=AnalysisPass{tx:&tx,name,index,total,started,eta:Default::default()};let pass_started=Instant::now();
                let mut cmd=command(executable("ffmpeg"));cmd.args(["-hide_banner","-nostdin","-nostats","-xerror","-stats_period","0.1","-progress","pipe:1","-protocol_whitelist","file,pipe","-i"]).arg(&sample)
                    .args(["-protocol_whitelist","file,pipe","-i"]).arg(&original)
                    .arg("-lavfi").arg(format!("[0:v:0]setpts=PTS-STARTPTS,setsar=1[d];[1:v:0]{reference}setpts=PTS-STARTPTS,setsar=1[r];[d][r]{filter}"))
                    .args(["-an","-sn","-dn","-f","null","NUL"]);
                let (seconds,status,message)=match capture_analysis(cmd,&c,&pass) {
                    Ok(result)=>{
                        let diagnostic_failure=analysis_diagnostic_failure(&result.diagnostics);
                        let complete=analysis_complete_coverage(result.seconds,total);
                        let score=if result.code==0&&diagnostic_failure.is_none()&&complete {analysis_score(&result.diagnostics,marker)}else{None};
                        report[name]=score.map_or(Value::Null,|score|json!(score));
                        if score.is_some() {(result.seconds,"Complete",format!("{name} measurement complete"))}else{
                            let unavailable=result.diagnostics.contains("No such filter")||result.diagnostics.contains("Filter not found");
                            let status=if unavailable {"Unavailable"}else{"Failed"};
                            report[format!("{name}Error")]=json!(if result.code!=0 {format!("Quality measurement failed (exit {}): {}",result.code,result.diagnostics)}
                                else if let Some(message)=diagnostic_failure {format!("Quality measurement reported a decoding error: {message}")}
                                else if !complete {format!("Quality measurement covered only {:.3} of {total:.3} seconds; no full-video score is available.",result.seconds)}
                                else {format!("No {name} score was reported. {}",result.diagnostics)});
                            (result.seconds,status,if unavailable {format!("{name} is unavailable in this FFmpeg build; skipped")}else{format!("{name} could not be measured; see its diagnostic details")})
                        }
                    },
                    Err(error)=>{
                        if c.load(Ordering::SeqCst){return Err(error);}
                        report[name]=Value::Null;report[format!("{name}Error")]=json!(error);
                        (0.0,"Failed",format!("{name} could not be measured; see its diagnostic details"))
                    }
                };
                report[format!("{name}Status")]=json!(status);
                emit_analysis_progress(&pass,seconds,pass_started.elapsed().as_secs_f64(),status,&message,true);
            }
            report["ElapsedSeconds"]=json!(started.elapsed().as_secs_f64());
            let _=tx.send(Event::AnalysisReady(report));Ok(())})
    }
}
fn stream_lines<R: Read + Send + 'static>(stream: R, tx: Sender<Event>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(stream)
            .lines()
            .map_while(std::result::Result::ok)
        {
            let _ = tx.send(Event::Log(line));
        }
    })
}
fn read_progress(
    path: &Path,
    offset: &mut u64,
    partial: &mut Vec<u8>,
    tx: &Sender<Event>,
    kind: RunKind,
) {
    let Ok(mut file) = fs::File::open(path) else {
        return;
    };
    if file
        .metadata()
        .is_ok_and(|metadata| metadata.len() < *offset)
    {
        *offset = 0;
        partial.clear();
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return;
    }
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let count = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        *offset += count as u64;
        for part in buffer[..count].split_inclusive(|byte| *byte == b'\n') {
            partial.extend_from_slice(part);
            if part.last() == Some(&b'\n') {
                if let Ok(value) = serde_json::from_slice::<Value>(partial) {
                    dispatch_engine_progress(value, tx, kind);
                }
                partial.clear();
            }
        }
    }
}
fn dispatch_engine_progress(value: Value, tx: &Sender<Event>, kind: RunKind) {
    if value["Event"] == "VideoResult" {
        if kind == RunKind::Library {
            let _ = tx.send(Event::VideoResult(value["Result"].clone()));
        }
        return;
    }
    match value["Event"].as_str() {
        Some("Paused") => {
            let _ = tx.send(Event::State("Paused safely at a completed step".into()));
        }
        Some("Resumed") => {
            let _ = tx.send(Event::State("Running".into()));
        }
        _ => {}
    }
    let _ = tx.send(Event::Progress(value));
}
pub fn open_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(format!("Path does not exist: {}", path.display()));
    }
    let operation = wide(std::ffi::OsStr::new("open"));
    let file = wide(path.as_os_str());
    let code = unsafe {
        ShellExecuteW(
            0,
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    if code <= 32 {
        Err(format!(
            "Windows could not open {} (code {code}).",
            path.display()
        ))
    } else {
        Ok(())
    }
}

pub fn open_licences() -> Result<()> {
    let folder = run_folder(&std::env::temp_dir().join(crate::APP_NAME), "notices")?;
    let path = folder.join("Third-party licences.html");
    fs::write(&path, LICENCE_HTML).map_err(|e| err("Prepare bundled licence notices", e))?;
    if fs::read(&path).map_err(|e| err("Verify licence notices", e))? != LICENCE_HTML {
        return Err("Licence notices failed verification.".into());
    }
    open_path(&path)
}

fn selected_queue_self_test() -> Result<()> {
    let root = std::env::var_os("VIDEO_COMPRESSION_TEST_ROOT")
        .map(PathBuf::from)
        .ok_or("Set an isolated selected-queue test folder.")?;
    local_work(&root)?;
    if fs::read_dir(&root)
        .map_err(|error| err("Read selected-queue test folder", error))?
        .next()
        .is_some()
    {
        return Err("Selected-queue verification requires a fresh empty test folder.".into());
    }
    let source = root.join("source");
    let nested = source.join("日本語");
    fs::create_dir_all(&nested).map_err(|error| error.to_string())?;
    let first = source.join("generated-a.mp4");
    let second = nested.join("generated-b.mp4");
    let unselected = source.join("generated-c.mp4");
    let late = source.join("generated-late.mp4");
    let cancelled = AtomicBool::new(false);
    let mut generator = command(executable("ffmpeg"));
    generator
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-n",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=256x144:rate=12",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-crf",
            "0",
        ])
        .arg(&first);
    capture(generator, &cancelled)?;
    for path in [&second, &unselected] {
        fs::copy(&first, path).map_err(|error| err("Prepare generated queue video", error))?;
    }
    let settings = Settings {
        output_scope: "legacy".into(),
        source: source.to_string_lossy().into_owned(),
        work: root.join("staging").to_string_lossy().into_owned(),
        output: root.join("selected-output").to_string_lossy().into_owned(),
        container: "mkv".into(),
        crf: 28,
        preset: "ultrafast".into(),
        reserve_gib: 0.0,
        min_saving_percent: 0.0,
        replace_originals: false,
        move_originals: false,
        ..Default::default()
    };
    let mut controller = Controller::new();
    controller.start_scan(settings.clone())?;
    let scan = wait_test(&mut controller)?;
    if !scan
        .iter()
        .any(|event| matches!(event,Event::ScanFinished(items) if items.len()==3))
    {
        return Err("The generated initial queue snapshot did not contain three videos.".into());
    }
    let selection = vec![first.clone(), second.clone()];
    // This new arrival was never in the displayed snapshot and must not enter
    // a selected run even though the authoritative engine rediscovers sources.
    fs::copy(&first, &late).map_err(|error| err("Prepare generated late arrival", error))?;
    let originals = [
        first.clone(),
        second.clone(),
        unselected.clone(),
        late.clone(),
    ]
    .into_iter()
    .map(|path| {
        let hash = sample_hash(
            &mut fs::File::open(&path).map_err(|error| error.to_string())?,
            &cancelled,
        )?;
        Ok((path, hash))
    })
    .collect::<Result<Vec<_>>>()?;
    let report_from = |events: Vec<Event>| -> Result<Value> {
        events
            .into_iter()
            .find_map(|event| match event {
                Event::EngineFinished {
                    kind: RunKind::Library,
                    exit_code: 0,
                    summary,
                } => Some(summary),
                _ => None,
            })
            .ok_or("The selected generated run did not complete successfully.".into())
    };
    controller.start_selected(settings.clone(), selection.clone())?;
    let selected = report_from(wait_test(&mut controller)?)?;
    if selected["SelectedPathWhitelistApplied"] != true
        || selected["SelectedFilesRequested"] != 2
        || selected["Counts"]["Encoded"] != 2
        || selected["Counts"]["Published"] != 2
        || selected["Counts"]["Examined"] != 2
        || selected["Counts"]["Failed"] != 0
    {
        return Err(format!(
            "The selected queue did not process exactly its two requested rows: {selected}"
        ));
    }
    let validate_results = |report: &Value| -> Result<()> {
        let rows = report["Results"]
            .as_array()
            .ok_or("The selected run has no result list.")?;
        if rows.len() != 2
            || rows.iter().any(|row| {
                !row["SourcePath"].as_str().is_some_and(|path| {
                    selection.iter().any(|selected| {
                        sample_path_equal(Path::new(path), selected).unwrap_or(false)
                    })
                })
            })
        {
            return Err("A selected run admitted an unselected or newly discovered source.".into());
        }
        Ok(())
    };
    validate_results(&selected)?;
    let avoided_settings = Settings {
        work: root.join("avoided-staging").to_string_lossy().into_owned(),
        output: root.join("avoided-output").to_string_lossy().into_owned(),
        processing_mode: "concurrent".into(),
        max_concurrent_files: 2,
        excluded_paths: vec![second.to_string_lossy().into_owned()],
        ..settings.clone()
    };
    controller.start_selected(avoided_settings.clone(), selection.clone())?;
    let avoided = report_from(wait_test(&mut controller)?)?;
    validate_results(&avoided)?;
    if avoided["Counts"]["Encoded"] != 1
        || avoided["Counts"]["Published"] != 1
        || avoided["Counts"]["Skipped"] != 1
        || avoided["Counts"]["Failed"] != 0
    {
        return Err(format!(
            "The exact-path avoid list was not honoured by the concurrent selected run: {avoided}"
        ));
    }
    // Selecting the nested second source must override traversal order. A
    // normal one-file sample without the whitelist would choose another row.
    let sample_settings = Settings {
        work: root
            .join("selected-sample-staging")
            .to_string_lossy()
            .into_owned(),
        output: root
            .join("selected-sample-output")
            .to_string_lossy()
            .into_owned(),
        ..settings.clone()
    };
    controller.start_sample_selected(sample_settings.clone(), second.clone())?;
    let sample_events = wait_test(&mut controller)?;
    let sample_runs = sample_events
        .iter()
        .filter_map(|event| {
            if let Event::EngineFinished {
                kind,
                exit_code,
                summary,
            } = event
            {
                Some((kind, exit_code, summary))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    if sample_runs.len() != 1 || *sample_runs[0].0 != RunKind::Sample || *sample_runs[0].1 != 0 {
        return Err(
            "The selected sample did not finish exactly one successful Sample operation.".into(),
        );
    }
    let sample = sample_runs[0].2;
    if sample["RunKind"] != "Sample"
        || sample["SampleLimit"] != 1
        || sample["SelectedPathWhitelistApplied"] != true
        || sample["SelectedFilesRequested"] != 1
        || sample["Counts"]["Examined"] != 1
        || sample["Counts"]["Encoded"] != 1
        || sample["Counts"]["Published"] != 1
        || sample["Counts"]["Failed"] != 0
        || sample["Counts"]["Skipped"] != 0
    {
        return Err("The selected sample did not request and examine exactly one source.".into());
    }
    let sample_rows = sample["Results"]
        .as_array()
        .ok_or("The selected sample has no result list.")?;
    if sample_rows.len() != 1
        || !sample_rows[0]["SourcePath"]
            .as_str()
            .is_some_and(|path| sample_path_equal(Path::new(path), &second).unwrap_or(false))
    {
        return Err(
            "The selected sample admitted a source other than the requested nested row.".into(),
        );
    }
    let sample_output = sample_rows[0]["OutputPath"]
        .as_str()
        .map(PathBuf::from)
        .ok_or("The selected sample has no output path.")?;
    let expected_sample = Path::new(&sample_settings.output)
        .join(
            second
                .strip_prefix(&source)
                .map_err(|error| error.to_string())?,
        )
        .with_extension("mkv");
    if !sample_path_equal(&sample_output, &expected_sample)?
        || probe(&sample_output, &cancelled)?["streams"][0]["codec_name"] != "hevc"
    {
        return Err(
            "The selected sample did not retain the nested path and chosen HEVC container.".into(),
        );
    }
    let mut decode = command(executable("ffmpeg"));
    decode
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-err_detect",
            "explode",
            "-i",
        ])
        .arg(&sample_output)
        .args([
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-sn",
            "-dn",
            "-abort_on",
            "empty_output+empty_output_stream",
            "-f",
            "null",
            "NUL",
        ]);
    capture(decode, &cancelled)?;
    for path in [&first, &unselected, &late] {
        if Path::new(&sample_settings.output)
            .join(
                path.strip_prefix(&source)
                    .map_err(|error| error.to_string())?,
            )
            .with_extension("mkv")
            .exists()
        {
            return Err("The selected sample produced an output for an unrequested source.".into());
        }
    }
    for (path, hash) in &originals {
        if sample_hash(
            &mut fs::File::open(path).map_err(|error| error.to_string())?,
            &cancelled,
        )? != *hash
        {
            return Err("Selected processing changed a generated original.".into());
        }
    }
    for path in [&first, &second] {
        let output = Path::new(&settings.output)
            .join(
                path.strip_prefix(&source)
                    .map_err(|error| error.to_string())?,
            )
            .with_extension("mkv");
        if probe(&output, &cancelled)?["streams"][0]["codec_name"] != "hevc" {
            return Err("A selected result is not verified HEVC.".into());
        }
        let mut decode = command(executable("ffmpeg"));
        decode
            .args(["-hide_banner", "-nostdin", "-v", "error", "-xerror", "-i"])
            .arg(&output)
            .args(["-map", "0:v?", "-map", "0:a?", "-f", "null", "NUL"]);
        capture(decode, &cancelled)?;
    }
    for output in [&settings.output, &avoided_settings.output] {
        for path in [&unselected, &late] {
            if Path::new(output)
                .join(
                    path.strip_prefix(&source)
                        .map_err(|error| error.to_string())?,
                )
                .with_extension("mkv")
                .exists()
            {
                return Err("An unselected or late source produced an output.".into());
            }
        }
    }
    if Path::new(&avoided_settings.output)
        .join(
            second
                .strip_prefix(&source)
                .map_err(|error| error.to_string())?,
        )
        .with_extension("mkv")
        .exists()
    {
        return Err("The avoided selected source produced an output.".into());
    }
    let report = json!({"Language":"en-GB","Status":"Passed","SelectedRowsRegressionPassed":true,"SelectedSampleRegressionPassed":true,"OriginalsPreserved":true,
        "Checks":["Initial three-video scan snapshot","Exact two-row whitelist processes two selected sources","New arrival after scan is not processed","Unselected source produces no output","Unicode nested path retained","Selected results contain no other sources","Sequential selected pipeline completes","Concurrent selected pipeline honours the avoid list","Avoided selected source produces no output","Selected sample finishes as Sample with a one-video limit","Selected sample whitelist requests and examines exactly one source","Selected sample result targets the nested second source only","Selected sample HEVC output passes strict complete decoding","Selected sample produces no output for other queue sources","Every generated original retains its SHA-256","Selected HEVC outputs pass complete decoding"]});
    fs::write(
        root.join("self-test-en-GB.json"),
        serde_json::to_vec_pretty(&report).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn self_test() -> Result<()> {
    if std::env::var("VIDEO_COMPRESSION_TEST_SELECTED_ROWS").as_deref() == Ok("1") {
        return selected_queue_self_test();
    }
    let container =
        std::env::var("VIDEO_COMPRESSION_TEST_CONTAINER").unwrap_or_else(|_| "original".into());
    if !["original", "mp4", "mkv"].contains(&container.as_str()) {
        return Err("Unsupported self-test container.".into());
    }
    let frame_cap =
        std::env::var("VIDEO_COMPRESSION_TEST_FRAME_RATE").unwrap_or_else(|_| "original".into());
    let encoder = std::env::var("VIDEO_COMPRESSION_TEST_ENCODER").unwrap_or_else(|_| "cpu".into());
    if !matches!(encoder.as_str(), "cpu" | "nvidia") {
        return Err("Choose a supported generated-test encoder.".into());
    }
    if !crate::model::valid_frame_rate(&frame_cap) {
        return Err("Unsupported self-test frame-rate cap.".into());
    }
    let fixture_rate = if frame_cap == "original" { "12" } else { "50" };
    let root = std::env::var_os("VIDEO_COMPRESSION_TEST_ROOT")
        .map(PathBuf::from)
        .ok_or("Set VIDEO_COMPRESSION_TEST_ROOT to a disposable local test folder.")?;
    local_work(&root)?;
    let source = root.join("source");
    let work = root.join("staging");
    fs::create_dir_all(source.join("nested")).map_err(|e| err("Create test fixture", e))?;
    let c = AtomicBool::new(false);
    for path in [
        source.join("first.mp4"),
        source.join("nested/日本語 - clip.mp4"),
    ] {
        if path.exists() {
            return Err("Self-test requires a fresh test folder.".into());
        }
        let mut cmd = command(executable("ffmpeg"));
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=256x144:rate={fixture_rate}"),
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-crf",
            "0",
            "-y",
        ])
        .arg(&path);
        capture(cmd, &c)?;
    }
    fs::write(
        source.join("untouched.txt"),
        "Language: en-GB\nKeep this file.\n",
    )
    .map_err(|e| err("Write ignored test file", e))?;
    let settings = Settings {
        output_scope: "legacy".into(),
        source: source.display().to_string(),
        work: work.display().to_string(),
        container: container.clone(),
        encoder: encoder.clone(),
        max_frame_rate: frame_cap.clone(),
        reserve_gib: 0.0,
        min_saving_percent: 0.0,
        preset: "veryfast".into(),
        ..Default::default()
    };
    let selected_extension = if container == "original" {
        "mp4"
    } else {
        &container
    };
    let mut original_hashes = Vec::new();
    for path in [
        source.join("first.mp4"),
        source.join("nested/日本語 - clip.mp4"),
    ] {
        original_hashes.push((
            path.clone(),
            sample_hash(
                &mut fs::File::open(path).map_err(|error| error.to_string())?,
                &c,
            )?,
        ));
    }
    // A fresh controller must be able to process a whole keep-originals batch
    // before any sample exists. This is entirely disposable generated media.
    let keep_output = root.join("without-sample-output");
    let mut controller = Controller::new();
    let keep_settings = Settings {
        output: keep_output.to_string_lossy().into_owned(),
        replace_originals: false,
        move_originals: false,
        ..settings.clone()
    };
    controller.start_engine(keep_settings, RunKind::Library)?;
    let keep_events = wait_test(&mut controller)?;
    if !keep_events.iter().any(|event| {
        matches!(
            event,
            Event::EngineFinished {
                kind: RunKind::Library,
                exit_code: 0,
                ..
            }
        )
    }) {
        return Err(format!("Batch without a sample failed: {keep_events:?}"));
    }
    if controller.ticket.lock().unwrap().is_some() {
        return Err("A batch incorrectly created a sample-quality ticket.".into());
    }
    let mut verified_encoder_tags = Vec::new();
    for (path, expected) in &original_hashes {
        if sample_hash(
            &mut fs::File::open(path).map_err(|error| error.to_string())?,
            &c,
        )? != *expected
        {
            return Err("Keep-originals batch changed an original.".into());
        }
        let output = keep_output
            .join(
                path.strip_prefix(&source)
                    .map_err(|error| error.to_string())?,
            )
            .with_extension(selected_extension);
        let output_probe = probe(&output, &c)?;
        if output_probe["streams"][0]["codec_name"] != "hevc" {
            return Err(
                "Keep-originals batch did not preserve the relative path and chosen container."
                    .into(),
            );
        }
        let tag = output_probe["streams"][0]["tags"]
            .as_object()
            .and_then(|tags| {
                tags.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("encoder"))
            })
            .and_then(|(_, value)| value.as_str())
            .unwrap_or("")
            .to_owned();
        if encoder == "nvidia" && !tag.to_ascii_lowercase().contains("hevc_nvenc") {
            return Err(
                "The generated GPU output does not identify the selected NVIDIA encoder.".into(),
            );
        }
        verified_encoder_tags.push(tag);
        crate::model::validate_frame_rate_output(
            &probe(path, &c)?["streams"][0],
            &output_probe["streams"][0],
            &frame_cap,
        )?;
    }
    if keep_output.join("untouched.txt").exists() {
        return Err("The batch processed a non-video file.".into());
    }
    controller.start_scan(settings.clone())?;
    let scan_events = wait_test(&mut controller)?;
    if !scan_events
        .iter()
        .any(|e| matches!(e,Event::ScanFinished(items) if items.len()==2))
    {
        return Err("Recursive video scan failed.".into());
    }
    let scan_rows = scan_events
        .iter()
        .filter_map(|event| {
            if let Event::Progress(value) = event {
                Some(value)
            } else {
                None
            }
        })
        .filter(|value| value["Event"] == "ScanProgress")
        .collect::<Vec<_>>();
    if scan_rows
        .first()
        .and_then(|value| value["Directory"].as_str())
        .map(Path::new)
        != Some(source.as_path())
        || !original_hashes.iter().all(|(path, _)| {
            scan_rows.iter().any(|value| {
                value["File"].as_str().map(Path::new) == Some(path.as_path())
                    && value["Directory"].as_str().map(Path::new) == path.parent()
            })
        })
        || !scan_rows
            .last()
            .is_some_and(|value| value["BatchPercent"] == 100.0)
    {
        return Err(
            "Scan progress did not retain current directory and Unicode file paths.".into(),
        );
    }
    controller.start_engine(settings.clone(), RunKind::Sample)?;
    let events = wait_test(&mut controller)?;
    let report = events
        .iter()
        .find_map(|e| {
            if let Event::EngineFinished {
                kind: RunKind::Sample,
                exit_code: 0,
                summary,
            } = e
            {
                Some(summary.clone())
            } else {
                None
            }
        })
        .ok_or_else(|| format!("Sample failed: {events:?}"))?;
    let entry = report["Results"]
        .as_array()
        .and_then(|r| r.iter().find(|r| r["OutputPath"].is_string()))
        .ok_or("No sample result")?;
    let original = PathBuf::from(entry["SourcePath"].as_str().unwrap());
    let sample = PathBuf::from(entry["OutputPath"].as_str().unwrap());
    if original.file_stem() != sample.file_stem()
        || sample.extension().and_then(|s| s.to_str()) != Some(selected_extension)
        || !original.is_file()
    {
        return Err("Sample changed original or has an unexpected container filename.".into());
    }
    // A new controller models reopening: no in-memory quality ticket survives.
    // The full sample can still be restored without another encode or scan.
    controller = Controller::new();
    if controller.ticket.lock().unwrap().is_some() {
        return Err("Reopening unexpectedly retained a sample-quality ticket.".into());
    }
    controller.restore_sample(settings.clone())?;
    let restored = wait_test(&mut controller)?;
    if !restored.iter().any(|event|matches!(event,Event::SampleRestored{summary,..} if summary["Results"][0]["OutputPath"].as_str()==sample.to_str())) {
        return Err(format!("Existing full sample was not restored after reopening: {restored:?}"));
    }
    controller.request_frames(original.clone(), sample.clone(), 0.5, work.clone())?;
    let events = wait_test(&mut controller)?;
    if !events.iter().any(|e|matches!(e,Event::FramesReady{original,sample,..} if original.is_file()&&sample.is_file())){return Err("Comparison frame generation failed.".into());}
    controller.analyse(original, sample, work.clone())?;
    let events = wait_test(&mut controller)?;
    if !events
        .iter()
        .any(|e| matches!(e,Event::AnalysisReady(v) if v["SSIM"].as_f64().is_some()))
    {
        return Err("SSIM analysis failed.".into());
    }
    for phase in ["SSIM", "VMAF"] {
        if !events.iter().any(|event|matches!(event,Event::AnalysisProgress(value) if value["Phase"]==phase&&value["Status"]=="Running")) ||
            !events.iter().any(|event|matches!(event,Event::AnalysisProgress(value) if value["Phase"]==phase&&value["FilePercent"]==100.0)) {
            return Err(format!("{phase} progress was not reported."));
        }
    }
    // Exercise a real paced FFmpeg process, including package-manager shims,
    // without reading personal media or writing an output file.
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = cancelled.clone();
    let cancel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::SeqCst);
    });
    let (tx, _rx) = mpsc::channel();
    let started = Instant::now();
    let pass = AnalysisPass {
        tx: &tx,
        name: "SSIM",
        index: 0,
        total: 30.0,
        started,
        eta: Default::default(),
    };
    let mut cmd = command(executable("ffmpeg"));
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-progress",
        "pipe:1",
        "-re",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=256x144:rate=12",
        "-t",
        "30",
        "-f",
        "null",
        "NUL",
    ]);
    let cancelled_result = capture_analysis(cmd, &cancelled, &pass);
    let _ = cancel_thread.join();
    if !cancelled_result.is_err_and(|error| error.contains("Stopped sample quality measurement"))
        || started.elapsed() > Duration::from_secs(10)
    {
        return Err(
            "Quality cancellation did not stop the media process and its pipe readers promptly."
                .into(),
        );
    }
    controller.start_engine(settings, RunKind::Library)?;
    let events = wait_test(&mut controller)?;
    if !events
        .iter()
        .any(|e| matches!(e, Event::EngineFinished { exit_code: 0, .. }))
    {
        return Err(format!("Move/return run failed: {events:?}"));
    }
    for path in [
        source.join("first.mp4"),
        source.join("nested/日本語 - clip.mp4"),
    ] {
        let target = path.with_extension(selected_extension);
        let p = probe(&target, &c)?;
        if p["streams"][0]["codec_name"] != "hevc" {
            return Err("Returned video is not HEVC.".into());
        }
        if target != path && path.exists() {
            return Err("Verified changed-container replacement left its original behind.".into());
        }
    }
    if fs::read_to_string(source.join("untouched.txt"))
        .map_err(|e| err("Read ignored test file", e))?
        != "Language: en-GB\nKeep this file.\n"
    {
        return Err("Ignored file changed.".into());
    }
    fs::write(root.join("self-test-en-GB.json"),serde_json::to_vec_pretty(&json!({"Language":"en-GB","Status":"Passed","Container":container,"Encoder":encoder,"VerifiedVideoEncoderTags":verified_encoder_tags,"GPUOutputVerified":encoder=="nvidia"&&verified_encoder_tags.iter().all(|tag|tag.to_ascii_lowercase().contains("hevc_nvenc")),"Checks":["Batch without sample","Keep-mode source hashes retained","Keep-mode recursive output and selected extensions","Keep-mode non-video ignored","Recursive inventory","Current scan directory and nested Unicode file paths","Sample original retained","Basenames and selected extensions","Reopen sample-quality ticket reset","Existing full sample restored with hashes verified","Comparison frames","SSIM","Measured SSIM and VMAF progress","Quality measurement cancellation and pipe cleanup","Move and return","HEVC returned","Non-video retained"]})).unwrap()).map_err(|e|err("Write self-test report",e))?;
    Ok(())
}

pub fn prepare_gui_sample_test() -> Result<(Settings, PathBuf)> {
    if std::env::var("VIDEO_COMPRESSION_GUI_BATCH_SAVE_CLOSE").as_deref() == Ok("1") {
        let root = PathBuf::from(
            std::env::var_os("VIDEO_COMPRESSION_BATCH_RESUME_TEST_ROOT")
                .ok_or("The native saved-batch test requires an isolated root.")?,
        );
        let preferences = std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT")
            .map(PathBuf::from)
            .ok_or("The native saved-batch test requires isolated preferences.")?;
        let marker: Value = serde_json::from_slice(
            &fs::read(root.join("audit-owned-en-GB.json")).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        if !sample_path_equal(&preferences, &root.join("preferences"))?
            || marker["Kind"] != "generated-batch-resume"
            || marker["AllowGeneratedMediaOnly"] != true
        {
            return Err(
                "The native saved-batch test must remain inside an explicitly generated fixture."
                    .into(),
            );
        }
        let request: Value = serde_json::from_slice(
            &fs::read(root.join("request-en-GB.json")).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())?;
        let settings: Settings = serde_json::from_value(request["Settings"].clone())
            .map_err(|error| error.to_string())?;
        if !sample_path_equal(Path::new(&settings.source), &root.join("source"))?
            || !sample_path_equal(Path::new(&settings.work), &root.join("jobs"))?
            || !sample_path_equal(Path::new(&settings.output), &root.join("output"))?
        {
            return Err("The generated native test locations are invalid.".into());
        }
        return Ok((settings, root));
    }
    let root = PathBuf::from(
        std::env::var_os("VIDEO_COMPRESSION_GUI_TEST_ROOT")
            .ok_or("Set a dedicated VIDEO_COMPRESSION_GUI_TEST_ROOT for this explicit test")?,
    );
    local_work(&root)?;
    let source_folder = root.join("source");
    fs::create_dir_all(&source_folder).map_err(|e| err("Create generated GUI source folder", e))?;
    let source = source_folder.join("generated-sample.mp4");
    if source.exists() {
        return Err(
            "Use a fresh GUI test directory; existing files will not be overwritten.".into(),
        );
    }
    let mut cmd = command(executable("ffmpeg"));
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=960x540:rate=24",
        "-t",
        "8",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "lossless=1:log-level=error",
        "-n",
    ])
    .arg(&source);
    capture(cmd, &AtomicBool::new(false))?;
    let settings = Settings {
        source: source.to_string_lossy().into_owned(),
        work: root.join("staging").to_string_lossy().into_owned(),
        output: root.join("sample-output").to_string_lossy().into_owned(),
        container: "mkv".into(),
        max_height: 480,
        crf: 24,
        preset: "veryfast".into(),
        reserve_gib: 0.0,
        min_saving_percent: 0.0,
        include_efficient_codecs: true,
        ..Default::default()
    };
    Ok((settings, root))
}

pub fn prepare_gui_comparison_test() -> Result<(Settings, MediaItem, PathBuf)> {
    let root = PathBuf::from(
        std::env::var_os("VIDEO_COMPRESSION_COMPARISON_TEST_ROOT")
            .ok_or("Set an isolated VIDEO_COMPRESSION_COMPARISON_TEST_ROOT")?,
    );
    local_work(&root)?;
    let folder = root.join("source");
    fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    let source = folder.join("generated-comparison.mkv");
    if source.exists() {
        return Err("The comparison test needs a fresh folder.".into());
    }
    let mut generator = command(executable("ffmpeg"));
    generator
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=24",
            "-t",
            "28",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "0",
            "-n",
        ])
        .arg(&source);
    capture(generator, &AtomicBool::new(false))?;
    let settings = Settings {
        source: source.to_string_lossy().into_owned(),
        work: root.join("staging").to_string_lossy().into_owned(),
        output: root.join("sample-output").to_string_lossy().into_owned(),
        container: "mkv".into(),
        preset: "veryfast".into(),
        crf: 24,
        reserve_gib: 50.0,
        ..Default::default()
    };
    let item = MediaItem {
        path: source.clone(),
        size_bytes: fs::metadata(source)
            .map_err(|error| error.to_string())?
            .len(),
        duration_seconds: 28.0,
        width: 640,
        height: 360,
        codec: "h264".into(),
        fps: 24.0,
        ..Default::default()
    };
    Ok((settings, item, root))
}
fn wait_test(controller: &mut Controller) -> Result<Vec<Event>> {
    let start = std::time::Instant::now();
    let mut events = Vec::new();
    loop {
        events.extend(controller.poll());
        if !controller.is_busy() {
            events.extend(controller.poll());
            break;
        }
        if start.elapsed() > Duration::from_secs(180) {
            controller.stop()?;
            return Err(
                "Self-test timed out; stop requested. Keep test folder for recovery.".into(),
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
    if let Some(message) = events.iter().find_map(|e| {
        if let Event::Failed(e) = e {
            Some(e)
        } else {
            None
        }
    }) {
        return Err(message.clone());
    }
    Ok(events)
}

#[cfg(test)]
mod analysis_progress_tests {
    use super::*;
    #[test]
    fn per_video_results_are_routed_only_for_library_work_and_do_not_pollute_progress() {
        let value = json!({"Event":"VideoResult","Result":{"SourcePath":"C:\\generated\\one.mkv","Status":"Kept","QueueComplete":true}});
        for kind in [RunKind::Sample, RunKind::Preview, RunKind::Library] {
            let (tx, rx) = mpsc::channel();
            dispatch_engine_progress(value.clone(), &tx, kind);
            let events: Vec<_> = rx.try_iter().collect();
            if kind == RunKind::Library {
                assert!(
                    matches!(events.as_slice(),[Event::VideoResult(result)] if result==&value["Result"])
                );
            } else {
                assert!(events.is_empty());
            }
        }
        let (tx, rx) = mpsc::channel();
        let progress = json!({"Event":"Progress","Phase":"Encode","PhasePercent":100});
        dispatch_engine_progress(progress.clone(), &tx, RunKind::Library);
        assert!(matches!(rx.try_recv().unwrap(),Event::Progress(value) if value==progress));
    }
    #[test]
    fn recovery_drop_shares_control_publication_gate_and_releases_it_while_waiting() {
        let root =
            std::env::temp_dir().join(format!("generated-recovery-control-gate-{}", stamp()));
        fs::create_dir(&root).unwrap();
        let path = root.join("control.json");
        write_control(&path, false, false).unwrap();
        let controller = Controller::new();
        *controller.control.lock().unwrap() = Some(path.clone());
        let mut command = command(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "media_engine::tests::nested_process_fixture",
                "--nocapture",
            ])
            .env("VIDEO_COMPRESSION_NESTED_PROCESS_TEST", "child")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = crate::cpu_budget::spawn_recovery_runner(&mut command).unwrap();
        let guard = EngineChild {
            child,
            control: path.clone(),
            control_gate: controller.control.clone(),
            cancelled: controller.cancelled.clone(),
            finished: false,
        };
        let gate = controller.control.lock().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let finished = done.clone();
        let dropper = thread::spawn(move || {
            drop(guard);
            finished.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        while !controller.cancelled.load(Ordering::SeqCst)
            && started.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(controller.cancelled.load(Ordering::SeqCst));
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()["Stop"],
            false,
            "Recovery publication must wait for the shared control gate."
        );
        drop(gate);
        let started = Instant::now();
        while !serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()["Stop"]
            .as_bool()
            .unwrap()
            && started.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!done.load(Ordering::SeqCst));
        let started = Instant::now();
        controller.sync_cpu_budget().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "The recovery wait must not hold the control gate."
        );
        assert!(controller.pause().is_err());
        assert!(controller.resume().is_err());
        dropper.join().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()["Stop"],
            true
        );
        *controller.control.lock().unwrap() = None;
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn budget_epoch_sync_preserves_pause_stop_and_other_control_fields() {
        let root = std::env::temp_dir().join(format!("generated-cpu-budget-control-{}", stamp()));
        fs::create_dir(&root).unwrap();
        let path = root.join("control.json");
        write_control(&path, false, false).unwrap();
        let initial: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            initial.get("CpuBackgroundCodecThreads"),
            Some(&json!(crate::cpu_budget::background_encoder_threads()))
        );
        fs::write(&path,json!({"Language":"en-GB","Pause":true,"Stop":true,"RecoveryToken":"retained","CpuBudgetRevision":999,"CpuLimitPercent":42}).to_string()).unwrap();
        let controller = Controller::new();
        *controller.control.lock().unwrap() = Some(path.clone());
        controller.cancelled.store(true, Ordering::SeqCst);
        controller.sync_cpu_budget().unwrap();
        let actual: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(actual["Pause"], true);
        assert_eq!(actual["Stop"], true);
        assert_eq!(actual["RecoveryToken"], "retained");
        assert_eq!(actual["CpuBudgetRevision"], crate::cpu_budget::revision());
        assert_eq!(actual["CpuLimitPercent"], crate::cpu_budget::limit());
        assert_eq!(
            actual["CpuBackgroundProcessing"],
            crate::cpu_budget::background_enabled()
        );
        assert_eq!(
            actual.get("CpuBackgroundCodecThreads"),
            Some(&json!(crate::cpu_budget::background_encoder_threads()))
        );
        assert!(controller.cancelled.load(Ordering::SeqCst));
        assert!(controller.resume().is_err());
        assert!(controller.pause().is_err());
        *controller.control.lock().unwrap() = None;
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn budget_epoch_sync_retains_an_invalid_control_document_unchanged() {
        let root =
            std::env::temp_dir().join(format!("generated-cpu-budget-invalid-control-{}", stamp()));
        fs::create_dir(&root).unwrap();
        let path = root.join("control.json");
        let original = br#"{"Language":"en-GB","Pause":"pending","Stop":true}"#;
        fs::write(&path, original).unwrap();
        let controller = Controller::new();
        *controller.control.lock().unwrap() = Some(path.clone());
        assert!(controller.sync_cpu_budget().is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        *controller.control.lock().unwrap() = None;
        controller.sync_cpu_budget().unwrap();
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn pause_and_resume_cannot_clear_a_pending_stop_request() {
        let root = std::env::temp_dir().join(format!("video-compression-stop-control-{}", stamp()));
        fs::create_dir(&root).unwrap();
        let path = root.join("control.json");
        write_control(&path, false, false).unwrap();
        let controller = Controller::new();
        *controller.control.lock().unwrap() = Some(path.clone());
        controller.pause().unwrap();
        controller.stop().unwrap();
        let stopped = fs::read(&path).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&stopped).unwrap()["Stop"],
            true
        );
        assert!(controller.resume().is_err());
        assert!(controller.pause().is_err());
        assert_eq!(fs::read(&path).unwrap(), stopped);
        *controller.control.lock().unwrap() = None;
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn cleanup_accepts_finished_partial_failure_reports_but_retains_pending_runs() {
        let report = json!({"Language":"en-GB","Status":"CompleteWithErrors","Counts":{"Failed":1},"Results":[{"Status":"Failed"}]});
        assert!(terminal_run_report(&report));
        for status in ["Running", "Restoring", "Pending", ""] {
            assert!(!terminal_run_report(
                &json!({"Language":"en-GB","Status":status})
            ));
        }
        assert!(!terminal_run_report(
            &json!({"Language":"en-US","Status":"CompleteWithErrors"})
        ));
        assert!(!terminal_run_report(&Value::Null));
    }
    #[test]
    fn scan_classifies_all_engine_video_extensions_and_partial_downloads() {
        for extension in [
            "mp4", "mkv", "mov", "m4v", "avi", "wmv", "webm", "ts", "m2ts", "mpeg", "mpg", "vob",
            "flv", "mts", "3gp", "ogv", "f4v", "3g2", "asf", "m2v", "mpe", "qt",
        ] {
            let name = format!("nested\\video.{}", extension.to_ascii_uppercase());
            assert!(
                ScanPurpose::Compression.accepts(Path::new(&name))
                    && ScanPurpose::Integrity.accepts(Path::new(&name)),
                "{name}"
            );
            for suffix in ["part", "!qB", "partial", "crdownload", "tmp"] {
                let partial = format!("{name}.{suffix}");
                assert!(
                    ScanPurpose::Integrity.accepts(Path::new(&partial))
                        && !ScanPurpose::Compression.accepts(Path::new(&partial)),
                    "{partial}"
                );
            }
        }
        for name in [
            "cover.jpg",
            "notes.pdf.part",
            "video.mp4.exe",
            "folder.mkv\\notes.txt",
            "video",
            "video.part",
        ] {
            assert!(!ScanPurpose::Integrity.accepts(Path::new(name)), "{name}");
        }
    }
    #[test]
    fn timestamps_use_microseconds_for_both_ffmpeg_keys() {
        assert_eq!(
            analysis_timestamp(b"out_time_us=1250000\r"),
            Some(1_250_000)
        );
        assert_eq!(analysis_timestamp(b"out_time_ms=1250000"), Some(1_250_000));
        for line in [
            b"out_time_us=-1".as_slice(),
            b"out_time_us=N/A",
            b"out_time_us=18446744073709551616",
            b"out_time=00:00:01",
        ] {
            assert_eq!(analysis_timestamp(line), None);
        }
    }
    #[test]
    fn progress_reader_is_bounded_and_never_moves_backwards() {
        let seconds = Arc::new(AtomicU64::new(0));
        let mut bytes = b"out_time_us=3000000\nout_time_ms=1000000\n".to_vec();
        bytes.extend_from_slice(b"out_time_us=9000000");
        bytes.extend(std::iter::repeat_n(b' ', ANALYSIS_PROGRESS_LINE_LIMIT));
        bytes.extend_from_slice(b"\nout_time_ms=4000000");
        drain_analysis_progress(bytes.as_slice(), seconds.clone()).unwrap();
        assert_eq!(seconds.load(Ordering::Relaxed), 4_000_000);
    }
    #[test]
    fn diagnostic_reader_retains_a_bounded_tail_and_final_scores() {
        let mut bytes = vec![b'x'; ANALYSIS_DIAGNOSTIC_LIMIT * 3];
        bytes.extend_from_slice(b"\nSSIM All:0.9557 (13.5)\nVMAF score: 75.617000\n");
        let tail = drain_analysis_diagnostics(bytes.as_slice()).unwrap();
        assert!(tail.starts_with("[Earlier diagnostics omitted]"));
        assert!(tail.len() <= ANALYSIS_DIAGNOSTIC_LIMIT + 40);
        assert_eq!(analysis_score(&tail, "All:"), Some(0.9557));
        assert_eq!(analysis_score(&tail, "VMAF score: "), Some(75.617));
        assert_eq!(analysis_score("0.4 but no score marker", "All:"), None);
        assert_eq!(analysis_score("All:NaN", "All:"), None);
    }
    #[test]
    fn quality_scores_require_clean_diagnostics_and_complete_coverage() {
        let corrupt = "[h264 @ 1234] error while decoding MB 8 2\nSSIM All:0.996668 (24.7)";
        assert!(analysis_score(corrupt, "All:").is_some());
        assert!(analysis_diagnostic_failure(corrupt).is_some());
        assert!(analysis_diagnostic_failure("[vist#0:0 @ 1234] corrupt decoded frame").is_some());
        assert!(
            analysis_diagnostic_failure(
                "Input #0 from 'C:\\media\\error while decoding.mp4':\nSSIM All:1.0 (inf)"
            )
            .is_none()
        );
        assert!(analysis_complete_coverage(8.0, 8.0));
        assert!(analysis_complete_coverage(7.8, 8.0));
        assert!(!analysis_complete_coverage(2.0, 8.0));
        assert!(!analysis_complete_coverage(f64::NAN, 8.0));
        assert!(!analysis_complete_coverage(1.0, 0.0));
    }
    #[test]
    fn a_new_operation_waits_until_previous_terminal_events_are_consumed() {
        let mut controller = Controller::new();
        controller
            .worker(|tx, _| {
                tx.send(Event::ScanFinished(Vec::new())).unwrap();
                Ok(())
            })
            .unwrap();
        let started = Instant::now();
        while controller.busy.load(Ordering::SeqCst) {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(controller.is_busy());
        assert!(controller.worker(|_, _| Ok(())).is_err());
        assert!(
            controller
                .poll()
                .iter()
                .any(|event| matches!(event, Event::ScanFinished(_)))
        );
        assert!(!controller.is_busy());
        controller
            .worker(|tx, _| {
                tx.send(Event::State("New operation".into())).unwrap();
                Ok(())
            })
            .unwrap();
        let events = wait_test(&mut controller).unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ScanFinished(_)))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event,Event::State(message) if message=="New operation"))
        );
    }
    #[test]
    fn failed_workers_deliver_their_error_before_becoming_idle() {
        let mut controller = Controller::new();
        controller
            .worker(|_, _| Err("Expected failure".into()))
            .unwrap();
        let started = Instant::now();
        while controller.busy.load(Ordering::SeqCst) {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(controller.is_busy());
        assert!(
            controller
                .poll()
                .iter()
                .any(|event| matches!(event,Event::Failed(message) if message=="Expected failure"))
        );
        assert!(!controller.is_busy());
    }
    #[test]
    fn overall_eta_waits_for_vmaf_and_unknown_durations_stay_indeterminate() {
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        for index in [0, 1] {
            let pass = AnalysisPass {
                tx: &tx,
                name: if index == 0 { "SSIM" } else { "VMAF" },
                index,
                total: 10.0,
                started,
                eta: Default::default(),
            };
            emit_analysis_progress(&pass, 1.0, 4.0, "Running", "Measuring", false);
            let Event::AnalysisProgress(progress) = rx.recv().unwrap() else {
                panic!("Missing analysis progress")
            };
            assert_eq!(progress["FilePercent"], 10.0);
            assert!(
                (progress["BatchPercent"].as_f64().unwrap() - if index == 0 { 5.0 } else { 55.0 })
                    .abs()
                    < 0.001
            );
            assert!(progress["FileSecondsRemaining"].is_null());
            assert!(progress["EtaSeconds"].is_null());
            for tick in 5..=20 {
                emit_analysis_progress(
                    &pass,
                    tick as f64 / 4.0,
                    tick as f64,
                    "Running",
                    "Measuring",
                    false,
                );
            }
            let Event::AnalysisProgress(progress) = rx.try_iter().last().unwrap() else {
                panic!("Missing measured analysis progress")
            };
            assert_eq!(progress["FileSecondsRemaining"], 20);
            if index == 0 {
                assert!(progress["EtaSeconds"].is_null());
            } else {
                assert_eq!(progress["EtaSeconds"], 20);
            }
            assert!(progress["FileEtaUpperSeconds"].as_f64().unwrap() > 20.0);
        }
        assert_eq!(analysis_fraction(1.0, 0.0), None);
        assert_eq!(analysis_fraction(f64::NAN, 10.0), None);
    }
    #[test]
    fn cancellation_before_start_does_not_launch_a_media_tool() {
        let (tx, _rx) = mpsc::channel();
        let pass = AnalysisPass {
            tx: &tx,
            name: "SSIM",
            index: 0,
            total: 10.0,
            started: Instant::now(),
            eta: Default::default(),
        };
        let result = capture_analysis(
            command("this-program-must-not-be-started"),
            &AtomicBool::new(true),
            &pass,
        );
        assert!(result.is_err_and(|error| error == "Stopped sample quality measurement."));
    }
    fn inherited_pipe_launcher() -> Command {
        let mut cmd = command(std::env::current_exe().unwrap());
        cmd.args([
            "--ignored",
            "--exact",
            "health::tests::inherited_pipe_fixture",
            "--nocapture",
        ])
        .env("VIDEO_COMPRESSION_HEALTH_PIPE_FIXTURE", "launcher");
        cmd
    }
    #[test]
    fn read_only_capture_remains_cancellable_after_launcher_exit() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let request = cancelled.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1000));
            request.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result = capture(inherited_pipe_launcher(), &cancelled);
        canceller.join().unwrap();
        assert!(result.is_err_and(|error| error == "Stopped read-only operation."));
        assert!(started.elapsed() < Duration::from_secs(8));
    }
    #[test]
    fn quality_capture_remains_cancellable_after_launcher_exit() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let request = cancelled.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1000));
            request.store(true, Ordering::SeqCst);
        });
        let (tx, _rx) = mpsc::channel();
        let started = Instant::now();
        let pass = AnalysisPass {
            tx: &tx,
            name: "SSIM",
            index: 0,
            total: 30.0,
            started,
            eta: Default::default(),
        };
        let result = capture_analysis(inherited_pipe_launcher(), &cancelled, &pass);
        canceller.join().unwrap();
        assert!(result.is_err_and(|error| error == "Stopped sample quality measurement."));
        assert!(started.elapsed() < Duration::from_secs(8));
    }
    #[test]
    fn final_metadata_distinguishes_a_sample_from_a_one_file_keep_batch() {
        let root = std::env::temp_dir().join(format!("video-compression-run-kind-{}", stamp()));
        fs::create_dir(&root).unwrap();
        let path = root.join("summary-en-GB.json");
        let mut report =
            json!({"Language":"en-GB","Status":"Complete","Results":[{"Mode":"Keep"}]});
        fs::write(&path, report.to_string()).unwrap();
        save_run_kind(&path, &mut report, RunKind::Library).unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, report);
        assert_eq!(saved["RunKind"], "Library");
        assert!(saved["SampleLimit"].is_null());
        save_run_kind(&path, &mut report, RunKind::Sample).unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["RunKind"], "Sample");
        assert_eq!(saved["SampleLimit"], 1);
        assert!(!path.with_extension("metadata.json").exists());
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
mod sample_restore_tests {
    use super::*;
    #[test]
    fn sample_restore_matches_the_requested_original_before_verifying_its_pair() {
        let original = Path::new(r"F:\generated\film.mp4");
        let other = Path::new(r"F:\generated\another.mp4");
        let output = Path::new(r"F:\generated-output\film.mkv");
        let journal = json!({"SourcePath":r"\\?\F:\GENERATED\Film.mp4","OutputPath":output});
        assert!(sample_matches_requested_files(&journal, None, None));
        assert!(sample_matches_requested_files(
            &journal,
            Some(original),
            None
        ));
        assert!(!sample_matches_requested_files(&journal, Some(other), None));
        assert!(sample_matches_requested_files(
            &journal,
            Some(original),
            Some(output)
        ));
        assert!(!sample_matches_requested_files(
            &journal,
            Some(original),
            Some(other)
        ));
    }

    #[test]
    fn estimate_reports_unavailable_source_on_the_worker() {
        let mut controller = Controller::new();
        let missing = std::env::temp_dir().join(format!("missing-estimate-source-{}.mp4", stamp()));
        let settings = Settings {
            source: missing.to_string_lossy().into_owned(),
            ..Settings::default()
        };
        controller
            .start_estimate(
                settings,
                MediaItem {
                    path: missing,
                    ..Default::default()
                },
            )
            .expect("File access is deferred");
        assert!(
            wait_test(&mut controller)
                .unwrap_err()
                .contains("existing absolute source")
        );
    }
    fn temporary_root() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("video-compression-sample-restore-{}", stamp()));
        fs::create_dir(&path).unwrap();
        path
    }
    #[test]
    fn settings_identity_matches_real_engine_checkpoint() {
        let settings = Settings {
            min_saving_percent: 0.0,
            preset: "veryfast".into(),
            ..Default::default()
        };
        let (_, hash) = sample_expected_settings(&settings).unwrap();
        assert_eq!(
            hash,
            "35e06f685580004229e8d06fae5a915dccf075366135a2b56cd39e528f99efeb"
        );
        let settings = Settings {
            crf: 24,
            container: "mkv".into(),
            max_height: 480,
            ..settings
        };
        let (_, hash) = sample_expected_settings(&settings).unwrap();
        assert_eq!(
            hash,
            "c76908cb02c322f0eccb92df3f42f43378922df07ad682bc320804f2772b35fc"
        );
    }
    #[test]
    fn auxiliary_data_omission_is_opt_in_and_changes_the_checkpoint_identity() {
        let settings = Settings {
            min_saving_percent: 0.0,
            preset: "veryfast".into(),
            ..Default::default()
        };
        let config = serde_json::to_value(&settings).unwrap();
        assert!(config.get("omit_auxiliary_data_tracks").is_none());
        assert!(
            !serde_json::from_value::<Settings>(config)
                .unwrap()
                .omit_auxiliary_data_tracks
        );
        assert!(
            !processing_engine_arguments(&settings)
                .iter()
                .any(|arg| arg == "-OmitAuxiliaryDataTracks")
        );
        let opted_in = Settings {
            omit_auxiliary_data_tracks: true,
            ..settings.clone()
        };
        assert_eq!(
            serde_json::to_value(&opted_in).unwrap()["omit_auxiliary_data_tracks"],
            true
        );
        assert!(
            processing_engine_arguments(&opted_in)
                .iter()
                .any(|arg| arg == "-OmitAuxiliaryDataTracks")
        );
        let (identity, hash) = sample_expected_settings(&opted_in).unwrap();
        assert_eq!(identity["OmitAuxiliaryDataTracks"], true);
        let expected = br#"{"Version":1,"CRF":20,"Preset":"veryfast","MinSavingPercent":0.0,"IncludeEfficientCodecs":false,"OmitAuxiliaryDataTracks":true}"#;
        assert_eq!(
            hash,
            sample_hash(&mut expected.as_slice(), &AtomicBool::new(false)).unwrap()
        );
        assert_ne!(hash, sample_expected_settings(&settings).unwrap().1);
    }
    #[test]
    fn encoder_identity_uses_only_effective_quality_controls() {
        let cpu = Settings {
            min_saving_percent: 0.0,
            preset: "veryfast".into(),
            ..Default::default()
        };
        let (_, legacy) = sample_expected_settings(&cpu).unwrap();
        let changed_inactive = Settings {
            gpu_quality: 38,
            gpu_preset: "p1".into(),
            processing_mode: "concurrent".into(),
            max_concurrent_files: 4,
            ..cpu.clone()
        };
        assert_eq!(
            sample_expected_settings(&changed_inactive).unwrap().1,
            legacy
        );
        let gpu = Settings {
            encoder: "nvidia".into(),
            ..cpu.clone()
        };
        let (identity, gpu_hash) = sample_expected_settings(&gpu).unwrap();
        let expected=br#"{"Version":1,"Encoder":"nvidia","GPUQuality":24,"GPUPreset":"p6","MinSavingPercent":0.0,"IncludeEfficientCodecs":false}"#;
        assert_eq!(
            gpu_hash,
            sample_hash(&mut expected.as_slice(), &AtomicBool::new(false)).unwrap()
        );
        assert_ne!(gpu_hash, legacy);
        assert!(identity.get("CRF").is_none());
        assert!(identity.get("Preset").is_none());
        assert_eq!(
            sample_expected_settings(&Settings {
                crf: 28,
                preset: "slower".into(),
                ..gpu.clone()
            })
            .unwrap()
            .1,
            gpu_hash
        );
        assert_ne!(
            sample_expected_settings(&Settings {
                gpu_quality: 25,
                ..gpu.clone()
            })
            .unwrap()
            .1,
            gpu_hash
        );
        assert_ne!(
            sample_expected_settings(&Settings {
                gpu_preset: "p5".into(),
                ..gpu.clone()
            })
            .unwrap()
            .1,
            gpu_hash
        );
    }
    #[test]
    fn engine_encoder_and_concurrency_parameters_are_passed_as_separate_arguments() {
        let settings = Settings {
            encoder: "nvidia".into(),
            gpu_quality: 27,
            gpu_preset: "p5".into(),
            processing_mode: "concurrent".into(),
            max_concurrent_files: 3,
            ..Default::default()
        };
        let mut cmd = Command::new("unused");
        cmd.args(processing_engine_arguments(&settings));
        let arguments = cmd
            .get_args()
            .map(|argument| argument.to_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            &arguments[..10],
            &[
                "-Encoder",
                "nvidia",
                "-GPUQuality",
                "27",
                "-GPUPreset",
                "p5",
                "-ProcessingMode",
                "concurrent",
                "-MaxConcurrentFiles",
                "3"
            ]
        );
        assert_eq!(
            &arguments[10..13],
            &["-OutputScope", "source-root", "-AdvancedEncodingJson"]
        );
        let advanced: crate::model::AdvancedEncoding = serde_json::from_str(arguments[13]).unwrap();
        assert_eq!(advanced, settings.advanced_encoding);
        assert!(
            validate_processing_settings(&Settings {
                max_concurrent_files: 1,
                ..settings.clone()
            })
            .is_err()
        );
        assert!(
            validate_processing_settings(&Settings {
                max_concurrent_files: 5,
                ..settings.clone()
            })
            .is_err()
        );
        assert!(
            validate_processing_settings(&Settings {
                gpu_quality: 52,
                ..settings.clone()
            })
            .is_err()
        );
        assert!(
            validate_processing_settings(&Settings {
                gpu_preset: "unknown".into(),
                ..settings
            })
            .is_err()
        );
    }
    #[test]
    fn sample_thread_limits_preserve_foreground_and_hardware_encoder_settings() {
        let cpu = Settings::default();
        for (codec, option) in [
            ("hevc", "-x265-params:v:0"),
            ("h264", "-threads:v:0"),
            ("av1", "-threads:v:0"),
        ] {
            let mut settings = cpu.clone();
            settings.advanced_encoding.video_codec = codec.into();
            let foreground = video_encoder_arguments(&settings, "yuv420p", None).unwrap();
            for count in [1, 3, 8] {
                let mut expected = foreground.clone();
                let expected_value = if codec == "hevc" {
                    format!("pools={count}:frame-threads={}", count.min(2))
                } else {
                    count.to_string()
                };
                let actual = video_encoder_arguments(&settings, "yuv420p", Some(count)).unwrap();
                assert_eq!(
                    actual.iter().filter(|arg| arg.as_str() == option).count(),
                    1
                );
                if codec == "av1" {
                    let index = expected.iter().position(|arg| arg == option).unwrap();
                    assert_eq!(expected[index + 1], "8");
                    expected[index + 1] = expected_value;
                } else {
                    assert!(!expected.iter().any(|arg| arg == option));
                    let index = actual.iter().position(|arg| arg == option).unwrap();
                    expected.splice(index..index, [option.to_owned(), expected_value]);
                }
                assert_eq!(actual, expected);
            }
        }
        let gpu = Settings {
            encoder: "nvidia".into(),
            ..cpu
        };
        assert_eq!(
            video_encoder_arguments(&gpu, "yuv420p", Some(4)).unwrap(),
            video_encoder_arguments(&gpu, "yuv420p", None).unwrap()
        );
    }

    #[test]
    fn sample_input_limits_precede_input_without_affecting_foreground_defaults() {
        for (count, expected) in [
            (None, vec![]),
            (Some(1), vec!["-filter_threads", "1", "-threads:v:0", "1"]),
            (Some(8), vec!["-filter_threads", "2", "-threads:v:0", "2"]),
        ] {
            let mut command = Command::new("ffmpeg");
            sample_input_thread_arguments(&mut command, count);
            command.args(["-i", "generated-source.mkv"]);
            let arguments = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(arguments[..arguments.len() - 2], expected);
            assert_eq!(
                arguments[arguments.len() - 2..],
                ["-i", "generated-source.mkv"]
            );
        }
    }

    #[test]
    fn estimate_encoder_controls_match_cpu_and_nvenc_preservation_profiles() {
        let cpu = Settings::default();
        let cpu_arguments = video_encoder_arguments(&cpu, "yuv422p10le", None).unwrap();
        assert!(
            cpu_arguments
                .windows(2)
                .any(|pair| pair == ["-c:v:0", "libx265"])
        );
        assert!(
            cpu_arguments
                .windows(2)
                .any(|pair| pair == ["-crf:v:0", "20"])
        );
        let gpu = Settings {
            encoder: "nvidia".into(),
            gpu_quality: 26,
            gpu_preset: "p5".into(),
            ..cpu
        };
        for (pixel, expected_pixel, profile) in [
            ("yuv420p", "yuv420p", "main"),
            ("yuvj420p", "yuv420p", "main"),
            ("yuv420p10le", "p010le", "main10"),
        ] {
            let arguments = video_encoder_arguments(&gpu, pixel, None).unwrap();
            for pair in [
                ["-c:v:0", "hevc_nvenc"],
                ["-preset:v:0", "p5"],
                ["-tune:v:0", "hq"],
                ["-rc:v:0", "vbr"],
                ["-cq:v:0", "26"],
                ["-b:v:0", "0"],
                ["-multipass:v:0", "fullres"],
                ["-pix_fmt:v:0", expected_pixel],
                ["-profile:v:0", profile],
            ] {
                assert!(
                    arguments
                        .windows(2)
                        .any(|value| value[0] == pair[0] && value[1] == pair[1])
                );
            }
            assert!(!arguments.iter().any(|value| value == "-crf:v:0"));
        }
        for unsupported in ["yuv422p", "yuv444p10le", "yuv420p12le", "rgb24"] {
            assert!(video_encoder_arguments(&gpu, unsupported, None).is_err());
        }
    }
    #[test]
    fn source_membership_requires_a_component_boundary() {
        assert!(
            sample_source_selected(
                Path::new(r"C:\MEDIA\nested\film.mp4"),
                Path::new(r"C:\media"),
                false
            )
            .unwrap()
        );
        assert!(
            !sample_source_selected(
                Path::new(r"C:\media-elsewhere\film.mp4"),
                Path::new(r"C:\media"),
                false
            )
            .unwrap()
        );
        assert!(
            !sample_source_selected(
                Path::new(r"C:\media\film.mp4"),
                Path::new(r"C:\media\other.mp4"),
                true
            )
            .unwrap()
        );
        assert!(sample_path_key(Path::new(r"C:\media\..\other.mp4")).is_err());
    }
    #[test]
    fn sample_identity_uses_windows_ordinal_case_comparison_without_unicode_expansion() {
        assert!(
            !sample_path_equal(
                Path::new(r"C:\Straße\clip.mkv"),
                Path::new(r"C:\STRASSE\clip.mkv")
            )
            .unwrap()
        );
        assert!(
            !sample_source_selected(
                Path::new(r"C:\Straße\clip.mkv"),
                Path::new(r"C:\STRASSE"),
                false
            )
            .unwrap()
        );
        assert!(
            !sample_source_selected(
                Path::new(r"C:\media\Straße.mkv"),
                Path::new(r"C:\media\STRASSE.mkv"),
                true
            )
            .unwrap()
        );
        assert!(
            sample_path_equal(
                Path::new(r"C:\MÉDIA\clip.mkv"),
                Path::new(r"c:/média/CLIP.MKV")
            )
            .unwrap()
        );
        assert!(
            sample_source_selected(
                Path::new(r"C:\MÉDIA\nested\clip.mkv"),
                Path::new(r"c:\média"),
                false
            )
            .unwrap()
        );
        let ticket = SampleTicket {
            settings: Settings::default(),
            original: PathBuf::from(r"C:\Straße\clip.mkv"),
            compressed: PathBuf::from(r"C:\output\Straße.mkv"),
        };
        assert!(!ticket.matches(
            Path::new(r"C:\STRASSE\clip.mkv"),
            Path::new(r"C:\output\STRASSE.mkv")
        ));
    }
    #[test]
    fn frame_rate_caps_invalidate_samples_and_allow_only_actual_efficient_codec_reductions() {
        let original = Settings::default();
        let capped = Settings {
            max_frame_rate: "25".into(),
            ..original.clone()
        };
        let (default_identity, default_hash) = sample_expected_settings(&original).unwrap();
        assert!(default_identity.get("MaxFrameRate").is_none());
        let (identity, capped_hash) = sample_expected_settings(&capped).unwrap();
        assert_eq!(identity["MaxFrameRate"], "25");
        assert_ne!(default_hash, capped_hash);
        assert!(
            validate_processing_settings(&Settings {
                max_frame_rate: "29.97".into(),
                ..original.clone()
            })
            .is_err()
        );
        let mut item = MediaItem {
            path: PathBuf::from("synthetic.mkv"),
            codec: "hevc".into(),
            fps: 50.0,
            ..Default::default()
        };
        assert!(!candidate_status(&item, &capped).starts_with("Efficient codec: skipped"));
        assert!(candidate_status(&item, &original).starts_with("Efficient codec: skipped"));
        item.fps = 24.0;
        assert!(candidate_status(&item, &capped).starts_with("Efficient codec: skipped"));
        item.fps = 50.0;
        item.status = "Interlaced: individual review required".into();
        assert!(candidate_status(&item, &capped).starts_with("Interlaced:"));
    }
    #[test]
    fn a_saved_av1_full_sample_reopens_for_a_profile_that_preserves_efficient_video() {
        let root = temporary_root();
        let source = root.join("source");
        let output = root.join("output");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&output).unwrap();
        let original = source.join("clip.mp4");
        let compressed = output.join("clip.mkv");
        let cancel = AtomicBool::new(false);
        let mut generate = command(executable("ffmpeg"));
        generate
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-n",
                "-f",
                "lavfi",
                "-i",
                "color=s=64x48:r=12",
                "-t",
                "1",
                "-c:v",
                "libaom-av1",
                "-cpu-used",
                "8",
                "-threads:v",
                "1",
            ])
            .arg(&original);
        capture(generate, &cancel).unwrap();
        let mut remux = command(executable("ffmpeg"));
        remux
            .args(["-nostdin", "-hide_banner", "-v", "error", "-n", "-i"])
            .arg(&original)
            .args(["-c", "copy"])
            .arg(&compressed);
        capture(remux, &cancel).unwrap();
        let original_meta = fs::metadata(&original).unwrap();
        let journal = json!({"ContainerCopy":true,"SourcePath":original,"OutputPath":compressed,
            "SourceLength":original_meta.len(),"SourceWriteTicks":original_meta.last_write_time()+504_911_232_000_000_000,
            "SourceHash":sample_hash(&mut fs::File::open(&original).unwrap(),&cancel).unwrap(),
            "OutputLength":fs::metadata(&compressed).unwrap().len(),
            "OutputHash":sample_hash(&mut fs::File::open(&compressed).unwrap(),&cancel).unwrap()});
        let settings = Settings {
            source: source.to_string_lossy().into_owned(),
            output: output.to_string_lossy().into_owned(),
            container: "mkv".into(),
            output_scope: "legacy".into(),
            ..Default::default()
        };
        let sample =
            sample_validate_checkpoint(&settings, &source, false, &journal, &cancel).unwrap();
        assert_eq!(sample.summary["Results"][0]["ContainerCopy"], true);
        assert_eq!(sample.output_probe["streams"][0]["codec_name"], "av1");
        drop(sample);
        fs::remove_file(original).unwrap();
        fs::remove_file(compressed).unwrap();
        fs::remove_dir(source).unwrap();
        fs::remove_dir(output).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn changed_sample_is_rejected_without_changing_either_file() {
        let root = temporary_root();
        let source = root.join("source");
        let output = root.join("output");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&output).unwrap();
        let original = source.join("film.mp4");
        let compressed = output.join("film.mp4");
        fs::write(&original, b"original").unwrap();
        fs::write(&compressed, b"edited").unwrap();
        let metadata = fs::metadata(&original).unwrap();
        let c = AtomicBool::new(false);
        let journal = json!({"SourcePath":original,"OutputPath":compressed,"SourceLength":8,
            "SourceWriteTicks":metadata.last_write_time()+504_911_232_000_000_000,
            "SourceHash":sample_hash(&mut &b"original"[..],&c).unwrap(),"OutputLength":6,
            "OutputHash":sample_hash(&mut &b"sample"[..],&c).unwrap()});
        let settings = Settings {
            source: source.to_string_lossy().into_owned(),
            output: output.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let error =
            sample_validate_checkpoint(&settings, &source, false, &journal, &c).unwrap_err();
        assert!(error.contains("has changed"));
        assert_eq!(fs::read(&original).unwrap(), b"original");
        assert_eq!(fs::read(&compressed).unwrap(), b"edited");
        fs::remove_file(original).unwrap();
        fs::remove_file(compressed).unwrap();
        fs::remove_dir(source).unwrap();
        fs::remove_dir(output).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn failed_restore_clears_an_existing_ticket() {
        let root = temporary_root();
        let mut controller = Controller::new();
        *controller.ticket.lock().unwrap() = Some(SampleTicket {
            settings: Settings::default(),
            original: root.join("old-original.mp4"),
            compressed: root.join("old-sample.mp4"),
        });
        controller
            .restore_sample(Settings {
                work: root.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        let events = wait_test(&mut controller).unwrap();
        assert!(controller.ticket.lock().unwrap().is_none());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::SampleRestoreUnavailable(_)))
        );
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn cancelled_hash_does_not_read_the_file() {
        let c = AtomicBool::new(true);
        let mut input = &b"unchanged"[..];
        assert!(sample_hash(&mut input, &c).is_err());
        assert_eq!(input, b"unchanged");
    }
    #[test]
    fn verified_input_guards_prevent_writes_and_parent_replacement() {
        let root = temporary_root();
        let folder = root.join("source");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("input.mp4");
        fs::write(&path, b"original").unwrap();
        let directories = sample_pin_directories(&folder).unwrap();
        let file = sample_open_file(&path).unwrap();
        assert!(fs::OpenOptions::new().write(true).open(&path).is_err());
        assert!(fs::rename(&folder, root.join("renamed")).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        drop(file);
        drop(directories);
        fs::write(&path, b"released").unwrap();
        fs::remove_file(path).unwrap();
        fs::remove_dir(folder).unwrap();
        fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
mod generated_eta_sampling_tests {
    use super::*;
    #[test]
    fn sequential_and_concurrent_samples_exclude_skips_reuse_failures_and_old_epochs() {
        // Parse the embedded engine and invoke only its pure sampling helpers.
        // No media paths, worker, application state or host power action is opened.
        let script = r#"
$null=[Console]::InputEncoding=[Text.UTF8Encoding]::new($false);$source=[Console]::In.ReadToEnd().TrimStart([char]0xFEFF);$tokens=$null;$errors=$null
$ast=[System.Management.Automation.Language.Parser]::ParseInput($source,[ref]$tokens,[ref]$errors)
if($errors.Count){throw 'Generated engine parsing failed'}
foreach($name in @('Test-FullEncodingSample','Get-ConcurrentSampleBytes','Test-RunControlBudgetRevision')){
 $node=$ast.Find({param($item) $item -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $item.Name -eq $name},$true)
 if(!$node){throw 'Sampling helper missing'}
 . ([ScriptBlock]::Create($node.Extent.Text))
}
$job=@{EncodeDone=$true;Skipped=$false;PublishedExisting=$false;ReuseOutput=$false;Promotion=$null}
foreach($encoder in @('cpu','nvenc')){ $job['Encoder']=$encoder;if(!(Test-FullEncodingSample $job $false $false 5 5)){throw 'Valid encoded sample rejected'} }
foreach($field in @('Skipped','PublishedExisting','ReuseOutput','Promotion')){ $changed=$job.Clone();$changed[$field]=$true;if(Test-FullEncodingSample $changed $false $false 5 5){throw "Invalid $field accepted"} }
if((Test-FullEncodingSample $job $true $false 5 5) -or (Test-FullEncodingSample $job $false $true 5 5) -or (Test-FullEncodingSample $job $false $false 4 5)){throw 'Stopped, preview or old-epoch sample accepted'}
$worker=@{InvocationFailed=$false;InputBytes=1234L;SourcePath='C:\generated\sample.mkv'}
$record=@{SourcePath='C:\generated\sample.mkv';Status='Kept';QueueComplete=$true;ProcessingSampleEligible=$true;ProcessingCpuBudgetRevision=5}
$summary=@{Status='Complete';Results=@($record)}
foreach($status in @('Kept','Replaced')){$record['Status']=$status;if((Get-ConcurrentSampleBytes $worker $summary 5) -ne 1234){throw 'Completed encoded sample rejected'}}
$record['Status']='Skipped';if((Get-ConcurrentSampleBytes $worker $summary 5) -ne 0){throw 'Skip counted'};$record['Status']='Kept'
$record['ProcessingSampleEligible']=$false;if((Get-ConcurrentSampleBytes $worker $summary 5) -ne 0){throw 'Reused output counted'};$record['ProcessingSampleEligible']=$true
$record['ProcessingCpuBudgetRevision']=4;if((Get-ConcurrentSampleBytes $worker $summary 5) -ne 0){throw 'Old epoch counted'};$record['ProcessingCpuBudgetRevision']=5
$record['SourcePath']='C:\generated\other.mkv';if((Get-ConcurrentSampleBytes $worker $summary 5) -ne 0){throw 'Unrelated source counted'};$record['SourcePath']=$worker.SourcePath
$summary['Status']='Failed';if((Get-ConcurrentSampleBytes $worker $summary 5) -ne 0){throw 'Failed worker counted'};$summary['Status']='Complete'
$worker['InvocationFailed']=$true;if((Get-ConcurrentSampleBytes $worker $summary 5) -ne 0){throw 'Failed invocation counted'}
$script:ControlState=@{CpuBudgetRevision=6};$script:CpuBudgetRevision=5L;$script:Rates=@{};$script:CpuRateWarmup=@{};$script:EtaState=$null;$script:ActiveProgress=$null
$script:ObservedInputBytes=123L;$script:ObservedProcessingSeconds=20.0;$script:FinishedInputBytes=100L;$script:ConcurrentTimer=$null;$script:RecentProcessingCost=500.0
Test-RunControlBudgetRevision
if($script:CpuBudgetRevision -ne 6 -or $script:RecentProcessingCost -ne 0 -or $script:ObservedBytesAtBudgetChange -ne 123 -or $script:FinishedBytesAtBudgetChange -ne 100){throw 'Budget change retained a stale throughput sample'}
'PASS'
"#;
        let mut cmd = command(executable("pwsh"));
        let mut child = cmd
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("PowerShell required for generated engine regression");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(ENGINE_SOURCE)
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "Generated ETA sampling regression failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "PASS");
    }
}

// Language: en-GB
//! Optional, non-destructive disc-engine automation.
use crate::themes::Checkbox;
use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Cursor, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
type Result<T> = std::result::Result<T, String>;
fn duration(text: &str) -> Option<f64> {
    let parts: Vec<f64> = text
        .split(':')
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()
        .ok()?;
    if parts.len() != 3
        || parts.iter().any(|v| !v.is_finite() || *v < 0.0)
        || parts[1] >= 60.0
        || parts[2] >= 60.0
    {
        return None;
    }
    Some(parts[0] * 3600.0 + parts[1] * 60.0 + parts[2])
}
fn safe_leaf(text: &str) -> String {
    let value: String = text
        .chars()
        .filter(|c| !c.is_control() && !"<>:\"/\\|?*".contains(*c))
        .take(72)
        .collect();
    let value = value.trim_matches([' ', '.']);
    if value.is_empty() {
        "Disc".into()
    } else {
        format!("Disc-{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_queue_lease_remains_exclusive_until_every_owner_finishes() {
        let f = Fixture::new();
        let path = f.0.join("queue.json");
        let first = QueueLease::acquire(&path).unwrap();
        let worker = first.clone();
        assert!(QueueLease::acquire(&path).is_err());
        drop(first);
        assert!(QueueLease::acquire(&path).is_err());
        drop(worker);
        assert!(QueueLease::acquire(&path).is_ok());
    }
    #[test]
    fn stale_queue_snapshot_cannot_overwrite_newer_progress() {
        let f = Fixture::new();
        let path = f.0.join("queue.json");
        let mut first = Document::default();
        first.jobs.push(job(&f.0));
        save(&path, &mut first).unwrap();
        let mut stale = load(&path).unwrap();
        first.jobs[0].label = "Updated title".into();
        save(&path, &mut first).unwrap();
        let expected = fs::read(&path).unwrap();
        stale.jobs.clear();
        assert!(save(&path, &mut stale).unwrap_err().contains("Reload"));
        assert_eq!(fs::read(&path).unwrap(), expected);
    }
    #[test]
    fn current_drive_states_are_discovered_and_empty_slots_are_ignored() {
        let mut scan = Scan::default();
        for line in [
            r#"DRV:0,0,999,0,"Example drive","","X:""#,
            r#"DRV:1,256,999,0,"","","""#,
            r#"DRV:0,2,999,0,"Example drive","Example disc","X:""#,
        ] {
            let (tag, values) = fields(line).unwrap();
            scan.accept(tag, &values).unwrap();
        }
        assert_eq!(scan.drives.len(), 1);
        assert_eq!(scan.drives[0].0, 0);
        assert!(scan.drives[0].1.contains("Example disc"));
    }
    #[test]
    fn fake_failed_backup_engine() {
        println!("\nMSG:5081,0,0,\"Backup done\"\nMSG:5082,0,0,\"Backup hash check failed\"");
    }
    #[test]
    fn success_exit_with_backup_hash_failures_is_not_accepted() {
        let exe = std::env::current_exe().unwrap();
        let r = run(
            &exe,
            &[
                "--exact".into(),
                "disc_tools::tests::fake_failed_backup_engine".into(),
                "--nocapture".into(),
            ],
            &AtomicBool::new(false),
            |_, _| {},
        )
        .unwrap();
        assert!(!r.backup_complete);
    }
    #[test]
    fn dropping_a_worker_releases_its_owned_engine() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, id: u32) -> isize;
            fn GetExitCodeProcess(handle: isize, code: *mut u32) -> i32;
            fn CloseHandle(handle: isize) -> i32;
        }
        let exe = std::env::current_exe().unwrap();
        let owner = crate::owned_process::OwnedProcess::spawn(
            Command::new(exe)
                .args([
                    "--exact",
                    "disc_tools::tests::fake_slow_engine",
                    "--nocapture",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
            0x08000000,
        )
        .unwrap();
        let pid = owner.id();
        drop(owner);
        unsafe {
            let handle = OpenProcess(0x1000, 0, pid);
            if handle != 0 {
                let mut code = 0;
                let ok = GetExitCodeProcess(handle, &mut code);
                CloseHandle(handle);
                assert_ne!(ok, 0);
                assert_ne!(code, 259, "engine was left running");
            }
        }
    }
    #[test]
    fn installed_native_media_tools_bypass_the_managed_launcher() {
        for name in ["ffmpeg", "ffprobe"] {
            let native = PathBuf::from(format!(
                r"C:\ProgramData\chocolatey\lib\ffmpeg\tools\ffmpeg\bin\{name}.exe"
            ));
            if ordinary(&native, false) {
                assert_eq!(crate::backend::executable(name), native);
            }
        }
    }
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("encby-disc-test-{}", fresh_id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn job(root: &Path) -> Job {
        Job {
            id: "fixture".into(),
            source: Source::Disc(0),
            fingerprint: "a".repeat(64),
            label: "Example title".into(),
            operation: Operation::Import(0),
            output: root.join("new-output"),
            status: "Ready".into(),
            selected: true,
            files: Vec::new(),
            bytes: 0,
        }
    }
    #[test]
    fn robot_quotes_commas_and_backslashes_are_preserved() {
        let name = "A, B \\ \"Title\"";
        let line = format!("TINFO:0,2,0,{}", serde_json::to_string(name).unwrap());
        let (tag, v) = fields(&line).unwrap();
        assert_eq!(tag, "TINFO");
        assert_eq!(v[3], name);
        assert!(fields("broken").is_err());
    }
    #[test]
    fn metadata_fingerprint_ignores_progress_and_detects_changed_disc() {
        let mut s = Scan::default();
        for line in [
            r#"CINFO:2,0,"Example""#,
            r#"TINFO:0,2,0,"Title""#,
            r#"SINFO:0,0,1,0,"Video""#,
        ] {
            let (t, v) = fields(line).unwrap();
            s.accept(t, &v).unwrap();
        }
        assert_eq!(s.titles[&0].streams.len(), 1);
        let before = s.fingerprint().unwrap();
        let (t, v) = fields("PRGV:4,5,10").unwrap();
        s.accept(t, &v).unwrap();
        assert_eq!(s.fingerprint().unwrap(), before);
        s.disc.insert(2, "Different disc".into());
        assert_ne!(s.fingerprint().unwrap(), before);
    }
    #[test]
    fn image_backup_is_refused_and_only_media_commands_are_constructed() {
        assert!(
            arguments(
                &Source::Image(PathBuf::from(r"C:\disc.iso")),
                Some(&Operation::Backup { decrypt: false }),
                Some(Path::new(r"C:\output"))
            )
            .is_err()
        );
        let a = arguments(
            &Source::Disc(0),
            Some(&Operation::Backup { decrypt: true }),
            Some(Path::new(r"C:\output")),
        )
        .unwrap();
        assert!(a.contains(&"--decrypt".into()));
        assert!(!a.iter().any(|a| a == "f" || a == "reg" || a == "stream"));
    }
    #[test]
    fn same_drive_is_allowed_but_source_descendants_are_not() {
        assert!(contained(
            Path::new(r"E:\source\new"),
            Path::new(r"e:\SOURCE")
        ));
        assert!(!contained(Path::new(r"E:\new"), Path::new(r"E:\source")));
        assert!(!contained(
            Path::new(r"E:\source-two"),
            Path::new(r"E:\source")
        ));
    }
    #[test]
    fn future_and_invalid_recovery_data_are_preserved() {
        let f = Fixture::new();
        let path = f.0.join("queue.json");
        let d = Document {
            schema_version: 99,
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&d).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(load(&path).is_err());
        assert!(save(&path, &mut Document::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    #[test]
    fn interrupted_queue_requires_review_and_does_not_remove_output() {
        let f = Fixture::new();
        let path = f.0.join("queue.json");
        let mut d = Document::default();
        let mut j = job(&f.0);
        j.status = "Running".into();
        fs::create_dir(&j.output).unwrap();
        fs::write(j.output.join("partial"), b"retained").unwrap();
        d.jobs.push(j);
        save(&path, &mut d).unwrap();
        let loaded = load(&path).unwrap();
        assert!(loaded.jobs[0].status.starts_with("Interrupted"));
        assert_eq!(
            fs::read(loaded.jobs[0].output.join("partial")).unwrap(),
            b"retained"
        );
    }
    #[test]
    fn adding_titles_creates_no_output_directories() {
        let f = Fixture::new();
        let mut ui = DiscUi::new(false);
        ui.document = Some(Document::default());
        ui.source = Some(Source::Disc(0));
        let mut scan = Scan::default();
        scan.titles.insert(
            0,
            Title {
                id: 0,
                ..Default::default()
            },
        );
        ui.scan = Some(scan);
        ui.chosen.insert(0);
        ui.output = f.0.to_string_lossy().into_owned();
        ui.add(false).unwrap();
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 0);
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        while ui.busy() && Instant::now() < deadline {
            ui.poll(&ctx);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(ui.count(false), 1);
        assert!(!ui.document.as_ref().unwrap().jobs[0].output.exists());
    }
    #[test]
    fn traversal_and_outside_output_records_are_refused() {
        let f = Fixture::new();
        let mut d = Document::default();
        let mut j = job(&f.0);
        j.files.push(f.0.join("outside"));
        d.jobs.push(j);
        assert!(validate(&d).is_err());
        d.jobs[0].files.clear();
        d.jobs[0].output = f.0.join(r"..\outside");
        assert!(validate(&d).is_err());
    }
    #[test]
    fn large_inventory_and_messages_are_bounded() {
        let mut s = Scan::default();
        let (t, v) = fields(r#"SINFO:10000,0,1,0,"Video""#).unwrap();
        assert!(s.accept(t, &v).is_err());
        assert!(fields(&"a".repeat(MAX_LINE + 1)).is_err());
    }
    #[test]
    fn title_picture_and_cancellation_are_checked() {
        let mut title = Title::default();
        title
            .streams
            .entry(0)
            .or_default()
            .insert(1, "Audio".into());
        assert!(title.validate_picture(false).is_ok());
        title
            .streams
            .entry(1)
            .or_default()
            .insert(1, "Video".into());
        assert!(title.validate_picture(false).is_err());
        assert!(title.validate_picture(true).is_ok());
        assert!(
            output_files(Path::new("unused"), &AtomicBool::new(true))
                .unwrap_err()
                .contains("stopped")
        );
    }
    #[test]
    fn title_duration_and_output_names_are_validated() {
        assert_eq!(duration("1:02:03.5"), Some(3723.5));
        assert!(duration("1:99:0").is_none());
        assert!(duration("NaN:0:0").is_none());
        assert!(!safe_leaf("../CON:invalid?").contains(['/', ':', '?']));
    }
    #[test]
    fn prospective_output_is_compared_in_the_canonical_source_namespace() {
        let f = Fixture::new();
        let source = f.0.join("source");
        fs::create_dir(&source).unwrap();
        let (pinned, _pins) = pinned_source(&Source::Folder(source.clone())).unwrap();
        let Source::Folder(resolved_source) = pinned else {
            panic!("Expected folder");
        };
        let output = source.join("not-created").join("title");
        assert!(contained(
            &resolved_destination(&output).unwrap(),
            &resolved_source
        ));
        assert!(!output.exists());
        let sibling = f.0.join("separate-output").join("title");
        assert!(!contained(
            &resolved_destination(&sibling).unwrap(),
            &resolved_source
        ));
    }
    #[test]
    fn fake_robot_engine() {
        println!(
            "\nCINFO:2,0,\"Generated disc\"\nTINFO:0,2,0,\"Generated title\"\nPRGV:1,2,10\nMSG:5081,0,0,\"Backup done\""
        );
    }
    #[test]
    fn fake_slow_engine() {
        if std::env::args().any(|s| s == "--nocapture") {
            println!("\nPRGV:0,0,10");
            thread::sleep(Duration::from_secs(30));
        }
    }
    #[test]
    #[ignore = "generated process fixture, invoked only by the ownership test"]
    fn fake_inherited_pipe_holder() {
        println!("\nPRGV:0,0,10");
        thread::sleep(Duration::from_secs(30));
    }
    #[test]
    #[ignore = "generated process fixture, invoked only by the ownership test"]
    #[allow(
        clippy::zombie_processes,
        reason = "the ownership test requires inherited pipes after parent exit"
    )]
    fn fake_exited_parent_with_inherited_pipes() {
        use std::os::windows::process::CommandExt;
        // The spawned fixture retains inherited stdout/stderr after this test
        // executable exits. The private job must still own that descendant.
        let _child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "disc_tools::tests::fake_inherited_pipe_holder",
                "--nocapture",
            ])
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
    }
    #[test]
    fn exited_engine_with_descendant_pipes_is_bounded() {
        let at = Instant::now();
        let error = run(
            &std::env::current_exe().unwrap(),
            &[
                "--ignored".into(),
                "--exact".into(),
                "disc_tools::tests::fake_exited_parent_with_inherited_pipes".into(),
                "--nocapture".into(),
            ],
            &AtomicBool::new(false),
            |_, _| {},
        )
        .unwrap_err();
        assert!(error.contains("output streams did not finish"), "{error}");
        assert!(at.elapsed() < Duration::from_secs(10));
    }
    #[test]
    fn cancelling_engine_with_descendant_pipes_is_bounded() {
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        let setter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(400));
            signal.store(true, Ordering::Release);
        });
        let at = Instant::now();
        let result = run(
            &std::env::current_exe().unwrap(),
            &[
                "--ignored".into(),
                "--exact".into(),
                "disc_tools::tests::fake_exited_parent_with_inherited_pipes".into(),
                "--nocapture".into(),
            ],
            &cancel,
            |_, _| {},
        );
        setter.join().unwrap();
        assert!(result.unwrap_err().contains("Stopped safely"));
        assert!(at.elapsed() < Duration::from_secs(10));
    }
    #[test]
    fn process_protocol_is_parsed_without_accessing_a_disc() {
        let exe = std::env::current_exe().unwrap();
        let mut progress = 0.0;
        let r = run(
            &exe,
            &[
                "--exact".into(),
                "disc_tools::tests::fake_robot_engine".into(),
                "--nocapture".into(),
            ],
            &AtomicBool::new(false),
            |p, _| {
                if p >= 0.0 {
                    progress = p;
                }
            },
        )
        .unwrap();
        assert_eq!(r.scan.titles.len(), 1);
        assert!(r.backup_complete);
        assert_eq!(progress, 0.2);
    }
    #[test]
    fn cancelled_worker_stops_only_its_owned_child() {
        let exe = std::env::current_exe().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let c = cancel.clone();
        let setter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            c.store(true, Ordering::Release);
        });
        let at = Instant::now();
        let result = run(
            &exe,
            &[
                "--exact".into(),
                "disc_tools::tests::fake_slow_engine".into(),
                "--nocapture".into(),
            ],
            &cancel,
            |_, _| {},
        );
        setter.join().unwrap();
        assert!(result.unwrap_err().contains("Stopped safely"));
        assert!(at.elapsed() < Duration::from_secs(10));
    }
    #[test]
    fn disc_workspace_layout_fits_at_both_zoom_levels() {
        for zoom in [1.0, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let mut ui_state = DiscUi::new(false);
            ui_state.document = Some(Document::default());
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(620.0, 700.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(560.0, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                let right = ui.max_rect().right();
                                ui_state.show(ui, false);
                                assert!(ui.min_rect().right() <= right + 0.5);
                            },
                        );
                    });
                },
            );
            assert!(!ui_state.busy());
        }
    }
}
const MAX_DOCUMENT: u64 = 2 * 1024 * 1024;
const MAX_LINE: usize = 65536;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
enum Source {
    Disc(u32),
    Image(PathBuf),
    Folder(PathBuf),
}
impl Source {
    fn argument(&self) -> Result<String> {
        match self{Self::Disc(i) if *i<1024=>Ok(format!("disc:{i}")),Self::Image(p)|Self::Folder(p) if ordinary(p,matches!(self,Self::Folder(_)))=>Ok(format!("{}:{}",if matches!(self,Self::Image(_)){"iso"}else{"file"},p.display())),_=>Err("Choose an available disc, image or disc folder. Links and relative locations are not supported.".into())}
    }
    fn label(&self) -> String {
        match self {
            Self::Disc(i) => format!("Disc {}", i + 1),
            Self::Image(p) | Self::Folder(p) => p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        }
    }
    fn location(&self) -> Option<PathBuf> {
        match self {
            Self::Image(p) => p.parent().map(Path::to_path_buf),
            Self::Folder(p) => Some(p.clone()),
            _ => None,
        }
    }
}
fn ordinary(p: &Path, dir: bool) -> bool {
    p.is_absolute()
        && !p
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        && fs::symlink_metadata(p).is_ok_and(|m| {
            m.file_attributes() & 0x400 == 0 && if dir { m.is_dir() } else { m.is_file() }
        })
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Title {
    id: u32,
    attributes: BTreeMap<u32, String>,
    streams: BTreeMap<u32, BTreeMap<u32, String>>,
}
impl Title {
    fn validate_picture(&self, has_picture: bool) -> Result<()> {
        if !has_picture
            && self.streams.values().any(|attrs| {
                attrs
                    .get(&1)
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("video"))
                    || attrs.contains_key(&19)
            })
        {
            return Err(
                "The imported title is missing its video track. Output retained for review.".into(),
            );
        }
        Ok(())
    }
    fn label(&self) -> String {
        self.attributes
            .get(&2)
            .filter(|x| !x.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("Title {}", self.id + 1))
    }
    fn duration(&self) -> String {
        self.attributes.get(&9).cloned().unwrap_or_default()
    }
}
#[derive(Clone, Debug, Default)]
struct Scan {
    drives: Vec<(u32, String)>,
    disc: BTreeMap<u32, String>,
    titles: BTreeMap<u32, Title>,
}
fn fields(line: &str) -> Result<(&str, Vec<Value>)> {
    if line.len() > MAX_LINE {
        return Err("A disc-engine message exceeded its safety limit.".into());
    }
    let (tag, payload) = line.trim().split_once(':').ok_or("Not a robot record.")?;
    let values: Vec<Value> = serde_json::from_str(&format!("[{payload}]"))
        .map_err(|_| "The disc engine returned malformed automation data.")?;
    Ok((tag, values))
}
fn number(v: &[Value], i: usize) -> Option<u32> {
    v.get(i)?.as_u64().and_then(|x| x.try_into().ok())
}
fn string(v: &[Value], i: usize) -> Option<String> {
    v.get(i)?
        .as_str()
        .map(|s| s.chars().filter(|c| !c.is_control()).take(4096).collect())
}
impl Scan {
    fn accept(&mut self, tag: &str, v: &[Value]) -> Result<()> {
        match tag {
            "DRV" => {
                if let (Some(i), Some(name), Some(disc)) =
                    (number(v, 0), string(v, 4), string(v, 5))
                {
                    // Current engines use numeric states (including 0/2/999),
                    // not the booleans described by the older usage document.
                    // Named devices are real drives; unnamed entries are slots.
                    if i < 1024 && !name.trim().is_empty() {
                        let label = format!("{name}  {disc}").trim().to_owned();
                        if let Some(drive) = self.drives.iter_mut().find(|d| d.0 == i) {
                            drive.1 = label;
                        } else if self.drives.len() < 1024 {
                            self.drives.push((i, label));
                        }
                    }
                }
            }
            "CINFO" => {
                if let (Some(id), Some(value)) = (number(v, 0), string(v, 2)) {
                    self.disc.insert(id, value);
                    if self.disc.len() > 256 {
                        return Err("Disc metadata exceeds its safety limit.".into());
                    }
                }
            }
            "TINFO" => {
                if let (Some(id), Some(attr), Some(value)) =
                    (number(v, 0), number(v, 1), string(v, 3))
                {
                    if id >= 10000 {
                        return Err("The disc contains too many titles to review safely.".into());
                    }
                    let attrs = &mut self
                        .titles
                        .entry(id)
                        .or_insert_with(|| Title {
                            id,
                            ..Default::default()
                        })
                        .attributes;
                    attrs.insert(attr, value);
                    if attrs.len() > 256 {
                        return Err("Title metadata exceeds its safety limit.".into());
                    }
                }
            }
            "SINFO" => {
                if let (Some(title), Some(stream), Some(attr), Some(value)) =
                    (number(v, 0), number(v, 1), number(v, 2), string(v, 4))
                {
                    if title >= 10000 || stream >= 256 {
                        return Err("The disc track inventory exceeds its safety limit.".into());
                    }
                    let attrs = self
                        .titles
                        .entry(title)
                        .or_insert_with(|| Title {
                            id: title,
                            ..Default::default()
                        })
                        .streams
                        .entry(stream)
                        .or_default();
                    attrs.insert(attr, value);
                    if attrs.len() > 128 {
                        return Err("Track metadata exceeds its safety limit.".into());
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn fingerprint(&self) -> Result<String> {
        let bytes = serde_json::to_vec(&(&self.disc, &self.titles)).map_err(|e| e.to_string())?;
        crate::backend::hash_reader(&mut Cursor::new(bytes), &AtomicBool::new(false), |_| {})
    }
}
fn default_engine() -> PathBuf {
    for root in [
        std::env::var_os("ProgramFiles(x86)"),
        std::env::var_os("ProgramFiles"),
    ]
    .into_iter()
    .flatten()
    {
        let p = PathBuf::from(root).join("MakeMKV/makemkvcon64.exe");
        if ordinary(&p, false) {
            return p;
        }
    }
    PathBuf::new()
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
enum Operation {
    Import(u32),
    Backup { decrypt: bool },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Job {
    id: String,
    source: Source,
    fingerprint: String,
    label: String,
    operation: Operation,
    output: PathBuf,
    status: String,
    selected: bool,
    files: Vec<PathBuf>,
    bytes: u64,
}
#[derive(Clone, Serialize, Deserialize)]
struct Document {
    language: String,
    schema_version: u32,
    engine: PathBuf,
    jobs: Vec<Job>,
    #[serde(skip)]
    loaded_hash: Option<String>,
}
impl Default for Document {
    fn default() -> Self {
        Self {
            language: "en-GB".into(),
            schema_version: 1,
            engine: default_engine(),
            jobs: Vec::new(),
            loaded_hash: None,
        }
    }
}
fn validate(doc: &Document) -> Result<()> {
    if doc.language != "en-GB"
        || doc.schema_version != 1
        || doc.jobs.len() > 512
        || !doc.engine.as_os_str().is_empty() && !doc.engine.is_absolute()
    {
        return Err("The saved disc queue has an unsupported version or invalid settings. It has been retained unchanged.".into());
    }
    let mut ids = BTreeSet::new();
    for j in &doc.jobs {
        if !ids.insert(&j.id)
            || j.id.len() > 80
            || j.label.len() > 1024
            || j.fingerprint.len() != 64
            || !j.fingerprint.bytes().all(|x| x.is_ascii_hexdigit())
            || !j.output.is_absolute()
            || j.output.parent().is_none()
            || j.output.file_name().is_none()
            || j.output
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || j.files.len() > 20000
            || j.files.iter().any(|p| !p.starts_with(&j.output))
        {
            return Err(
                "The saved disc queue contains an invalid record and has been retained unchanged."
                    .into(),
            );
        }
    }
    Ok(())
}
fn document_path() -> Result<PathBuf> {
    Ok(crate::preferences::data_root()?.join("disc-tools-en-GB.json"))
}
struct QueueLease {
    _pins: Vec<fs::File>,
    _file: fs::File,
}
impl QueueLease {
    fn acquire(path: &Path) -> Result<Arc<Self>> {
        let parent = path
            .parent()
            .ok_or("The disc queue has no parent folder.")?;
        let pins = crate::preferences::pin_directories(parent, true)?
            .ok_or("Disc queue storage is unavailable.")?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(0x0020_0000)
            .open(parent.join(".disc-queue.lock"))
            .map_err(|_| {
                "The disc queue is in use by another EncBy window. Close that window or reload the saved queue later."
            })?;
        let m = file.metadata().map_err(|e| e.to_string())?;
        if !m.is_file() || m.file_attributes() & 0x400 != 0 || m.len() != 0 {
            return Err(
                "The disc queue lock is not an ordinary empty file. Existing data was retained."
                    .into(),
            );
        }
        Ok(Arc::new(Self {
            _pins: pins,
            _file: file,
        }))
    }
}
fn document_hash(bytes: &[u8]) -> Result<String> {
    crate::backend::hash_reader(&mut Cursor::new(bytes), &AtomicBool::new(false), |_| {})
}
fn load(path: &Path) -> Result<Document> {
    let Some(bytes) = crate::preferences::read_document_bytes(path, MAX_DOCUMENT)? else {
        return Ok(Document::default());
    };
    let mut doc: Document = serde_json::from_slice(&bytes)
        .map_err(|_| "The saved disc queue cannot be read. It has been retained unchanged.")?;
    validate(&doc)?;
    doc.loaded_hash = Some(document_hash(&bytes)?);
    for j in &mut doc.jobs {
        if j.status == "Running" {
            j.status = "Interrupted; review retained output before retrying".into();
        }
    }
    Ok(doc)
}
fn save(path: &Path, doc: &mut Document) -> Result<()> {
    validate(doc)?;
    let bytes = serde_json::to_vec_pretty(doc).map_err(|e| e.to_string())?;
    let expected = doc.loaded_hash.clone();
    crate::preferences::save_document_bytes(path, &bytes, MAX_DOCUMENT, |p| {
        let existing = crate::preferences::read_document_bytes(p, MAX_DOCUMENT)?;
        if let Some(b) = &existing {
            let old: Document = serde_json::from_slice(b)
                .map_err(|_| "The existing disc queue cannot be read; it has been retained.")?;
            validate(&old)?;
        }
        let found = existing.as_deref().map(document_hash).transpose()?;
        if found != expected {
            return Err("The saved disc queue changed outside this window. Reload the saved queue before continuing; existing progress was retained.".into());
        }
        Ok(())
    })?;
    doc.loaded_hash = Some(document_hash(&bytes)?);
    Ok(())
}
fn base_arguments() -> Vec<String> {
    [
        "--robot",
        "--noscan",
        "--cache=128",
        "--messages=-stdout",
        "--progress=-same",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}
fn arguments(
    source: &Source,
    operation: Option<&Operation>,
    output: Option<&Path>,
) -> Result<Vec<String>> {
    let mut args = base_arguments();
    match operation {
        None => args.extend(["info".into(), source.argument()?]),
        Some(Operation::Import(id)) => args.extend([
            "mkv".into(),
            source.argument()?,
            id.to_string(),
            output
                .ok_or("Choose an output folder.")?
                .to_string_lossy()
                .into_owned(),
        ]),
        Some(Operation::Backup { decrypt }) => {
            if !matches!(source, Source::Disc(_)) {
                return Err("This MakeMKV version only supports backups from physical discs. Use Import Titles for images and disc folders.".into());
            }
            if *decrypt {
                args.push("--decrypt".into());
            }
            args.extend([
                "backup".into(),
                source.argument()?,
                output
                    .ok_or("Choose an output folder.")?
                    .to_string_lossy()
                    .into_owned(),
            ]);
        }
    }
    Ok(args)
}
#[derive(Debug)]
struct RunResult {
    scan: Scan,
    backup_complete: bool,
}
// A panic or failed reader allocation must not leave the engine owning a drive.
fn run(
    engine: &Path,
    args: &[String],
    cancel: &AtomicBool,
    mut progress: impl FnMut(f32, String),
) -> Result<RunResult> {
    if cancel.load(Ordering::Acquire) {
        return Err("Stopped safely. Originals and partial output were retained.".into());
    }
    if !ordinary(engine, false) {
        return Err("MakeMKV is not available. Select its installed console engine in App Settings > Install & Setup > Disc Engine.".into());
    }
    let mut child = crate::owned_process::OwnedProcess::spawn(
        Command::new(engine)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        0x08000000 | 0x00004000,
    )?;
    let (tx, rx) = mpsc::sync_channel(64);
    let mut readers = Vec::new();
    for pipe in [
        child
            .take_stdout()
            .map(|x| Box::new(x) as Box<dyn Read + Send>),
        child
            .take_stderr()
            .map(|x| Box::new(x) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let tx = tx.clone();
        readers.push(thread::spawn(move || {
            let mut reader = BufReader::new(pipe);
            loop {
                let mut line = Vec::new();
                let result = Read::by_ref(&mut reader)
                    .take((MAX_LINE + 1) as u64)
                    .read_until(b'\n', &mut line);
                match result {
                    Ok(0) => break,
                    Ok(_) if line.len() <= MAX_LINE => {
                        if tx
                            .send(Ok(String::from_utf8_lossy(&line).into_owned()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => {
                        let _ = tx.send(Err(
                            "The disc engine returned an oversized or unreadable message."
                                .to_string(),
                        ));
                        break;
                    }
                }
            }
        }));
    }
    drop(tx);
    let mut scan = Scan::default();
    let mut recent = std::collections::VecDeque::new();
    let mut complete = false;
    let mut backup_failed = false;
    let mut status = None;
    let mut last = Instant::now();
    let mut failure = None;
    let mut metadata_bytes = 0usize;
    let mut exited_at = None;
    loop {
        if cancel.load(Ordering::Acquire) {
            failure =
                Some("Stopped safely. Originals and any partial output were retained.".to_owned());
            break;
        }
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(Ok(line)) => {
                last = Instant::now();
                if let Ok((tag, v)) = fields(&line) {
                    if matches!(tag, "CINFO" | "TINFO" | "SINFO") {
                        metadata_bytes = metadata_bytes.saturating_add(line.len());
                        if metadata_bytes > 8 * 1024 * 1024 {
                            failure = Some("Disc metadata exceeds the supported size.".into());
                            break;
                        }
                    }
                    if let Err(e) = scan.accept(tag, &v) {
                        failure = Some(e);
                        break;
                    }
                    match tag {
                        "PRGV" => {
                            if let (Some(cur), Some(max)) = (
                                v.get(1).and_then(Value::as_f64),
                                v.get(2).and_then(Value::as_f64),
                            ) && cur.is_finite()
                                && max.is_finite()
                                && max > 0.0
                            {
                                progress(
                                    (cur / max).clamp(0.0, 1.0) as f32,
                                    "Processing disc".into(),
                                );
                            }
                        }
                        "PRGC" | "PRGT" => {
                            if let Some(s) = string(&v, 2) {
                                progress(-1.0, s);
                            }
                        }
                        "MSG" => {
                            if matches!(number(&v, 0), Some(5070 | 5081)) {
                                complete = true;
                            }
                            if matches!(number(&v, 0), Some(5069 | 5079 | 5080 | 5082)) {
                                backup_failed = true;
                            }
                            if let Some(s) = string(&v, 3) {
                                if recent.len() == 8 {
                                    recent.pop_front();
                                }
                                recent.push_back(s);
                            }
                        }
                        _ => {}
                    }
                } else if !line.trim().is_empty() {
                    if recent.len() == 8 {
                        recent.pop_front();
                    }
                    recent.push_back(line.chars().take(1000).collect());
                }
            }
            Ok(Err(e)) => {
                failure = Some(e);
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                exited_at.get_or_insert_with(Instant::now);
            }
            Ok(None) => {}
            Err(e) => {
                failure = Some(format!("Read disc-engine state: {e}"));
                break;
            }
        }
        if exited_at.is_some_and(|at: Instant| at.elapsed() > Duration::from_secs(2)) {
            failure = Some("The disc engine closed but its output streams did not finish. Partial output was retained.".into());
            break;
        }
        if last.elapsed() > Duration::from_secs(600) {
            failure = Some(
                "No disc-engine response for 10 minutes. Partial output was retained for review."
                    .into(),
            );
            break;
        }
    }
    if failure.is_some() {
        child.terminate_tree();
    } else if status.is_none() {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(s)) => {
                    status = Some(s);
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        if status.is_none() {
            child.terminate_tree();
            failure =
                Some("The disc engine did not close cleanly. Partial output was retained.".into());
        }
    }
    // Kill descendants even when the direct child exited successfully. This
    // releases inherited pipe handles before joining blocking pipe readers.
    child.terminate_tree();
    drop(rx);
    for reader in readers {
        let _ = reader.join();
    }
    if let Some(e) = failure {
        return Err(e);
    }
    if !status.is_some_and(|s| s.success()) {
        return Err(format!(
            "Disc engine failed. {}",
            recent.into_iter().collect::<Vec<_>>().join("\n")
        ));
    }
    Ok(RunResult {
        scan,
        backup_complete: complete && !backup_failed,
    })
}
fn fresh_id() -> String {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:032x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            ^ SEQ.fetch_add(1, Ordering::Relaxed) as u128
    )
}
fn contained(child: &Path, parent: &Path) -> bool {
    let parts = |p: &Path| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
    };
    parts(child).starts_with(&parts(parent))
}
// Resolve the existing ancestor before appending missing output components.
// This handles drive aliases without creating folders during validation.
fn resolved_destination(path: &Path) -> Result<PathBuf> {
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(
                    ancestor
                        .file_name()
                        .ok_or("The output has no existing parent.")?
                        .to_os_string(),
                );
                ancestor = ancestor
                    .parent()
                    .ok_or("The output has no existing parent.")?;
            }
            Err(e) => return Err(format!("Inspect disc output: {e}")),
        }
    }
    let mut resolved =
        fs::canonicalize(ancestor).map_err(|e| format!("Resolve disc output: {e}"))?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}
fn pinned_source(source: &Source) -> Result<(Source, Vec<fs::File>)> {
    match source {
        Source::Disc(_) => Ok((source.clone(), Vec::new())),
        Source::Image(path) | Source::Folder(path) => {
            source.argument()?;
            let resolved =
                fs::canonicalize(path).map_err(|e| format!("Resolve disc source: {e}"))?;
            let folder = if matches!(source, Source::Folder(_)) {
                resolved.as_path()
            } else {
                resolved
                    .parent()
                    .ok_or("The source has no parent folder.")?
            };
            let pins = crate::preferences::pin_directories(folder, false)?
                .ok_or("The source is unavailable.")?;
            let source = if matches!(source, Source::Folder(_)) {
                Source::Folder(resolved)
            } else {
                Source::Image(resolved)
            };
            Ok((source, pins))
        }
    }
}
fn process_job(
    engine: &Path,
    job: &Job,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(f32, String),
) -> Result<(Vec<PathBuf>, u64)> {
    let (source, _source_pins) = pinned_source(&job.source)?;
    let scan = run(
        engine,
        &arguments(&source, None, None)?,
        cancelled,
        &mut progress,
    )?
    .scan;
    if !scan
        .fingerprint()
        .is_ok_and(|fingerprint| fingerprint == job.fingerprint)
    {
        return Err("The source disc or title inventory changed. Read Titles and queue a new job for this source.".into());
    }
    if cancelled.load(Ordering::Acquire) {
        return Err("Stopped safely. Originals and partial output were retained.".into());
    }

    let parent = job
        .output
        .parent()
        .ok_or("The output has no parent folder.")?;
    if let Source::Folder(folder) = &source
        && contained(&resolved_destination(&job.output)?, folder)
    {
        return Err("Choose an output outside the source disc folder.".into());
    }
    let _pins =
        crate::preferences::pin_directories(parent, true)?.ok_or("The output is unavailable.")?;
    if fs::symlink_metadata(&job.output).is_ok() {
        return Err(
            "The output already exists. It was retained; retry into a new destination.".into(),
        );
    }
    fs::create_dir(&job.output).map_err(|error| format!("Create disc output: {error}"))?;
    let _output_pins = crate::preferences::pin_directories(&job.output, false)?
        .ok_or("The output disappeared.")?;

    progress(0.0, "Importing disc content".into());
    let result = run(
        engine,
        &arguments(&source, Some(&job.operation), Some(&job.output))?,
        cancelled,
        progress,
    )?;
    let files = output_files(&job.output, cancelled)?;
    if files.is_empty() {
        return Err("The disc engine produced no non-empty output. Review its licence, source readability and engine settings.".into());
    }
    match job.operation {
        Operation::Import(title) => {
            let videos: Vec<_> = files.into_iter()
                .filter(|(path,_)| path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("mkv")))
                .collect();
            let [(video,bytes)] = videos.as_slice() else {
                return Err("Expected one imported title. The output was retained for review.".into());
            };
            let info = crate::media_engine::probe_cancellable(video,cancelled)?;
            if cancelled.load(Ordering::Acquire){return Err("Disc verification stopped.".into());}
            if let Some(source)=scan.titles.get(&title) {source.validate_picture(!info.video_streams.is_empty())?;}
            let expected = scan.titles.get(&title)
                .and_then(|title| title.attributes.get(&9))
                .and_then(|value| duration(value));
            if expected.is_some_and(|seconds| info.duration + 2.0 < seconds * 0.99) {
                return Err("The imported title is shorter than the source duration. The output was retained for review.".into());
            }
            if info.duration <= 0.0 || info.tracks.is_empty() {
                return Err("The imported title has no readable media. Output was retained.".into());
            }
            Ok((vec![video.clone()],*bytes))
        }
        Operation::Backup { .. } if result.backup_complete => {
            let bytes=files.iter().try_fold(0u64,|sum,(_,length)|sum.checked_add(*length)).ok_or("Disc output size overflow.")?;
            Ok((Vec::new(),bytes))
        },
        Operation::Backup { .. } => Err("The engine did not confirm backup completion. The copy was retained for review and is not marked complete.".into()),
    }
}

fn output_files(root: &Path, cancelled: &AtomicBool) -> Result<Vec<(PathBuf, u64)>> {
    let mut dirs = vec![root.to_path_buf()];
    let mut files = Vec::new();
    let mut count = 0;
    while let Some(dir) = dirs.pop() {
        if cancelled.load(Ordering::Acquire) {
            return Err("Disc verification stopped.".into());
        }
        for entry in fs::read_dir(&dir).map_err(|e| e.to_string())? {
            if cancelled.load(Ordering::Acquire) {
                return Err("Disc verification stopped.".into());
            }
            let entry = entry.map_err(|e| e.to_string())?;
            let m = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            count += 1;
            if count > 20000 || m.file_attributes() & 0x400 != 0 {
                return Err(
                    "The output contains links or too many entries; review it before use.".into(),
                );
            }
            if m.is_dir() {
                dirs.push(entry.path());
            } else if m.is_file() && m.len() > 0 {
                files.push((entry.path(), m.len()));
            }
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Err("Disc verification stopped.".into());
    }
    Ok(files)
}
enum Event {
    Loaded(Result<(Document, Option<Arc<QueueLease>>)>),
    Scanned(Result<Scan>),
    Saved(Result<Document>),
    Row(Job),
    Progress(f32, String),
    Finished(Document, bool, usize),
    Error(String),
    Picked(Option<PathBuf>, u8),
}
struct Worker {
    rx: mpsc::Receiver<Event>,
    cancel: Arc<AtomicBool>,
    stop_after: Arc<AtomicBool>,
    processing: bool,
}
pub struct DiscUi {
    document: Option<Document>,
    lease: Option<Arc<QueueLease>>,
    worker: Option<Worker>,
    source: Option<Source>,
    scan: Option<Scan>,
    chosen: BTreeSet<u32>,
    output: String,
    decrypt: bool,
    progress: f32,
    stage: String,
    error: Option<String>,
    completion: Option<bool>,
    pub revision: u64,
    pub(crate) work_generation: u64,
    table: crate::ui_table::TableState,
    reveal_output: Option<PathBuf>,
    open: crate::open_actions::OpenTask,
    review: Option<PathBuf>,
    persistent: bool,
}
impl Drop for DiscUi {
    fn drop(&mut self) {
        self.stop();
    }
}
#[cfg(test)]
mod activity_state_tests {
    use super::*;
    #[test]
    fn grouped_context_remains_compact_with_a_long_failure() {
        let ctx = egui::Context::default();
        let mut disc = DiscUi::new(false);
        let output = PathBuf::from("X:/synthetic-disc-output");
        let mut doc = Document {
            engine: PathBuf::new(),
            ..Default::default()
        };
        doc.jobs.push(Job {
            id: "fixture".into(),
            source: Source::Disc(0),
            fingerprint: "a".repeat(64),
            label: "Example title".into(),
            operation: Operation::Import(0),
            output: output.clone(),
            status: format!("Failed: {}", "Decoder details ".repeat(500)),
            selected: false,
            files: Vec::new(),
            bytes: 0,
        });
        disc.document = Some(doc);
        assert!(disc.reveal_job(&output));
        assert_eq!(disc.reveal_output.as_ref(), Some(&output));
        assert!(!disc.document.as_ref().unwrap().jobs[0].selected);
        let mut height = 0.0;
        let rendered = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(480.0, 360.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let top = ui.cursor().top();
                    disc.context(ui, &output, false);
                    height = ui.cursor().top() - top;
                });
            },
        );
        assert!(
            height < 300.0,
            "Long diagnostics must not turn the context menu into a scrolling report: {height}"
        );
        for label in ["Selection", "Processing", "Open", "Queue Management"] {
            assert!(rendered.shapes.iter().any(|shape|matches!(&shape.shape,egui::Shape::Text(text) if text.galley.job.text==label)),"Missing context group: {label}");
        }
    }
    #[test]
    fn stop_after_title_is_a_cancellable_request_not_a_paused_worker() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut ui = DiscUi::new(false);
        ui.worker = Some(Worker {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            stop_after: Arc::new(AtomicBool::new(false)),
            processing: true,
        });
        ui.pause();
        assert!(ui.processing());
        assert!(ui.stop_pending());
        ui.resume();
        assert!(ui.processing());
        assert!(!ui.stop_pending());
        ui.worker.as_mut().unwrap().processing = false;
        ui.pause();
        assert!(
            !ui.stop_pending(),
            "A picker or scan cannot be paused as a title import"
        );
    }
}
impl DiscUi {
    pub fn new(persistent: bool) -> Self {
        Self {
            document: None,
            lease: None,
            worker: None,
            source: None,
            scan: None,
            chosen: BTreeSet::new(),
            output: String::new(),
            decrypt: false,
            progress: 0.0,
            stage: "Ready".into(),
            error: None,
            completion: None,
            revision: 0,
            work_generation: 0,
            table: Default::default(),
            reveal_output: None,
            open: Default::default(),
            review: None,
            persistent,
        }
    }
    pub fn busy(&self) -> bool {
        self.worker.is_some()
    }
    pub fn processing(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.processing)
    }
    pub fn stop(&mut self) {
        if let Some(w) = &self.worker {
            w.cancel.store(true, Ordering::Release);
        }
    }
    pub fn pause(&mut self) {
        if let Some(w) = &self.worker {
            w.stop_after.store(true, Ordering::Release);
        }
    }
    pub fn resume(&mut self) {
        if let Some(w) = &self.worker {
            w.stop_after.store(false, Ordering::Release);
        }
    }
    pub fn status(&self) -> String {
        self.stage.clone()
    }
    pub fn stop_pending(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|w| w.processing && w.stop_after.load(Ordering::Acquire))
    }
    pub fn take_completion(&mut self) -> Option<bool> {
        self.completion.take()
    }
    pub fn take_review(&mut self) -> Option<PathBuf> {
        self.review.take()
    }
    pub(crate) fn request_review(&mut self, path: PathBuf) {
        self.review = Some(path);
    }
    pub fn count(&self, remaining: bool) -> usize {
        self.document
            .as_ref()
            .map(|d| {
                d.jobs
                    .iter()
                    .filter(|j| !remaining || !j.status.starts_with("Complete"))
                    .count()
            })
            .unwrap_or(0)
    }
    pub fn snapshot(&self) -> Vec<(PathBuf, u64, String, String)> {
        self.document
            .as_ref()
            .map(|d| {
                d.jobs
                    .iter()
                    .map(|j| {
                        (
                            j.output.clone(),
                            j.bytes,
                            if matches!(j.operation, Operation::Import(_)) {
                                "Disc Import".into()
                            } else {
                                "Disc Backup".into()
                            },
                            j.status.clone(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn reveal_job(&mut self, output: &Path) -> bool {
        if !self.owns(output) {
            return false;
        }
        self.reveal_output = Some(output.to_owned());
        true
    }

    pub fn owns(&self, p: &Path) -> bool {
        self.document
            .as_ref()
            .is_some_and(|d| d.jobs.iter().any(|j| j.output == p))
    }
    #[cfg(test)]
    pub fn locations(&self, p: &Path) -> Option<(PathBuf, PathBuf)> {
        let j = self
            .document
            .as_ref()?
            .jobs
            .iter()
            .find(|j| j.output == p)?;
        Some((j.source.location()?, j.output.clone()))
    }
    fn spawn(
        &mut self,
        processing: bool,
        work: impl FnOnce(mpsc::SyncSender<Event>, Arc<AtomicBool>, Arc<AtomicBool>) + Send + 'static,
    ) {
        if self.busy() {
            return;
        }
        let (tx, rx) = mpsc::sync_channel(64);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop_after = Arc::new(AtomicBool::new(false));
        self.work_generation = self.work_generation.wrapping_add(1);
        self.worker = Some(Worker {
            rx,
            cancel: cancel.clone(),
            stop_after: stop_after.clone(),
            processing,
        });
        self.error = None;
        let lease = self.lease.clone();
        thread::spawn(move || {
            let _lease = lease;
            let fallback = tx.clone();
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(tx, cancel, stop_after)
            }))
            .is_err()
            {
                let _=fallback.send(Event::Error("The disc task stopped unexpectedly. Sources and partial outputs were retained.".into()));
            }
        });
    }
    fn persist(&mut self, mut doc: Document) {
        self.stage = "Saving disc queue".into();
        let persistent = self.persistent;
        self.spawn(false, move |tx, _, _| {
            let result = if persistent {
                document_path().and_then(|p| save(&p, &mut doc))
            } else {
                Ok(())
            };
            let _ = tx.send(Event::Saved(result.map(|_| doc)));
        });
    }
    pub fn poll(&mut self, ctx: &egui::Context) {
        if self.persistent {
            self.ensure_loaded();
        }
        if let Some(r) = self.open.poll()
            && let Err(e) = r
        {
            self.error = Some(e);
        }
        let mut disconnected = false;
        let mut events = Vec::new();
        if let Some(w) = &self.worker {
            for _ in 0..128 {
                match w.rx.try_recv() {
                    Ok(e) => events.push(e),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        let mut terminal = false;
        for event in events {
            match event {
                Event::Loaded(r) => {
                    match r {
                        Ok((d, lease)) => {
                            self.document = Some(d);
                            self.lease = lease;
                        }
                        Err(e) => self.error = Some(e),
                    }
                    self.worker = None;
                    terminal = true;
                    self.stage = "Disc queue ready".into();
                    self.revision += 1;
                }
                Event::Saved(r) => {
                    match r {
                        Ok(d) => self.document = Some(d),
                        Err(e) => self.error = Some(e),
                    }
                    self.worker = None;
                    terminal = true;
                    self.stage = "Disc queue ready".into();
                    self.revision += 1;
                }
                Event::Scanned(r) => {
                    match r {
                        Ok(scan) => {
                            self.chosen = scan.titles.keys().copied().collect();
                            self.stage = if scan.titles.is_empty() {
                                format!("{} detected drives", scan.drives.len())
                            } else {
                                format!("{} titles found", scan.titles.len())
                            };
                            self.scan = Some(scan);
                        }
                        Err(e) => self.error = Some(e),
                    }
                    self.worker = None;
                    terminal = true;
                }
                Event::Progress(p, s) => {
                    if p >= 0.0 {
                        self.progress = p;
                    }
                    self.stage = s;
                }
                Event::Row(row) => {
                    if row.status == "Running" {
                        self.progress = 0.0;
                        self.stage = "Checking disc source".into();
                    }
                    if let Some(d) = &mut self.document
                        && let Some(j) = d.jobs.iter_mut().find(|j| j.id == row.id)
                    {
                        *j = row;
                    }
                    self.revision += 1;
                }
                Event::Finished(d, natural, failed) => {
                    self.document = Some(d);
                    self.worker = None;
                    terminal = true;
                    self.completion = Some(natural);
                    self.stage = if !natural {
                        "Disc queue stopped safely".into()
                    } else if failed > 0 {
                        format!(
                            "Disc queue finished with {failed} failed job(s). Review the queue for details."
                        )
                    } else {
                        "Disc queue complete".into()
                    };
                    self.revision += 1;
                }
                Event::Error(e) => {
                    if let Some(d) = &mut self.document {
                        for j in &mut d.jobs {
                            if j.status == "Running" {
                                j.status =
                                    "Interrupted; review retained output before retrying".into();
                                j.selected = false;
                            }
                        }
                    }
                    self.revision += 1;
                    self.worker = None;
                    terminal = true;
                    self.error = Some(e);
                }
                Event::Picked(p, kind) => {
                    self.worker = None;
                    terminal = true;
                    if let Some(p) = p {
                        match kind {
                            0 => {
                                self.source = Some(Source::Image(p));
                                self.scan = None;
                            }
                            1 => {
                                self.source = Some(Source::Folder(p));
                                self.scan = None;
                            }
                            2 => self.output = p.to_string_lossy().into_owned(),
                            3 => {
                                if let Some(mut d) = self.document.clone() {
                                    d.engine = p;
                                    self.persist(d);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if disconnected && !terminal && self.worker.is_some() {
            self.worker = None;
            self.error = Some(
                "The disc task ended without a result. Review the queue before retrying.".into(),
            );
        }
        if self.busy() || self.open.is_pending() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
    fn ensure_loaded(&mut self) {
        if self.document.is_none() && !self.busy() && self.error.is_none() {
            let persistent = self.persistent;
            let current_lease = self.lease.clone();
            self.spawn(false, move |tx, _, _| {
                let result = if persistent {
                    document_path().and_then(|p| {
                        let lease = match current_lease {
                            Some(lease) => lease,
                            None => QueueLease::acquire(&p)?,
                        };
                        Ok((load(&p)?, Some(lease)))
                    })
                } else {
                    Ok((Document::default(), None))
                };
                let _ = tx.send(Event::Loaded(result));
            });
        }
    }
    pub(crate) fn reload_saved_queue(&mut self) {
        if !self.busy() {
            self.document = None;
            self.error = None;
            self.ensure_loaded();
        }
    }
    fn scan(&mut self, drives: bool) {
        let Some(doc) = &self.document else {
            return;
        };
        let engine = doc.engine.clone();
        let source = if drives {
            Some(Source::Disc(9999))
        } else {
            self.source.clone()
        };
        let Some(source) = source else {
            self.error = Some("Choose a source first.".into());
            return;
        };
        self.scan = None;
        self.chosen.clear();
        self.stage = "Reading disc information".into();
        self.spawn(false, move |tx, cancel, _| {
            let args = if drives {
                let mut a = base_arguments();
                a.extend(["info".into(), "disc:9999".into()]);
                Ok(a)
            } else {
                arguments(&source, None, None)
            };
            let result = args
                .and_then(|a| {
                    run(&engine, &a, &cancel, |p, s| {
                        let _ = tx.try_send(Event::Progress(p, s));
                    })
                })
                .map(|r| r.scan);
            let _ = tx.send(Event::Scanned(result));
        });
    }
    fn pick(&mut self, kind: u8) {
        self.spawn(false, move |tx, _, _| {
            let p = match kind {
                0 => rfd::FileDialog::new()
                    .set_title("Choose Disc Image")
                    .add_filter("Disc image", &["iso"])
                    .pick_file(),
                1 => rfd::FileDialog::new()
                    .set_title("Choose Disc Folder")
                    .pick_folder(),
                2 => rfd::FileDialog::new()
                    .set_title("Choose Disc Output")
                    .pick_folder(),
                _ => rfd::FileDialog::new()
                    .set_title("Choose MakeMKV Console Engine")
                    .add_filter("Application", &["exe"])
                    .pick_file(),
            };
            let _ = tx.send(Event::Picked(p, kind));
        });
    }
    fn add(&mut self, backup: bool) -> Result<()> {
        let source = self
            .source
            .clone()
            .ok_or("Choose and scan a source first.")?;
        let scan = self
            .scan
            .as_ref()
            .filter(|s| !s.titles.is_empty())
            .ok_or("Scan the selected source first.")?;
        let fingerprint = scan.fingerprint()?;
        let base = PathBuf::from(self.output.trim());
        if !base.is_absolute()
            || base
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(
                "Choose an absolute output folder without parent-directory shortcuts.".into(),
            );
        }
        let mut doc = self.document.clone().ok_or("Load disc settings first.")?;
        let operations: Vec<_> = if backup {
            if !matches!(source, Source::Disc(_)) {
                return Err(
                    "Backups require a physical disc. Use Import Titles for images and folders."
                        .into(),
                );
            }
            vec![(
                "Disc Backup".into(),
                Operation::Backup {
                    decrypt: self.decrypt,
                },
            )]
        } else {
            self.chosen
                .iter()
                .filter_map(|id| {
                    scan.titles
                        .get(id)
                        .map(|t| (t.label(), Operation::Import(*id)))
                })
                .collect()
        };
        if operations.is_empty() {
            return Err("Select at least one title.".into());
        }
        if doc.jobs.len() + operations.len() > 512 {
            return Err("The disc queue is full. Clear completed entries first.".into());
        }
        for (label, operation) in operations {
            let id = fresh_id();
            let output = base.join(format!(
                "{}-{}",
                safe_leaf(&format!("{} {}", source.label(), label)),
                &id[20..]
            ));
            if let Source::Folder(p) = &source
                && contained(&output, p)
            {
                return Err("Choose an output outside the source disc folder.".into());
            }
            doc.jobs.push(Job {
                id,
                source: source.clone(),
                fingerprint: fingerprint.clone(),
                label,
                operation,
                output,
                status: "Ready".into(),
                selected: true,
                files: Vec::new(),
                bytes: 0,
            });
        }
        self.persist(doc);
        Ok(())
    }
    fn start(&mut self) {
        let Some(mut doc) = self.document.clone() else {
            return;
        };
        if !doc.jobs.iter().any(|j| j.selected && j.status == "Ready") {
            return;
        }
        let persistent = self.persistent;
        self.progress = 0.0;
        self.stage = "Checking disc queue".into();
        self.spawn(true, move |tx, cancel, stop_after| {
            let result = (|| -> Result<(bool, usize)> {
                let path = persistent.then(document_path).transpose()?;
                let persist = |document: &mut Document| match &path {
                    Some(path) => save(path, document),
                    None => Ok(()),
                };
                let mut attempted = false;
                let mut failed = 0;
                for index in 0..doc.jobs.len() {
                    if !doc.jobs[index].selected || doc.jobs[index].status != "Ready" {
                        continue;
                    }
                    if cancel.load(Ordering::Acquire) || stop_after.load(Ordering::Acquire) {
                        break;
                    }
                    doc.jobs[index].status = "Running".into();
                    persist(&mut doc)?;
                    let _ = tx.send(Event::Row(doc.jobs[index].clone()));
                    let result =
                        process_job(&doc.engine, &doc.jobs[index], &cancel, |percent, stage| {
                            let _ = tx.try_send(Event::Progress(percent, stage));
                        });
                    let job = &mut doc.jobs[index];
                    match result {
                        _ if cancel.load(Ordering::Acquire) => {
                            job.status = "Interrupted; partial output retained if present".into();
                        }
                        Ok((files, bytes)) => {
                            job.bytes = bytes;
                            job.files = files;
                            job.status = "Complete; review output".into();
                        }
                        Err(reason) => {
                            failed += 1;
                            job.status = format!(
                                "Failed: {}",
                                reason.chars().take(4096).collect::<String>()
                            );
                        }
                    }
                    job.selected = false;
                    attempted = true;
                    persist(&mut doc)?;
                    let _ = tx.send(Event::Row(doc.jobs[index].clone()));
                    if cancel.load(Ordering::Acquire) || stop_after.load(Ordering::Acquire) {
                        break;
                    }
                }
                let natural = attempted
                    && !cancel.load(Ordering::Acquire)
                    && !stop_after.load(Ordering::Acquire);
                Ok((natural, failed))
            })();
            let event = match result {
                Ok((natural, failed)) => Event::Finished(doc, natural, failed),
                Err(reason) => Event::Error(format!(
                    "Disc queue stopped to preserve recovery data: {reason}"
                )),
            };
            let _ = tx.send(event);
        });
    }
    pub fn activity(&self, ui: &mut egui::Ui) {
        ui.label(&self.stage);
        if self.busy() {
            ui.add(egui::ProgressBar::new(self.progress.clamp(0.0, 1.0)));
            if self.stop_pending() {
                ui.weak("Stopping after the current title. Progress is saved automatically.");
            }
        }
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
    }
    pub fn settings_ui(&mut self, ui: &mut egui::Ui) {
        self.ensure_loaded();
        egui::CollapsingHeader::new("Disc Engine").open(crate::settings_browser::reveal(ui,"Disc Engine")).show(ui,|ui|{
            if let Some(doc)=&self.document{ui.label(if doc.engine.as_os_str().is_empty(){"MakeMKV not detected".into()}else{format!("MakeMKV: {}",doc.engine.display())});}
            ui.add_enabled_ui(self.document.is_some()&&!self.busy(),|ui|{
                if ui.button("Choose Installed Engine…").clicked(){self.pick(3);}
                if ui.button("Open MakeMKV").on_hover_text("Open the installed application for registration, preferences and advanced track profiles.\nNo registration details are copied into EncBy.").clicked()
                    && let Some(parent)=self.document.as_ref().and_then(|d|d.engine.parent()){self.error=self.open.start(parent.join("makemkv.exe")).err();}
            });
            if let Some(error)=&self.error{ui.colored_label(ui.visuals().error_fg_color,error);}
            if self.error.is_some()&&ui.add_enabled(!self.busy(),egui::Button::new("Reload Saved Disc Queue")).clicked(){self.reload_saved_queue();}
            ui.small("Optional, separately installed software. MakeMKV licensing and compatibility requirements continue to apply.");
            ui.hyperlink_to("MakeMKV developer documentation","https://www.makemkv.com/developers/");
        });
    }
    pub fn show(&mut self, ui: &mut egui::Ui, blocked: bool) {
        self.ensure_loaded();
        if !self.busy() && self.error.is_some() && ui.button("Reload Saved Disc Queue").clicked() {
            self.reload_saved_queue();
        }
        let enabled = !blocked && !self.busy() && self.document.is_some();
        ui.add_enabled_ui(enabled,|ui|{
   ui.horizontal_wrapped(|ui| {
       if ui.button("Find Drives").clicked() {
           self.scan(true);
       }
       if ui.button("Choose Image…").clicked() {
           self.pick(0);
       }
       if ui.button("Choose Disc Folder…").clicked() {
           self.pick(1);
       }
   });
   if let Some(scan)=&self.scan{let drives=scan.drives.clone();for(index,label)in drives{if ui.selectable_label(self.source==Some(Source::Disc(index)),label).clicked(){self.source=Some(Source::Disc(index));self.scan=None;}}}
   ui.horizontal_wrapped(|ui|{ui.label(self.source.as_ref().map(Source::label).unwrap_or_else(||"No source selected".into()));if ui.add_enabled(self.source.is_some(),egui::Button::new("Read Titles")).clicked(){self.scan(false);}});
   ui.label("Output");ui.horizontal(|ui|{ui.add(egui::TextEdit::singleline(&mut self.output).desired_width((ui.available_width()-85.0).max(60.0)));if ui.button("Choose…").clicked(){self.pick(2);}});
   if let Some(scan)=&self.scan&& !scan.titles.is_empty(){ui.horizontal_wrapped(|ui|{let all=self.chosen.len()==scan.titles.len();if ui.button(if all{"Select None"}else{"Select All"}).clicked(){self.chosen=if all{BTreeSet::new()}else{scan.titles.keys().copied().collect()};}ui.label(format!("{} selected · {} titles",self.chosen.len(),scan.titles.len()));});egui::ScrollArea::vertical().id_salt("disc-title-list").max_height(260.0).show(ui,|ui|{for(id,t)in &scan.titles{let mut selected=self.chosen.contains(id);if ui.add(Checkbox::new(&mut selected,format!("{} · {}",t.label(),t.duration()))).changed(){if selected{self.chosen.insert(*id);}else{self.chosen.remove(id);}}egui::CollapsingHeader::new(format!("Tracks ({})",t.streams.len())).id_salt(("disc-tracks",id)).show(ui,|ui|{for attrs in t.streams.values(){let summary=[1,6,4].iter().filter_map(|id|attrs.get(id)).cloned().collect::<Vec<_>>().join(" · ");ui.label(if summary.is_empty(){"Track metadata unavailable".into()}else{summary}).on_hover_text(attrs.iter().map(|(id,value)|format!("{id}: {value}")).collect::<Vec<_>>().join("\n"));}});}});}
   ui.horizontal_wrapped(|ui| {
       if ui.button("Queue Selected Titles")
           .on_hover_text("Lossless import through MakeMKV. Its track-selection preferences apply. Review imported tracks in Audio & Subtitles before compression.")
           .clicked()
       {
           self.error = self.add(false).err();
       }
       if ui.add_enabled(matches!(self.source, Some(Source::Disc(_))), egui::Button::new("Queue Disc Backup")).clicked() {
           self.error = self.add(true).err();
       }
       ui.add(Checkbox::new(&mut self.decrypt, "Decrypt Backup"))
           .on_hover_text("Request MakeMKV's supported decrypted backup. Off preserves the disc protection. Physical-disc backups only.");
   });
  });
        self.activity(ui);
        ui.small("Import preserves quality using MakeMKV's track selections. Omitted tracks cannot be restored during later review.").on_hover_text("Review and reorder imported tracks in Audio & Subtitles, then use Compression for smaller output. Sources are never moved, changed or deleted. Every operation uses a new output folder created only when processing starts. Stopped or failed output is retained. Imports are checked for readable metadata, not a full integrity decode. Firmware and registration remain in MakeMKV.");
    }
    pub fn context(&mut self, ui: &mut egui::Ui, output: &Path, blocked: bool) {
        let Some(d) = self.document.clone() else {
            return;
        };
        let Some(row) = d.jobs.iter().find(|j| j.output == output).cloned() else {
            return;
        };
        ui.label(&row.label);
        ui.separator();
        ui.menu_button("Selection", |ui| {
            if ui
                .add_enabled(
                    !blocked && !self.busy(),
                    egui::Button::new("Select This Item Only"),
                )
                .clicked()
            {
                let mut doc = d.clone();
                for j in &mut doc.jobs {
                    j.selected = j.id == row.id;
                }
                self.persist(doc);
                ui.close();
            }
            let all = d
                .jobs
                .iter()
                .filter(|j| j.status == "Ready")
                .all(|j| j.selected);
            if ui
                .add_enabled(
                    !blocked && !self.busy(),
                    egui::Button::new(if all {
                        "Select None"
                    } else {
                        "Select All Ready"
                    }),
                )
                .clicked()
            {
                let mut doc = d.clone();
                for j in &mut doc.jobs {
                    j.selected = !all && j.status == "Ready";
                }
                self.persist(doc);
                ui.close();
            }
        });
        ui.menu_button("Processing", |ui| {
            if ui
                .add_enabled(
                    !blocked && !self.busy() && row.status == "Ready",
                    egui::Button::new("Process Selected"),
                )
                .clicked()
            {
                self.start();
                ui.close();
            }
            if ui
                .add_enabled(
                    self.processing(),
                    egui::Button::new(if self.stop_pending() {
                        "Cancel Stop After Title"
                    } else {
                        "Stop After Current Title"
                    }),
                )
                .clicked()
            {
                if self.stop_pending() {
                    self.resume();
                } else {
                    self.pause();
                }
                ui.close();
            }
            if ui
                .add_enabled(self.busy(), egui::Button::new("Stop Disc Task"))
                .clicked()
            {
                self.stop();
                ui.close();
            }
            if ui
                .add_enabled(
                    !blocked
                        && !self.busy()
                        && (row.status.starts_with("Failed")
                            || row.status.starts_with("Interrupted")),
                    egui::Button::new("Retry In New Destination"),
                )
                .clicked()
            {
                let mut doc = d.clone();
                let j = doc.jobs.iter_mut().find(|j| j.id == row.id).unwrap();
                let id = fresh_id();
                j.output = j.output.parent().unwrap().join(format!(
                    "{}-{}",
                    safe_leaf(&j.label),
                    &id[20..]
                ));
                j.id = id;
                j.status = "Ready".into();
                j.selected = true;
                j.files.clear();
                j.bytes = 0;
                self.persist(doc);
                ui.close();
            }
        });
        ui.separator();
        ui.menu_button("Open", |ui| {
            if let Some(p) = row.source.location()
                && ui.button("Open Original Location").clicked()
            {
                self.error = self.open.start(p).err();
                ui.close();
            }
            if ui
                .add_enabled(
                    row.status != "Ready",
                    egui::Button::new("Open Output Location"),
                )
                .clicked()
            {
                self.error = self.open.start(row.output.clone()).err();
                ui.close();
            }
        });
        if ui
            .add_enabled(
                !blocked
                    && !self.busy()
                    && row.status.starts_with("Complete")
                    && matches!(row.operation, Operation::Import(_)),
                egui::Button::new("Review Tracks In Media Tools"),
            )
            .clicked()
        {
            self.request_review(row.output.clone());
            ui.close();
        }
        ui.separator();
        ui.menu_button("Queue Management", |ui| {
            if ui
                .add_enabled(
                    !blocked && !self.busy(),
                    egui::Button::new("Remove From Queue"),
                )
                .on_hover_text("Remove the record only. Source and output media are retained.")
                .clicked()
            {
                let mut doc = d.clone();
                doc.jobs.retain(|j| j.id != row.id);
                self.persist(doc);
                ui.close();
            }
            if ui
                .add_enabled(
                    !blocked && !self.busy() && self.error.is_some(),
                    egui::Button::new("Reload Saved Disc Queue"),
                )
                .clicked()
            {
                self.reload_saved_queue();
                ui.close();
            }
            if ui
                .add_enabled(
                    !blocked && !self.busy(),
                    egui::Button::new("Clear Completed Disc Jobs"),
                )
                .clicked()
            {
                if let Some(mut doc) = self.document.clone() {
                    doc.jobs.retain(|j| !j.status.starts_with("Complete"));
                    self.persist(doc);
                }
                ui.close();
            }
            if ui
                .add_enabled(
                    !blocked && !self.busy(),
                    egui::Button::new("Clear Disc Queue"),
                )
                .on_hover_text("Remove records only. Source and output media are retained.")
                .clicked()
            {
                if let Some(mut doc) = self.document.clone() {
                    doc.jobs.clear();
                    self.persist(doc);
                }
                ui.close();
            }
        });
        if row.status.starts_with("Failed") || row.status.starts_with("Interrupted") {
            ui.separator();
            ui.add(egui::Label::new(&row.status).truncate())
                .on_hover_text(&row.status);
        }
    }
    pub fn queue_ui(&mut self, ui: &mut egui::Ui, blocked: bool) {
        if self.count(false) == 0 && !self.busy() {
            return;
        }
        ui.strong("Disc Queue");
        let selected_ready = self
            .document
            .as_ref()
            .map(|d| {
                d.jobs
                    .iter()
                    .filter(|j| j.selected && j.status == "Ready")
                    .count()
            })
            .unwrap_or(0);
        let mut changed = None;
        ui.horizontal_wrapped(|ui| {
            if let Some(d) = &self.document {
                let all = d
                    .jobs
                    .iter()
                    .filter(|j| j.status == "Ready")
                    .all(|j| j.selected);
                if ui
                    .add_enabled(
                        !blocked && !self.busy(),
                        egui::Button::new(if all { "Select None" } else { "Select All" }),
                    )
                    .clicked()
                {
                    let mut d = d.clone();
                    for j in &mut d.jobs {
                        j.selected = !all && j.status == "Ready";
                    }
                    changed = Some(d);
                }
            }
            if ui
                .add_enabled(
                    !blocked && !self.busy() && selected_ready > 0,
                    egui::Button::new(format!("Process Selected ({selected_ready})")),
                )
                .clicked()
            {
                self.start();
            }
            if ui
                .add_enabled(
                    self.processing(),
                    egui::Button::new(if self.stop_pending() {
                        "Cancel Stop After Title"
                    } else {
                        "Stop After Current Title"
                    }),
                )
                .clicked()
            {
                if self.stop_pending() {
                    self.resume();
                } else {
                    self.pause();
                }
            }
            if ui
                .add_enabled(self.busy(), egui::Button::new("Stop Disc Task"))
                .clicked()
            {
                self.stop();
            }
            if ui
                .add_enabled(
                    !blocked && !self.busy(),
                    egui::Button::new("Clear Disc Queue"),
                )
                .on_hover_text(
                    "Clear queue records only. All source and output media are retained.",
                )
                .clicked()
                && let Some(mut d) = self.document.clone()
            {
                d.jobs.clear();
                changed = Some(d);
            }
            if ui
                .add_enabled(
                    !blocked && !self.busy(),
                    egui::Button::new("Clear Completed Disc Jobs"),
                )
                .clicked()
                && let Some(mut d) = self.document.clone()
            {
                d.jobs.retain(|j| !j.status.starts_with("Complete"));
                changed = Some(d);
            }
        });
        if let Some(d) = changed.take() {
            self.persist(d);
        }
        let mut rows = self
            .document
            .as_ref()
            .map(|d| d.jobs.iter().collect::<Vec<_>>())
            .unwrap_or_default();
        if rows.is_empty() {
            return;
        }
        if let Some((column, ascending)) = self.table.sort {
            rows.sort_by(|a, b| {
                let order = match column {
                    1 => format!("{:?}", a.operation).cmp(&format!("{:?}", b.operation)),
                    2 => a.status.cmp(&b.status),
                    _ => a.label.cmp(&b.label),
                };
                if ascending { order } else { order.reverse() }
            });
        }
        if let Some(output) = self.reveal_output.take()
            && let Some(index) = rows.iter().position(|job| job.output == output)
        {
            self.table.reveal_row(index);
        }
        let columns = [
            crate::ui_table::Column::new("Title", 220.0, 100.0, 2.0),
            crate::ui_table::Column::new("Operation", 110.0, 80.0, 0.0),
            crate::ui_table::Column::new("Status", 240.0, 100.0, 2.0),
        ];
        let mut context = None;
        let mut select = None;
        let mut table = std::mem::take(&mut self.table);
        crate::ui_table::show(
            ui,
            "disc-job-table",
            &columns,
            &mut table,
            rows.len(),
            |ui, column| {
                rows.iter()
                    .map(|r| {
                        crate::ui_table::text_width(
                            ui,
                            match column {
                                0 => &r.label,
                                1 => {
                                    if matches!(r.operation, Operation::Import(_)) {
                                        "Import"
                                    } else {
                                        "Backup"
                                    }
                                }
                                _ => &r.status,
                            },
                        )
                    })
                    .fold(0.0, f32::max)
            },
            |ui, index, column| {
                let row = &rows[index];
                let text = match column {
                    0 => row.label.as_str(),
                    1 => {
                        if matches!(row.operation, Operation::Import(_)) {
                            "Import"
                        } else {
                            "Backup"
                        }
                    }
                    _ => row.status.as_str(),
                };
                let response = crate::ui_table::selectable_cell(ui, row.selected, text);
                if response.clicked() && !blocked {
                    select = Some(row.id.clone());
                }
                let keyboard_menu = response.has_focus()
                    && ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)
                    });
                let open = if response.secondary_clicked() || keyboard_menu {
                    Some(egui::SetOpenCommand::Bool(true))
                } else if response.clicked() {
                    Some(egui::SetOpenCommand::Bool(false))
                } else {
                    None
                };
                let popup = egui::Popup::menu(&response)
                    .id(egui::Id::new(("disc-menu", &row.id, column)))
                    .open_memory(open);
                if response.secondary_clicked()
                    || keyboard_menu
                    || (context.is_none() && popup.is_open())
                {
                    context = Some((popup, row.output.clone()));
                }
            },
        );
        self.table = table;
        if let Some((popup, output)) = context {
            popup.show(|ui| self.context(ui, &output, blocked));
        }
        if !self.busy()
            && !blocked
            && let Some(id) = select
            && let Some(mut d) = self.document.clone()
            && let Some(job) = d.jobs.iter_mut().find(|j| j.id == id)
        {
            job.selected = !job.selected;
            self.persist(d);
        }
    }
}

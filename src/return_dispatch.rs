// Language: en-GB
//! Discover recorded pairs and dispatch explicit return work without encoding.
use crate::{
    model::{Event, Settings},
    return_outputs::{RecordedPair, ReturnOptions, ReturnProgress, ReturnReport},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::windows::ffi::OsStrExt;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        mpsc::Sender,
    },
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;
pub(crate) const MAX_RETURN_ITEMS: usize = 20_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Discovery {
    pub rows: Vec<PreviewRow>,
    pub work_path: PathBuf,
    #[serde(default)]
    pub recovery: bool,
    #[serde(default)]
    pub recovery_warnings: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PreviewRow {
    pub original: PathBuf,
    pub pair: Option<RecordedPair>,
    pub reason: String,
    #[serde(default)]
    pub recorded_options: Option<ReturnOptions>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BatchItemReport {
    pub original: PathBuf,
    pub result: Result<ReturnReport>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct BatchReport {
    pub items: Vec<BatchItemReport>,
    pub stopped: bool,
    pub evidence_root: PathBuf,
    #[serde(default)]
    pub cleanup: Option<crate::output_folder_cleanup::CleanupReport>,
    #[serde(default)]
    pub recovery_warnings: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ReturnOutcome {
    pub completed: usize,
    pub file_review: usize,
    pub unattempted: usize,
    pub folder_review: bool,
    stopped: bool,
}
impl ReturnOutcome {
    pub fn from_results(
        completed: usize,
        attempted: usize,
        total: usize,
        stopped: bool,
        cleanup: Option<&crate::output_folder_cleanup::CleanupReport>,
        warnings: &[String],
    ) -> Self {
        Self {
            completed,
            file_review: attempted.saturating_sub(completed),
            unattempted: total.saturating_sub(attempted),
            stopped,
            folder_review: !warnings.is_empty()
                || cleanup.is_some_and(|cleanup| cleanup.requires_review()),
        }
    }
    pub fn clean(&self) -> bool {
        !self.stopped && self.file_review == 0 && self.unattempted == 0 && !self.folder_review
    }
    pub fn heading(&self) -> &'static str {
        if self.stopped {
            "Return stopped safely"
        } else if self.file_review > 0 || self.unattempted > 0 {
            "Return finished with files to review"
        } else if self.folder_review && self.completed > 0 {
            "Media returned. Folder cleanup needs review"
        } else if self.folder_review {
            "Folder cleanup needs review"
        } else if self.completed > 0 {
            "Verified outputs returned"
        } else {
            "Folder cleanup finished"
        }
    }
    pub fn file_counts(&self) -> String {
        format!(
            "Files completed: {} · Files needing review: {} · Not attempted: {}",
            self.completed, self.file_review, self.unattempted
        )
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CompareStringOrdinal(
        first: *const u16,
        first_length: i32,
        second: *const u16,
        second_length: i32,
        ignore_case: i32,
    ) -> i32;
}
fn ordinal_key(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .map(|unit| {
            if unit == b'/' as u16 {
                b'\\' as u16
            } else {
                unit
            }
        })
        .collect()
}
fn ordinal_compare(first: &[u16], second: &[u16]) -> Ordering {
    match unsafe {
        CompareStringOrdinal(
            first.as_ptr(),
            first.len() as i32,
            second.as_ptr(),
            second.len() as i32,
            1,
        )
    } {
        1 => Ordering::Less,
        2 => Ordering::Equal,
        3 => Ordering::Greater,
        _ => first.cmp(second),
    }
}

fn pair_from_journal(original: &Path, journal: &Value) -> Result<RecordedPair> {
    if journal["Language"] != "en-GB" || journal["WorkflowVersion"] != 2 {
        return Err("The completed-output record uses an unsupported format.".into());
    }
    let recorded = journal["SourcePath"]
        .as_str()
        .map(Path::new)
        .ok_or("The recorded original location is missing.")?;
    if !crate::backend::sample_path_equal(original, recorded)? {
        return Err("The completed-output record identifies a different original.".into());
    }
    if journal["State"] == "Skipped" {
        return Err(
            "The recorded attempt was skipped; there is no completed output to return.".into(),
        );
    }
    if journal["State"] != "Complete" {
        return Err(
            "The recorded conversion has not completed; finish recovery before returning it."
                .into(),
        );
    }
    if journal["Mode"] != "Keep"
        || journal["OriginalDeleted"].as_bool() != Some(false)
        || journal["LocalOriginalOnly"].as_bool() != Some(false)
    {
        return Err(
            "Only completed separate copies with a retained original can be returned here.".into(),
        );
    }
    let output = PathBuf::from(
        journal["OutputPath"]
            .as_str()
            .ok_or("The recorded completed-output location is missing.")?,
    );
    let extension = output
        .extension()
        .and_then(|value| value.to_str())
        .ok_or("The completed output has no recognised container extension.")?;
    if !["mkv", "mp4", "mov", "m4v"].contains(&extension.to_ascii_lowercase().as_str()) {
        return Err("The recorded output container is not supported for return.".into());
    }
    let pair = RecordedPair {
        audio_repair_stream: journal
            .get("AudioRepairStream")
            .filter(|v| !v.is_null())
            .map(|v| {
                v.as_u64()
                    .ok_or("Invalid repaired audio stream identifier.")
            })
            .transpose()?,
        original_path: recorded.into(),
        original_length: journal["SourceLength"]
            .as_u64()
            .ok_or("The recorded original length is missing.")?,
        original_sha256: journal["SourceHash"]
            .as_str()
            .ok_or("The recorded original hash is missing.")?
            .into(),
        output_path: output.clone(),
        output_length: journal["OutputLength"]
            .as_u64()
            .ok_or("The recorded completed-output length is missing.")?,
        output_sha256: journal["OutputHash"]
            .as_str()
            .ok_or("The recorded completed-output hash is missing.")?
            .into(),
        target_path: crate::return_outputs::return_target(recorded, &output)?,
    };
    crate::return_outputs::preview(&pair, ReturnOptions::default())?;
    Ok(pair)
}

fn block_shared_paths(rows: &mut [PreviewRow]) {
    let mut references = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(pair) = &row.pair {
            for path in [&pair.original_path, &pair.output_path, &pair.target_path] {
                references.push((ordinal_key(path), index));
            }
        }
    }
    references.sort_by(|first, second| ordinal_compare(&first.0, &second.0));
    let mut blocked = BTreeSet::new();
    let mut begin = 0;
    while begin < references.len() {
        let mut end = begin + 1;
        while end < references.len()
            && ordinal_compare(&references[begin].0, &references[end].0) == Ordering::Equal
        {
            end += 1;
        }
        let owners: BTreeSet<_> = references[begin..end].iter().map(|entry| entry.1).collect();
        if owners.len() > 1 {
            blocked.extend(owners);
        }
        begin = end;
    }
    for index in blocked {
        rows[index].pair = None;
        rows[index].reason="Selected return pairs share a source, output or return location. Review the source selection before returning.".into();
    }
}

pub(crate) fn discover(
    settings: &Settings,
    paths: Vec<PathBuf>,
    journals: &BTreeMap<String, Value>,
    cancelled: &AtomicBool,
) -> Result<Discovery> {
    if paths.is_empty() || paths.len() > MAX_RETURN_ITEMS {
        return Err("Select between 1 and 20,000 videos for the return preview.".into());
    }
    let mut rows = Vec::with_capacity(paths.len());
    for original in paths {
        if cancelled.load(AtomicOrdering::Acquire) {
            return Err("Return preview stopped safely.".into());
        }
        let result = journals
            .get(&crate::queue_selection::key(&original))
            .ok_or_else(|| {
                "No completed separate output is recorded for this original.".to_string()
            })
            .and_then(|journal| pair_from_journal(&original, journal));
        let (pair, reason) = match result {
            Ok(pair) => (
                Some(pair),
                "Recorded pair found. Full content verification runs before return.".into(),
            ),
            Err(reason) => (None, reason),
        };
        rows.push(PreviewRow {
            original,
            pair,
            reason,
            recorded_options: None,
        });
    }
    block_shared_paths(&mut rows);
    Ok(Discovery {
        rows,
        work_path: PathBuf::from(settings.work.trim()),
        recovery: false,
        recovery_warnings: Vec::new(),
    })
}

/// Recovery is discovered from validated return receipts rather than a fresh
/// source scan. Originals may already be absent after a verified replacement.
/// Discovery never reads or changes media and never continues work itself.
pub(crate) fn discover_recovery(
    settings: &Settings,
    receipts_root: &Path,
    cancelled: &AtomicBool,
) -> Result<Discovery> {
    let mut rows = Vec::new();
    let scan = crate::return_outputs::recovery_entries(receipts_root, cancelled)?;
    for entry in scan.entries {
        if cancelled.load(AtomicOrdering::Acquire) {
            return Err("Return recovery discovery stopped safely.".into());
        }
        if entry.complete {
            continue;
        }
        if rows.len() >= MAX_RETURN_ITEMS {
            return Err(
                "Too many pending return records. Existing return records and media were retained."
                    .into(),
            );
        }
        let reason = format!(
            "Saved return: {}. Recorded action: {}; {}. All existing content is verified again.",
            entry.state,
            if entry.options.replace_originals {
                "replace matched original"
            } else {
                "keep original"
            },
            if entry.options.move_outputs {
                "move completed copy"
            } else {
                "keep completed copy"
            }
        );
        rows.push(PreviewRow {
            original: entry.pair.original_path.clone(),
            pair: Some(entry.pair),
            reason,
            recorded_options: Some(entry.options),
        });
    }
    block_shared_paths(&mut rows);
    Ok(Discovery {
        rows,
        work_path: PathBuf::from(settings.work.trim()),
        recovery: true,
        recovery_warnings: scan.warnings,
    })
}

pub(crate) fn selected_pairs(
    discovery: &Discovery,
    indices: &[usize],
    options: ReturnOptions,
) -> Result<Vec<RecordedPair>> {
    if indices.is_empty() || indices.len() > MAX_RETURN_ITEMS {
        return Err("Select at least one ready output to return.".into());
    }
    let mut selected = BTreeSet::new();
    let mut pairs = Vec::with_capacity(indices.len());
    for index in indices {
        if !selected.insert(*index) {
            return Err("A return item was selected more than once.".into());
        }
        let row = discovery
            .rows
            .get(*index)
            .ok_or("The return selection includes an unavailable row.")?;
        if row
            .recorded_options
            .is_some_and(|recorded| recorded != options)
        {
            return Err("Pending returns must use their recorded options. Choose the matching saved action before continuing.".into());
        }
        let pair = row
            .pair
            .as_ref()
            .ok_or("The return selection includes a blocked or unavailable row.")?;
        crate::return_outputs::preview(pair, options)?;
        pairs.push(pair.clone());
    }
    Ok(pairs)
}

fn write_evidence(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("Create return evidence: {error}"))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("Save return evidence: {error}"))
}

pub(crate) fn execute(
    pairs: Vec<RecordedPair>,
    evidence_root: PathBuf,
    receipts_root: PathBuf,
    work_root: &Path,
    options: ReturnOptions,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<BatchReport> {
    let _evidence_pins = crate::backend::sample_pin_directories(&evidence_root)?;
    let _receipt_pins = crate::backend::sample_pin_directories(&receipts_root)?;
    let total = pairs.len();
    write_evidence(
        &evidence_root.join("request-en-GB.json"),
        &json!({"Language":"en-GB","Options":options,"Pairs":pairs,"ReceiptRoot":receipts_root}),
    )?;
    let mut report = BatchReport {
        items: Vec::new(),
        stopped: false,
        evidence_root,
        cleanup: None,
        recovery_warnings: Vec::new(),
    };
    let mut moved_outputs = Vec::new();
    for (index, pair) in pairs.iter().enumerate() {
        if cancelled.load(AtomicOrdering::Acquire) {
            report.stopped = true;
            break;
        }
        let _ = tx.send(Event::State(format!(
            "Returning verified output {} of {total}",
            index + 1
        )));
        let mut last = Instant::now() - Duration::from_secs(1);
        let mut phase = None;
        let check = options
            .replace_originals
            .then_some(crate::media_engine::verify_return_chapters as _);
        let result = crate::return_outputs::execute_with_check(
            pair,
            &receipts_root,
            options,
            check,
            cancelled,
            |progress: ReturnProgress| {
                if phase != Some(progress.phase)
                    || progress.bytes_done == progress.bytes_total
                    || last.elapsed() >= Duration::from_millis(150)
                {
                    phase = Some(progress.phase);
                    last = Instant::now();
                    let _ = tx.send(Event::ReturnProgress {
                        index: index + 1,
                        total,
                        progress,
                    });
                }
            },
        );
        if options.move_outputs
            && result
                .as_ref()
                .is_ok_and(|item| item.output_removed && item.warnings.is_empty())
        {
            moved_outputs.push(pair.output_path.clone());
        }
        let message = match &result {
            Ok(result) => format!(
                "{}: {} | {} | original {}; completed copy {}. {}",
                if result.warnings.is_empty() {
                    "RETURNED"
                } else {
                    "RETURN REQUIRES REVIEW"
                },
                pair.original_path.display(),
                pair.target_path.display(),
                if result.original_removed {
                    "removed after verification"
                } else {
                    "retained"
                },
                if result.output_removed {
                    "moved"
                } else {
                    "retained"
                },
                result
                    .original_backup
                    .iter()
                    .map(|path| format!("Original backup retained at {}", path.display()))
                    .chain(result.warnings.iter().cloned())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            Err(error) => format!(
                "RETURN REQUIRES REVIEW: {} | {error}",
                pair.original_path.display()
            ),
        };
        let _ = tx.send(Event::Log(message));
        report.items.push(BatchItemReport {
            original: pair.original_path.clone(),
            result,
        });
        if cancelled.load(AtomicOrdering::Acquire) {
            report.stopped = true;
            break;
        }
    }
    report.stopped |= cancelled.load(AtomicOrdering::Acquire);
    if !moved_outputs.is_empty() {
        match crate::output_folder_cleanup::cleanup(work_root, &moved_outputs, cancelled) {
            Ok(cleanup) => {
                let _ = tx.send(Event::Log(cleanup.summary()));
                report.cleanup = Some(cleanup);
            }
            Err(error) => {
                let warning = format!(
                    "Verified return completed; output folder cleanup requires review: {error}"
                );
                let _ = tx.send(Event::Log(warning.clone()));
                report.recovery_warnings.push(warning);
            }
        }
    }
    let completed = report
        .items
        .iter()
        .filter(|item| {
            item.result
                .as_ref()
                .is_ok_and(|result| result.warnings.is_empty())
        })
        .count();
    let outcome = ReturnOutcome::from_results(
        completed,
        report.items.len(),
        total,
        report.stopped,
        report.cleanup.as_ref(),
        &report.recovery_warnings,
    );
    if let Err(error) = write_evidence(
        &report.evidence_root.join("batch-report-en-GB.json"),
        &json!({"Language":"en-GB","Outcome":outcome,"Report":report}),
    ) {
        let _=tx.send(Event::Log(format!("Return work finished, but its batch summary could not be saved: {error}. Individual transaction receipts are retained.")));
    }
    let _ = tx.send(Event::Log(format!(
        "{}. {}",
        outcome.heading(),
        outcome.file_counts()
    )));
    Ok(report)
}

/// Retry only directory tidying. A receipt is not sufficient by itself: the
/// returned target must still have its recorded complete content, and the
/// separate output must be absent. No media is written or removed here.
pub(crate) fn retry_recorded_cleanup(
    work_root: &Path,
    receipts_root: &Path,
    cancelled: &AtomicBool,
) -> Result<BatchReport> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    let scan = crate::return_outputs::recovery_entries(receipts_root, cancelled)?;
    let mut outputs = Vec::new();
    let mut warnings = scan.warnings;
    for entry in scan.entries {
        if cancelled.load(AtomicOrdering::Acquire) {
            break;
        }
        if !entry.options.move_outputs || !(entry.output_removed || entry.output_removal_intent) {
            continue;
        }
        let verify = (|| -> Result<()> {
            match fs::symlink_metadata(&entry.pair.output_path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err("The separate output is present; its folders were retained.".into());
                }
                Err(error) => {
                    return Err(format!("The separate output could not be checked: {error}"));
                }
            }
            let _pins = crate::backend::sample_pin_directories(
                entry
                    .pair
                    .target_path
                    .parent()
                    .ok_or("The returned target has no parent folder.")?,
            )?;
            let mut target = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .custom_flags(0x0020_0000)
                .open(&entry.pair.target_path)
                .map_err(|error| format!("The returned target is unavailable: {error}"))?;
            let metadata = target.metadata().map_err(|error| error.to_string())?;
            if !metadata.is_file()
                || metadata.file_attributes() & 0x400 != 0
                || metadata.len() != entry.pair.output_length
            {
                return Err(
                    "The returned target has changed; its output folders were retained.".into(),
                );
            }
            let hash = crate::backend::hash_reader(
                &mut crate::bulk_io::BulkFile::new(&mut target),
                cancelled,
                |_| {},
            )?;
            if !hash.eq_ignore_ascii_case(&entry.pair.output_sha256) {
                return Err(
                    "The returned target has changed content; its output folders were retained."
                        .into(),
                );
            }
            Ok(())
        })();
        match verify {
            Ok(()) => outputs.push(entry.pair.output_path),
            Err(error) => {
                if warnings.len() < 100 {
                    warnings.push(error);
                }
            }
        }
    }
    let cleanup = crate::output_folder_cleanup::cleanup(work_root, &outputs, cancelled)?;
    Ok(BatchReport {
        items: Vec::new(),
        stopped: cancelled.load(AtomicOrdering::Acquire),
        evidence_root: PathBuf::new(),
        cleanup: Some(cleanup),
        recovery_warnings: warnings,
    })
}

/// Explicit, generated-only release verification. The caller supplies all roots;
/// no application preference or report location may fall back to real app data.
pub(crate) fn self_test() -> Result<Value> {
    let root = PathBuf::from(
        std::env::var_os("VIDEO_COMPRESSION_RETURN_TEST_ROOT")
            .ok_or("An explicit generated return-test root is required.")?,
    );
    if !root.is_absolute()
        || root.exists()
        || !root
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("F:\\")
        || root.components().any(|part| {
            matches!(
                part,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return Err(
            "The return test requires a fresh absolute F: folder without relative components."
                .into(),
        );
    }
    for (name, relative) in [
        ("VIDEO_COMPRESSION_PREFERENCES_ROOT", "preferences"),
        ("VIDEO_COMPRESSION_REPORT_ROOT", "reports"),
        ("LOCALAPPDATA", "app-data"),
    ] {
        let actual = PathBuf::from(std::env::var_os(name).ok_or(
            "The generated return test requires isolated configuration and report locations.",
        )?);
        if !crate::backend::sample_path_equal(&actual, &root.join(relative))? {
            return Err(
                "All generated return-test locations must stay inside its owned root.".into(),
            );
        }
    }
    let _parent_pins = crate::backend::sample_pin_directories(
        root.parent().ok_or("The return-test root has no parent.")?,
    )?;
    fs::create_dir(&root).map_err(|error| format!("Create generated return-test root: {error}"))?;
    write_evidence(
        &root.join("audit-owned-en-GB.json"),
        &json!({"Language":"en-GB","Kind":"generated-return-verification","Version":env!("CARGO_PKG_VERSION"),"GeneratedDataOnly":true}),
    )?;
    for name in ["source", "output", "work"] {
        fs::create_dir(root.join(name)).map_err(|error| error.to_string())?;
    }
    let settings = Settings {
        source: root.join("source").to_string_lossy().into_owned(),
        output: root.join("output").to_string_lossy().into_owned(),
        work: root.join("work").to_string_lossy().into_owned(),
        crf: 42,
        container: "mp4".into(),
        ..Default::default()
    };
    let cancelled = AtomicBool::new(false);
    fn hash(mut bytes: &[u8]) -> Result<String> {
        crate::backend::hash_reader(&mut bytes, &AtomicBool::new(false), |_| {})
    }
    fn make_media(root: &Path, args: &[&str]) -> Result<()> {
        use std::os::windows::process::CommandExt;
        let output = std::process::Command::new(crate::backend::executable("ffmpeg"))
            .current_dir(root)
            .creation_flags(0x08000000)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-n"])
            .args(args)
            .output()
            .map_err(|error| format!("Generate return verification media: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "Generate return verification media: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(())
    }
    make_media(
        &root,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=s=64x48:r=12",
            "-t",
            "1",
            "-c:v",
            "mpeg4",
            "-threads:v",
            "1",
            "seed.mp4",
        ],
    )?;
    make_media(&root, &["-i", "seed.mp4", "-c", "copy", "seed.mkv"])?;
    for (name, middle) in [("original", 500), ("changed", 750)] {
        fs::write(root.join(format!("{name}.ffmeta")),format!(";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND={middle}\ntitle=Opening\n[CHAPTER]\nTIMEBASE=1/1000\nSTART={middle}\nEND=1000\ntitle=Ending\n")).map_err(|error|error.to_string())?;
    }
    make_media(
        &root,
        &[
            "-i",
            "seed.mp4",
            "-f",
            "ffmetadata",
            "-i",
            "original.ffmeta",
            "-map",
            "0:v:0",
            "-map_chapters",
            "1",
            "-c",
            "copy",
            "chaptered.mp4",
        ],
    )?;
    make_media(
        &root,
        &[
            "-i",
            "seed.mp4",
            "-f",
            "ffmetadata",
            "-i",
            "changed.ffmeta",
            "-map",
            "0:v:0",
            "-map_chapters",
            "1",
            "-c",
            "copy",
            "shifted.mkv",
        ],
    )?;
    let read_fixture = |name: &str| fs::read(root.join(name)).map_err(|error| error.to_string());
    let original_media = read_fixture("seed.mp4")?;
    let output_media = read_fixture("seed.mkv")?;
    let chaptered = read_fixture("chaptered.mp4")?;
    let shifted = read_fixture("shifted.mkv")?;
    let work_text = settings
        .work
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_uppercase();
    let history = root
        .join("reports/checkpoints")
        .join(hash(work_text.as_bytes())?);
    fs::create_dir_all(&history).map_err(|error| error.to_string())?;
    let mut originals = Vec::new();
    let mut history_hashes = Vec::new();
    for name in ["keep", "replace", "changed", "missing", "legacy-chapters"] {
        let source = root.join("source").join(format!("{name}.mp4"));
        let output = root.join("output").join(format!("{name}.mkv"));
        let (source_bytes, output_bytes) = if name == "legacy-chapters" {
            (&chaptered, &shifted)
        } else {
            (&original_media, &output_media)
        };
        fs::write(&source, source_bytes).map_err(|error| error.to_string())?;
        fs::write(&output, output_bytes).map_err(|error| error.to_string())?;
        let record = json!({"Language":"en-GB","WorkflowVersion":2,"State":"Complete","Mode":"Keep","SourcePath":source,"OutputPath":output,
            "SourceLength":source_bytes.len(),"SourceHash":hash(source_bytes)?,"OutputLength":output_bytes.len(),"OutputHash":hash(output_bytes)?,
            "OriginalDeleted":false,"LocalOriginalOnly":false,"SettingsHash":"c".repeat(64),"UpdatedUtc":"2026-01-01T00:00:00.0000000Z"});
        let bytes = serde_json::to_vec_pretty(&record).map_err(|error| error.to_string())?;
        let identity = format!(
            "{}|{}|Keep",
            source.to_string_lossy().to_uppercase(),
            output.to_string_lossy().to_uppercase()
        );
        let path = history.join(format!(
            "{}-{}.json",
            hash(identity.as_bytes())?,
            hash(&bytes)?
        ));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        file.write_all(&bytes)
            .and_then(|_| file.sync_all())
            .map_err(|error| error.to_string())?;
        history_hashes.push((path, hash(&bytes)?));
        originals.push(source);
    }
    fn wait(controller: &mut crate::backend::Controller) -> Result<Vec<Event>> {
        let started = Instant::now();
        let mut events = Vec::new();
        loop {
            events.extend(controller.poll());
            if !controller.is_busy() {
                break;
            }
            if started.elapsed() > Duration::from_secs(30) {
                let _ = controller.stop();
                return Err("The generated return operation exceeded its deadline; a safe stop was requested.".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(error) = events.iter().find_map(|event| {
            if let Event::Failed(error) = event {
                Some(error.clone())
            } else {
                None
            }
        }) {
            return Err(error);
        }
        Ok(events)
    }
    let mut controller = crate::backend::Controller::new();
    controller.preview_verified_returns(settings.clone(), originals.clone())?;
    let discovery = wait(&mut controller)?
        .into_iter()
        .find_map(|event| {
            if let Event::ReturnPreviewReady(discovery) = event {
                Some(discovery)
            } else {
                None
            }
        })
        .ok_or("The generated return preview did not complete.")?;
    if discovery.rows.len() != originals.len()
        || discovery.rows.iter().any(|row| row.pair.is_none())
    {
        return Err("Archived return discovery did not find completed copies independently of current encoding settings.".into());
    }
    let mut checks =
        vec![json!({"Name":"Archived discovery ignores current encoding settings","Passed":true})];
    let pair = discovery.rows[0].pair.clone().unwrap();
    let mut duplicate = pair.clone();
    duplicate.original_path = pair.original_path.with_extension("mov");
    let mut rows = vec![
        PreviewRow {
            original: pair.original_path.clone(),
            pair: Some(pair),
            reason: String::new(),
            recorded_options: None,
        },
        PreviewRow {
            original: duplicate.original_path.clone(),
            pair: Some(duplicate),
            reason: String::new(),
            recorded_options: None,
        },
    ];
    block_shared_paths(&mut rows);
    if rows.iter().any(|row| row.pair.is_some()) {
        return Err("The generated return collision was not blocked.".into());
    }
    checks.push(json!({"Name":"Colliding destinations are blocked","Passed":true}));
    fn run(
        controller: &mut crate::backend::Controller,
        discovery: Discovery,
        index: usize,
        options: ReturnOptions,
    ) -> Result<BatchReport> {
        controller.start_verified_returns(discovery, vec![index], options)?;
        wait(controller)?
            .into_iter()
            .find_map(|event| {
                if let Event::ReturnFinished(report) = event {
                    Some(report)
                } else {
                    None
                }
            })
            .ok_or("The generated return did not produce its report.".into())
    }
    let kept = run(
        &mut controller,
        discovery.clone(),
        0,
        ReturnOptions::default(),
    )?;
    let kept = kept
        .items
        .first()
        .ok_or("The generated kept-original return lost its item.")?
        .result
        .as_ref()
        .map_err(Clone::clone)?;
    if kept.original_removed
        || !kept.output_removed
        || !kept.warnings.is_empty()
        || fs::read(&originals[0]).map_err(|error| error.to_string())? != original_media
        || fs::read(originals[0].with_extension("mkv")).map_err(|error| error.to_string())?
            != output_media
    {
        return Err(
            "The generated move-back did not retain the original and verified returned copy."
                .into(),
        );
    }
    checks.push(json!({"Name":"Move-back keeps originals by default","Passed":true}));
    let repeated = run(
        &mut controller,
        discovery.clone(),
        0,
        ReturnOptions::default(),
    )?;
    if !repeated.items[0]
        .result
        .as_ref()
        .is_ok_and(|result| result.already_present && result.warnings.is_empty())
    {
        return Err("An identical returned target was not handled idempotently.".into());
    }
    checks.push(json!({"Name":"Identical target retry is idempotent","Passed":true}));
    let replaced = run(
        &mut controller,
        discovery.clone(),
        1,
        ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        },
    )?;
    if !replaced.items[0].result.as_ref().is_ok_and(|result| {
        result.original_removed && result.output_removed && result.warnings.is_empty()
    }) || originals[1].exists()
        || fs::read(originals[1].with_extension("mkv")).map_err(|error| error.to_string())?
            != output_media
    {
        return Err(format!(
            "The explicitly approved replacement failed its return check: {:?}",
            replaced.items[0].result
        ));
    }
    checks.push(
        json!({"Name":"Explicit original replacement follows verified return","Passed":true}),
    );
    fs::write(&originals[2], b"changed!").map_err(|error| error.to_string())?;
    let changed = run(
        &mut controller,
        discovery.clone(),
        2,
        ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        },
    )?;
    if changed.items[0].result.is_ok()
        || fs::read(&originals[2]).map_err(|error| error.to_string())? != b"changed!"
        || originals[2].with_extension("mkv").exists()
    {
        return Err("An altered generated original was accepted or modified.".into());
    }
    checks.push(json!({"Name":"Altered originals are retained and rejected","Passed":true}));
    let absent = discovery.rows[3].pair.as_ref().unwrap().output_path.clone();
    fs::remove_file(&absent).map_err(|error| error.to_string())?;
    let missing = run(
        &mut controller,
        discovery.clone(),
        3,
        ReturnOptions::default(),
    )?;
    if missing.items[0].result.is_ok()
        || fs::read(&originals[3]).map_err(|error| error.to_string())? != original_media
        || originals[3].with_extension("mkv").exists()
    {
        return Err("A missing generated output was accepted or its original changed.".into());
    }
    checks.push(json!({"Name":"Missing completed copies are rejected without changing originals","Passed":true}));
    let legacy_output = discovery.rows[4].pair.as_ref().unwrap().output_path.clone();
    let legacy = run(
        &mut controller,
        discovery,
        4,
        ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        },
    )?;
    if !legacy.items[0]
        .result
        .as_ref()
        .is_err_and(|reason| reason.to_lowercase().contains("chapter"))
        || fs::read(&originals[4]).map_err(|error| error.to_string())? != chaptered
        || fs::read(&legacy_output).map_err(|error| error.to_string())? != shifted
        || originals[4].with_extension("mkv").exists()
    {
        return Err("An earlier completed copy with altered chapter times was allowed to replace the source.".into());
    }
    checks.push(json!({"Name":"Older completed copies with the right chapter count and wrong chapter times retain both files","Passed":true}));
    for (path, expected) in history_hashes {
        if hash(&fs::read(path).map_err(|error| error.to_string())?)? != expected {
            return Err("Completed compression history changed during return.".into());
        }
    }
    checks.push(json!({"Name":"Completed compression history remains unchanged","Passed":true}));
    if cancelled.load(AtomicOrdering::Acquire) {
        return Err("Generated return verification was unexpectedly cancelled.".into());
    }
    let report = json!({"Language":"en-GB","Version":env!("CARGO_PKG_VERSION"),"Status":"Passed","Checks":checks,
        "GeneratedDataOnly":true,"ActualMediaUsed":false,"RealPreferencesRead":false,"RealPreferencesWritten":false});
    write_evidence(&root.join("verification-en-GB.json"), &report)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn journal(source: &str, output: &str) -> Value {
        json!({"Language":"en-GB","WorkflowVersion":2,"State":"Complete","Mode":"Keep",
        "SourcePath":source,"OutputPath":output,"SourceLength":8,"SourceHash":"a".repeat(64),"OutputLength":6,"OutputHash":"b".repeat(64),
        "OriginalDeleted":false,"LocalOriginalOnly":false,"SettingsHash":"recorded-encoding-settings"})
    }
    fn discover_rows(records: Vec<Value>) -> Discovery {
        let paths = records
            .iter()
            .map(|record| PathBuf::from(record["SourcePath"].as_str().unwrap()))
            .collect();
        let journals = records
            .into_iter()
            .map(|record| {
                (
                    crate::queue_selection::key(Path::new(record["SourcePath"].as_str().unwrap())),
                    record,
                )
            })
            .collect();
        discover(
            &Settings {
                work: r"C:\generated\jobs".into(),
                crf: 42,
                ..Default::default()
            },
            paths,
            &journals,
            &AtomicBool::new(false),
        )
        .unwrap()
    }
    #[test]
    fn recorded_pair_keeps_container_and_ignores_current_encoding_choices() {
        let result = discover_rows(vec![journal(
            r"C:\generated\source\one.mp4",
            r"D:\generated\output\one.mkv",
        )]);
        let pair = result.rows[0].pair.as_ref().unwrap();
        assert_eq!(
            pair.target_path,
            PathBuf::from(r"C:\generated\source\one.mkv")
        );
        assert_eq!(pair.original_sha256, "a".repeat(64));
        assert_eq!(pair.output_sha256, "b".repeat(64));
    }
    #[test]
    fn noncompleted_replaced_and_incomplete_records_are_blocked() {
        let original = Path::new(r"C:\generated\source\one.mp4");
        for (key, value) in [
            ("State", json!("Skipped")),
            ("State", json!("Encoding")),
            ("Mode", json!("Move")),
            ("OriginalDeleted", json!(true)),
            ("LocalOriginalOnly", json!(true)),
            ("SourceHash", Value::Null),
            ("OutputLength", json!(0)),
        ] {
            let mut record = journal(original.to_str().unwrap(), r"D:\generated\output\one.mkv");
            record[key] = value;
            assert!(pair_from_journal(original, &record).is_err());
        }
    }
    #[test]
    fn a_different_original_and_unknown_output_container_are_blocked() {
        let record = journal(
            r"C:\generated\source\one.mp4",
            r"D:\generated\output\one.mkv",
        );
        assert!(pair_from_journal(Path::new(r"C:\generated\source\another.mp4"), &record).is_err());
        let record = journal(
            r"C:\generated\source\one.mp4",
            r"D:\generated\output\one.exe",
        );
        assert!(pair_from_journal(Path::new(r"C:\generated\source\one.mp4"), &record).is_err());
    }
    #[test]
    fn colliding_destinations_block_all_involved_rows_with_windows_case_comparison() {
        let result = discover_rows(vec![
            journal(
                r"C:\generated\source\one.mp4",
                r"D:\generated\first\one.mkv",
            ),
            journal(
                r"C:\generated\source\ONE.mov",
                r"D:\generated\second\ONE.MKV",
            ),
        ]);
        assert!(
            result
                .rows
                .iter()
                .all(|row| row.pair.is_none() && row.reason.contains("share"))
        );
    }
    #[test]
    fn shared_input_or_output_copies_cannot_be_deleted_out_from_another_selected_pair() {
        let result = discover_rows(vec![
            journal(r"C:\generated\source\one.mp4", r"D:\generated\shared.mkv"),
            journal(r"C:\generated\source\two.mp4", r"D:\generated\shared.mkv"),
        ]);
        assert!(result.rows.iter().all(|row| row.pair.is_none()));
    }
    #[test]
    fn missing_history_remains_visible_and_selection_rejects_blocked_and_repeated_indices() {
        let paths = vec![PathBuf::from(r"C:\generated\missing.mp4")];
        let result = discover(
            &Settings::default(),
            paths,
            &BTreeMap::new(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(result.rows.len(), 1);
        assert!(result.rows[0].pair.is_none());
        assert!(result.rows[0].reason.contains("No completed"));
        assert!(selected_pairs(&result, &[0], ReturnOptions::default()).is_err());
        let result = discover_rows(vec![journal(
            r"C:\generated\source\one.mp4",
            r"D:\generated\output\one.mkv",
        )]);
        assert!(selected_pairs(&result, &[0, 0], ReturnOptions::default()).is_err());
        assert!(selected_pairs(&result, &[0], ReturnOptions::default()).is_ok());
    }
    #[test]
    fn preview_cancellation_does_not_read_or_change_media() {
        assert!(
            discover(
                &Settings::default(),
                vec![PathBuf::from(r"C:\generated\missing.mp4")],
                &BTreeMap::new(),
                &AtomicBool::new(true)
            )
            .is_err()
        );
    }

    struct RecoveryFixture {
        root: PathBuf,
        receipts: PathBuf,
        pair: RecordedPair,
    }
    impl RecoveryFixture {
        fn new() -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "generated-return-discovery-{}-{stamp}",
                std::process::id()
            ));
            let source = root.join("source");
            let output = root.join("output");
            let receipts = root.join("receipts");
            for path in [&source, &output, &receipts] {
                fs::create_dir_all(path).unwrap();
            }
            let original = source.join("original.mp4");
            let completed = output.join("original.mkv");
            fs::write(&original, b"generated original").unwrap();
            fs::write(&completed, b"generated completed").unwrap();
            let hash = |data: &[u8]| {
                crate::backend::hash_reader(&mut &data[..], &AtomicBool::new(false), |_| {})
                    .unwrap()
            };
            let pair = RecordedPair {
                audio_repair_stream: None,
                original_path: original,
                original_length: 18,
                original_sha256: hash(b"generated original"),
                output_path: completed,
                output_length: 19,
                output_sha256: hash(b"generated completed"),
                target_path: source.join("original.mkv"),
            };
            Self {
                root,
                receipts,
                pair,
            }
        }
    }
    impl Drop for RecoveryFixture {
        fn drop(&mut self) {
            if self.root.parent() == Some(std::env::temp_dir().as_path())
                && self.root.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .starts_with("generated-return-discovery-")
                })
            {
                let _ = fs::remove_dir_all(&self.root);
            }
        }
    }
    #[test]
    fn pending_return_is_discovered_from_receipt_after_original_was_removed_and_retries_safely() {
        let fixture = RecoveryFixture::new();
        let cancelled = AtomicBool::new(false);
        let options = ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        };
        let report = crate::return_outputs::execute(
            &fixture.pair,
            &fixture.receipts,
            options,
            &cancelled,
            |progress| {
                if progress.phase == crate::return_outputs::ReturnPhase::RemovingOutput {
                    cancelled.store(true, AtomicOrdering::Release);
                }
            },
        )
        .unwrap();
        assert!(report.original_removed && !report.output_removed && !report.warnings.is_empty());
        assert!(!fixture.pair.original_path.exists());
        assert!(fixture.pair.target_path.is_file() && fixture.pair.output_path.is_file());
        cancelled.store(false, AtomicOrdering::Release);
        let settings = Settings {
            source: String::new(),
            work: fixture.root.join("work").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let discovery = discover_recovery(&settings, &fixture.receipts, &cancelled).unwrap();
        assert!(discovery.recovery);
        assert_eq!(discovery.rows.len(), 1);
        assert_eq!(discovery.rows[0].pair.as_ref(), Some(&fixture.pair));
        assert!(selected_pairs(&discovery, &[0], ReturnOptions::default()).is_err());
        assert_eq!(
            selected_pairs(&discovery, &[0], options).unwrap(),
            vec![fixture.pair.clone()]
        );
        let retry = crate::return_outputs::execute(
            &fixture.pair,
            &fixture.receipts,
            options,
            &cancelled,
            |_| {},
        )
        .unwrap();
        assert!(retry.original_removed && retry.output_removed && retry.warnings.is_empty());
        assert!(
            discover_recovery(&settings, &fixture.receipts, &cancelled)
                .unwrap()
                .rows
                .is_empty()
        );
        assert_eq!(
            fs::read(&fixture.pair.target_path).unwrap(),
            b"generated completed"
        );
    }
    #[test]
    fn cleanup_retry_rechecks_returned_content_and_corrupt_receipts_are_retained() {
        let fixture = RecoveryFixture::new();
        let cancelled = AtomicBool::new(false);
        let options = ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        };
        let returned = crate::return_outputs::execute(
            &fixture.pair,
            &fixture.receipts,
            options,
            &cancelled,
            |_| {},
        )
        .unwrap();
        fs::write(&fixture.pair.target_path, b"changed").unwrap();
        let retry =
            retry_recorded_cleanup(&fixture.root.join("work"), &fixture.receipts, &cancelled)
                .unwrap();
        assert!(!retry.recovery_warnings.is_empty());
        assert_eq!(fs::read(&fixture.pair.target_path).unwrap(), b"changed");
        fs::write(&returned.receipt_path, b"unreadable").unwrap();
        let discovery =
            discover_recovery(&Settings::default(), &fixture.receipts, &cancelled).unwrap();
        assert!(discovery.rows.is_empty() && !discovery.recovery_warnings.is_empty());
        assert_eq!(fs::read(&returned.receipt_path).unwrap(), b"unreadable");
    }
    #[test]
    fn folder_retry_accepts_durable_output_removal_intent_only_after_absence_and_target_hash_checks()
     {
        let fixture = RecoveryFixture::new();
        let cancelled = AtomicBool::new(false);
        let options = ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        };
        crate::return_outputs::execute(
            &fixture.pair,
            &fixture.receipts,
            options,
            &cancelled,
            |_| {},
        )
        .unwrap();
        // Simulate power loss after unlink but before its completion receipt.
        crate::return_outputs::test_rewrite_output_removal_intent(&fixture.receipts, &fixture.pair)
            .unwrap();
        let scan = crate::return_outputs::recovery_entries(&fixture.receipts, &cancelled).unwrap();
        assert_eq!(scan.entries.len(), 1);
        assert!(!scan.entries[0].output_removed && scan.entries[0].output_removal_intent);
        assert!(!fixture.pair.output_path.exists());
        let retry =
            retry_recorded_cleanup(&fixture.root.join("work"), &fixture.receipts, &cancelled)
                .unwrap();
        // A missing ledger is reported only when the recorded output was
        // admitted as eligible; no directory ownership is inferred here.
        assert!(retry.cleanup.unwrap().untracked && retry.recovery_warnings.is_empty());
        assert_eq!(
            fs::read(&fixture.pair.target_path).unwrap(),
            b"generated completed"
        );
        fs::write(&fixture.pair.target_path, b"changed").unwrap();
        let retry =
            retry_recorded_cleanup(&fixture.root.join("work"), &fixture.receipts, &cancelled)
                .unwrap();
        assert!(!retry.recovery_warnings.is_empty());
    }
    #[test]
    fn missing_return_receipts_do_not_create_storage_or_need_a_source() {
        let fixture = RecoveryFixture::new();
        let missing = fixture.root.join("not-created");
        assert!(
            discover_recovery(&Settings::default(), &missing, &AtomicBool::new(false))
                .unwrap()
                .rows
                .is_empty()
        );
        assert!(!missing.exists());
    }
}

#[cfg(test)]
mod generated_folder_lifecycle_test {
    use super::*;
    #[test]
    #[ignore = "Requires the explicitly generated folder-lifecycle fixture"]
    fn real_engine_records_drive_safe_verified_return_and_folder_cleanup() {
        let root = PathBuf::from(
            std::env::var_os("VIDEO_COMPRESSION_FOLDER_LIFECYCLE_TEST_ROOT")
                .expect("Set the generated fixture root"),
        );
        let stage = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap();
        let canonical = root.canonicalize().unwrap();
        assert_eq!(canonical.parent(), Some(stage.as_path()));
        assert!(
            canonical
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("generated-folder-integration-")
        );
        let marker: Value =
            serde_json::from_slice(&fs::read(root.join("audit-owned-en-GB.json")).unwrap())
                .unwrap();
        assert_eq!(marker["Language"], "en-GB");
        assert_eq!(marker["Kind"], "generated-folder-lifecycle");
        assert_eq!(marker["GeneratedMediaOnly"], true);
        let source = root.join("source");
        let output = root.join("output");
        let work = root.join("work");
        let _root_pins = crate::backend::sample_pin_directories(&root).unwrap();
        for dir in [&source, &output, &work] {
            let _ = crate::backend::sample_pin_directories(dir).unwrap();
        }
        let jobs = work.join("jobs");
        let mut pairs = Vec::new();
        for entry in fs::read_dir(&jobs).unwrap() {
            let entry = entry.unwrap();
            let journal = entry.path().join("job.json");
            if !journal.is_file() {
                continue;
            }
            let data: Value = serde_json::from_slice(&fs::read(journal).unwrap()).unwrap();
            if data["State"] != "Complete" || data["Mode"] != "Keep" {
                continue;
            }
            let original = PathBuf::from(data["SourcePath"].as_str().unwrap());
            let pair = pair_from_journal(&original, &data).unwrap();
            assert!(pair.original_path.starts_with(&source));
            assert!(pair.output_path.starts_with(output.join("source")));
            assert_eq!(
                pair.target_path,
                pair.original_path
                    .with_extension(pair.output_path.extension().unwrap())
            );
            assert!(pair.original_path.is_file() && pair.output_path.is_file());
            pairs.push(pair);
        }
        assert_eq!(pairs.len(), 2);
        pairs.sort_by_key(|pair| pair.original_path.components().count());
        assert_eq!(pairs[0].original_path.parent().unwrap(), source);
        assert_eq!(
            pairs[1].original_path.parent().unwrap(),
            source.join("nested")
        );
        assert_eq!(
            pairs[0].output_path.parent().unwrap(),
            output.join("source")
        );
        assert_eq!(
            pairs[1].output_path.parent().unwrap(),
            output.join("source/nested")
        );
        let owned_root = output.join("source");
        let sentinel = owned_root.join("generated-unrelated");
        fs::write(&sentinel, b"preserve").unwrap();
        let preexisting = output.join("preexisting");
        fs::create_dir(&preexisting).unwrap();
        let test_root = root.join("return-verification");
        let receipts = test_root.join("receipts");
        fs::create_dir_all(&receipts).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let cancelled = AtomicBool::new(false);
        let options = ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        };
        let run = |pair: RecordedPair, index: usize| {
            let evidence = test_root.join(format!("return-{index}"));
            fs::create_dir(&evidence).unwrap();
            let report = execute(
                vec![pair],
                evidence,
                receipts.clone(),
                &work,
                options,
                &tx,
                &cancelled,
            )
            .unwrap();
            assert!(!report.stopped);
            assert_eq!(report.items.len(), 1);
            let item = report.items[0].result.as_ref().unwrap();
            assert!(item.original_removed && item.output_removed && item.warnings.is_empty());
        };
        run(pairs[0].clone(), 1);
        assert!(owned_root.is_dir() && sentinel.is_file() && pairs[1].output_path.exists());
        run(pairs[1].clone(), 2);
        assert!(owned_root.is_dir() && sentinel.is_file());
        assert!(!output.join("source/nested").exists());
        for pair in &pairs {
            assert!(pair.target_path.exists() && !pair.output_path.exists());
            if !crate::backend::sample_path_equal(&pair.original_path, &pair.target_path).unwrap() {
                assert!(!pair.original_path.exists());
            }
        }
        fs::remove_file(&sentinel).unwrap();
        run(pairs[0].clone(), 3);
        assert!(!owned_root.exists());
        assert!(output.is_dir() && preexisting.is_dir());
        for pair in &pairs {
            assert!(pair.target_path.is_file());
        }
    }
}

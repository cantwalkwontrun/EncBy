// Language: en-GB
//! Review and retry original returns held by the Move workflow.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Pending,
    Returned,
    NoLongerPending,
    StillPending,
    NeedsReview,
}
impl Status {
    pub(crate) fn retryable(self) -> bool {
        matches!(self, Self::Pending | Self::StillPending)
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Returned => "Returned",
            Self::NoLongerPending => "Already resolved",
            Self::StillPending => "Still pending",
            Self::NeedsReview => "Needs review",
        }
    }
}
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub id: String,
    pub source: PathBuf,
    pub output: PathBuf,
    pub reason: String,
    pub status: Status,
}
#[derive(Debug, Default)]
pub(crate) struct Review {
    pub work: PathBuf,
    pub rows: Vec<Row>,
    pub warnings: Vec<String>,
    pub retried: bool,
    pub stopped: bool,
}
impl Review {
    pub(crate) fn summary(&self) -> String {
        if !self.retried {
            return if self.rows.is_empty() {
                if self.warnings.is_empty() {
                    "No pending original returns found".into()
                } else {
                    "Check the original return records".into()
                }
            } else {
                format!("Pending original returns: {}", self.rows.len())
            };
        }
        let returned = self
            .rows
            .iter()
            .filter(|row| row.status == Status::Returned)
            .count();
        let resolved = self
            .rows
            .iter()
            .filter(|row| row.status == Status::NoLongerPending)
            .count();
        let review = self.rows.len() - returned - resolved;
        let action = if self.stopped {
            "Return check stopped"
        } else {
            "Return check finished"
        };
        format!(
            "{action}. Returned: {returned} · Already resolved: {resolved} · To review: {review}"
        )
    }
}

fn discover(work: PathBuf, expected: Vec<PathBuf>, cancelled: &AtomicBool) -> Result<Review> {
    let mut review = Review {
        work: work.clone(),
        ..Default::default()
    };
    let mut missing: BTreeMap<_, _> = expected
        .into_iter()
        .map(|path| (crate::queue_selection::key(&path), path))
        .collect();
    let filter: BTreeSet<_> = missing.keys().cloned().collect();
    local_work(&work)?;
    let _lock = crate::workspace_cleanup::recovery_workspace_lock(&work)?;
    let root = work.join("jobs");
    if root
        .try_exists()
        .map_err(|error| err("Check pending original returns", error))?
    {
        let _pins = sample_pin_directories(&root)?;
        let mut identity = ArchiveIdentity::default();
        let hasher = CheckpointHasher::new()?;
        let mut unreadable = 0usize;
        let mut first_issue = String::new();
        for (index, entry) in fs::read_dir(&root)
            .map_err(|error| err("Read original return records", error))?
            .enumerate()
        {
            if cancelled.load(Ordering::Acquire) {
                review.stopped = true;
                break;
            }
            if index >= 100_000 || review.rows.len() >= crate::return_dispatch::MAX_RETURN_ITEMS {
                review.warnings.push("The review limit was reached. Retry these returns, then open the review again to check the remaining records.".into());
                break;
            }
            let row = (|| -> Result<Option<Row>> {
                let entry = entry.map_err(|error| err("Read job entry", error))?;
                let id = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if !sample_valid_hash(&id) {
                    return Ok(None);
                }
                let Some(bytes) = crate::preferences::read_document_bytes(
                    &entry.path().join("job.json"),
                    256 * 1024,
                )?
                else {
                    return Ok(None);
                };
                let value: Value = serde_json::from_slice(&bytes)
                    .map_err(|error| err("Read original return record", error))?;
                let pending = value["ReturnPending"] == true
                    || (value["ReturnPending"].is_null() && value["State"] == "RestorePending");
                if !local_original_needs_return(&value) || !pending {
                    return Ok(None);
                }
                if value["WorkflowVersion"] != 2
                    || value["Language"] != "en-GB"
                    || !identity.active_matches(&value, &id, &hasher, cancelled)?
                {
                    return Err(format!("Job {id} has an unverified identity."));
                }
                let (source, output) = (
                    value["SourcePath"].as_str().unwrap_or_default(),
                    value["OutputPath"].as_str().unwrap_or_default(),
                );
                sample_path_key(Path::new(source))?;
                sample_path_key(Path::new(output))?;
                let key = crate::queue_selection::key(Path::new(source));
                if !filter.is_empty() && !filter.contains(&key) {
                    return Ok(None);
                }
                missing.remove(&key);
                Ok(Some(Row{id,source:source.into(),output:output.into(),status:Status::Pending,
                    reason:value["LastError"].as_str().filter(|text|!text.trim().is_empty())
                        .unwrap_or("The original is protected in job storage until its return can be verified.").to_owned()}))
            })();
            match row {
                Ok(Some(row)) => review.rows.push(row),
                Ok(None) => {}
                Err(error) => {
                    unreadable += 1;
                    if first_issue.is_empty() {
                        first_issue = error;
                    }
                }
            }
        }
        if unreadable > 0 {
            review.warnings.push(format!("{unreadable} job record(s) could not be verified. Their files were retained. {first_issue}"));
        }
    }
    if review.stopped {
        review
            .warnings
            .push("The search was stopped. Reopen the review to check all records.".into());
    } else {
        for path in missing.into_values() {
            review.warnings.push(format!("No pending job record was found for {} in this job storage. Check the storage location or the original return report.",path.display()));
        }
    }
    review
        .rows
        .sort_by(|a, b| a.source.cmp(&b.source).then(a.id.cmp(&b.id)));
    Ok(review)
}

// A missing, duplicate or unrecognised result is never counted as a successful return.
fn apply_summary(review: &mut Review, summary: &Value) {
    let mut results = BTreeMap::new();
    for result in summary["SelectedRecoveryResults"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(id) = result["JobId"].as_str() {
            results
                .entry(id.to_ascii_lowercase())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(result));
        }
    }
    for row in &mut review.rows {
        let result = results.remove(&row.id).flatten();
        row.status = match result.and_then(|value| value["Status"].as_str()) {
            Some("Returned") => Status::Returned,
            Some("NoLongerPending") => Status::NoLongerPending,
            Some("StillPending") => Status::StillPending,
            _ => Status::NeedsReview,
        };
        row.reason=result.and_then(|value|value["Reason"].as_str()).filter(|reason|!reason.is_empty())
            .unwrap_or("No verified outcome was recorded for this job. Reopen the review to check its current state.").to_owned();
    }
    review.stopped = summary["Status"] == "Stopped";
    if let Some(message) = summary["Error"]
        .as_str()
        .filter(|message| !message.is_empty())
    {
        review.warnings.push(message.to_owned());
    }
    if let Some(warnings) = summary["RecoveryWarnings"].as_array() {
        for message in warnings.iter().filter_map(Value::as_str) {
            review.warnings.push(message.to_owned());
        }
    }
}

fn retry(
    mut review: Review,
    tx: &Sender<Event>,
    cancelled: Arc<AtomicBool>,
    control_gate: Arc<Mutex<Option<PathBuf>>>,
) -> Result<Review> {
    let ids: BTreeSet<_> = review.rows.iter().map(|row| row.id.as_str()).collect();
    if ids.is_empty()
        || ids.len() != review.rows.len()
        || ids.len() > crate::return_dispatch::MAX_RETURN_ITEMS
        || review
            .rows
            .iter()
            .any(|row| !sample_valid_hash(&row.id) || !row.status.retryable())
    {
        return Err("Select one or more pending original returns to retry.".into());
    }
    let id_bytes = serde_json::to_vec(&ids)
        .map_err(|error| err("Prepare original return selection", error))?;
    let location = review.work.clone();
    let work = location.as_path();
    let folder = run_folder(work, "app-runs")?;
    let _pins = sample_pin_directories(&folder)?;
    let (script, script_guard) = prepare_engine(&folder)?;
    let input = folder.join("selected-paths-en-GB.json");
    let mut writer = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&input)
        .map_err(|error| err("Prepare original return selection", error))?;
    writer
        .write_all(&id_bytes)
        .and_then(|_| writer.sync_all())
        .map_err(|error| err("Save original return selection", error))?;
    drop(writer);
    let mut selection_guard = sample_open_file(&input)?;
    let mut readback = Vec::new();
    selection_guard
        .read_to_end(&mut readback)
        .map_err(|error| err("Verify original return selection", error))?;
    if readback != id_bytes {
        return Err("The prepared original return selection changed.".into());
    }
    let history = checkpoint_history(work)?;
    let control = folder.join("control.json");
    let summary = folder.join("summary-en-GB.json");
    let owner = crate::windows_native::current_process_times()
        .map_err(|error| err("Read application lifetime", error))?
        .created;
    {
        let mut gate = control_gate
            .lock()
            .map_err(|_| "The operation control is unavailable.")?;
        write_control(&control, false, cancelled.load(Ordering::Acquire))?;
        *gate = Some(control.clone());
    }
    let mut cmd = command(executable("pwsh"));
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
    ])
    .arg(script)
    .args([
        "-RestoreOnly",
        "-SelectedRecoveryOnly",
        "-ReplaceOriginal",
        "-MoveOriginals",
        "-SelectedRecoveryFile",
    ])
    .arg(&input)
    .arg("-WorkPath")
    .arg(work)
    .arg("-RunDirectory")
    .arg(&folder)
    .arg("-CheckpointHistoryPath")
    .arg(history)
    .arg("-SummaryPath")
    .arg(&summary)
    .arg("-ControlPath")
    .arg(&control)
    .arg("-OwnerProcessId")
    .arg(std::process::id().to_string())
    .arg("-OwnerStartFileTime")
    .arg(owner.to_string())
    .arg("-FfmpegPath")
    .arg(executable("ffmpeg"))
    .arg("-FfprobePath")
    .arg(executable("ffprobe"))
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .stdin(Stdio::null());
    let status = (|| -> Result<_> {
        let child = crate::cpu_budget::spawn_recovery_runner(&mut cmd)?;
        let mut guard = EngineChild {
            child,
            control,
            control_gate: control_gate.clone(),
            cancelled,
            finished: false,
        };
        let stdout = stream_lines(
            guard
                .child
                .stdout
                .take()
                .ok_or("The recovery log is unavailable.")?,
            tx.clone(),
        );
        let stderr = stream_lines(
            guard
                .child
                .stderr
                .take()
                .ok_or("The recovery diagnostic log is unavailable.")?,
            tx.clone(),
        );
        let status = guard
            .child
            .wait()
            .map_err(|error| err("Wait for original return", error))?;
        guard.finished = true;
        let _ = stdout.join();
        let _ = stderr.join();
        Ok(status)
    })();
    *control_gate
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = None;
    let status = status?;
    let bytes=crate::preferences::read_document_bytes(&summary,64*1024*1024)?
        .ok_or("The original return worker did not save its report. Reopen the review to check the job records.")?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|error| err("Read original return report", error))?;
    review.retried = true;
    apply_summary(&mut review, &value);
    if !status.success() && review.warnings.is_empty() {
        review.warnings.push(format!(
            "The original return worker exited with code {}. Review the individual outcomes.",
            status.code().unwrap_or(1)
        ));
    }
    drop(script_guard);
    drop(selection_guard);
    drop(_pins);
    match archive_run(&folder, work, &value) {
        Ok(path) => {
            let _ = tx.send(Event::Log(format!(
                "Original return report: {}",
                path.display()
            )));
            if let Err(error) = crate::workspace_cleanup::clean_run(&folder, work) {
                let _ = tx.send(Event::Log(format!(
                    "Temporary return records retained: {error}"
                )));
            }
        }
        Err(error) => review.warnings.push(format!(
            "The report is retained in job storage at {}. {error}",
            summary.display()
        )),
    }
    Ok(review)
}

impl Controller {
    pub(crate) fn preview_move_returns(
        &mut self,
        work: PathBuf,
        paths: Vec<PathBuf>,
    ) -> Result<()> {
        self.worker(move |tx, cancelled| {
            let result = discover(work, paths, &cancelled);
            let _ = tx.send(Event::MoveReturns(result));
            Ok(())
        })
    }
    pub(crate) fn retry_move_returns(&mut self, review: Review) -> Result<()> {
        let control = self.control.clone();
        self.worker(move |tx, cancelled| {
            let result = retry(review, &tx, cancelled, control);
            let _ = tx.send(Event::MoveReturns(result));
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        work: &Path,
        name: &str,
        mode: &str,
        state: &str,
        pending: Option<bool>,
    ) -> (PathBuf, String) {
        let source = work
            .with_file_name("library")
            .join(name)
            .with_extension("mp4");
        let output = source.with_extension("mkv");
        let keys = format!(
            "{}|{}|{mode}",
            source.display().to_string().to_ascii_uppercase(),
            output.display().to_string().to_ascii_uppercase()
        );
        let id = sample_hash(&mut keys.as_bytes(), &AtomicBool::new(false)).unwrap();
        let folder = work.join("jobs").join(&id);
        fs::create_dir_all(&folder).unwrap();
        let mut record = json!({"Language":"en-GB","WorkflowVersion":2,"Mode":mode,"State":state,"LocalOriginalOnly":true,
            "SourcePath":source,"OutputPath":output,"Settings":{"Container":"mkv"},
            "TemporaryPath":format!("{}.codex-{}.partial",output.display(),&id[..16]),
            "LastError":"The generated return path was busy."});
        if let Some(pending) = pending {
            record["ReturnPending"] = pending.into();
        }
        fs::write(
            folder.join("job.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        (source, id)
    }

    #[test]
    fn discovery_uses_actual_pending_move_journals_without_a_source_or_output_setting() {
        let work = std::env::temp_dir().join(format!("mf-move-discovery-test-{}", stamp()));
        let (first, _) = record(&work, "first", "Move", "Validated", Some(true));
        let (legacy, id) = record(&work, "legacy", "Move", "RestorePending", None);
        record(&work, "live", "Move", "Encoding", None);
        record(&work, "benign", "Move", "RestorePending", Some(false));
        record(&work, "manual", "Keep", "RestorePending", Some(true));
        let (_, tampered) = record(&work, "tampered", "Move", "Encoding", Some(true));
        fs::rename(
            work.join("jobs").join(tampered),
            work.join("jobs").join("0".repeat(64)),
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let all = discover(work.clone(), vec![], &cancel).unwrap();
        assert_eq!(all.rows.len(), 2);
        assert_eq!(all.rows[0].source, first);
        assert!(
            all.warnings
                .iter()
                .any(|warning| warning.contains("unverified identity"))
        );
        let want = work.join("unknown.mp4");
        let selected = discover(work.clone(), vec![legacy.clone(), want.clone()], &cancel).unwrap();
        assert_eq!(selected.rows.len(), 1);
        assert_eq!(selected.rows[0].id, id);
        assert_eq!(selected.rows[0].source, legacy);
        assert!(
            selected
                .warnings
                .iter()
                .any(|warning| warning.contains(&want.display().to_string()))
        );
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn controller_retries_only_the_reviewed_journal_in_an_isolated_profile() {
        let root = std::env::temp_dir().join(format!("mf-return-controller-{}", stamp()));
        fs::create_dir(&root).unwrap();
        let mut cmd = command(std::env::current_exe().unwrap());
        let output = cmd
            .args([
                "--ignored",
                "--exact",
                "backend::move_recovery::tests::controller_fixture",
                "--nocapture",
            ])
            .env("MF_GENERATED_MOVE_RETURN_TEST", &root)
            .env("VIDEO_COMPRESSION_REPORT_ROOT", root.join("reports"))
            .env(
                "VIDEO_COMPRESSION_PREFERENCES_ROOT",
                root.join("preferences"),
            )
            .env("LOCALAPPDATA", root.join("app-data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "child process with isolated generated job and report roots"]
    fn controller_fixture() {
        let root = PathBuf::from(
            std::env::var_os("MF_GENERATED_MOVE_RETURN_TEST")
                .expect("An isolated generated return root is required"),
        );
        assert_eq!(root.parent(), Some(std::env::temp_dir().as_path()));
        assert!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("mf-return-controller-")
        );
        assert_eq!(
            PathBuf::from(std::env::var_os("VIDEO_COMPRESSION_REPORT_ROOT").unwrap()),
            root.join("reports")
        );
        let work = root.join("work");
        fs::create_dir(root.join("library")).unwrap();
        let original = b"generated protected original bytes";
        let (source, id) = record(&work, "chosen", "Move", "RestorePending", None);
        let (unselected, other) = record(&work, "leave", "Move", "RestorePending", Some(true));
        for other_id in [&id, &other] {
            let folder = work.join("jobs").join(other_id);
            let path = folder.join("job.json");
            let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            value["SourceHash"] = sample_hash(&mut original.as_slice(), &AtomicBool::new(false))
                .unwrap()
                .into();
            value["SourceLength"] = original.len().into();
            value["OriginalDeleted"] = true.into();
            value["SourceWriteTicks"] = 638712864000000000_i64.into();
            fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            fs::write(folder.join("input.mp4"), original).unwrap();
        }
        let other_record = work.join("jobs").join(other).join("job.json");
        let before = fs::read(&other_record).unwrap();
        fn wait(controller: &mut Controller) -> Review {
            let until = Instant::now() + Duration::from_secs(50);
            let mut result = None;
            loop {
                for event in controller.poll() {
                    match event {
                        Event::MoveReturns(review) => result = Some(review.unwrap()),
                        Event::Failed(error) => panic!("{error}"),
                        Event::Log(error) if error.starts_with("ERROR") => eprintln!("{error}"),
                        Event::EngineFinished { .. }
                        | Event::VideoResult(_)
                        | Event::BatchSaved(_) => {
                            panic!("Return dispatch started ordinary batch processing.")
                        }
                        _ => {}
                    }
                }
                if !controller.is_busy() {
                    return result
                        .expect("The controller completed without a scoped return report");
                }
                assert!(Instant::now() < until, "The return worker did not finish");
                thread::sleep(Duration::from_millis(25));
            }
        }
        let mut controller = Controller::new();
        controller
            .preview_move_returns(work.clone(), vec![source.clone()])
            .unwrap();
        let preview = wait(&mut controller);
        assert_eq!(preview.rows.len(), 1);
        assert_eq!(preview.rows[0].id, id);
        controller.retry_move_returns(preview).unwrap();
        let report = wait(&mut controller);
        assert!(report.retried && !report.stopped);
        assert_eq!(report.rows[0].status, Status::Returned, "{report:?}");
        assert_eq!(fs::read(source).unwrap(), original);
        assert!(!unselected.exists());
        assert_eq!(fs::read(other_record).unwrap(), before);
    }

    #[test]
    fn selected_retry_requires_one_authoritative_outcome_per_job() {
        let row = |id: &str| Row {
            id: id.into(),
            source: "test".into(),
            output: "test.mkv".into(),
            status: Status::Pending,
            reason: String::new(),
        };
        let mut review = Review {
            rows: ["a", "b", "c", "d", "e", "f"].map(row).to_vec(),
            ..Default::default()
        };
        apply_summary(
            &mut review,
            &json!({"Status":"Stopped","SelectedRecoveryResults":[
            {"JobId":"A","Status":"Returned","Reason":"Verified original restored"},
            {"JobId":"b","Status":"StillPending","Reason":"Destination unavailable"},
            {"JobId":"c","Status":"NoLongerPending","Reason":"Earlier return verified"},
            {"JobId":"d","Status":"Returned"},{"JobId":"d","Status":"Returned"},
            {"JobId":"e","Status":"Unknown"}]}),
        );
        assert!(review.stopped);
        assert_eq!(
            review.rows.iter().map(|row| row.status).collect::<Vec<_>>(),
            [
                Status::Returned,
                Status::StillPending,
                Status::NoLongerPending,
                Status::NeedsReview,
                Status::NeedsReview,
                Status::NeedsReview
            ]
        );
        assert_eq!(review.rows[0].reason, "Verified original restored");
        assert!(review.rows[1].status.retryable());
        assert!(!review.rows[2].status.retryable());
    }
}

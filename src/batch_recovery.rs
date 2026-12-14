// Language: en-GB
//! Link explicit replacement approval to its saved compression item. The batch
//! records intent first. Only a completed return receipt can release the hold.
use super::{Lease, Result, SavedBatch};
use crate::{
    backend,
    model::{Event, Settings},
    return_outputs::{self, RecordedPair},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct ReviewedCopy {
    pair: RecordedPair,
    settings_hash: String,
}

pub(crate) struct Approval {
    lease: Lease,
    copy: ReviewedCopy,
}

fn result_slot(batch: &SavedBatch, path: &Path) -> Option<usize> {
    let key = crate::queue_selection::key(path);
    batch.results.iter().position(|row| {
        row["SourcePath"]
            .as_str()
            .is_some_and(|source| crate::queue_selection::key(Path::new(source)) == key)
    })
}

pub(crate) struct CompressionRetry {
    batch_id: String,
    generation: u64,
    paths: Vec<PathBuf>,
}

fn retryable_failure(row: &Value) -> Option<&Path> {
    if row["Status"] != "Failed"
        || row["QueueComplete"] == true
        || row["InheritedReviewHold"] == true
        || row["LocalOriginalOnly"] == true
        || row["ReturnPending"] == true
        || row["RestorationPending"] == true
        || !row["ReviewedCopyIntent"].is_null()
        || row["Reason"]
            .as_str()
            .is_some_and(|reason| reason.to_ascii_lowercase().contains("return pending"))
    {
        return None;
    }
    row["SourcePath"].as_str().map(Path::new)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetryKind {
    TimingOrNaming,
    DamagedAc3,
}

fn retry_candidate(row: &Value) -> Option<(RetryKind, &Path)> {
    let reason = row["Reason"].as_str()?;
    let reason = reason
        .strip_prefix("Held for Review & Fix or an explicit retry. Previous failure: ")
        .or_else(|| {
            reason.strip_prefix("Held until the saved batch is cleared. Previous failure: ")
        })
        .unwrap_or(reason);
    let kind = if reason.starts_with("Output filename collision:")
        || reason == "Validation failed: duration differs by more than 0.5 seconds."
    {
        RetryKind::TimingOrNaming
    } else if reason.contains("decode failed (exit -1094995529):")
        && reason.contains("[ac3 @ ")
        && reason.contains("delta bit allocation strategy reserved")
    {
        RetryKind::DamagedAc3
    } else {
        return None;
    };
    Some((kind, retryable_failure(row)?))
}

impl CompressionRetry {
    pub(crate) fn counts(batch: &SavedBatch) -> (usize, usize) {
        let mut counts = (0, 0);
        if batch.pending() {
            for (kind, _) in batch.results.iter().filter_map(retry_candidate) {
                match kind {
                    RetryKind::TimingOrNaming => counts.0 += 1,
                    RetryKind::DamagedAc3 => counts.1 += 1,
                }
            }
        }
        counts
    }

    pub(crate) fn timing_or_naming(batch: &SavedBatch) -> Option<Self> {
        Self::matching_failures(batch, RetryKind::TimingOrNaming)
    }

    pub(crate) fn damaged_ac3(batch: &SavedBatch) -> Option<Self> {
        Self::matching_failures(batch, RetryKind::DamagedAc3)
    }

    fn matching_failures(batch: &SavedBatch, kind: RetryKind) -> Option<Self> {
        if !batch.pending() {
            return None;
        }
        let paths: Vec<_> = batch
            .results
            .iter()
            .filter_map(retry_candidate)
            .filter(|(candidate, _)| *candidate == kind)
            .map(|(_, path)| path.to_owned())
            .collect();
        (!paths.is_empty()).then(|| Self {
            batch_id: batch.id.clone(),
            generation: batch.generation,
            paths,
        })
    }

    pub(crate) fn for_selection(
        rows: &[&crate::health::HealthRow],
        batches: &[SavedBatch],
    ) -> Option<Self> {
        let mut requests = Self::grouped_selection(rows, batches);
        (requests.len() == 1).then(|| requests.remove(0))
    }

    pub(crate) fn grouped_selection(
        rows: &[&crate::health::HealthRow],
        batches: &[SavedBatch],
    ) -> Vec<Self> {
        let clean: BTreeSet<_> = rows
            .iter()
            .filter(|row| {
                row.status == crate::health::CLEAN
                    && row.approved_replacement.is_none()
                    && row.output_path.is_none()
            })
            .map(|row| crate::queue_selection::key(&row.path))
            .collect();
        if clean.is_empty() {
            return Vec::new();
        }
        let mut requests = Vec::new();
        for batch in batches.iter().filter(|batch| batch.pending()) {
            let paths: Vec<_> = batch
                .results
                .iter()
                .filter_map(retryable_failure)
                .filter(|path| clean.contains(&crate::queue_selection::key(path)))
                .map(Path::to_owned)
                .collect();
            if paths.is_empty() {
                continue;
            }
            requests.push(Self {
                batch_id: batch.id.clone(),
                generation: batch.generation,
                paths,
            });
        }
        requests
    }

    pub(crate) fn count(&self) -> usize {
        self.paths.len()
    }

    pub(crate) fn batch_id(&self) -> &str {
        &self.batch_id
    }

    pub(crate) fn begin(self, cancelled: &AtomicBool) -> Result<(Lease, Vec<usize>)> {
        self.begin_at(&super::default_root()?, cancelled)
    }

    fn begin_at(self, root: &Path, cancelled: &AtomicBool) -> Result<(Lease, Vec<usize>)> {
        let mut lease = Lease::resume_at(root, &self.batch_id)?;
        if cancelled.load(Ordering::Acquire) {
            return Err("The compression retry was stopped.".into());
        }
        let indices = self.prepare(&mut lease.batch)?;
        Ok((lease, indices))
    }

    pub(crate) fn prepare(&self, batch: &mut SavedBatch) -> Result<Vec<usize>> {
        if batch.id != self.batch_id || batch.generation != self.generation || !batch.pending() {
            return Err(
                "The saved batch changed. Review its current queue before retrying.".into(),
            );
        }
        let requested: BTreeSet<_> = self
            .paths
            .iter()
            .map(|path| crate::queue_selection::key(path))
            .collect();
        let indices: Vec<_> = batch
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| requested.contains(&crate::queue_selection::key(&item.path)))
            .map(|(index, _)| index)
            .collect();
        let confirmed: BTreeSet<_> = batch
            .results
            .iter()
            .filter_map(retryable_failure)
            .map(crate::queue_selection::key)
            .filter(|key| requested.contains(key))
            .collect();
        if requested.is_empty()
            || requested.len() != self.paths.len()
            || confirmed != requested
            || indices.len() != requested.len()
        {
            return Err("Some selected videos are no longer held for compression retry.".into());
        }
        // The normal resume worker commits the retry first, then verifies each
        // selected source stamp and journal before admitting any encoding.
        for row in &mut batch.results {
            if retryable_failure(row)
                .is_some_and(|path| requested.contains(&crate::queue_selection::key(path)))
            {
                row["Status"] = json!("Queued");
                row["QueueComplete"] = json!(false);
                row["ReviewHold"] = json!(false);
            }
        }
        Ok(indices)
    }
}

pub(crate) fn applies_to_queue(result: &Value, current: &Settings, batches: &[SavedBatch]) -> bool {
    let Some(id) = result["ReviewedBatchId"].as_str() else {
        return true;
    };
    let Some(owner) = batches.iter().find(|batch| batch.id == id) else {
        return false;
    };
    let Some(path) = result["SourcePath"].as_str().map(Path::new) else {
        return false;
    };
    backend::sample_path_equal(
        Path::new(&owner.settings.source),
        Path::new(&current.source),
    )
    .unwrap_or(false)
        && backend::sample_path_equal(Path::new(&owner.settings.work), Path::new(&current.work))
            .unwrap_or(false)
        && backend::sample_expected_settings(current)
            .is_ok_and(|(_, hash)| result["SettingsHash"] == hash)
        && !batches.iter().any(|batch| {
            batch.id != id
                && batch.pending()
                && result_slot(batch, path)
                    .is_some_and(|slot| batch.results[slot]["Status"] == "Failed")
        })
}

// Queue and older recovery records may have no stored owner. Use the snapshots
// the GUI already loaded, and defer filesystem/stamp verification to approval.
pub(crate) fn bind_unique(
    row: &mut crate::health::HealthRow,
    batches: &[SavedBatch],
    current: &Settings,
) {
    if row.recovery_batch.is_some() {
        return;
    }
    let Some(copy) = row.compressed_recovery() else {
        return;
    };
    let work = row
        .recovery_work
        .as_deref()
        .unwrap_or(Path::new(current.work.trim()));
    let mut owners = batches.iter().filter(|batch| {
        batch.pending()
            && backend::sample_path_equal(work, Path::new(batch.settings.work.trim()))
                .unwrap_or(false)
            && result_slot(batch, &row.path).is_some_and(|slot| {
                let value = &batch.results[slot];
                value["InheritedReviewHold"] != true
                    && matches!(value["Status"].as_str(), Some("Failed" | "Skipped"))
            })
            && backend::sample_expected_settings(&batch.settings)
                .is_ok_and(|(_, hash)| hash == copy.settings_hash)
    });
    if let Some(first) = owners.next()
        && owners.next().is_none()
    {
        row.recovery_batch = Some(first.id.clone());
    }
}

fn eligible(batch: &SavedBatch, settings: &Settings, copy: &ReviewedCopy, original: &Path) -> bool {
    let pair = &copy.pair;
    if !batch.pending()
        || !backend::sample_path_equal(
            Path::new(settings.work.trim()),
            Path::new(batch.settings.work.trim()),
        )
        .unwrap_or(false)
        || !backend::sample_expected_settings(&batch.settings)
            .is_ok_and(|(_, hash)| hash == copy.settings_hash)
    {
        return false;
    }
    let key = crate::queue_selection::key(&pair.original_path);
    let Some(index) = batch
        .items
        .iter()
        .position(|item| crate::queue_selection::key(&item.path) == key)
    else {
        return false;
    };
    let Some(slot) = result_slot(batch, &pair.original_path) else {
        return false;
    };
    let previous = &batch.results[slot];
    if previous["InheritedReviewHold"] == true
        || !matches!(previous["Status"].as_str(), Some("Failed" | "Skipped"))
    {
        return false;
    }
    if previous
        .get("ReviewedCopyIntent")
        .and_then(|value| serde_json::from_value::<ReviewedCopy>(value.clone()).ok())
        .as_ref()
        == Some(copy)
    {
        return true;
    }
    if let Some(hash) = previous["SourceHash"]
        .as_str()
        .filter(|hash| !hash.is_empty())
    {
        return hash.eq_ignore_ascii_case(&pair.original_sha256);
    }
    if let Some(stamp) = &batch.source_stamps[index] {
        return stamp.bytes == pair.original_length && stamp.matches(original);
    }
    let bytes = batch.items[index].size_bytes;
    bytes == 0 || bytes == pair.original_length
}

impl Approval {
    pub(crate) fn prepare(
        bound_id: Option<&str>,
        settings: &Settings,
        pair: &RecordedPair,
        settings_hash: &str,
        original: &Path,
    ) -> Result<Option<Self>> {
        let Some(id) = bound_id else {
            return Ok(None);
        };
        Self::prepare_at(
            &super::default_root()?,
            id,
            settings,
            pair,
            settings_hash,
            original,
        )
    }

    fn prepare_at(
        root: &Path,
        id: &str,
        settings: &Settings,
        pair: &RecordedPair,
        settings_hash: &str,
        original: &Path,
    ) -> Result<Option<Self>> {
        let copy = ReviewedCopy {
            pair: pair.clone(),
            settings_hash: settings_hash.into(),
        };
        if !super::valid_id(id) || super::metadata_path_absent(&root.join(id))? {
            return Ok(None);
        }
        let snapshot = super::read_at(root, id)?;
        if backend::sample_expected_settings(&snapshot.settings)?.1 == settings_hash {
            crate::health::compression::check_requested_container(&snapshot.settings, pair)?;
        }
        if !eligible(&snapshot, settings, &copy, original) {
            return Ok(None);
        }
        let mut lease = Lease::resume_at(root, id)?;
        if !eligible(&lease.batch, settings, &copy, original) {
            return Ok(None);
        }
        let slot = result_slot(&lease.batch, &pair.original_path)
            .ok_or("The held video left its saved batch.")?;
        lease.batch.results[slot]["ReviewedCopyIntent"] = json!(copy);
        let state = lease.batch.state.clone();
        lease.save(&state)?;
        Ok(Some(Self { lease, copy }))
    }

    pub(crate) fn finish(mut self, tx: &Sender<Event>) -> Result<()> {
        if !has_receipt(&self.lease.batch, &self.copy)? {
            return Err("The replacement has no completed approval receipt yet. Its saved batch item is still held.".into());
        }
        let value = completion(&self.copy);
        self.lease.batch.remember_result(&value);
        update_state(&mut self.lease.batch);
        let state = self.lease.batch.state.clone();
        self.lease.save(&state)?;
        let mut display_result = value;
        display_result["ReviewedBatchId"] = json!(self.lease.batch.id);
        let _ = tx.send(Event::VideoResult(display_result));
        let _ = tx.send(Event::BatchSaved(Box::new(self.lease.batch.clone())));
        Ok(())
    }
}

fn completion(copy: &ReviewedCopy) -> Value {
    let pair = &copy.pair;
    json!({"SourcePath":pair.original_path,"OutputPath":pair.target_path,
        "SourceBytes":pair.original_length,"OutputBytes":pair.output_length,
        "SourceHash":pair.original_sha256,"OutputHash":pair.output_sha256,"SettingsHash":copy.settings_hash,
        "Status":"Replaced","QueueComplete":true,"ReviewedRecovery":true,
        "Reason":"The reviewed compressed recovery was verified at the original location."})
}

fn has_receipt(batch: &SavedBatch, copy: &ReviewedCopy) -> Result<bool> {
    let health = Path::new(batch.settings.work.trim()).join("health-runs");
    if !copy
        .pair
        .output_path
        .parent()
        .and_then(Path::parent)
        .is_some_and(|actual| backend::sample_path_equal(actual, &health).unwrap_or(false))
        || backend::sample_expected_settings(&batch.settings)?.1 != copy.settings_hash
        || crate::health::compression::check_requested_container(&batch.settings, &copy.pair)
            .is_err()
    {
        return Ok(false);
    }
    return_outputs::reviewed_replacement_complete(&health.join("approved-returns"), &copy.pair)
}

fn update_state(batch: &mut SavedBatch) {
    let indexed = backend::saved_result_index(&batch.results);
    if batch.items.iter().all(|item| {
        indexed
            .get(&crate::queue_selection::key(&item.path))
            .is_some_and(|result| backend::terminal_batch_result(result))
    }) {
        batch.state = "Complete".into();
    } else if batch.state == "Needs Attention"
        && !batch.results.iter().any(|row| row["Status"] == "Failed")
    {
        batch.state = "Stopped".into();
    }
}

pub(super) fn replay(batch: &mut SavedBatch) {
    // Read only the matching, checksummed local return receipt. A missing or
    // damaged receipt keeps its original failure and cannot block other jobs.
    let mut changed = false;
    for slot in 0..batch.results.len() {
        let row = &batch.results[slot];
        let Some(marker) = row.get("ReviewedCopyIntent") else {
            continue;
        };
        let Ok(copy) = serde_json::from_value::<ReviewedCopy>(marker.clone()) else {
            continue;
        };
        if row["SourcePath"].as_str().is_some_and(|path| {
            crate::queue_selection::key(Path::new(path))
                == crate::queue_selection::key(&copy.pair.original_path)
        }) && has_receipt(batch, &copy).unwrap_or(false)
        {
            let mut resolved = completion(&copy);
            resolved["SourcePath"] = row["SourcePath"].clone();
            batch.results[slot] = resolved;
            changed = true;
        }
    }
    if changed {
        update_state(batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MediaItem;
    use std::{
        fs,
        path::PathBuf,
        sync::{atomic::AtomicBool, mpsc},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn clean_selection_queues_one_held_video_and_preserves_the_saved_batch() {
        let fixture = Fixture::new(true, "mkv");
        let root = fixture.root.join("batches");
        let snapshot = super::super::read_at(&root, &fixture.id).unwrap();
        let clean = crate::health::HealthRow {
            path: fixture.pair.original_path.clone(),
            status: crate::health::CLEAN.into(),
            ..Default::default()
        };
        let report = std::slice::from_ref(&snapshot);
        let retry = CompressionRetry::for_selection(&[&clean], report).unwrap();
        assert_eq!(retry.count(), 1);
        let stale = CompressionRetry::for_selection(&[&clean], report).unwrap();
        let cancelled = AtomicBool::new(true);
        assert!(
            CompressionRetry::for_selection(&[&clean], report)
                .unwrap()
                .begin_at(&root, &cancelled)
                .is_err()
        );
        assert_eq!(
            super::super::read_at(&root, &fixture.id).unwrap().results,
            snapshot.results
        );
        cancelled.store(false, Ordering::Release);
        let (mut lease, indices) = retry.begin_at(&root, &cancelled).unwrap();
        assert_eq!(indices, [0]);
        assert_eq!(
            super::super::read_at(&root, &fixture.id).unwrap().results,
            snapshot.results
        );
        lease.save("Running").unwrap();
        let updated = lease.batch.results.clone();
        drop(lease);
        let saved = super::super::read_at(&root, &fixture.id).unwrap();
        assert_eq!(saved.results, updated);
        assert_eq!(saved.settings, snapshot.settings);
        assert_eq!(saved.paths(), snapshot.paths());
        let chosen = result_slot(&saved, &clean.path).unwrap();
        assert_eq!(saved.results[chosen]["Status"], "Queued");
        assert_eq!(saved.results[chosen]["QueueComplete"], false);
        assert_eq!(
            saved.results[chosen]["Reason"],
            snapshot.results[chosen]["Reason"]
        );
        let held = result_slot(&saved, &saved.items[1].path).unwrap();
        assert_eq!(saved.results[held], snapshot.results[held]);
        assert!(
            saved.source_stamps[0]
                .as_ref()
                .unwrap()
                .matches(&clean.path)
        );
        assert!(
            stale
                .begin_at(&root, &cancelled)
                .err()
                .unwrap()
                .contains("batch changed")
        );
        assert!(CompressionRetry::for_selection(&[&clean], &[saved]).is_none());
    }

    #[test]
    fn retry_selection_excludes_damaged_replaced_and_ambiguous_results() {
        let fixture = Fixture::new(false, "mkv");
        let root = fixture.root.join("batches");
        let mut saved = super::super::read_at(&root, &fixture.id).unwrap();
        let mut clean = crate::health::HealthRow {
            path: fixture.pair.original_path.clone(),
            status: crate::health::CLEAN.into(),
            ..Default::default()
        };
        assert!(
            CompressionRetry::for_selection(&[&clean], &[saved.clone(), saved.clone()]).is_none()
        );
        clean.approved_replacement = Some(fixture.pair.target_path.clone());
        assert!(CompressionRetry::for_selection(&[&clean], std::slice::from_ref(&saved)).is_none());
        clean.approved_replacement = None;
        clean.status = crate::health::SALVAGE_FAILED.into();
        assert!(CompressionRetry::for_selection(&[&clean], std::slice::from_ref(&saved)).is_none());
        clean.status = crate::health::CLEAN.into();
        saved.results[0]["Reason"] = json!("Original return pending: generated protected file");
        assert!(CompressionRetry::for_selection(&[&clean], std::slice::from_ref(&saved)).is_none());
        saved.results[0]["Reason"] = json!("Generated hold");
        saved.results[0]["ReviewedCopyIntent"] = json!({"test": true});
        assert!(CompressionRetry::for_selection(&[&clean], &[saved]).is_none());
    }

    #[test]
    fn distinct_saved_batches_offer_independent_retries_for_the_checked_rows() {
        let first = Fixture::new(false, "mkv");
        let second = Fixture::new(false, "mp4");
        let batches: Vec<_> = [&first, &second]
            .iter()
            .map(|fixture| {
                super::super::read_at(&fixture.root.join("batches"), &fixture.id).unwrap()
            })
            .collect();
        let rows: Vec<_> = [&first, &second]
            .iter()
            .map(|fixture| crate::health::HealthRow {
                path: fixture.pair.original_path.clone(),
                status: crate::health::CLEAN.into(),
                ..Default::default()
            })
            .collect();
        let retries =
            CompressionRetry::grouped_selection(&rows.iter().collect::<Vec<_>>(), &batches);
        assert_eq!(retries.len(), 2);
        for (index, retry) in retries.into_iter().enumerate() {
            assert_eq!(retry.batch_id, batches[index].id);
            assert_eq!(retry.paths, [rows[index].path.clone()]);
            let mut batch = batches[index].clone();
            assert_eq!(retry.prepare(&mut batch).unwrap(), [0]);
            assert_eq!(batch.settings, batches[index].settings);
        }
    }

    #[test]
    fn retry_timing_and_name_conflicts_together_but_leave_protected_results_alone() {
        let fixture = Fixture::new(true, "mkv");
        let mut batch = super::super::read_at(&fixture.root.join("batches"), &fixture.id).unwrap();
        assert!(CompressionRetry::timing_or_naming(&batch).is_none());
        batch.results[0]["Reason"] = json!("Output filename collision: two videos");
        batch.results[1]["Reason"] =
            json!("Validation failed: duration differs by more than 0.5 seconds.");
        for flag in [
            "ReturnPending",
            "InheritedReviewHold",
            "LocalOriginalOnly",
            "QueueComplete",
        ] {
            batch.results[0][flag] = json!(true);
            assert_eq!(CompressionRetry::counts(&batch), (1, 0));
            assert_eq!(
                CompressionRetry::timing_or_naming(&batch).unwrap().count(),
                1
            );
            batch.results[0][flag] = json!(false);
        }
        batch.results[0]["Reason"] = json!(
            "Held until the saved batch is cleared. Previous failure: Output filename collision: two videos"
        );
        let request = CompressionRetry::timing_or_naming(&batch).unwrap();
        assert_eq!(request.prepare(&mut batch).unwrap(), [0, 1]);
        assert!(batch.results.iter().all(|row| row["Status"] == "Queued"));
    }

    #[test]
    fn ac3_retry_requeues_only_the_matching_unprotected_audio_failure() {
        let fixture = Fixture::new(true, "mkv");
        let root = fixture.root.join("batches");
        let mut batch = super::super::read_at(&root, &fixture.id).unwrap();
        let original = batch.results.clone();
        let failure = "decode failed (exit -1094995529): [ac3 @ 1234] delta bit allocation strategy reserved\n[aist#0:1/ac3 @ 5678] corrupt decoded frame";
        batch.results[0]["Reason"] = json!(failure);
        batch.results[1]["Reason"] = json!(failure);
        batch.results[1]["LocalOriginalOnly"] = json!(true);
        let protected = batch.results[1].clone();
        assert_eq!(CompressionRetry::counts(&batch), (0, 1));
        assert_eq!(CompressionRetry::damaged_ac3(&batch).unwrap().count(), 1);
        batch.results[0]["Reason"] = json!(failure.lines().next().unwrap());
        let retry = CompressionRetry::damaged_ac3(&batch).unwrap();
        assert_eq!(retry.count(), 1);
        assert_eq!(retry.prepare(&mut batch).unwrap(), [0]);
        assert_eq!(batch.results[0]["Status"], "Queued");
        assert_eq!(batch.results[1], protected);
        batch.results = original;
        assert!(CompressionRetry::damaged_ac3(&batch).is_none());
    }

    struct Fixture {
        root: PathBuf,
        settings: Settings,
        pair: RecordedPair,
        id: String,
        hash: String,
    }

    impl Fixture {
        fn new(two: bool, container: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("mf-approved-batch-{}-{nonce}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let source = root.join("source");
            let work = root.join("jobs");
            let run = work.join("health-runs").join("generated-run");
            fs::create_dir(&source).unwrap();
            fs::create_dir_all(&run).unwrap();
            fs::create_dir(work.join("health-runs").join("approved-returns")).unwrap();
            let settings = Settings {
                source: source.to_string_lossy().into_owned(),
                work: work.to_string_lossy().into_owned(),
                container: container.into(),
                ..Settings::default()
            };
            let original = b"first generated original";
            let copy = b"generated verified copy";
            let pair = RecordedPair {
                audio_repair_stream: None,
                original_path: source.join("one.mp4"),
                target_path: source.join("one.mkv"),
                output_path: run.join("compressed.mkv"),
                original_length: original.len() as u64,
                output_length: copy.len() as u64,
                original_sha256: super::super::digest(original).unwrap(),
                output_sha256: super::super::digest(copy).unwrap(),
            };
            fs::write(&pair.original_path, original).unwrap();
            fs::write(&pair.output_path, copy).unwrap();
            let mut items = vec![MediaItem {
                path: pair.original_path.clone(),
                size_bytes: pair.original_length,
                ..Default::default()
            }];
            if two {
                let path = source.join("two.mp4");
                fs::write(&path, b"other source").unwrap();
                items.push(MediaItem {
                    path,
                    size_bytes: 12,
                    ..Default::default()
                });
            }
            let mut lease =
                Lease::begin_at(&root.join("batches"), settings.clone(), items).unwrap();
            for (index, path) in lease.batch.paths().into_iter().enumerate() {
                lease.batch.source_stamps[index] = super::super::SourceStamp::read(&path);
                lease.batch.remember_result(
                    &json!({"SourcePath":path, "Status":"Failed", "Reason":"Generated hold"}),
                );
            }
            lease.save("Needs Attention").unwrap();
            let id = lease.batch.id.clone();
            let hash = backend::sample_expected_settings(&settings).unwrap().1;
            Self {
                root,
                settings,
                pair,
                id,
                hash,
            }
        }

        fn read(&self) -> SavedBatch {
            super::super::read_at(&self.root.join("batches"), &self.id).unwrap()
        }
        fn prepare(&self) -> Approval {
            Approval::prepare_at(
                &self.root.join("batches"),
                &self.id,
                &self.settings,
                &self.pair,
                &self.hash,
                &self.pair.original_path,
            )
            .unwrap()
            .unwrap()
        }
        fn publish(&self) {
            let root = Path::new(&self.settings.work)
                .join("health-runs")
                .join("approved-returns");
            let returned = return_outputs::approve_recovery(
                &self.pair,
                &root,
                &AtomicBool::new(false),
                |_| {},
            )
            .unwrap();
            assert!(return_outputs::reviewed_replacement_complete(&root, &self.pair).unwrap());
            assert_eq!(
                fs::read(returned.original_backup.unwrap()).unwrap(),
                b"first generated original"
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn reviewed_status_updates_only_the_matching_visible_queue() {
        let fixture = Fixture::new(false, "mkv");
        let current = fixture.read();
        let result = json!({"ReviewedBatchId":fixture.id,"SourcePath":fixture.pair.original_path,"SettingsHash":fixture.hash});
        assert!(applies_to_queue(
            &result,
            &fixture.settings,
            std::slice::from_ref(&current)
        ));
        let other_profile = Settings {
            crf: 19,
            ..fixture.settings.clone()
        };
        assert!(!applies_to_queue(
            &result,
            &other_profile,
            std::slice::from_ref(&current)
        ));
        let mut other_hold = current.clone();
        other_hold.id = "another-batch".into();
        assert!(!applies_to_queue(
            &result,
            &fixture.settings,
            &[current, other_hold]
        ));
        assert!(applies_to_queue(
            &json!({"Status":"Replaced"}),
            &other_profile,
            &[]
        ));
    }

    #[test]
    fn older_wrong_container_cannot_be_approved_adopted_or_replayed() {
        let fixture = Fixture::new(false, "original");
        let pair = &fixture.pair; // This old receipt copied an original MP4 to MKV.
        let input = RecordedPair {
            output_path: pair.output_path.with_file_name("recovered-input.mkv"),
            ..pair.clone()
        };
        let row = crate::health::HealthRow {
            path: pair.original_path.clone(),
            output_path: Some(input.output_path.clone()),
            compressed_recovery: Some(
                serde_json::from_value(json!({
                    "input_sha256": input.output_sha256, "settings_hash": fixture.hash, "pair": pair
                }))
                .unwrap(),
            ),
            recovery_pair: Some(input),
            ..Default::default()
        };
        let (tx, _) = mpsc::channel();
        assert!(row.compressed_recovery().is_some());
        assert!(
            crate::health::approve_recovered_video(
                &fixture.settings,
                row.clone(),
                &pair.output_path,
                false,
                &tx,
                &AtomicBool::new(false)
            )
            .is_err_and(|error| error.contains("Compress Recovered Copies"))
        );
        let root = fixture.root.join("batches");
        let other_current = Settings {
            container: "mkv".into(),
            ..fixture.settings.clone()
        };
        assert!(
            crate::health::approve_recovered_video(
                &other_current,
                row,
                &pair.output_path,
                false,
                &tx,
                &AtomicBool::new(false)
            )
            .is_err_and(|error| error.contains("cannot be confirmed"))
        );
        assert!(
            Approval::prepare_at(
                &root,
                &fixture.id,
                &other_current,
                pair,
                &fixture.hash,
                &pair.original_path
            )
            .is_err_and(|error| error.contains("MP4"))
        );
        assert_eq!(
            fs::read(&pair.original_path).unwrap(),
            b"first generated original"
        );
        assert!(pair.output_path.is_file());

        let mut lease = Lease::resume_at(&root, &fixture.id).unwrap();
        lease.batch.results[0]["ReviewedCopyIntent"] = json!(ReviewedCopy {
            pair: pair.clone(),
            settings_hash: fixture.hash.clone()
        });
        lease.save("Needs Attention").unwrap();
        drop(lease);
        fixture.publish(); // Physical receipt left behind by the earlier version.
        let saved = fixture.read();
        assert!(saved.pending());
        assert_eq!(saved.results[0]["Status"], "Failed");
        assert_eq!(
            fs::read(&pair.target_path).unwrap(),
            b"generated verified copy"
        );
    }

    #[test]
    fn approval_replays_only_the_matching_hold_after_crash_during_checkpointing() {
        let fixture = Fixture::new(true, "mkv");
        let approval = fixture.prepare();
        assert_eq!(fixture.read().results[0]["Status"], "Failed");
        fixture.publish();
        drop(approval); // Return succeeded, before the checkpoint was finalised.
        let mut lease = Lease::resume_at(&fixture.root.join("batches"), &fixture.id).unwrap();
        let first = result_slot(&lease.batch, &fixture.pair.original_path).unwrap();
        assert_eq!(lease.batch.results[first]["Status"], "Replaced");
        assert_eq!(lease.batch.results[first]["SettingsHash"], fixture.hash);
        assert_eq!(lease.batch.results[1 - first]["Status"], "Failed");
        assert_eq!(lease.batch.state, "Needs Attention");
        lease.save("Needs Attention").unwrap();
        drop(lease);
        assert_eq!(fixture.read().results[first]["QueueComplete"], true);
    }

    #[test]
    fn approval_checks_profile_store_and_item_before_releasing_the_last_hold() {
        let fixture = Fixture::new(false, "mkv");
        let root = fixture.root.join("batches");
        let mut other = fixture.settings.clone();
        other.work = fixture
            .root
            .join("other-jobs")
            .to_string_lossy()
            .into_owned();
        assert!(
            Approval::prepare_at(
                &root,
                &fixture.id,
                &other,
                &fixture.pair,
                &fixture.hash,
                &fixture.pair.original_path
            )
            .unwrap()
            .is_none()
        );
        assert!(
            Approval::prepare_at(
                &root,
                &fixture.id,
                &fixture.settings,
                &fixture.pair,
                "different-profile",
                &fixture.pair.original_path
            )
            .unwrap()
            .is_none()
        );
        let other_pair = RecordedPair {
            original_path: fixture.pair.original_path.with_file_name("other.mp4"),
            ..fixture.pair.clone()
        };
        assert!(
            Approval::prepare_at(
                &root,
                &fixture.id,
                &fixture.settings,
                &other_pair,
                &fixture.hash,
                &other_pair.original_path
            )
            .unwrap()
            .is_none()
        );
        assert!(
            fixture.read().results[0]
                .get("ReviewedCopyIntent")
                .is_none()
        );
        let approval = fixture.prepare();
        let (tx, rx) = mpsc::channel();
        fixture.publish();
        approval.finish(&tx).unwrap();
        assert!(
            rx.try_iter()
                .any(|event| matches!(event, Event::BatchSaved(saved) if !saved.pending()))
        );
        let reopened = fixture.read();
        assert!(!reopened.pending());
        assert_eq!(
            reopened.results[0]["OutputPath"],
            json!(fixture.pair.target_path)
        );
    }
}

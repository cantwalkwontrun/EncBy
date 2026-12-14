// Language: en-GB
//! Per-video results and planning estimates are independent of phase counters.
use crate::{
    model::{MediaItem, Settings},
    queue_selection::key,
    work_progress::Eta,
};
use serde_json::Value;
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Completed,
    Skipped,
    Failed,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub completed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub active: usize,
    pub total: usize,
}
impl Counts {
    /// Remaining includes active work; failed and skipped items are no longer
    /// awaiting work in this run, even though they were not completed outputs.
    pub fn remaining(self) -> usize {
        self.total.saturating_sub(
            self.completed
                .saturating_add(self.skipped)
                .saturating_add(self.failed),
        )
    }
    pub fn label(self) -> String {
        let mut parts = vec![
            format!("{} completed", self.completed),
            format!("{} skipped", self.skipped),
        ];
        if self.failed > 0 {
            parts.push(format!("{} failed", self.failed));
        }
        parts.push(format!("{} active", self.active));
        parts.push(format!("{} remaining", self.remaining()));
        parts.push(format!("{} total", self.total));
        parts.join(" · ")
    }
}
struct Active {
    remaining: Option<Eta>,
    elapsed: Option<f64>,
    project: bool,
}
pub struct RunProgress {
    work: BTreeMap<String, Option<f64>>,
    outcomes: BTreeMap<String, Outcome>,
    active: BTreeMap<String, Active>,
    costs: VecDeque<f64>,
    epoch: Option<u64>,
    outstanding_sizes: BTreeMap<u64, usize>,
    active_expected: Option<usize>,
    cached_eta: Cell<Option<Option<Eta>>>,
    totals: Counts,
    outstanding_work: f64,
    outstanding_unknown: usize,
}

fn positive(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|number| number.is_finite() && *number > 0.0)
}
fn workload(item: &MediaItem, settings: &Settings) -> Option<f64> {
    let codec = item.codec.to_ascii_lowercase();
    let mp4 = crate::model::is_mp4_input(&item.path, &item.format_name);
    if (settings.max_frame_rate != "original" && (!item.fps.is_finite() || item.fps <= 0.0))
        || (mp4 && settings.max_height > 0 && item.height == 0)
    {
        return None;
    }
    match settings.video_processing(
        if codec == "h265" { "hevc" } else { &codec },
        mp4,
        u64::from(item.height),
        crate::model::frame_rate_reduction(item.fps, &settings.max_frame_rate),
    ) {
        crate::model::VideoProcessing::Encode => {}
        crate::model::VideoProcessing::SkipEfficient => return Some(0.0),
        // Stream copying is I/O bound. Never charge it at an encoder's speed or as free.
        crate::model::VideoProcessing::CopyToMatroska => return None,
    }
    if item.width == 0
        || item.height == 0
        || !item.duration_seconds.is_finite()
        || item.duration_seconds <= 0.0
        || !item.fps.is_finite()
        || item.fps <= 0.0
    {
        return None;
    }
    let scale = if settings.max_height > 0 {
        (settings.max_height as f64 / item.height as f64).min(1.0)
    } else {
        1.0
    };
    let fps = crate::model::frame_rate_ratio(&settings.max_frame_rate)
        .map_or(item.fps, |(n, d)| item.fps.min(n as f64 / d as f64));
    let units = item.duration_seconds
        * (fps / 30.0)
        * (item.width as f64 * item.height as f64 * scale * scale / (1280.0 * 720.0));
    (units.is_finite() && units > 0.0).then_some(units)
}
fn remaining(value: &Value) -> Option<Eta> {
    let seconds = value["FileSecondsRemaining"]
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0 && *seconds <= i32::MAX as f64)?;
    let range = value["FileEtaLowerSeconds"]
        .as_f64()
        .zip(value["FileEtaUpperSeconds"].as_f64())
        .filter(|(low, high)| {
            low.is_finite()
                && high.is_finite()
                && *low >= 0.0
                && *low <= seconds
                && *high >= seconds
                && *high <= i32::MAX as f64
        })
        .map(|(low, high)| (low.ceil() as i64, high.ceil() as i64));
    Some(Eta {
        seconds: seconds.ceil() as i64,
        range,
    })
}
impl RunProgress {
    pub fn new(items: &[MediaItem], settings: &Settings) -> Self {
        let excluded: BTreeSet<_> = settings
            .excluded_paths
            .iter()
            .map(|path| key(Path::new(path)))
            .collect();
        let work: BTreeMap<_, _> = items
            .iter()
            .map(|item| {
                let path = key(&item.path);
                let units = if excluded.contains(&path) {
                    Some(0.0)
                } else {
                    workload(item, settings)
                };
                (path, units)
            })
            .collect();
        let totals = Counts {
            total: work.len(),
            ..Default::default()
        };
        let mut outstanding_sizes = BTreeMap::new();
        for units in work.values().flatten() {
            *outstanding_sizes.entry(units.to_bits()).or_default() += 1;
        }
        let outstanding_work = work.values().filter_map(|units| *units).sum();
        let outstanding_unknown = work.values().filter(|units| units.is_none()).count();
        Self {
            work,
            outcomes: BTreeMap::new(),
            active: BTreeMap::new(),
            costs: VecDeque::new(),
            totals,
            outstanding_work,
            outstanding_unknown,
            epoch: None,
            outstanding_sizes,
            active_expected: None,
            cached_eta: Cell::new(None),
        }
    }
    fn adjust_count(&mut self, outcome: Outcome, add: bool) {
        let count = match outcome {
            Outcome::Completed => &mut self.totals.completed,
            Outcome::Skipped => &mut self.totals.skipped,
            Outcome::Failed => &mut self.totals.failed,
        };
        if add {
            *count += 1;
        } else {
            *count -= 1;
        }
    }
    fn epoch(&mut self, revision: u64) {
        self.cached_eta.set(None);
        if self.epoch.is_some_and(|previous| previous != revision) {
            self.costs.clear();
            self.active.clear();
            self.active_expected = None;
        }
        self.epoch = Some(revision);
    }
    pub fn restore_result(&mut self, value: &Value, revision: u64) {
        self.record_result(value, revision, false);
    }
    pub fn result(&mut self, value: &Value, revision: u64) {
        self.record_result(value, revision, true);
    }
    fn record_result(&mut self, value: &Value, revision: u64, learn: bool) {
        self.epoch(revision);
        let Some(path) = value["SourcePath"]
            .as_str()
            .map(|path| key(Path::new(path)))
        else {
            return;
        };
        if !self.work.contains_key(&path) {
            return;
        }
        let outcome = match value["Status"].as_str() {
            Some("Kept" | "Replaced") if value["QueueComplete"] == true => Outcome::Completed,
            Some("Skipped") if value["QueueComplete"] == true => Outcome::Skipped,
            Some("Failed") => Outcome::Failed,
            _ => return,
        };
        let previous = self.outcomes.get(&path).copied();
        if matches!(previous, Some(Outcome::Completed | Outcome::Skipped))
            && outcome == Outcome::Failed
        {
            return;
        }
        if previous != Some(outcome) {
            if let Some(previous) = self.outcomes.insert(path.clone(), outcome) {
                self.adjust_count(previous, false);
            } else {
                match self.work[&path] {
                    Some(units) => {
                        self.outstanding_work -= units;
                        let key = units.to_bits();
                        if let Some(count) = self.outstanding_sizes.get_mut(&key) {
                            *count -= 1;
                            if *count == 0 {
                                self.outstanding_sizes.remove(&key);
                            }
                        }
                    }
                    None => self.outstanding_unknown -= 1,
                }
            }
            self.adjust_count(outcome, true);
        }
        self.active.remove(&path);
        if learn
            && !matches!(previous, Some(Outcome::Completed | Outcome::Skipped))
            && outcome != Outcome::Failed
            && value["ProcessingSampleEligible"] == true
            && value["ProcessingCpuBudgetRevision"].as_u64() == Some(revision)
            && let Some((seconds, units)) = positive(&value["ProcessingSeconds"])
                .zip(self.work[&path].filter(|units| *units > 0.0))
        {
            let cost = seconds / units;
            if cost.is_finite() && cost > 0.0 {
                self.costs.push_back(cost);
                while self.costs.len() > 8 {
                    self.costs.pop_front();
                }
            }
        }
    }
    fn active_entry(&mut self, value: &Value, retry_started: bool) {
        let Some(path) = value["File"].as_str().map(|path| key(Path::new(path))) else {
            return;
        };
        if !self.work.contains_key(&path) {
            return;
        }
        // A resumed item can have a recorded failure and subsequently be
        // admitted for a new attempt. Once active it is pending again; the old
        // failure must not hide its live ETA or count it as already processed.
        match self.outcomes.get(&path) {
            Some(Outcome::Failed) if retry_started => {
                self.outcomes.remove(&path);
                self.adjust_count(Outcome::Failed, false);
                match self.work[&path] {
                    Some(units) => {
                        self.outstanding_work += units;
                        *self.outstanding_sizes.entry(units.to_bits()).or_default() += 1;
                    }
                    None => self.outstanding_unknown += 1,
                }
            }
            Some(Outcome::Failed) => return,
            Some(Outcome::Completed | Outcome::Skipped) => return,
            None => {}
        }
        self.active.insert(
            path,
            Active {
                remaining: remaining(value),
                elapsed: positive(&value["TransactionActiveSeconds"]),
                project: value["CanProjectQueuedWork"] == true,
            },
        );
    }
    pub fn observe(&mut self, value: &Value, revision: u64) {
        self.epoch(revision);
        if let Some(active) = value["ActiveFiles"].as_u64() {
            self.active_expected = usize::try_from(active).ok();
            if active == 0 {
                self.active.clear();
                return;
            }
        }
        let retry_started = value["ActiveFiles"]
            .as_u64()
            .is_some_and(|active| active > 0);
        if let Some(entries) = value["ActiveFileEstimates"].as_array() {
            self.active.clear();
            for entry in entries.iter().take(4) {
                self.active_entry(entry, retry_started);
            }
        } else if value["ActiveFiles"].as_u64().unwrap_or(1) <= 1 {
            self.active.clear();
            self.active_entry(value, retry_started);
        }
    }
    pub fn remaining_and_total(&self) -> (usize, usize) {
        (
            self.work.len().saturating_sub(self.outcomes.len()),
            self.work.len(),
        )
    }
    pub fn counts(&self, active: usize) -> Counts {
        Counts {
            active: active.min(self.totals.remaining()),
            ..self.totals
        }
    }
    pub fn processed_percent(&self, terminal: bool) -> Option<f64> {
        let total = self.work.len();
        if total == 0 {
            return None;
        }
        let percent = 100.0 * self.outcomes.len().min(total) as f64 / total as f64;
        Some(if terminal { percent } else { percent.min(99.9) })
    }
    pub fn overall_eta(&self) -> Option<Eta> {
        if let Some(eta) = self.cached_eta.get() {
            return eta;
        }
        let eta = self.estimate(false);
        self.cached_eta.set(Some(eta));
        eta
    }

    pub fn pending_unknown(&self) -> usize {
        self.outstanding_unknown.saturating_sub(
            self.active
                .keys()
                .filter(|p| self.work[*p].is_none())
                .count(),
        )
    }
    pub fn known_eta(&self) -> Option<Eta> {
        self.estimate(true)
    }
    fn estimate(&self, partial: bool) -> Option<Eta> {
        if self
            .active_expected
            .is_some_and(|expected| expected != self.active.len())
        {
            return None;
        }
        let (mut pending, mut unknown) = (self.outstanding_work, self.outstanding_unknown);
        for path in self.active.keys() {
            match self.work[path] {
                Some(units) => pending -= units,
                None => unknown -= 1,
            }
        }
        if unknown != 0 && !partial {
            return None;
        }
        let pending = if self.totals.remaining() == self.active.len() || pending <= 0.0 {
            0.0
        } else {
            pending
        };
        if self.active.is_empty() && self.outcomes.len() < self.work.len() {
            return None;
        }
        let mut active_point: f64 = 0.0;
        let mut active_low: f64 = 0.0;
        let mut active_high: f64 = 0.0;
        let mut costs: Vec<f64> = self.costs.iter().copied().collect();
        for (path, active) in &self.active {
            let eta = active.remaining?;
            active_point = active_point.max(eta.seconds as f64);
            let (low, high) = eta.range.unwrap_or((eta.seconds, eta.seconds));
            active_low = active_low.max(low as f64);
            active_high = active_high.max(high as f64);
            if active.project
                && active.elapsed.is_some_and(|seconds| seconds >= 15.0)
                && let Some(units) = self.work[path].filter(|units| *units > 0.0)
            {
                let cost = (active.elapsed.unwrap() + eta.seconds as f64) / units;
                if cost.is_finite() && cost > 0.0 {
                    costs.push(cost);
                }
            }
        }
        if pending == 0.0 {
            return Some(Eta {
                seconds: active_point.ceil() as i64,
                range: Some((active_low.ceil() as i64, active_high.ceil() as i64)),
            });
        }
        if costs.is_empty() {
            return None;
        }
        costs.sort_by(f64::total_cmp);
        let middle = costs[costs.len() / 2];
        let low = costs[0] * 0.65;
        let high = costs[costs.len() - 1] * 1.5;
        // A group of n large jobs needs at least ceil(n/workers) waves, even
        // with idle workers. Bound per-frame cost for libraries of unique sizes.
        let mut queued = 0usize;
        let mut waves = 0.0_f64;
        for (&bits, &count) in self.outstanding_sizes.iter().rev().take(256) {
            let active = self
                .active
                .keys()
                .filter(|p| self.work[*p].is_some_and(|u| u.to_bits() == bits))
                .count();
            queued += count.saturating_sub(active);
            waves =
                waves.max(f64::from_bits(bits) * queued.div_ceil(self.active.len().max(1)) as f64);
        }
        let schedule = |cost: f64, bound: fn(Eta) -> i64| {
            let mut first = f64::INFINITY;
            let mut last = 0.0_f64;
            let mut total = 0.0;
            for eta in self.active.values().filter_map(|a| a.remaining) {
                let seconds = bound(eta) as f64;
                first = first.min(seconds);
                last = last.max(seconds);
                total += seconds;
            }
            last.max(first + waves * cost)
                .max((total + pending * cost) / self.active.len().max(1) as f64)
        };
        let point = schedule(middle, |e| e.seconds);
        let lower = schedule(low, |e| e.range.map_or(e.seconds, |r| r.0));
        let upper = schedule(high, |e| e.range.map_or(e.seconds, |r| r.1));
        if !point.is_finite() || !upper.is_finite() || upper > i32::MAX as f64 {
            return None;
        }
        Some(Eta {
            seconds: point.ceil() as i64,
            range: Some((lower.ceil() as i64, upper.ceil() as i64)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn item(index: usize) -> MediaItem {
        MediaItem {
            path: format!("C:\\generated\\item-{index}.mkv").into(),
            duration_seconds: 100.0,
            width: 1280,
            height: 720,
            fps: 30.0,
            codec: "h264".into(),
            ..Default::default()
        }
    }
    fn result(index: usize, status: &str, complete: bool) -> Value {
        json!({"SourcePath":item(index).path,"Status":status,"QueueComplete":complete})
    }
    #[test]
    fn workload_tracks_the_planner_and_restore_never_teaches_costs() {
        for codec in ["hevc", "av1"] {
            let mut v = item(0);
            v.codec = codec.into();
            v.path.set_extension("mp4");
            let mut settings = Settings {
                container: "mkv".into(),
                include_efficient_codecs: false,
                max_height: 720,
                ..Default::default()
            };
            settings.advanced_encoding.audio_mode = "copy".into();
            v.height = 800;
            assert!(workload(&v, &settings).unwrap() > 0.0);
            v.height = 720;
            assert_eq!(workload(&v, &settings), None);
            settings.advanced_encoding.audio_mode = "aac".into();
            assert!(workload(&v, &settings).unwrap() > 0.0);
        }
        let mut run = RunProgress::new(&[item(0)], &Settings::default());
        let mut row = result(0, "Kept", true);
        row["ProcessingSampleEligible"] = json!(true);
        row["ProcessingCpuBudgetRevision"] = json!(1);
        row["ProcessingSeconds"] = json!(15);
        run.restore_result(&row, 1);
        assert!(run.costs.is_empty());
    }
    #[test]
    fn completed_outputs_skips_and_failures_are_distinct_and_repeated_results_are_idempotent() {
        let items: Vec<_> = (0..189).map(item).collect();
        let mut run = RunProgress::new(&items, &Settings::default());
        for index in 0..31 {
            run.result(&result(index, "Kept", true), 0);
            run.result(&result(index, "Kept", true), 0);
        }
        for index in 31..81 {
            run.result(&result(index, "Skipped", true), 0);
        }
        assert_eq!(
            run.counts(1),
            Counts {
                completed: 31,
                skipped: 50,
                failed: 0,
                active: 1,
                total: 189
            }
        );
        assert_eq!(run.counts(1).remaining(), 108);
        run.result(&result(0, "Failed", false), 0);
        assert_eq!(run.counts(1).completed, 31);
    }
    #[test]
    fn remaining_includes_active_and_excludes_each_terminal_outcome_once() {
        let items: Vec<_> = (0..98).map(item).collect();
        let mut run = RunProgress::new(&items, &Settings::default());
        for index in 0..67 {
            run.result(&result(index, "Kept", true), 0);
        }
        for index in 67..73 {
            run.result(&result(index, "Skipped", true), 0);
        }
        assert_eq!(run.counts(1).remaining(), 25);
        run.result(&result(73, "Failed", false), 0);
        assert_eq!(run.counts(1).remaining(), 24);
        assert_eq!(run.remaining_and_total(), (24, 98));
        assert_eq!(
            run.counts(1).label(),
            "67 completed · 6 skipped · 1 failed · 1 active · 24 remaining · 98 total"
        );
        assert_eq!(
            Counts {
                completed: 4,
                skipped: 4,
                failed: 4,
                active: 1,
                total: 2
            }
            .remaining(),
            0
        );
    }
    #[test]
    fn phase_counters_and_unverified_outputs_cannot_complete_a_video() {
        let mut run = RunProgress::new(&[item(0)], &Settings::default());
        for phase in ["Stage", "Move", "Encode", "Publish"] {
            run.observe(&json!({"Event":"FilePhaseCompleted","File":item(0).path,"CompletedFiles":4,"Phase":phase,"ActiveFiles":1}),0);
        }
        run.result(&result(0, "Kept", false), 0);
        assert_eq!(run.counts(1).completed, 0);
        run.result(&result(0, "Replaced", true), 0);
        assert_eq!(
            run.counts(1),
            Counts {
                completed: 1,
                skipped: 0,
                failed: 0,
                active: 0,
                total: 1
            }
        );
    }
    #[test]
    fn selected_and_restored_scopes_ignore_unrelated_rows_and_pending_worker_totals() {
        let mut run = RunProgress::new(&[item(1), item(2)], &Settings::default());
        run.result(&result(0, "Kept", true), 0);
        run.result(&result(1, "Kept", true), 0);
        run.observe(
            &json!({"File":item(2).path,"TotalFiles":1,"CompletedFiles":81,"ActiveFiles":1}),
            0,
        );
        assert_eq!(
            run.counts(1),
            Counts {
                completed: 1,
                skipped: 0,
                failed: 0,
                active: 1,
                total: 2
            }
        );
        run.result(&result(2, "Failed", false), 0);
        assert_eq!(
            run.counts(1).label(),
            "1 completed · 0 skipped · 1 failed · 0 active · 0 remaining · 2 total"
        );
    }
    #[test]
    fn queue_work_uses_output_pixels_frames_and_duration_and_does_not_charge_known_codec_skips() {
        let mut settings = Settings {
            max_height: 720,
            max_frame_rate: "30".into(),
            ..Default::default()
        };
        let base = item(0);
        let mut large = base.clone();
        large.width *= 2;
        large.height *= 2;
        large.fps = 50.0;
        large.size_bytes = 10_000_000_000;
        assert_eq!(workload(&base, &settings), workload(&large, &settings));
        large.codec = "hevc".into();
        assert_eq!(workload(&large, &settings), Some(100.0));
        large.fps = 30.0;
        assert_eq!(workload(&large, &settings), Some(0.0));
        settings.include_efficient_codecs = true;
        assert_eq!(workload(&large, &settings), Some(100.0));
    }
    #[test]
    fn efficient_codec_frame_conversion_requires_work_and_unknown_rates_are_not_declared_skipped() {
        let mut video = item(0);
        video.codec = "av1".into();
        video.fps = 50.0;
        let mut settings = Settings {
            max_frame_rate: "25".into(),
            ..Default::default()
        };
        assert!(workload(&video, &settings).unwrap() > 0.0);
        video.fps = f64::NAN;
        assert_eq!(workload(&video, &settings), None);
        settings.max_frame_rate = "original".into();
        assert_eq!(workload(&video, &settings), Some(0.0));
    }
    #[test]
    fn overall_eta_uses_normalised_work_skips_known_ineligible_sources_and_relearns_after_cpu_changes()
     {
        let mut skipped = item(3);
        skipped.codec = "hevc".into();
        let settings = Settings::default();
        let mut run = RunProgress::new(&[item(0), item(1), item(2), skipped], &settings);
        let mut receipt = result(0, "Kept", true);
        receipt["ProcessingSeconds"] = json!(100.0);
        receipt["ProcessingSampleEligible"] = json!(true);
        receipt["ProcessingCpuBudgetRevision"] = json!(0);
        run.result(&receipt, 0);
        let progress = json!({"File":item(1).path,"ActiveFiles":1,"FileSecondsRemaining":20,"TransactionActiveSeconds":80,"CanProjectQueuedWork":true});
        run.observe(&progress, 0);
        let eta = run.overall_eta().unwrap();
        assert_eq!(eta.seconds, 120);
        assert!(eta.range.unwrap().0 < 120 && eta.range.unwrap().1 > 120);
        run.observe(
            &json!({"File":item(1).path,"ActiveFiles":1,"FileSecondsRemaining":20}),
            1,
        );
        assert!(run.overall_eta().is_none());
        assert_eq!(run.counts(1).completed, 1);
    }
    #[test]
    fn estimates_account_for_indivisible_waves() {
        for workers in 2..=4 {
            for pending in [workers - 1, workers, workers + 1] {
                let items: Vec<_> = (0..workers + pending).map(item).collect();
                let mut run = RunProgress::new(&items, &Settings::default());
                let entries:Vec<_>=(0..workers).map(|i|json!({"File":item(i).path,"FileSecondsRemaining":10,"TransactionActiveSeconds":90,"CanProjectQueuedWork":true})).collect();
                run.observe(
                    &json!({"ActiveFiles":workers,"ActiveFileEstimates":entries}),
                    0,
                );
                let eta = run.overall_eta().unwrap();
                let expected = 10 + 100 * pending.div_ceil(workers) as i64;
                assert_eq!(eta.seconds, expected);
                assert!(eta.range.unwrap().1 >= expected);
            }
        }
    }
    #[test]
    fn single_tail_file_cannot_be_split_between_workers() {
        let mut run = RunProgress::new(&[item(0), item(1), item(2)], &Settings::default());
        for (second, expected) in [(10, 110), (80, 110)] {
            run.observe(&json!({"ActiveFiles":2,"ActiveFileEstimates":[
                {"File":item(0).path,"FileSecondsRemaining":10,"TransactionActiveSeconds":90,"CanProjectQueuedWork":true},
                {"File":item(1).path,"FileSecondsRemaining":second,"TransactionActiveSeconds":100-second,"CanProjectQueuedWork":true}]}),0);
            let eta = run.overall_eta().unwrap();
            assert_eq!(eta.seconds, expected);
            assert!(eta.range.unwrap().1 >= expected);
        }
    }
    #[test]
    fn mixed_queue_estimates_known_work_without_claiming_a_finish_time() {
        let mut settings = Settings {
            container: "mkv".into(),
            include_efficient_codecs: false,
            max_height: 720,
            ..Default::default()
        };
        settings.advanced_encoding.audio_mode = "copy".into();
        let mut videos: Vec<_> = (0..100).map(item).collect();
        videos[99].codec = "hevc".into();
        videos[99].path.set_extension("mp4");
        let mut run = RunProgress::new(&videos, &settings);
        run.observe(&json!({"File":item(0).path,"ActiveFiles":1,"FileSecondsRemaining":10,"TransactionActiveSeconds":90,"CanProjectQueuedWork":true}),0);
        assert_eq!(run.pending_unknown(), 1);
        assert!(run.overall_eta().is_none());
        assert_eq!(run.known_eta().unwrap().seconds, 9810);
    }
    #[test]
    fn concurrent_eta_waits_for_every_active_file_and_missing_metadata_is_not_guessed() {
        let mut bad = item(2);
        bad.duration_seconds = 0.0;
        let mut run = RunProgress::new(&[item(0), item(1), bad], &Settings::default());
        run.observe(&json!({"ActiveFiles":2,"ActiveFileEstimates":[{"File":item(0).path,"FileSecondsRemaining":10},{"File":item(1).path,"FileSecondsRemaining":null}]}),0);
        assert!(run.overall_eta().is_none());
        run.result(&result(2, "Skipped", true), 0);
        run.observe(&json!({"ActiveFiles":2,"ActiveFileEstimates":[{"File":item(0).path,"FileSecondsRemaining":10},{"File":item(1).path,"FileSecondsRemaining":20}]}),0);
        assert_eq!(run.overall_eta().unwrap().seconds, 20);
    }
}

#[cfg(test)]
mod eta_range_scope_tests {
    #[test]
    fn invalid_ranges_never_override_the_point_estimate() {
        let e=super::remaining(&serde_json::json!({"FileSecondsRemaining":20,"FileEtaLowerSeconds":30,"FileEtaUpperSeconds":40})).unwrap();
        assert_eq!(e.seconds, 20);
        assert_eq!(e.range, None);
        let e=super::remaining(&serde_json::json!({"FileSecondsRemaining":20,"FileEtaLowerSeconds":10,"FileEtaUpperSeconds":30})).unwrap();
        assert_eq!(e.range, Some((10, 30)));
    }
}

#[cfg(test)]
mod queue_scope_regressions {
    use super::*;
    use serde_json::json;
    fn item(n: usize) -> MediaItem {
        MediaItem {
            path: format!("C:\\generated\\scope-{n}.mkv").into(),
            duration_seconds: 100.0,
            width: 1280,
            height: 720,
            fps: 30.0,
            codec: "h264".into(),
            ..Default::default()
        }
    }
    #[test]
    fn percentage_counts_selected_outcomes_and_waits_for_terminal() {
        let items: Vec<_> = (0..4).map(item).collect();
        let mut r = RunProgress::new(&items, &Settings::default());
        for (i, status) in [(0, "Kept"), (1, "Skipped"), (2, "Failed")] {
            r.result(&json!({"SourcePath":items[i].path,"Status":status,"QueueComplete":status!="Failed"}),0);
        }
        assert_eq!(r.processed_percent(false), Some(75.0));
        r.result(
            &json!({"SourcePath":items[3].path,"Status":"Kept","QueueComplete":true}),
            0,
        );
        assert_eq!(r.processed_percent(false), Some(99.9));
        assert_eq!(r.processed_percent(true), Some(100.0));
    }
    #[test]
    fn concurrent_eta_requires_an_estimate_for_every_reported_active_video() {
        let items: Vec<_> = (0..3).map(item).collect();
        let mut r = RunProgress::new(&items, &Settings::default());
        r.observe(&json!({"ActiveFiles":2,"ActiveFileEstimates":[{"File":items[0].path,"FileSecondsRemaining":10}]}),0);
        assert!(r.overall_eta().is_none());
        r.observe(&json!({"ActiveFiles":2,"ActiveFileEstimates":[{"File":items[0].path,"FileSecondsRemaining":10},{"File":items[1].path,"FileSecondsRemaining":20}]}),0);
        r.result(
            &json!({"SourcePath":items[2].path,"Status":"Skipped","QueueComplete":true}),
            0,
        );
        assert_eq!(r.overall_eta().unwrap().seconds, 20);
    }
}

#[cfg(test)]
mod retry_progress_regressions {
    use super::*;
    use serde_json::json;
    #[test]
    fn actively_retried_failure_becomes_remaining_and_receives_its_live_eta() {
        let video = MediaItem {
            path: r"C:\generated\retry.mkv".into(),
            duration_seconds: 100.0,
            width: 1280,
            height: 720,
            fps: 30.0,
            codec: "h264".into(),
            ..Default::default()
        };
        let mut run = RunProgress::new(std::slice::from_ref(&video), &Settings::default());
        run.result(
            &json!({"SourcePath":video.path,"Status":"Failed","QueueComplete":false}),
            0,
        );
        assert_eq!(run.counts(0).failed, 1);
        assert_eq!(run.processed_percent(false), Some(99.9));
        run.observe(&json!({"Event":"FileAvoided","File":video.path}), 0);
        assert_eq!(run.counts(0).failed, 1);
        run.observe(
            &json!({"File":video.path,"ActiveFiles":1,"FileSecondsRemaining":20}),
            0,
        );
        assert_eq!(
            run.counts(1),
            Counts {
                total: 1,
                active: 1,
                ..Default::default()
            }
        );
        assert_eq!(run.counts(1).remaining(), 1);
        assert_eq!(run.processed_percent(false), Some(0.0));
        assert_eq!(run.overall_eta().unwrap().seconds, 20);
        run.result(
            &json!({"SourcePath":video.path,"Status":"Kept","QueueComplete":true}),
            0,
        );
        assert_eq!(run.counts(0).completed, 1);
        assert_eq!(run.counts(0).failed, 0);
    }
    #[test]
    fn verified_completed_outcomes_cannot_be_reopened_by_late_progress() {
        let video = MediaItem {
            path: r"C:\generated\done.mkv".into(),
            duration_seconds: 100.0,
            width: 1280,
            height: 720,
            fps: 30.0,
            codec: "h264".into(),
            ..Default::default()
        };
        let mut run = RunProgress::new(std::slice::from_ref(&video), &Settings::default());
        run.result(
            &json!({"SourcePath":video.path,"Status":"Kept","QueueComplete":true}),
            0,
        );
        run.observe(
            &json!({"File":video.path,"ActiveFiles":1,"FileSecondsRemaining":20}),
            0,
        );
        assert_eq!(run.counts(1).completed, 1);
        assert_eq!(run.counts(1).active, 0);
    }
}

#[cfg(test)]
mod active_result_interleaving_regressions {
    use super::*;
    use serde_json::json;
    #[test]
    fn result_invalidates_the_old_active_set_until_a_matching_progress_update() {
        let items: Vec<_> = (0..2)
            .map(|i| MediaItem {
                path: format!("C:\\generated\\concurrent-{i}.mkv").into(),
                duration_seconds: 100.0,
                width: 1280,
                height: 720,
                fps: 30.0,
                codec: "h264".into(),
                ..Default::default()
            })
            .collect();
        let mut run = RunProgress::new(&items, &Settings::default());
        run.observe(&json!({"ActiveFiles":2,"ActiveFileEstimates":[{"File":items[0].path,"FileSecondsRemaining":10},{"File":items[1].path,"FileSecondsRemaining":20}]}),0);
        assert_eq!(run.overall_eta().unwrap().seconds, 20);
        run.result(
            &json!({"SourcePath":items[0].path,"Status":"Kept","QueueComplete":true}),
            0,
        );
        assert!(run.overall_eta().is_none());
        run.observe(
            &json!({"ActiveFiles":1,"File":items[1].path,"FileSecondsRemaining":20}),
            0,
        );
        assert_eq!(run.overall_eta().unwrap().seconds, 20);
    }
}

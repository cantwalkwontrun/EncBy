// Language: en-GB
//! Pure presentation of distinct operation, file and run progress scopes.
//! Percentages are never inferred by giving unlike operations equal weights.
use serde_json::Value;

const RELEARN_SECONDS: f64 = 15.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Eta {
    pub seconds: i64,
    pub range: Option<(i64, i64)>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub struct HeaderEta {
    pub label: String,
    pub eta: Eta,
    pub current_stage_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub stage_label: String,
    pub stage_percent: Option<f64>,
    pub stage_eta: Option<Eta>,
    pub file_percent: Option<f64>,
    pub file_eta: Option<Eta>,
    pub batch_percent: Option<f64>,
    pub batch_eta: Option<Eta>,
    pub known_remaining_seconds: Option<i64>,
    pub unknown_remaining_phases: Vec<String>,
    pub remaining_stages_estimating: bool,
    pub completed_files: Option<u64>,
    pub total_files: Option<u64>,
    pub active_files: Option<u64>,
    pub failed_files: Option<u64>,
    pub relearning_eta: bool,
}

#[cfg(test)]
impl Snapshot {
    /// A current operation estimate must not be presented as a total-job ETA.
    pub fn header_eta(&self) -> Option<HeaderEta> {
        if let Some(eta) = self.batch_eta {
            Some(HeaderEta {
                label: "Overall ETA".into(),
                eta,
                current_stage_only: false,
            })
        } else {
            self.stage_eta.map(|eta| HeaderEta {
                label: format!("{} ETA", self.stage_label),
                eta,
                current_stage_only: true,
            })
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PhaseWeight {
    pub id: String,
    pub measured_seconds: f64,
}

/// A complete, ordered plan of comparable operation counters. IDs must match
/// ProgressStep, not a phase containing several copy/hash/verification counters.
#[derive(Clone, Debug, PartialEq)]
pub struct PhasePlan {
    steps: Vec<PhaseWeight>,
    total_seconds: f64,
}

impl PhasePlan {
    pub fn new(steps: Vec<PhaseWeight>) -> Option<Self> {
        if steps.is_empty() {
            return None;
        }
        let mut total_seconds = 0.0;
        for (index, step) in steps.iter().enumerate() {
            if step.id.is_empty()
                || !step.measured_seconds.is_finite()
                || step.measured_seconds <= 0.0
                || steps[..index].iter().any(|previous| previous.id == step.id)
            {
                return None;
            }
            total_seconds += step.measured_seconds;
        }
        total_seconds.is_finite().then_some(Self {
            steps,
            total_seconds,
        })
    }

    pub fn percent(&self, current_step: &str, stage_percent: f64) -> Option<f64> {
        if !stage_percent.is_finite() {
            return None;
        }
        let position = self.steps.iter().position(|step| step.id == current_step)?;
        let finished: f64 = self.steps[..position]
            .iter()
            .map(|step| step.measured_seconds)
            .sum();
        Some(
            100.0
                * (finished
                    + self.steps[position].measured_seconds * stage_percent.clamp(0.0, 100.0)
                        / 100.0)
                / self.total_seconds,
        )
    }

    fn from_event(value: &Value) -> Option<Self> {
        let values = value.get("PhasePlan")?.as_array()?;
        let steps: Option<Vec<_>> = values
            .iter()
            .map(|step| {
                Some(PhaseWeight {
                    id: step.get("Id")?.as_str()?.into(),
                    measured_seconds: step.get("MeasuredSeconds")?.as_f64()?,
                })
            })
            .collect();
        Self::new(steps?)
    }
}

#[derive(Clone, Debug)]
struct WarmUp {
    first: f64,
    last: f64,
    progress: Option<f64>,
    advances: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Tracker {
    snapshot: Snapshot,
    file: String,
    step: String,
    run: String,
    plan_floor: Option<f64>,
    last_sequence: Option<u64>,
    plan: Option<PhasePlan>,
    budget_revision: Option<u64>,
    warm_up: Option<WarmUp>,
}

impl Tracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// `active_elapsed_seconds` is monotonic and excludes pauses. Call reset
    /// before each new run. A producer can also identify a run with RunId.
    pub fn update(
        &mut self,
        value: &Value,
        budget_revision: u64,
        active_elapsed_seconds: f64,
    ) -> Snapshot {
        let event = text(value, "Event");
        let run = text(value, "RunId");
        if event == "RunStarted" || !run.is_empty() && !self.run.is_empty() && run != self.run {
            self.reset();
        }
        if !run.is_empty() {
            self.run = run.into();
        }
        if let Some(sequence) = value.get("ProgressSequence").and_then(Value::as_u64) {
            if self
                .last_sequence
                .is_some_and(|previous| sequence <= previous)
            {
                return self.snapshot.clone();
            }
            self.last_sequence = Some(sequence);
        }
        let previous_total = self.snapshot.total_files;
        let previous_active = self.snapshot.active_files;
        self.snapshot.completed_files =
            count(value, "CompletedFiles").or(self.snapshot.completed_files);
        self.snapshot.total_files = count(value, "TotalFiles").or(self.snapshot.total_files);
        self.snapshot.active_files = count(value, "ActiveFiles").or(self.snapshot.active_files);
        self.snapshot.failed_files = count(value, "FailedFiles").or(self.snapshot.failed_files);
        let total_changed = previous_total.is_some() && previous_total != self.snapshot.total_files;
        let file = text(value, "File");
        if !file.is_empty() && file != self.file {
            self.file = file.into();
            self.plan_floor = None;
            self.plan = None;
        }
        let phase = text(value, "Phase");
        let operation = text(value, "Operation");
        let supplied_step = text(value, "ProgressStep");
        let step = if supplied_step.is_empty() {
            format!("{phase}|{operation}")
        } else {
            supplied_step.into()
        };
        let step_changed = self.step != step;
        self.step = step;
        let version_two = value
            .get("ProgressVersion")
            .and_then(Value::as_u64)
            .is_some_and(|version| version >= 2);
        let legacy_analysis = matches!(
            event,
            "HealthProgress" | "EstimateProgress" | "ScanProgress"
        );
        let stage_complete = matches!(event, "FilePhaseCompleted" | "PhaseCompleted");
        let file_complete = matches!(event, "FileCompleted" | "BatchCompleted");
        let run_complete = event == "RunCompleted"
            || matches!(text(value, "Status"), "Complete" | "CompleteWithErrors")
            || file_complete
                && self.snapshot.total_files.is_some_and(|total| {
                    total > 0
                        && self
                            .snapshot
                            .completed_files
                            .is_some_and(|completed| completed >= total)
                        && self.snapshot.active_files == Some(0)
                });
        self.snapshot.stage_label = stage_label(phase, operation).into();
        self.snapshot.stage_percent = if stage_complete || file_complete || run_complete {
            Some(100.0)
        } else if version_two {
            // An ordinary progress event is not a completion acknowledgement.
            percentage(value, "PhasePercent").map(incomplete)
        } else {
            percentage(value, "Percent").or_else(|| percentage(value, "FilePercent"))
        };
        // The producer rounds PhasePercent for display. Use its comparable
        // raw work counter when available so a slow operation can relearn an
        // ETA without waiting for four entire percentage points to complete.
        let warm_up_progress = work_counter_percent(value).or(self.snapshot.stage_percent);
        self.snapshot.stage_eta = if stage_complete || file_complete || run_complete {
            Some(Eta {
                seconds: 0,
                range: None,
            })
        } else if version_two {
            eta(
                value,
                "PhaseSecondsRemaining",
                "PhaseEtaLowerSeconds",
                "PhaseEtaUpperSeconds",
            )
        } else {
            eta(
                value,
                "FileSecondsRemaining",
                "FileEtaLowerSeconds",
                "FileEtaUpperSeconds",
            )
        };
        self.snapshot.file_percent = if file_complete || run_complete {
            Some(100.0)
        } else if version_two {
            percentage(value, "FilePercent").map(incomplete)
        } else {
            None
        };
        self.snapshot.file_eta = if file_complete || run_complete {
            Some(Eta {
                seconds: 0,
                range: None,
            })
        } else if version_two {
            eta(
                value,
                "FileSecondsRemaining",
                "FileEtaLowerSeconds",
                "FileEtaUpperSeconds",
            )
        } else {
            None
        };
        self.snapshot.batch_percent = if run_complete {
            Some(100.0)
        } else if legacy_analysis {
            percentage(value, "BatchPercent")
        } else if version_two {
            percentage(value, "BatchPercent").map(incomplete)
        } else {
            None
        };
        self.snapshot.batch_eta = if run_complete {
            Some(Eta {
                seconds: 0,
                range: None,
            })
        } else if version_two || legacy_analysis {
            eta(
                value,
                "BatchSecondsRemaining",
                "BatchEtaLowerSeconds",
                "BatchEtaUpperSeconds",
            )
        } else {
            None
        };
        let unknown_steps = value
            .get("UnknownRemainingPhases")
            .and_then(Value::as_array)
            .is_some_and(|steps| !steps.is_empty());
        if self.plan.is_none() && version_two && !unknown_steps {
            self.plan = PhasePlan::from_event(value);
        }
        if self.snapshot.file_percent.is_none() && !file_complete && !run_complete && !unknown_steps
        {
            self.snapshot.file_percent = self
                .plan
                .as_ref()
                .and_then(|plan| {
                    plan.percent(supplied_step, self.snapshot.stage_percent?)
                        .map(incomplete)
                })
                .map(|value| {
                    let value = value.max(self.plan_floor.unwrap_or(0.0));
                    self.plan_floor = Some(value);
                    value
                });
        }
        // One file has exactly the same whole-file and whole-run work. The
        // operation percentage is deliberately not promoted into either scope.
        if self.snapshot.total_files == Some(1) {
            let percent = self.snapshot.file_percent.or(self.snapshot.batch_percent);
            let remaining = self.snapshot.file_eta.or(self.snapshot.batch_eta);
            self.snapshot.file_percent = percent;
            self.snapshot.batch_percent = percent;
            self.snapshot.file_eta = remaining;
            self.snapshot.batch_eta = remaining;
        }
        if self.snapshot.total_files == Some(1) {
            let percent = self.snapshot.file_percent.or(self.snapshot.batch_percent);
            self.snapshot.file_percent = percent;
            self.snapshot.batch_percent = percent;
        }
        self.snapshot.known_remaining_seconds = duration(value, "KnownRemainingSeconds");
        self.snapshot.unknown_remaining_phases = value
            .get("UnknownRemainingPhases")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        self.snapshot.remaining_stages_estimating = !run_complete
            && self.snapshot.batch_eta.is_none()
            && (self.snapshot.stage_eta.is_some()
                || !self.snapshot.unknown_remaining_phases.is_empty());
        let context_changed = self
            .budget_revision
            .is_some_and(|previous| previous != budget_revision)
            || previous_active.is_some() && previous_active != self.snapshot.active_files
            || total_changed;
        self.budget_revision = Some(budget_revision);
        if context_changed || step_changed && self.warm_up.is_some() {
            self.warm_up = Some(WarmUp {
                first: active_elapsed_seconds,
                last: active_elapsed_seconds,
                progress: warm_up_progress,
                advances: 0,
            });
        }
        if let Some(warm) = &mut self.warm_up {
            if !active_elapsed_seconds.is_finite()
                || !warm.first.is_finite()
                || active_elapsed_seconds < warm.last
            {
                warm.first = active_elapsed_seconds;
                warm.advances = 0;
                warm.progress = warm_up_progress;
            }
            if warm_up_progress
                .zip(warm.progress)
                .is_some_and(|(now, before)| now > before)
            {
                warm.advances = warm.advances.saturating_add(1);
            }
            warm.progress = warm_up_progress;
            warm.last = active_elapsed_seconds;
            if active_elapsed_seconds.is_finite()
                && (active_elapsed_seconds - warm.first) >= RELEARN_SECONDS
                && warm.advances >= 4
            {
                self.warm_up = None;
            }
        }
        self.snapshot.relearning_eta = self.warm_up.is_some() && !run_complete;
        if self.snapshot.relearning_eta {
            self.snapshot.stage_eta = None;
            self.snapshot.file_eta = None;
            self.snapshot.batch_eta = None;
            self.snapshot.known_remaining_seconds = None;
        }
        self.snapshot.clone()
    }
}

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}
fn count(value: &Value, field: &str) -> Option<u64> {
    value.get(field).and_then(Value::as_u64)
}
fn percentage(value: &Value, field: &str) -> Option<f64> {
    value
        .get(field)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .map(|number| number.clamp(0.0, 100.0))
}
fn work_counter_percent(value: &Value) -> Option<f64> {
    let done = value.get("Done")?.as_f64()?;
    let total = value.get("Total")?.as_f64()?;
    if !done.is_finite() || !total.is_finite() || done < 0.0 || total <= 0.0 || done > total {
        return None;
    }
    Some(done / total * 100.0)
}
fn duration(value: &Value, field: &str) -> Option<i64> {
    value
        .get(field)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number >= 0.0 && *number < i64::MAX as f64)
        .map(|number| number.ceil() as i64)
}
fn eta(value: &Value, seconds: &str, low: &str, high: &str) -> Option<Eta> {
    let seconds = duration(value, seconds)?;
    let range = duration(value, low)
        .zip(duration(value, high))
        .filter(|(low, high)| low <= &seconds && high >= &seconds);
    Some(Eta { seconds, range })
}
fn incomplete(percent: f64) -> f64 {
    percent.min(99.9)
}
fn stage_label<'a>(phase: &'a str, operation: &'a str) -> &'a str {
    let operation_lower = operation.to_ascii_lowercase();
    if operation_lower.contains("verif")
        || operation_lower.contains("readback")
        || operation_lower.contains("hash")
    {
        return "Verification";
    }
    match phase {
        "Encode" => "Encoding",
        "Stage" => "Staging",
        "Move" => "Original Transfer",
        "Publish" => "Return",
        "Restore" => "Restoration",
        "Scan" | "Discovery" => "Scanning",
        "SSIM" => "SSIM Measurement",
        "VMAF" => "VMAF Measurement",
        "Probing" => "Reading Details",
        _ if operation_lower.contains("encod") => "Encoding",
        _ if operation_lower.contains("restor") => "Restoration",
        _ if !operation.is_empty() => operation,
        _ => "Current Operation",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn progress(stage: f64) -> Value {
        json!({"ProgressVersion":2,"Event":"Progress","Phase":"Encode","Operation":"Encoding video",
            "File":"fixture","TotalFiles":1,"CompletedFiles":0,"ActiveFiles":1,"PhasePercent":stage,
            "PhaseSecondsRemaining":80,"PhaseEtaLowerSeconds":60,"PhaseEtaUpperSeconds":110,
            "FilePercent":null,"BatchPercent":null,"FileSecondsRemaining":null,"BatchSecondsRemaining":null,
            "KnownRemainingSeconds":80,"UnknownRemainingPhases":["Verification","Return"]})
    }

    #[test]
    fn legacy_stage_thirty_six_does_not_become_whole_file_forty_five() {
        let value = json!({"Event":"Progress","Phase":"Encode","Percent":36,"BatchPercent":45,
            "TotalFiles":1,"FileSecondsRemaining":80,"BatchSecondsRemaining":-1});
        let snapshot = Tracker::default().update(&value, 0, 20.0);
        assert_eq!(snapshot.stage_percent, Some(36.0));
        assert_eq!(snapshot.file_percent, None);
        assert_eq!(snapshot.batch_percent, None);
        assert_eq!(snapshot.stage_eta.unwrap().seconds, 80);
        assert_eq!(snapshot.batch_eta, None);
    }

    #[test]
    fn header_falls_back_to_labelled_current_operation_with_its_range() {
        let snapshot = Tracker::default().update(&progress(36.0), 0, 20.0);
        let header = snapshot.header_eta().unwrap();
        assert_eq!(header.label, "Encoding ETA");
        assert!(header.current_stage_only);
        assert_eq!(header.eta.range, Some((60, 110)));
        assert!(snapshot.remaining_stages_estimating);
        assert_eq!(
            snapshot.unknown_remaining_phases,
            vec!["Verification", "Return"]
        );
        assert_eq!(snapshot.known_remaining_seconds, Some(80));
    }

    #[test]
    fn verification_operation_is_labelled_even_inside_encode_phase() {
        let mut value = progress(10.0);
        value["Operation"] = json!("Verifying decoded video");
        assert_eq!(
            Tracker::default()
                .update(&value, 0, 20.0)
                .header_eta()
                .unwrap()
                .label,
            "Verification ETA"
        );
    }

    #[test]
    fn single_file_unifies_only_genuine_whole_work_scopes() {
        let mut tracker = Tracker::default();
        let mut value = progress(36.0);
        value["FilePercent"] = json!(20);
        value["BatchPercent"] = json!(45);
        value["FileSecondsRemaining"] = json!(100);
        value["BatchSecondsRemaining"] = json!(140);
        let snapshot = tracker.update(&value, 0, 20.0);
        assert_eq!(snapshot.file_percent, Some(20.0));
        assert_eq!(snapshot.batch_percent, Some(20.0));
        assert_eq!(snapshot.file_eta, snapshot.batch_eta);
        assert_eq!(snapshot.batch_eta.unwrap().seconds, 100);
        assert!(!snapshot.header_eta().unwrap().current_stage_only);
    }

    #[test]
    fn plan_requires_complete_positive_distinct_measured_weights() {
        let weight = |id: &str, seconds| PhaseWeight {
            id: id.into(),
            measured_seconds: seconds,
        };
        assert!(PhasePlan::new(vec![]).is_none());
        for seconds in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(PhasePlan::new(vec![weight("a", seconds)]).is_none());
        }
        assert!(PhasePlan::new(vec![weight("a", 1.0), weight("a", 2.0)]).is_none());
        let plan = PhasePlan::new(vec![weight("transfer", 10.0), weight("encode", 90.0)]).unwrap();
        assert_eq!(plan.percent("encode", 40.0), Some(46.0));
        assert_eq!(plan.percent("unknown", 40.0), None);
    }

    #[test]
    fn measured_plan_freezes_weights_and_progress_is_monotonic_across_operations() {
        let mut tracker = Tracker::default();
        let mut value = progress(50.0);
        value["UnknownRemainingPhases"] = json!([]);
        value["ProgressStep"] = json!("transfer");
        value["PhasePlan"] = json!([{"Id":"transfer","MeasuredSeconds":10.0},{"Id":"encode","MeasuredSeconds":90.0}]);
        let first = tracker.update(&value, 0, 20.0);
        assert_eq!(first.file_percent, Some(5.0));
        value["ProgressStep"] = json!("encode");
        value["PhasePercent"] = json!(0);
        value["PhasePlan"] = json!([{"Id":"transfer","MeasuredSeconds":90.0},{"Id":"encode","MeasuredSeconds":10.0}]);
        let second = tracker.update(&value, 0, 21.0);
        assert_eq!(second.file_percent, Some(10.0));
        value["PhasePercent"] = json!(40);
        let third = tracker.update(&value, 0, 22.0);
        assert_eq!(third.file_percent, Some(46.0));
        assert_eq!(third.file_percent, third.batch_percent);
        value["PhasePercent"] = json!(20);
        assert_eq!(tracker.update(&value, 0, 23.0).file_percent, Some(46.0));
    }

    #[test]
    fn null_is_unknown_even_after_an_earlier_valid_whole_progress_value() {
        let mut tracker = Tracker::default();
        let mut value = progress(50.0);
        value["FilePercent"] = json!(40);
        tracker.update(&value, 0, 20.0);
        value["FilePercent"] = Value::Null;
        assert_eq!(tracker.update(&value, 0, 21.0).file_percent, None);
    }

    #[test]
    fn phase_completion_does_not_complete_a_file_or_the_run() {
        let value = json!({"Event":"FilePhaseCompleted","Phase":"Encode","Percent":100,
            "FileSecondsRemaining":0,"TotalFiles":1});
        let snapshot = Tracker::default().update(&value, 0, 20.0);
        assert_eq!(snapshot.stage_percent, Some(100.0));
        assert_eq!(snapshot.stage_eta.unwrap().seconds, 0);
        assert_eq!(snapshot.file_percent, None);
        assert_eq!(snapshot.file_eta, None);
        assert_eq!(snapshot.batch_eta, None);
    }

    #[test]
    fn unfinished_work_never_reports_one_hundred_and_real_completion_does() {
        let mut tracker = Tracker::default();
        let mut value = progress(200.0);
        value["FilePercent"] = json!(200);
        value["BatchPercent"] = json!(200);
        let snapshot = tracker.update(&value, 0, 20.0);
        assert_eq!(snapshot.stage_percent, Some(99.9));
        assert_eq!(snapshot.file_percent, Some(99.9));
        value["Event"] = json!("RunCompleted");
        let done = tracker.update(&value, 0, 21.0);
        assert_eq!(done.file_percent, Some(100.0));
        assert_eq!(done.batch_percent, Some(100.0));
        assert_eq!(done.batch_eta.unwrap().seconds, 0);
    }

    #[test]
    fn stale_sequence_cannot_replace_current_progress_or_counts() {
        let mut tracker = Tracker::default();
        let mut value = progress(50.0);
        value["ProgressSequence"] = json!(10);
        let current = tracker.update(&value, 0, 20.0);
        value["ProgressSequence"] = json!(9);
        value["PhasePercent"] = json!(2);
        value["CompletedFiles"] = json!(9);
        assert_eq!(tracker.update(&value, 0, 21.0), current);
    }

    #[test]
    fn budget_revision_discards_all_eta_ranges_then_waits_for_fresh_advances() {
        let mut tracker = Tracker::default();
        tracker.update(&progress(10.0), 0, 20.0);
        let reset = tracker.update(&progress(20.0), 1, 21.0);
        assert!(reset.relearning_eta);
        assert!(reset.header_eta().is_none());
        assert!(reset.known_remaining_seconds.is_none());
        for elapsed in 22..=35 {
            assert!(
                tracker
                    .update(&progress(elapsed as f64), 1, elapsed as f64)
                    .stage_eta
                    .is_none()
            );
        }
        let ready = tracker.update(&progress(36.0), 1, 36.0);
        assert!(!ready.relearning_eta);
        assert_eq!(ready.stage_eta.unwrap().range, Some((60, 110)));
    }

    #[test]
    fn slow_raw_work_advances_relearn_an_eta_without_a_rounded_percent_change() {
        let mut tracker = Tracker::default();
        let mut value = progress(20.0);
        value["ProgressStep"] = json!("encode-long-video");
        value["Done"] = json!(2000.0);
        value["Total"] = json!(10000.0);
        tracker.update(&value, 0, 20.0);
        assert!(tracker.update(&value, 1, 21.0).relearning_eta);
        for elapsed in 22..=35 {
            value["Done"] = json!(2000.0 + (elapsed - 21) as f64);
            assert!(
                tracker
                    .update(&value, 1, elapsed as f64)
                    .stage_eta
                    .is_none()
            );
        }
        value["Done"] = json!(2015.0);
        let ready = tracker.update(&value, 1, 36.0);
        assert_eq!(ready.stage_percent, Some(20.0));
        assert!(!ready.relearning_eta);
        assert!(ready.stage_eta.is_some());
    }

    #[test]
    fn worker_count_changes_also_restart_eta_and_a_pause_does_not_age_the_window() {
        let mut tracker = Tracker::default();
        tracker.update(&progress(10.0), 0, 20.0);
        let mut value = progress(20.0);
        value["ActiveFiles"] = json!(2);
        assert!(tracker.update(&value, 0, 21.0).relearning_eta);
        for percent in 21..=30 {
            value["PhasePercent"] = json!(percent);
            assert!(tracker.update(&value, 0, 21.0).relearning_eta);
        }
        value["PhasePercent"] = json!(40);
        assert!(!tracker.update(&value, 0, 36.0).relearning_eta);
    }

    #[test]
    fn revised_overall_estimates_can_decrease_when_remaining_work_increases() {
        let mut tracker = Tracker::default();
        let mut value = progress(60.0);
        value["TotalFiles"] = json!(2);
        value["FilePercent"] = json!(80);
        value["BatchPercent"] = json!(40);
        tracker.update(&value, 0, 20.0);
        value["File"] = json!("next-fixture");
        value["FilePercent"] = json!(10);
        value["BatchPercent"] = json!(30);
        let snapshot = tracker.update(&value, 0, 21.0);
        assert_eq!(snapshot.file_percent, Some(10.0));
        assert_eq!(snapshot.batch_percent, Some(30.0));
    }

    #[test]
    fn existing_scan_health_and_estimate_events_keep_their_supported_semantics() {
        for event in ["ScanProgress", "HealthProgress", "EstimateProgress"] {
            let value = json!({"Event":event,"Percent":25,"BatchPercent":70,"FileSecondsRemaining":4,"BatchSecondsRemaining":8});
            let snapshot = Tracker::default().update(&value, 0, 20.0);
            assert_eq!(snapshot.stage_percent, Some(25.0));
            assert_eq!(snapshot.batch_percent, Some(70.0));
            assert_eq!(snapshot.batch_eta.unwrap().seconds, 8);
            let mut complete = value;
            complete["BatchPercent"] = json!(100);
            assert_eq!(
                Tracker::default().update(&complete, 0, 21.0).batch_percent,
                Some(100.0)
            );
        }
    }

    #[test]
    fn an_incomplete_plan_never_claims_whole_file_progress() {
        let mut value = progress(50.0);
        value["ProgressStep"] = json!("encode");
        value["PhasePlan"] = json!([{"Id":"encode","MeasuredSeconds":90.0}]);
        assert_eq!(
            Tracker::default().update(&value, 0, 20.0).file_percent,
            None
        );
    }

    #[test]
    fn last_file_completion_finishes_the_run_but_an_earlier_file_does_not() {
        let mut value = progress(50.0);
        value["Event"] = json!("BatchCompleted");
        value["TotalFiles"] = json!(2);
        value["CompletedFiles"] = json!(1);
        value["ActiveFiles"] = json!(0);
        let first = Tracker::default().update(&value, 0, 20.0);
        assert_eq!(first.file_percent, Some(100.0));
        assert_eq!(first.batch_percent, None);
        value["CompletedFiles"] = json!(2);
        let last = Tracker::default().update(&value, 0, 21.0);
        assert_eq!(last.batch_percent, Some(100.0));
        assert_eq!(last.batch_eta.unwrap().seconds, 0);
    }

    #[test]
    fn invalid_eta_ranges_are_discarded_without_inventing_a_replacement() {
        let mut value = progress(50.0);
        value["PhaseEtaLowerSeconds"] = json!(90);
        let snapshot = Tracker::default().update(&value, 0, 20.0);
        assert_eq!(
            snapshot.stage_eta,
            Some(Eta {
                seconds: 80,
                range: None
            })
        );
        value["PhaseSecondsRemaining"] = json!(-1);
        assert_eq!(Tracker::default().update(&value, 0, 20.0).stage_eta, None);
    }
}

#[cfg(test)]
mod stage_completion_regressions {
    use super::*;
    use serde_json::json;
    #[test]
    fn a_progress_counter_at_100_does_not_finish_the_current_operation() {
        let mut tracker = Tracker::default();
        let mut event = json!({"Event":"Progress","ProgressVersion":2,"Phase":"Encode","File":"generated","PhasePercent":100,"TotalFiles":2,"CompletedFiles":0,"ActiveFiles":1});
        assert_eq!(tracker.update(&event, 0, 1.0).stage_percent, Some(99.9));
        event["Event"] = json!("FilePhaseCompleted");
        assert_eq!(tracker.update(&event, 0, 2.0).stage_percent, Some(100.0));
    }
}

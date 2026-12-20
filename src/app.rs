// Language: en-GB
use crate::backend::{self, Controller};
use crate::comparison::{ComparisonEvent, ComparisonPlayer, ComparisonSource, PreviewOptions};
use crate::model::{
    BatchVerificationPhase, BatchVerificationProgress, ComparisonPreview, Event, MediaItem,
    RunKind, SelectedSources, Settings,
};
use crate::themes::Checkbox;
use eframe::egui::{self, Color32, RichText, TextureHandle, Vec2};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

const WORKSPACE_SIDE_INSET: i8 = 16;

#[path = "analysis_workspace.rs"]
mod analysis_workspace;
#[path = "move_recovery_ui.rs"]
mod move_recovery_ui;

#[derive(Clone, Copy)]
enum CloseDialogPhase {
    Processing { library: bool, concurrent: bool },
    FinishingStep,
    Closing { draining: bool },
    Finished,
}
#[derive(Clone, Copy)]
enum CloseDialogChoice {
    KeepOpen,
    Finish,
    Stop,
    Close,
}

fn join_existing_stop(
    stop_requested: bool,
    close_after_stop: &mut bool,
    close_completion_seen: &mut bool,
) {
    if stop_requested && !*close_after_stop {
        *close_after_stop = true;
        *close_completion_seen = false;
    }
}

fn close_dialog_ui(
    ctx: &egui::Context,
    phase: CloseDialogPhase,
    error: Option<&str>,
) -> Option<CloseDialogChoice> {
    let viewport = ctx.content_rect();
    let palette = crate::themes::current(ctx);
    let compact = viewport.height() < 520.0 || viewport.width() < 600.0;
    let gap = if compact { 6.0 } else { 12.0 };
    let mut choice = None;
    let mut controls = Vec::new();
    let response=egui::Window::new("Close EncBy?").id(egui::Id::new("safe-close-dialog"))
        .title_bar(false).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER,Vec2::ZERO)
        .default_width(540.0).min_width(160.0).max_width((viewport.width()-48.0).max(160.0))
        .frame(egui::Frame::window(&ctx.style()).inner_margin(if compact{14.0}else{20.0})).show(ctx,|ui|{
            ui.horizontal_wrapped(|ui|{
                ui.label(RichText::new("Close EncBy?").size(if compact{19.0}else{22.0}).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                    let response=ui.button("\u{00d7}").on_hover_text("Keep App Open");
                    response.widget_info(||egui::WidgetInfo::labeled(egui::WidgetType::Button,ui.is_enabled(),"Keep App Open"));
                    if response.clicked(){choice=Some(CloseDialogChoice::KeepOpen);}
                });
            });
            ui.add_space(gap);
            let mut button=|ui:&mut egui::Ui,label:&str,width:f32,primary:bool,action:CloseDialogChoice|{
                let text=RichText::new(label).color(if primary{palette.on_accent}else{palette.button_text});
                let mut button=egui::Button::new(text).wrap();if primary{button=button.fill(palette.accent);}
                let response=ui.add_sized([width,(if compact{32.0_f32}else{40.0_f32}).max(ui.spacing().interact_size.y)],button);
                controls.push(response.rect);if response.clicked(){choice=Some(action);}
            };
            match phase {
                CloseDialogPhase::Processing{library,concurrent}=>{
                    ui.label("Processing is still running.");
                    if library{ui.label(if concurrent{"Finish active videos to verify and return them before closing."}else{"Finish the current video to verify and return it before closing."});}
                    else{ui.label("Stop the active operation safely before closing.");}
                    ui.add_space(gap*1.33);
                    if library{
                        let label=if concurrent{"Finish Active Videos & Close"}else{"Finish Current Video & Close"};
                        button(ui,label,ui.available_width(),true,CloseDialogChoice::Finish);ui.add_space(gap*0.83);
                    }
                    let width=ui.available_width();
                    if width>=440.0{
                        let half=(width-ui.spacing().item_spacing.x)*0.5;
                        ui.horizontal(|ui|{button(ui,"Keep App Open",half,false,CloseDialogChoice::KeepOpen);button(ui,"Stop, Restore & Close",half,false,CloseDialogChoice::Stop);});
                    }else{
                        button(ui,"Keep App Open",width,false,CloseDialogChoice::KeepOpen);ui.add_space(6.0);
                        button(ui,"Stop, Restore & Close",width,false,CloseDialogChoice::Stop);
                    }
                    ui.add_space(gap);ui.add(egui::Label::new(RichText::new(if compact{"Restoring originals can take time."}else{"Stopping now may take time while originals are restored."}).color(palette.muted)).wrap());
                },
                CloseDialogPhase::FinishingStep|CloseDialogPhase::Closing{..}=>{
                    let message=match phase{CloseDialogPhase::Closing{draining:true}=>"Finishing active videos, verifying and returning outputs, then saving the queue.",_=>"Saving progress and returning moved originals. This may take time."};
                    ui.horizontal_wrapped(|ui|{crate::pixel_activity::show(ui);ui.label(message);});
                    ui.add_space(gap);ui.label("The app will close when the worker has finished safely.");ui.add_space(gap*1.33);
                    button(ui,"Keep App Open",ui.available_width(),false,CloseDialogChoice::KeepOpen);
                },
                CloseDialogPhase::Finished=>{
                    ui.label("Processing has finished. The app can be closed safely.");ui.add_space(gap*1.33);
                    button(ui,"Close App",ui.available_width(),true,CloseDialogChoice::Close);ui.add_space(gap*0.83);
                    button(ui,"Keep App Open",ui.available_width(),false,CloseDialogChoice::KeepOpen);
                }
            }
            if let Some(error)=error{ui.add_space(gap);egui::ScrollArea::vertical().id_salt("safe-close-error").max_height(120.0).show(ui,|ui|{ui.colored_label(palette.error,error);});}
        });
    if let Some(response) = response {
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new("close-dialog-fit"),
                viewport.expand(1.0).contains_rect(response.response.rect)
                    && controls
                        .iter()
                        .all(|rect| viewport.expand(1.0).contains_rect(*rect)),
            );
            data.insert_temp(egui::Id::new("close-dialog-buttons"), controls.len());
        });
    }
    choice
}

struct PreferenceState {
    enabled: bool,
    writable: bool,
    observed: String,
    saved: String,
    changed_at: Option<std::time::Instant>,
    attempted: Option<String>,
    warning: Option<String>,
}

fn saved_batch_source_warning(error: &str) -> String {
    format!(
        "{error} The saved batch can continue using its exact list. The previously remembered source may still appear after reopening; choose the source again before starting other work."
    )
}

fn save_forgotten_source<F>(
    mut snapshot: crate::preferences::SavedPreferences,
    save: F,
) -> Result<String, String>
where
    F: FnOnce(&crate::preferences::SavedPreferences) -> Result<(), String>,
{
    snapshot.settings.source.clear();
    let signature = serde_json::to_string(&snapshot)
        .map_err(|error| format!("Could not prepare saved settings: {error}"))?;
    save(&snapshot).map_err(|error| format!("Could not clear the remembered source: {error}"))?;
    Ok(signature)
}

#[cfg(test)]
mod explicit_selection_persistence_tests {
    use super::*;
    #[test]
    fn forgotten_source_is_written_before_selection_and_failures_are_reported() {
        let mut snapshot = crate::preferences::SavedPreferences::default();
        snapshot.settings.source = r"F:\synthetic\source".into();
        snapshot.application.remember_source = true;
        let result = save_forgotten_source(snapshot.clone(), |saved| {
            assert!(saved.settings.source.is_empty());
            assert!(saved.application.remember_source);
            Ok(())
        });
        assert!(result.is_ok());
        let failure =
            save_forgotten_source(snapshot, |_| Err("synthetic write failure".into())).unwrap_err();
        assert!(failure.contains("synthetic write failure"));
        let warning = saved_batch_source_warning(&failure);
        assert!(warning.contains("exact list"));
        assert!(warning.contains("remembered source"));
        assert!(warning.contains("after reopening"));
    }
}

fn shutdown_eligible(kind: RunKind, exit_code: i32, summary: &Value, stop_requested: bool) -> bool {
    if kind != RunKind::Library
        || stop_requested
        || (!summary["SafetyStop"].is_null() && summary["SafetyStop"].as_bool() != Some(false))
        || (!summary["Error"].is_null()
            && !summary["Error"]
                .as_str()
                .is_some_and(|error| error.trim().is_empty()))
        || (!summary["SafetyCategory"].is_null()
            && !summary["SafetyCategory"]
                .as_str()
                .is_some_and(|category| category.trim().is_empty()))
        || summary["Restored"] == false
        || summary["RestorationPending"] == true
        || summary["RecoveryPending"] == true
        || !summary["Counts"]["Examined"]
            .as_u64()
            .is_some_and(|count| count > 0)
    {
        return false;
    }
    match summary["Status"].as_str() {
        Some(status) if status.eq_ignore_ascii_case("Complete") => {
            exit_code == 0 && summary["Counts"]["Failed"].as_u64() == Some(0)
        }
        Some(status) if status.eq_ignore_ascii_case("CompleteWithErrors") => {
            matches!(exit_code, 0 | 1)
                && summary["SafetyStop"].as_bool() == Some(false)
                && summary["Counts"]["Failed"]
                    .as_u64()
                    .is_some_and(|count| count > 0)
        }
        _ => false,
    }
}

/// Only this exact completed-run review notice is non-blocking. Any different
/// error still cancels shutdown, even if it did not pass through `fail`.
#[derive(Default)]
struct CompletionShutdownState {
    review_notice: Option<String>,
    awaiting_idle: bool,
    owner: Option<WorkOwner>,
    due_attempts: u64,
}
fn shutdown_work_state(
    owner: Option<WorkOwner>,
    controller_busy: bool,
    media_queue_busy: bool,
    media_auxiliary_busy: bool,
    other_busy: bool,
) -> (bool, bool) {
    let other_busy = media_auxiliary_busy || other_busy;
    match owner {
        Some(WorkOwner::Controller) => (controller_busy, media_queue_busy || other_busy),
        Some(WorkOwner::MediaTools) => (media_queue_busy, controller_busy || other_busy),
        _ => (false, controller_busy || media_queue_busy || other_busy),
    }
}
impl CompletionShutdownState {
    fn blocks(&self, error: Option<&str>) -> bool {
        error.is_some_and(|error| self.review_notice.as_deref() != Some(error))
    }
    fn review(&mut self, error: &mut Option<String>, message: String) {
        if self.blocks(error.as_deref()) {
            if let Some(existing) = error.as_mut() {
                existing.push(' ');
                existing.push_str(&message);
            }
            self.review_notice = None;
        } else {
            self.review_notice = Some(message.clone());
            *error = Some(message);
        }
    }
    fn cancel(&mut self, countdown: &mut crate::power::ShutdownCountdown) {
        countdown.cancel();
        self.awaiting_idle = false;
        self.owner = None;
        self.review_notice = None;
    }
    fn arm(
        &mut self,
        countdown: &mut crate::power::ShutdownCountdown,
        now: std::time::Instant,
        owner: WorkOwner,
    ) -> Result<(), String> {
        countdown.arm(now, Duration::from_secs(60))?;
        self.awaiting_idle = true;
        self.owner = Some(owner);
        Ok(())
    }
    fn take_due(
        &mut self,
        countdown: &mut crate::power::ShutdownCountdown,
        error: Option<&str>,
        owner_busy: bool,
        other_busy: bool,
        now: std::time::Instant,
    ) -> bool {
        if !countdown.is_armed() {
            self.awaiting_idle = false;
            self.owner = None;
            return false;
        }
        if self.blocks(error) || other_busy {
            self.cancel(countdown);
            return false;
        }
        if owner_busy {
            // The completion event can precede the worker's final return. Wait
            // for that return; after idle was seen, any new work cancels it.
            if !self.awaiting_idle {
                self.cancel(countdown);
            }
            return false;
        }
        self.awaiting_idle = false;
        if countdown.take_due(now) {
            self.owner = None;
            self.due_attempts = self.due_attempts.saturating_add(1);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod completion_shutdown_tests {
    use super::*;
    use serde_json::json;
    fn failed_completion() -> Value {
        json!({"Status":"CompleteWithErrors","SafetyStop":false,"SafetyCategory":"","Error":null,
            "Counts":{"Examined":3,"Failed":4},"Results":[{"Status":"Failed","QueueComplete":false}]})
    }
    #[test]
    fn safely_finished_failed_videos_allow_both_engine_and_reconciled_completion_codes() {
        let summary = failed_completion();
        for code in [0, 1] {
            assert!(shutdown_eligible(RunKind::Library, code, &summary, false));
        }
        assert!(!shutdown_eligible(RunKind::Sample, 1, &summary, false));
        assert!(!shutdown_eligible(RunKind::Library, 1, &summary, true));
        for code in [-1, 2, 9] {
            assert!(!shutdown_eligible(RunKind::Library, code, &summary, false));
        }
    }
    #[test]
    fn safety_errors_unfinished_recovery_and_malformed_summaries_never_enable_shutdown() {
        let base = failed_completion();
        for (key, value) in [
            ("SafetyStop", json!(true)),
            ("SafetyStop", json!("false")),
            ("SafetyStop", Value::Null),
            ("SafetyCategory", json!("Restoration")),
            ("Error", json!("Run recovery failed")),
            ("Error", json!({"unexpected":true})),
            ("Restored", json!(false)),
            ("RestorationPending", json!(true)),
            ("RecoveryPending", json!(true)),
            ("Status", json!("Failed")),
            ("Status", json!("Stopped")),
        ] {
            let mut summary = base.clone();
            summary[key] = value;
            assert!(
                !shutdown_eligible(RunKind::Library, 1, &summary, false),
                "{key}"
            );
        }
        for counts in [
            json!({"Examined":0,"Failed":4}),
            json!({"Examined":3,"Failed":0}),
            json!({"Examined":3}),
            json!({"Failed":4}),
        ] {
            let mut summary = base.clone();
            summary["Counts"] = counts;
            assert!(!shutdown_eligible(RunKind::Library, 1, &summary, false));
        }
    }
    #[test]
    fn a_completed_review_warning_survives_power_updates_and_dismissal_until_due() {
        let now = std::time::Instant::now();
        let mut state = CompletionShutdownState::default();
        let mut countdown = crate::power::ShutdownCountdown::default();
        let mut error = None;
        state.review(&mut error, "Generated completed-batch review".into());
        state
            .arm(&mut countdown, now, WorkOwner::Controller)
            .unwrap();
        assert!(!state.take_due(
            &mut countdown,
            error.as_deref(),
            false,
            false,
            now + Duration::from_secs(2)
        ));
        assert!(countdown.is_armed());
        assert!(!state.blocks(error.as_deref()));
        error = None; // Dismissing review is separate from Cancel Shutdown.
        assert!(!state.take_due(
            &mut countdown,
            error.as_deref(),
            false,
            false,
            now + Duration::from_secs(3)
        ));
        assert!(countdown.is_armed());
        let mut simulated_requests = 0;
        if state.take_due(
            &mut countdown,
            error.as_deref(),
            false,
            false,
            now + Duration::from_secs(61),
        ) {
            simulated_requests += 1;
        }
        assert_eq!(simulated_requests, 1);
        assert_eq!(state.due_attempts, 1);
        assert!(!state.take_due(
            &mut countdown,
            None,
            false,
            false,
            now + Duration::from_secs(62)
        ));
    }
    #[test]
    fn a_new_or_existing_blocking_error_cannot_be_masked_by_completion_review() {
        let now = std::time::Instant::now();
        let mut state = CompletionShutdownState::default();
        let mut countdown = crate::power::ShutdownCountdown::default();
        let mut error = None;
        state.review(&mut error, "Generated review notice".into());
        state
            .arm(&mut countdown, now, WorkOwner::Controller)
            .unwrap();
        error = Some("Generated new fatal error".into());
        assert!(!state.take_due(
            &mut countdown,
            error.as_deref(),
            false,
            false,
            now + Duration::from_secs(61)
        ));
        assert!(!countdown.is_armed());
        assert_eq!(state.due_attempts, 0);
        state.review(&mut error, "Another completion notice".into());
        assert!(state.blocks(error.as_deref()));
        assert!(error.unwrap().contains("Generated new fatal error"));
    }
    #[test]
    fn completion_waits_for_its_worker_to_exit_and_new_work_after_idle_cancels() {
        let now = std::time::Instant::now();
        let mut state = CompletionShutdownState::default();
        let mut countdown = crate::power::ShutdownCountdown::default();
        state
            .arm(&mut countdown, now, WorkOwner::Controller)
            .unwrap();
        assert!(!state.take_due(
            &mut countdown,
            None,
            true,
            false,
            now + Duration::from_secs(61)
        ));
        assert!(countdown.is_armed());
        assert!(state.take_due(
            &mut countdown,
            None,
            false,
            false,
            now + Duration::from_secs(62)
        ));
        state
            .arm(&mut countdown, now, WorkOwner::Controller)
            .unwrap();
        assert!(!state.take_due(
            &mut countdown,
            None,
            false,
            false,
            now + Duration::from_secs(1)
        ));
        assert!(!state.take_due(
            &mut countdown,
            None,
            true,
            false,
            now + Duration::from_secs(2)
        ));
        assert!(!countdown.is_armed());
        assert!(!state.take_due(
            &mut countdown,
            None,
            false,
            false,
            now + Duration::from_secs(61)
        ));
    }
    #[test]
    fn cancellation_stops_a_due_countdown_without_requesting_shutdown() {
        let now = std::time::Instant::now();
        let mut state = CompletionShutdownState::default();
        let mut countdown = crate::power::ShutdownCountdown::default();
        state
            .arm(&mut countdown, now, WorkOwner::Controller)
            .unwrap();
        countdown.cancel();
        assert!(!state.take_due(
            &mut countdown,
            None,
            false,
            false,
            now + Duration::from_secs(61)
        ));
        assert_eq!(state.due_attempts, 0);
    }
    #[test]
    fn other_work_active_on_the_first_countdown_tick_cancels_instead_of_waiting() {
        let now = std::time::Instant::now();
        let mut state = CompletionShutdownState::default();
        let mut countdown = crate::power::ShutdownCountdown::default();
        state
            .arm(&mut countdown, now, WorkOwner::Controller)
            .unwrap();
        assert!(!state.take_due(
            &mut countdown,
            None,
            false,
            true,
            now + Duration::from_secs(1)
        ));
        assert!(!countdown.is_armed());
        assert_eq!(state.due_attempts, 0);
        assert!(!state.take_due(
            &mut countdown,
            None,
            false,
            false,
            now + Duration::from_secs(61)
        ));
    }
    #[test]
    fn a_media_preview_is_other_work_even_while_the_completed_queue_is_draining() {
        let now = std::time::Instant::now();
        let mut state = CompletionShutdownState::default();
        let mut countdown = crate::power::ShutdownCountdown::default();
        state
            .arm(&mut countdown, now, WorkOwner::MediaTools)
            .unwrap();
        let (owner_busy, other_busy) = shutdown_work_state(state.owner, false, true, true, false);
        assert!(owner_busy && other_busy);
        assert!(!state.take_due(
            &mut countdown,
            None,
            owner_busy,
            other_busy,
            now + Duration::from_secs(1)
        ));
        assert!(!countdown.is_armed());
        assert_eq!(state.due_attempts, 0);
        assert!(!state.take_due(
            &mut countdown,
            None,
            false,
            false,
            now + Duration::from_secs(61)
        ));
    }
}

#[derive(Clone)]
struct SampleReview {
    original: PathBuf,
    sample: PathBuf,
    original_bytes: u64,
    output_bytes: u64,
    duration_seconds: f64,
    settings_signature: String,
}

impl SampleReview {
    fn measured_sizes(
        &self,
        preview: &ComparisonPreview,
        settings: &Settings,
        excerpt: bool,
    ) -> Option<String> {
        if excerpt
            || preview.is_original()
            || self.original != preview.original
            || self.sample != preview.compressed
            || self.settings_signature != preview.settings_signature
            || self.original_bytes == 0
            || self.output_bytes == 0
            || self.settings_signature != settings_signature(settings)
        {
            return None;
        }
        let difference = self.original_bytes.abs_diff(self.output_bytes);
        let change = if difference == 0 {
            "Same size".to_owned()
        } else {
            let percent = difference as f64 / self.original_bytes as f64 * 100.0;
            let percent = if percent < 0.1 {
                "<0.1%".into()
            } else {
                format!("{percent:.1}%")
            };
            let label = if self.output_bytes < self.original_bytes {
                "Saved"
            } else {
                "Increased by"
            };
            format!("{label} {} ({percent})", format_bytes(difference))
        };
        Some(format!(
            "Original {} · Compressed {} · {change}",
            format_bytes(self.original_bytes),
            format_bytes(self.output_bytes)
        ))
    }

    fn show_measured_sizes(
        &self,
        ui: &mut egui::Ui,
        preview: &ComparisonPreview,
        settings: &Settings,
        excerpt: bool,
    ) {
        if let Some(summary) = self.measured_sizes(preview, settings, excerpt) {
            ui.add(egui::Label::new(summary).wrap());
        }
    }
}

#[cfg(test)]
mod measured_sample_tests {
    use super::*;

    fn sample() -> (SampleReview, ComparisonPreview, Settings) {
        let original = PathBuf::from(r"C:\generated\input.mp4");
        let compressed = PathBuf::from(r"C:\generated\output.mkv");
        let settings = Settings::default();
        let signature = settings_signature(&settings);
        let review = SampleReview {
            original: original.clone(),
            sample: compressed.clone(),
            original_bytes: 1024 * 1024,
            output_bytes: 512 * 1024,
            duration_seconds: 30.0,
            settings_signature: signature.clone(),
        };
        (
            review,
            ComparisonPreview::sample(original, compressed, 30.0, signature),
            settings,
        )
    }

    #[test]
    fn only_the_matching_full_sample_reports_measured_sizes() {
        let (review, preview, settings) = sample();
        assert!(review.measured_sizes(&preview, &settings, false).is_some());
        assert!(review.measured_sizes(&preview, &settings, true).is_none());
        let changed = Settings {
            crf: settings.crf + 1,
            ..settings.clone()
        };
        assert!(review.measured_sizes(&preview, &changed, false).is_none());
        let original_only = ComparisonPreview::original(
            review.original.clone(),
            30.0,
            review.settings_signature.clone(),
        );
        assert!(
            review
                .measured_sizes(&original_only, &settings, false)
                .is_none()
        );
        let mut other = preview.clone();
        other.original = PathBuf::from(r"C:\generated\other.mp4");
        assert!(review.measured_sizes(&other, &settings, false).is_none());
        let mut other = preview.clone();
        other.compressed = PathBuf::from(r"C:\generated\other.mkv");
        assert!(review.measured_sizes(&other, &settings, false).is_none());
        let mut other = preview;
        other.settings_signature = "previous".into();
        assert!(review.measured_sizes(&other, &settings, false).is_none());
    }

    #[test]
    fn measured_sizes_distinguish_savings_growth_equal_and_missing_sizes() {
        let (mut review, preview, settings) = sample();
        assert_eq!(
            review.measured_sizes(&preview, &settings, false).unwrap(),
            "Original 1.00 MiB · Compressed 512.00 KiB · Saved 512.00 KiB (50.0%)"
        );
        review.output_bytes = review.original_bytes * 2;
        assert!(
            review
                .measured_sizes(&preview, &settings, false)
                .unwrap()
                .ends_with("Increased by 1.00 MiB (100.0%)")
        );
        review.output_bytes = review.original_bytes;
        assert!(
            review
                .measured_sizes(&preview, &settings, false)
                .unwrap()
                .ends_with("Same size")
        );
        review.output_bytes -= 1;
        assert!(
            review
                .measured_sizes(&preview, &settings, false)
                .unwrap()
                .ends_with("Saved 1.00 B (<0.1%)")
        );
        review.output_bytes = 0;
        assert!(review.measured_sizes(&preview, &settings, false).is_none());
        review.output_bytes = 1;
        review.original_bytes = 0;
        assert!(review.measured_sizes(&preview, &settings, false).is_none());
    }

    #[test]
    fn measured_sample_summary_fits_wide_and_wraps_on_narrow_panels() {
        let (review, preview, settings) = sample();
        let text = review.measured_sizes(&preview, &settings, false).unwrap();
        for (width, wraps) in [(720.0, false), (180.0, true)] {
            let ctx = egui::Context::default();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 220.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        review.show_measured_sizes(ui, &preview, &settings, false);
                    });
                },
            );
            let drawn = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(drawn) if drawn.galley.job.text == text => Some(drawn),
                    _ => None,
                })
                .expect("Measured summary rendered");
            assert_eq!(drawn.galley.rows.len() > 1, wraps);
            assert!(drawn.pos.x + drawn.galley.size().x <= width);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum DetailTab {
    Queue,
    Activity,
    Completed,
    Skipped,
    Analysis,
    Log,
}

#[derive(Clone, Copy, PartialEq)]
enum DockScope {
    All,
    Compression,
    Integrity,
    MediaTools,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Compression,
    Analysis,
    Integrity,
    MediaTools,
    SettingsGuide,
    AppSettings,
    WatchedFolders,
}

// Indexed by the saved shortcut ID. TOP_TAB_ORDER controls the visual order.
const TOP_PAGES: [Page; 7] = [
    Page::Compression,
    Page::Integrity,
    Page::MediaTools,
    Page::WatchedFolders,
    Page::SettingsGuide,
    Page::AppSettings,
    Page::Analysis,
];

fn describe_navigation_tab(response: &egui::Response, selected: bool, label: &str) {
    response.ctx.accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Tab);
        node.set_label(label);
        node.set_selected(selected);
        node.clear_toggled();
    });
}

#[derive(Clone, Copy)]
enum PanelToggle {
    Sidebar,
    BottomDock,
    RightDock,
}

fn panel_toggle_size(style: &egui::Style) -> f32 {
    style.spacing.interact_size.y.max(30.0)
}

fn panel_visibility_toggle(
    ui: &mut egui::Ui,
    panel: PanelToggle,
    collapsed: &mut bool,
) -> egui::Response {
    let (id, show, hide) = match panel {
        PanelToggle::Sidebar => ("compression-sidebar-toggle", "Show Sidebar", "Hide Sidebar"),
        PanelToggle::BottomDock | PanelToggle::RightDock => {
            ("queue-dock-toggle", "Show Queue Panel", "Hide Queue Panel")
        }
    };
    let label = if *collapsed { show } else { hide };
    let (_, bounds) = ui.allocate_space(Vec2::splat(panel_toggle_size(ui.style())));
    // Use the same focus target in the expanded panel and its collapsed rail.
    let response = ui.interact(bounds, egui::Id::new(id), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, response.enabled(), label)
    });
    response
        .ctx
        .accesskit_node_builder(response.id, |node| node.set_expanded(!*collapsed));

    if ui.is_rect_visible(bounds) {
        let palette = crate::themes::current(ui.ctx());
        let painter = ui.painter();
        let (rail, arrow) = if response.has_focus() || response.is_pointer_button_down_on() {
            painter.rect_filled(bounds.shrink(2.0), 6.0, palette.accent);
            (palette.on_accent, palette.on_accent)
        } else if response.hovered() {
            painter.rect_filled(bounds.shrink(2.0), 6.0, palette.button_hover);
            (palette.accent, palette.accent)
        } else {
            (palette.accent, palette.muted)
        };

        // The bar marks the fixed edge. Only the chevron reverses, keeping
        // both glyphs centred in the same full-sized pointer target.
        let edge = match panel {
            PanelToggle::Sidebar => egui::vec2(-1.0, 0.0),
            PanelToggle::BottomDock => egui::vec2(0.0, 1.0),
            PanelToggle::RightDock => egui::vec2(1.0, 0.0),
        };
        let across = egui::vec2(-edge.y, edge.x);
        use egui::emath::GuiRounding;
        let scale = painter.pixels_per_point();
        let centre = bounds.center().round_to_pixels(scale);
        let bar = centre + edge * 6.0;
        let tip = centre - edge * 3.0;
        let offset = edge * if *collapsed { -2.5 } else { 2.5 };
        let weight = 2.0_f32.round_to_pixels(scale);
        painter.line_segment(
            [bar - across * 7.0, bar + across * 7.0],
            egui::Stroke::new(weight, rail),
        );
        painter.add(egui::Shape::line(
            vec![
                tip - offset + across * 5.0,
                tip + offset,
                tip - offset - across * 5.0,
            ],
            egui::Stroke::new(weight, arrow),
        ));
    }

    if response.clicked() {
        *collapsed = !*collapsed;
    }
    response.on_hover_text(label)
}

// Only shade the background. Keep controls, text, focus rings and the resize
// target fully opaque, even when the sidebar is reduced to a narrow strip.
fn paint_sidebar(ui: &egui::Ui, margin: egui::Margin, right: bool) {
    let rect = ui.max_rect() + margin;
    if !rect.is_positive() || !rect.is_finite() {
        return;
    }
    let palette = crate::themes::current(ui.ctx());
    let feather = (rect.width() * 0.32).min(56.0);
    let top = (rect.height() * 0.12).min(72.0);
    let mut mesh = egui::Mesh::default();
    let columns = [
        (0.0, 1.0),
        (rect.width() - feather, 0.96),
        (rect.width() - feather * 0.4, 0.68),
        (rect.width(), 0.0),
    ];
    for (y, intensity) in [
        (0.0, 0.28),
        (top, 0.85),
        (rect.height() * 0.44, 0.68),
        (rect.height() * 0.80, 0.24),
        (rect.height(), 0.0),
    ] {
        for (x, strength) in columns {
            let x = if right {
                rect.right() - x
            } else {
                rect.left() + x
            };
            let colour = palette
                .panel
                .lerp_to_gamma(palette.sidebar, intensity * strength);
            mesh.colored_vertex(egui::pos2(x, rect.top() + y), colour);
        }
    }
    let stride = columns.len() as u32;
    for i in stride..mesh.vertices.len() as u32 {
        if i % stride != 0 {
            mesh.add_triangle(i - stride - 1, i - stride, i);
            mesh.add_triangle(i - stride - 1, i, i - 1);
        }
    }
    ui.painter().add(mesh);
}

fn show_compression_sidebar(
    ctx: &egui::Context,
    collapsed: bool,
    contents: impl FnOnce(&mut egui::Ui),
) -> bool {
    let style = ctx.style();
    let margin = egui::Margin::symmetric(if collapsed { 8 } else { WORKSPACE_SIDE_INSET }, 8);
    let frame = egui::Frame::side_top_panel(&style)
        .fill(crate::themes::current(ctx).panel)
        .inner_margin(margin);
    let width = if collapsed {
        panel_toggle_size(&style) + frame.total_margin().sum().x
    } else {
        let font = egui::TextStyle::Body.resolve(&style);
        let family_scale = if font.family == egui::FontFamily::Monospace {
            1.15
        } else {
            1.0
        };
        let scale = (font.size / 14.0 * family_scale).clamp(1.0, 1.8);
        (260.0 * scale).min((ctx.available_rect().width() - 300.0).max(200.0))
    };
    let mut next_collapsed = collapsed;
    egui::SidePanel::left("settings-panel")
        .show_separator_line(false)
        .exact_width(width)
        .resizable(false)
        .frame(frame)
        .show(ctx, |ui| {
            paint_sidebar(ui, margin, false);
            ui.horizontal(|ui| {
                panel_visibility_toggle(ui, PanelToggle::Sidebar, &mut next_collapsed);
                if !collapsed {
                    let size = egui::TextStyle::Body.resolve(ui.style()).size;
                    ui.label(RichText::new("Batch settings").size(size + 3.0).strong());
                }
            });
            if !collapsed {
                contents(ui);
            }
        });
    next_collapsed
}

// Keep the whole edge resizable. egui draws the full highlight on hover and drag.
fn paint_queue_grip(response: &egui::Response, axis: crate::dock_layout::Axis) {
    let rect = response.rect;
    let (centre, size) = match axis {
        crate::dock_layout::Axis::Bottom => (
            rect.center_top() + egui::vec2(0.0, 3.0),
            egui::vec2(42.0, 3.0),
        ),
        crate::dock_layout::Axis::Right => (
            rect.left_center() + egui::vec2(3.0, 0.0),
            egui::vec2(3.0, 42.0),
        ),
    };
    response
        .ctx
        .layer_painter(response.layer_id)
        .with_clip_rect(rect)
        .rect_filled(
            egui::Rect::from_center_size(centre, size),
            2,
            crate::themes::current(&response.ctx).border,
        );
}

fn show_collapsed_bottom_dock(
    ctx: &egui::Context,
    frame: egui::Frame,
    contents: impl FnOnce(&mut egui::Ui),
) {
    let height = panel_toggle_size(&ctx.style()) + frame.total_margin().sum().y;
    egui::TopBottomPanel::bottom("queue-dock-bottom-collapsed")
        .show_separator_line(false)
        .min_height(height)
        .resizable(false)
        .frame(frame)
        .show(ctx, contents);
}

fn button_width(ui: &egui::Ui, label: &str) -> f32 {
    egui::WidgetText::from(label)
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Button,
        )
        .size()
        .x
        .ceil()
        + 2.0 * ui.spacing().button_padding.x
}

fn visible_top_tabs(widths: &[f32], available: f32, more: f32, gap: f32) -> usize {
    let full = widths.iter().sum::<f32>() + widths.len().saturating_sub(1) as f32 * gap;
    if full <= available {
        return widths.len();
    }
    let mut used = more;
    let count = widths
        .iter()
        .take_while(|&&width| {
            used += width + gap;
            used <= available
        })
        .count();
    count.max(2).min(widths.len())
}

fn compact_header(ctx: &egui::Context) -> bool {
    ctx.content_rect().height() < 420.0
}

fn header_navigation(
    ui: &mut egui::Ui,
    page: Page,
    prefs: &crate::accessibility::AccessibilityPreferences,
) -> Option<Page> {
    let reserve = display_control_width(ui) + 2.0 * ui.spacing().item_spacing.x;
    top_navigation(ui, page, prefs, reserve)
}

const DISPLAY_OFF_LABEL: &str = "Turn Off Displays";
const CANCEL_DISPLAY_OFF_LABEL: &str = "Cancel Display Off";

fn display_button_width(ui: &egui::Ui) -> f32 {
    button_width(ui, DISPLAY_OFF_LABEL).max(button_width(ui, CANCEL_DISPLAY_OFF_LABEL))
        + POWER_ICON
        + ui.spacing().icon_spacing.max(ui.spacing().item_spacing.x)
        + 1.0
}

fn display_control_width(ui: &egui::Ui) -> f32 {
    // Reserve one digit even while idle so neither the tabs nor the click target moves.
    display_button_width(ui) + display_countdown_width(ui)
}

fn display_countdown_width(ui: &egui::Ui) -> f32 {
    ui.spacing().item_spacing.x + ui.text_style_height(&egui::TextStyle::Monospace)
}

fn top_navigation(
    ui: &mut egui::Ui,
    current: Page,
    preferences: &crate::accessibility::AccessibilityPreferences,
    reserve: f32,
) -> Option<Page> {
    use crate::accessibility::{
        Action as Shortcut, TOP_TAB_LABELS, TOP_TAB_ORDER, navigation_label,
    };
    let tabs = TOP_TAB_ORDER.map(|id| {
        let title = navigation_label(
            ui.style(),
            preferences,
            Shortcut::TopTab(id),
            TOP_TAB_LABELS[id],
        );
        let galley = title.into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Button,
        );
        (TOP_PAGES[id], TOP_TAB_LABELS[id], galley)
    });
    let widths = tabs
        .each_ref()
        .map(|(_, _, text)| text.size().x.ceil() + 2.0 * ui.spacing().button_padding.x);
    let gap = ui.spacing().item_spacing.x;
    let more = button_width(ui, "More pages") + ui.spacing().icon_width + gap;
    let visible = visible_top_tabs(&widths, ui.available_width() - reserve, more, gap);
    let mut chosen = None;
    for (page, label, title) in &tabs[..visible] {
        let selected = current == *page;
        let response = ui
            .scope(|ui| {
                if selected {
                    let palette = crate::themes::current(ui.ctx());
                    let tint = palette.panel.lerp_to_gamma(palette.accent, 0.10);
                    if crate::themes::contrast(palette.accent, tint) >= 4.5 {
                        ui.visuals_mut().override_text_color = Some(palette.accent);
                        ui.visuals_mut().selection.bg_fill = tint;
                        ui.visuals_mut().selection.stroke.color = palette.accent;
                    }
                }
                ui.add(
                    egui::Button::new(title.clone())
                        .selected(selected)
                        .frame(true)
                        .frame_when_inactive(selected),
                )
            })
            .inner;
        describe_navigation_tab(&response, selected, label);
        if response.clicked() {
            chosen = Some(*page);
        }
    }
    if visible < tabs.len() {
        let others = &tabs[visible..];
        let current_label = others
            .iter()
            .find(|(page, _, _)| *page == current)
            .map(|(_, label, _)| *label);
        let menu = egui::ComboBox::from_id_salt("more-top-pages")
            .width(more)
            .truncate()
            .selected_text(current_label.unwrap_or("More pages"))
            .show_ui(ui, |ui| {
                for (page, label, title) in others {
                    let selected = *page == current;
                    let response = ui.selectable_label(selected, title.clone());
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            response.enabled(),
                            selected,
                            *label,
                        )
                    });
                    if response.clicked() {
                        chosen = Some(*page);
                    }
                }
            })
            .response
            .on_hover_text("Open another page");
        menu.ctx.accesskit_node_builder(menu.id, |node| {
            node.set_label("More pages");
            if let Some(label) = current_label {
                node.set_value(label);
            }
        });
    }
    chosen
}

use crate::settings_browser::{Browser as SettingsBrowser, Section as AppSettingsTab};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkOwner {
    Controller,
    MediaTools,
    WatchFolders,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkControl {
    Pause,
    Resume,
    Stop,
}

struct ActiveWork {
    owner: WorkOwner,
    status: String,
    can_pause: bool,
    paused: bool,
    pause_pending: bool,
    stopping: bool,
    interactive: bool,
    concurrent_drain: bool,
    stop_after_title: bool,
}

fn active_operation_label(work: &ActiveWork, progress: &ProgressDisplay) -> String {
    if work.stopping {
        "Stopping safely".into()
    } else if work.pause_pending {
        if work.stop_after_title {
            "Finishing current title".into()
        } else if work.concurrent_drain {
            "Finishing active videos".into()
        } else {
            "Finishing current video".into()
        }
    } else if work.paused {
        "Paused".into()
    } else if !progress.operation.trim().is_empty() {
        truncate(&progress.operation, 72)
    } else {
        truncate(&work.status, 72)
    }
}

fn restored_run_progress(
    items: &[MediaItem],
    settings: &Settings,
    results: &[Value],
) -> crate::run_progress::RunProgress {
    let mut run = crate::run_progress::RunProgress::new(items, settings);
    for result in results.iter().filter(|row| {
        row["QueueComplete"] == true
            && matches!(
                row["Status"].as_str(),
                Some("Kept" | "Replaced" | "Skipped")
            )
    }) {
        run.restore_result(result, crate::cpu_budget::revision());
    }
    run
}
fn displayed_batch_counts(
    progress: &ProgressDisplay,
    kind: Option<RunKind>,
    fallback: impl FnOnce() -> (usize, usize),
) -> (usize, usize) {
    if kind == Some(RunKind::Sample) {
        return fallback();
    }
    progress
        .run_results
        .as_ref()
        .map(crate::run_progress::RunProgress::remaining_and_total)
        .unwrap_or_else(fallback)
}
fn checking_queue(scope: DockScope, verifying: bool) -> bool {
    verifying && matches!(scope, DockScope::Compression | DockScope::All)
}

fn dock_tab_order(page: Page) -> &'static [(DetailTab, usize)] {
    use DetailTab::*;
    if page == Page::Compression {
        &[
            (Queue, 0),
            (Activity, 1),
            (Completed, 5),
            (Skipped, 2),
            (Analysis, 3),
            (Log, 4),
        ]
    } else {
        &[(Queue, 0), (Activity, 1), (Log, 2)]
    }
}

fn analysis_target(
    queue: &[MediaItem],
    checked: &[PathBuf],
    focus: Option<usize>,
) -> Option<usize> {
    if let Some(i) = focus
        .filter(|&i| i < queue.len() && (checked.is_empty() || checked.contains(&queue[i].path)))
    {
        return Some(i);
    }
    if let Some(path) = checked.first() {
        return queue.iter().position(|item| item.path == *path);
    }
    (!queue.is_empty()).then_some(0)
}

fn queue_counter_caption(checking: bool, count: usize) -> String {
    if checking {
        "Queue".into()
    } else {
        format!("Queue ({count})")
    }
}

fn activity_indicator(ui: &mut egui::Ui, paused: bool) {
    if paused {
        crate::pixel_activity::show_status(ui, crate::pixel_activity::Status::Paused);
    } else {
        crate::pixel_activity::show(ui);
    }
}

fn externally_restored(hidden: bool, settling: bool, native_visible: Option<bool>) -> bool {
    hidden && !settling && native_visible == Some(true)
}

#[derive(Clone)]
struct SkippedVideo {
    display: String,
    search: String,
    path: PathBuf,
    reasons: Vec<String>,
    historical: bool,
    complete: bool,
}
fn remember_skipped(
    rows: &mut std::collections::BTreeMap<String, SkippedVideo>,
    result: &Value,
    historical: bool,
) {
    let Some(source) = result["SourcePath"]
        .as_str()
        .filter(|source| !source.is_empty())
    else {
        return;
    };
    let key = crate::queue_selection::key(Path::new(source));
    if result["Status"] == "Failed"
        && rows
            .get(&key)
            .is_some_and(|row| row.complete && !row.historical)
    {
        return;
    }
    if result["Status"] != "Skipped" {
        if result["Status"] == "Failed"
            || (result["QueueComplete"] == true
                && matches!(result["Status"].as_str(), Some("Kept" | "Replaced")))
        {
            rows.remove(&key);
        }
        return;
    }
    let mut reasons = Vec::<String>::new();
    for field in ["Reasons", "SkipReasons"] {
        if let Some(list) = result[field].as_array() {
            for reason in list
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
            {
                if !reasons.iter().any(|old| old.eq_ignore_ascii_case(reason)) {
                    reasons.push(reason.into());
                }
            }
        }
    }
    if reasons.is_empty()
        && let Some(reason) = result["Reason"]
            .as_str()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
    {
        reasons.push(reason.into());
    }
    if reasons.is_empty()
        && let Some(row) = rows
            .get_mut(&key)
            .filter(|row| !row.reasons.is_empty() && !row.historical)
    {
        row.complete |= result["QueueComplete"] == true;
        return;
    }
    if reasons.is_empty() {
        reasons.push(
            "The saved result did not record a reason. Review the retained run report for details."
                .into(),
        );
    }
    if !historical && rows.get(&key).is_some_and(|row| row.historical) {
        rows.remove(&key);
    }
    let row = rows.entry(key).or_insert_with(|| SkippedVideo {
        display: String::new(),
        search: String::new(),
        path: source.into(),
        reasons: Vec::new(),
        historical,
        complete: false,
    });
    row.historical = historical;
    row.complete |= result["QueueComplete"] == true;
    for reason in reasons {
        let reason = clear_track_warning(&reason).to_owned();
        if !row
            .reasons
            .iter()
            .any(|old| old.eq_ignore_ascii_case(&reason))
        {
            row.reasons.push(reason);
        }
    }
    row.display = row.reasons.join(" · ");
    row.search = format!("{}\n{}", row.path.display(), row.display).to_lowercase();
}

#[derive(Default)]
struct SkipView {
    query: String,
    sort: Option<(usize, bool)>,
    keys: Vec<String>,
}

fn active_work_owner(controller: bool, media: bool, watch: bool) -> Option<WorkOwner> {
    if watch {
        Some(WorkOwner::WatchFolders)
    } else if media {
        Some(WorkOwner::MediaTools)
    } else if controller {
        Some(WorkOwner::Controller)
    } else {
        None
    }
}

#[derive(Default)]
struct WorkButtonProbe {
    pause: Option<bool>,
    pause_rect: Option<egui::Rect>,
    stop: bool,
    stop_rect: Option<egui::Rect>,
}

fn work_buttons(ui: &mut egui::Ui, work: &ActiveWork) -> (Option<WorkControl>, WorkButtonProbe) {
    let mut action = None;
    let mut probe = WorkButtonProbe::default();
    if work.can_pause {
        let caption = if work.paused {
            "Resume"
        } else if work.stop_after_title {
            if work.pause_pending {
                "Cancel Stop After Title"
            } else {
                "Stop After Current Title"
            }
        } else if work.owner == WorkOwner::Controller {
            match (work.concurrent_drain, work.pause_pending) {
                (true, true) => "Stopping After Active Videos",
                (true, false) => "Stop After Active Videos",
                (false, true) => "Stopping After Current Video",
                (false, false) => "Stop After Current Video",
            }
        } else {
            "Pause Queue"
        };
        let response=ui.add_enabled(work.interactive&&!work.stopping&&(!work.pause_pending||work.stop_after_title),egui::Button::new(caption))
            .on_hover_text(if work.stop_after_title {"Finish the current title and save the remaining disc queue. Cancel Stop After Title keeps processing the queue."}else{match work.owner {WorkOwner::Controller=>"Finish active videos, including verification and return, then save the remaining queue and stop. Concurrent processing finishes all already-active videos. Resume Batch continues after reopening.",WorkOwner::MediaTools=>"Pause the active media operation and queue. Resume from Media Tools.",WorkOwner::WatchFolders=>"Pause watch-folder processing. Resume from Watch Folders."}});
        probe.pause = Some(response.enabled());
        probe.pause_rect = Some(response.rect);
        if response.clicked() {
            action = Some(
                if work.paused || (work.stop_after_title && work.pause_pending) {
                    WorkControl::Resume
                } else {
                    WorkControl::Pause
                },
            );
        }
    }
    let response=ui.add_enabled(work.interactive&&!work.stopping,egui::Button::new(if work.stopping {"Stopping…"}else{"Stop"}))
        .on_hover_text("Stop the active operation safely. A moved original is restored before the operation finishes.");
    probe.stop = response.enabled();
    probe.stop_rect = Some(response.rect);
    if response.clicked() {
        action = Some(WorkControl::Stop);
    }
    (action, probe)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreviewVisibility {
    comparison: bool,
    media: bool,
}

fn preview_visibility(page: Page, hidden: bool) -> PreviewVisibility {
    PreviewVisibility {
        comparison: !hidden && page == Page::Analysis,
        media: !hidden && page == Page::MediaTools,
    }
}

// Row menus run while the active table is temporarily outside VideoApp.
// Apply their reset only after that table has been put back, so its final
// layout publication cannot overwrite the requested defaults.
#[derive(Default)]
struct DeferredQueueColumnReset {
    table_id: Option<&'static str>,
}
impl DeferredQueueColumnReset {
    fn request(&mut self, table_id: &'static str) {
        self.table_id = Some(table_id);
    }
    fn apply(&mut self, ctx: &egui::Context, table: &mut crate::ui_table::TableState) {
        if let Some(table_id) = self.table_id.take() {
            crate::ui_table::reset_columns(ctx, table_id, table);
        }
    }
}

enum Action {
    Scan,
    Sample,
    SampleSelected(PathBuf),
    LoadSample,
    Estimate(PathBuf),
    PreviewFile(PathBuf),
    RestoreExcerpt,
    Cleanup,
    UseAppFolder,
    OpenReports,
    StartBatch,
    StartSelected(Vec<PathBuf>),
    ReturnSourcePreview,
    ReviewPendingReturns,
    ReviewMoveReturns {
        work: PathBuf,
        paths: Vec<PathBuf>,
    },
    RetryMoveReturns(crate::backend::move_recovery::Review),
    ReviewAndFix {
        paths: Vec<PathBuf>,
        saved_batch: Option<String>,
    },
    RetryReturnCleanup,
    ReturnVerifiedOutputs(Vec<PathBuf>),
    ResumeBatch(String),
    ReviewBatch(String),
    ReviewHeldBatch(String),
    DeferSavedReview(String),
    ClearSavedBatch(String),
    ConfirmClearSavedBatch(String, u64),
    QueueAddVideos,
    QueueAddFolder,
    RemoveQueueRows(Vec<PathBuf>),
    UndoQueueRemoval,
    Frames,
    PlayComparison,
    SeekComparison,
    FullSampleComparison,
    Analyse,
    Pause,
    Resume,
    Stop,
    ReviewTracks(PathBuf),
    Open(PathBuf),
    BrowseSourceFolder,
    BrowseSourceFile,
    DropSource(Vec<PathBuf>),
    BrowseWork,
    BrowseOutput,
    Licences,
    Health(Box<crate::health_ui::HealthAction>),
}

#[derive(Default)]
struct SavedBatchNotices {
    loaded: Option<crate::batch_resume::LoadedBatches>,
    attempted_source: Option<PathBuf>,
}
impl SavedBatchNotices {
    fn load(
        &mut self,
        mut loaded: crate::batch_resume::LoadedBatches,
    ) -> Vec<crate::batch_resume::SavedBatch> {
        let batches = std::mem::take(&mut loaded.batches);
        self.loaded = Some(loaded);
        self.attempted_source = None;
        batches
    }
    fn observe_attempt(&mut self, action: &Action, source: &Path) {
        if matches!(
            action,
            Action::Scan | Action::StartBatch | Action::StartSelected(_)
        ) {
            self.attempted_source = (!source.as_os_str().is_empty()).then(|| source.to_path_buf());
        }
    }
    fn warning_for_source(&self, source: &Path) -> Option<String> {
        let attempted = self.attempted_source.as_ref()?;
        if crate::queue_selection::key(attempted) != crate::queue_selection::key(source) {
            return None;
        }
        self.loaded.as_ref()?.warning_for_source(source)
    }
}

fn saved_batch_controls_enabled(busy: bool, closing: bool) -> bool {
    !busy && !closing
}
fn clear_saved_batch_dialog(
    ctx: &egui::Context,
    name: &str,
    items: usize,
) -> egui::ModalResponse<(egui::Response, egui::Response)> {
    egui::Modal::new(egui::Id::new("confirm-clear-saved-batch")).show(ctx, |ui| {
        let viewport = ctx.content_rect().size();
        let compact = viewport.x < 370.0 || viewport.y < 280.0;
        ui.set_width((viewport.x - 40.0).clamp(140.0, 420.0));
        let row = ui.spacing().interact_size.y.max(ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y);
        let reserve = 48.0 + row * if compact { 2.0 } else { 1.0 };
        egui::ScrollArea::vertical()
            .id_salt("clear-saved-batch-details")
            .max_height((viewport.y - reserve).max(32.0))
            .min_scrolled_height(30.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.heading("Clear saved batch?");
                ui.label(format!("{items} {}", if items == 1 { "video" } else { "videos" }));
                ui.add(egui::Label::new(name).wrap().selectable(true));
                ui.label("This removes the batch from the saved list and releases its holds. The current queue, media files and job storage are kept.");
            });
        ui.horizontal_wrapped(|ui| {
            let cancel = ui.button("Cancel");
            let clear = ui.button(if compact { "Clear batch" } else { "Clear Saved Batch" });
            if !cancel.has_focus() && !clear.has_focus() { cancel.request_focus(); }
            (clear, cancel)
        }).inner
    })
}
// A historical queue is a temporary working profile. Only explicit edits
// made while reviewing it should reach the user's normal defaults.
fn reviewed_preferences(defaults: &Settings, loaded: &Settings, current: &Settings) -> Settings {
    let mut saved = defaults.clone();
    macro_rules! apply_edits {
        ($($field:ident),+ $(,)?) => {$(if current.$field != loaded.$field {
            saved.$field=current.$field.clone();
        })+};
    }
    apply_edits!(
        source,
        work,
        output,
        container,
        crf,
        preset,
        encoder,
        gpu_quality,
        gpu_preset,
        advanced_encoding,
        output_scope,
        processing_mode,
        max_concurrent_files,
        reserve_gib,
        max_batch_gib,
        min_saving_percent,
        move_originals,
        replace_originals,
        open_when_done,
        include_efficient_codecs,
        omit_auxiliary_data_tracks,
        max_height,
        max_frame_rate
    );
    saved
}

fn saved_failure_keys(
    batch: &crate::batch_resume::SavedBatch,
) -> std::collections::BTreeSet<String> {
    batch
        .results
        .iter()
        .filter(|row| row["Status"] == "Failed" && row["InheritedReviewHold"] != true)
        .filter_map(|row| {
            row["SourcePath"]
                .as_str()
                .map(|path| crate::queue_selection::key(Path::new(path)))
        })
        .collect()
}
fn refresh_saved_failure_rows(
    statuses: &mut std::collections::BTreeMap<String, String>,
    batches: &[crate::batch_resume::SavedBatch],
    released: &std::collections::BTreeSet<String>,
) {
    let held: std::collections::BTreeSet<_> = batches
        .iter()
        .filter(|batch| batch.pending())
        .flat_map(saved_failure_keys)
        .collect();
    statuses
        .retain(|key, status| status != "Failed" || !released.contains(key) || held.contains(key));
    for key in held {
        if statuses
            .get(&key)
            .is_none_or(|status| !crate::queue_presentation::finished_compression_status(status))
        {
            statuses.insert(key, "Failed".into());
        }
    }
}
fn selected_saved_continuation<'a>(
    batches: &'a [crate::batch_resume::SavedBatch],
    current: &Settings,
    paths: &[PathBuf],
) -> Option<&'a str> {
    let selected: std::collections::BTreeSet<_> = paths
        .iter()
        .map(|path| crate::queue_selection::key(path))
        .collect();
    if selected.is_empty() {
        return None;
    }
    batches
        .iter()
        .filter(|batch| {
            if !batch.pending()
                || crate::queue_selection::key(Path::new(&batch.settings.source))
                    != crate::queue_selection::key(Path::new(&current.source))
            {
                return false;
            }
            let all: std::collections::BTreeSet<_> = batch
                .items
                .iter()
                .map(|item| crate::queue_selection::key(&item.path))
                .collect();
            let omit_data = current.enables_data_track_omission_for(&batch.settings);
            let settled: std::collections::BTreeSet<_> = batch
                .results
                .iter()
                .filter(|row| {
                    row["Status"] == "Failed"
                        || backend::terminal_batch_result(row)
                            && !(omit_data && backend::skipped_for_auxiliary_data(row))
                })
                .filter_map(|row| {
                    row["SourcePath"]
                        .as_str()
                        .map(|path| crate::queue_selection::key(Path::new(path)))
                })
                .collect();
            // A fresh selection containing a finished path must go through
            // normal source verification, even when its name has not changed.
            selected.is_disjoint(&settled)
                && selected.is_subset(&all)
                && all.difference(&settled).all(|key| selected.contains(key))
        })
        .min_by_key(|batch| {
            if &batch.settings == current {
                0
            } else if current.enables_data_track_omission_for(&batch.settings) {
                1
            } else {
                2
            }
        })
        .map(|batch| batch.id.as_str())
}
fn apply_saved_batch_clear(
    batches: &mut Vec<crate::batch_resume::SavedBatch>,
    selected: &mut usize,
    id: &str,
) {
    if let Some(index) = batches.iter().position(|batch| batch.id == id) {
        batches.remove(index);
        if index < *selected {
            *selected -= 1;
        }
        *selected = (*selected).min(batches.len().saturating_sub(1));
    }
}

fn provider_close_blocks_action(action: &Action) -> bool {
    !matches!(
        action,
        Action::Open(_)
            | Action::OpenReports
            | Action::Licences
            | Action::Stop
            | Action::Pause
            | Action::Resume
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanContinuation {
    StartProcessing,
    ReviewReturns,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReturnSourcePlan {
    ReviewListed,
    ScanSource,
}

fn return_source_plan(has_snapshot: bool, rows: usize) -> ReturnSourcePlan {
    if has_snapshot && rows > 0 {
        ReturnSourcePlan::ReviewListed
    } else {
        ReturnSourcePlan::ScanSource
    }
}

fn source_return_paths(queue: &[MediaItem]) -> Vec<PathBuf> {
    // Completed rows are deliberately included; pending-only selection is
    // appropriate for encoding, not for returning completed copies.
    queue.iter().map(|item| item.path.clone()).collect()
}

struct QueueValidation {
    source: String,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    result: std::sync::mpsc::Receiver<Result<VecDeque<PathBuf>, String>>,
}
impl Drop for QueueValidation {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
impl QueueValidation {
    fn start(source: String, paths: Vec<PathBuf>) -> Result<Self, String> {
        let (tx, result) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = cancel.clone();
        let root = source.clone();
        std::thread::Builder::new()
            .name("queue-location-check".into())
            .spawn(move || {
                let _ = tx.send(Self::validate(&root, paths, &flag));
            })
            .map_err(|e| format!("Could not start checking locations. {e}"))?;
        Ok(Self {
            source,
            cancel,
            result,
        })
    }
    fn validate(
        source: &str,
        paths: Vec<PathBuf>,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<VecDeque<PathBuf>, String> {
        let source = Path::new(source.trim());
        if !source.is_dir() {
            return Err(
                "Choose a source folder before adding individual videos or subfolders.".into(),
            );
        }
        let root = match std::fs::canonicalize(source) {
            Ok(root) => crate::queue_selection::key(&root),
            Err(error) => {
                return Err(format!("The source folder cannot be read: {error}"));
            }
        };
        let mut validated = VecDeque::new();
        let mut seen = std::collections::BTreeSet::new();
        for path in paths {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Err("Cancelled".into());
            }
            let canonical = match std::fs::canonicalize(&path) {
                Ok(path) => crate::queue_selection::key(&path),
                Err(error) => {
                    return Err(format!("An added location cannot be read: {error}"));
                }
            };
            if canonical != root && !canonical.starts_with(&(root.clone() + "\\")) {
                return Err("Added videos and subfolders must remain inside the selected source folder. Choose a common parent source to include another location.".into());
            }
            if seen.insert(canonical) {
                validated.push_back(path);
            }
        }
        Ok(validated)
    }
}

#[test]
fn added_paths_are_checked_off_thread_and_cancellable() {
    let root = std::env::temp_dir().join(format!("encby-location-check-{}", std::process::id()));
    std::fs::create_dir_all(root.join("folder")).unwrap();
    let file = root.join("folder/test.mp4");
    std::fs::write(&file, b"fixture").unwrap();
    let check =
        QueueValidation::start(root.display().to_string(), vec![file.clone(), file.clone()])
            .unwrap();
    assert_eq!(
        check
            .result
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap(),
        std::slice::from_ref(&file)
    );
    let flag = std::sync::atomic::AtomicBool::new(false);
    assert!(
        QueueValidation::validate(
            &root.display().to_string(),
            vec![root.parent().unwrap().to_owned()],
            &flag
        )
        .is_err()
    );
    flag.store(true, std::sync::atomic::Ordering::Release);
    assert!(
        QueueValidation::validate(&root.display().to_string(), vec![file.clone()], &flag).is_err()
    );
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir(root.join("folder")).unwrap();
    std::fs::remove_dir(root).unwrap();
}

fn capture_return_scan(
    active: &mut bool,
    continuation: Option<ScanContinuation>,
    paths: &mut Option<Vec<PathBuf>>,
    items: &[MediaItem],
) -> bool {
    if !*active {
        return false;
    }
    *active = false;
    *paths =
        (continuation == Some(ScanContinuation::ReviewReturns)).then(|| source_return_paths(items));
    true
}

fn take_scan_continuation(
    continuation: &mut Option<ScanContinuation>,
    busy: bool,
    closing: bool,
    error: bool,
    has_snapshot: bool,
    return_scanned: bool,
) -> Option<ScanContinuation> {
    if busy {
        return None;
    }
    let requested = continuation.take()?;
    let complete = match requested {
        ScanContinuation::StartProcessing => has_snapshot,
        ScanContinuation::ReviewReturns => return_scanned,
    };
    if closing || error || !complete {
        None
    } else {
        Some(requested)
    }
}

#[derive(Default)]
struct RunTimer {
    started: Option<std::time::Instant>,
    finished: Option<std::time::Instant>,
    carried: Duration,
}

impl RunTimer {
    fn start(&mut self, now: std::time::Instant) {
        self.started = Some(now);
        self.finished = None;
        self.carried = Duration::ZERO;
    }
    fn continue_saved(&mut self, now: std::time::Instant, elapsed: Duration) {
        self.start(now);
        self.carried = elapsed;
    }
    fn finish(&mut self, now: std::time::Instant) {
        if self.started.is_some() && self.finished.is_none() {
            self.finished = Some(now);
        }
    }
    fn elapsed(&self, now: std::time::Instant) -> Option<Duration> {
        self.started.map(|started| {
            self.carried.saturating_add(
                self.finished
                    .unwrap_or(now)
                    .saturating_duration_since(started),
            )
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FailedVideo {
    source: Option<String>,
    reason: Option<String>,
}

fn has_saved_failure_review(
    batch: &crate::batch_resume::SavedBatch,
    failures: &[FailedVideo],
    pending_returns: &[PathBuf],
    expected: Option<usize>,
) -> bool {
    let held = saved_failure_keys(batch);
    batch.pending()
        && (!failures.is_empty() || !pending_returns.is_empty())
        && expected.is_none_or(|count| held.len() >= count)
        && failures.iter().all(|row| {
            row.source
                .as_deref()
                .is_some_and(|path| held.contains(&crate::queue_selection::key(Path::new(path))))
        })
        && pending_returns
            .iter()
            .all(|path| held.contains(&crate::queue_selection::key(path)))
}

struct SavedBatchReview {
    id: String,
    generation: u64,
    failures: Vec<FailedVideo>,
    pending_returns: Vec<PathBuf>,
}

impl SavedBatchReview {
    fn new(batch: &crate::batch_resume::SavedBatch) -> Self {
        let results = backend::saved_result_index(&batch.results);
        let failures: Vec<_> = batch
            .items
            .iter()
            .filter_map(|item| {
                let row = results.get(&crate::queue_selection::key(&item.path))?;
                if row["Status"] != "Failed" {
                    return None;
                }
                let reason = row["Reason"]
                    .as_str()
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty())
                    .map(str::to_owned);
                Some(FailedVideo {
                    source: Some(item.path.display().to_string()),
                    reason,
                })
            })
            .collect();
        let pending_returns = deferred_return_sources(std::iter::empty(), &failures);
        Self {
            id: batch.id.clone(),
            generation: batch.generation,
            failures,
            pending_returns,
        }
    }

    fn repair_paths(&self) -> Vec<PathBuf> {
        let pending: std::collections::BTreeSet<_> = self
            .pending_returns
            .iter()
            .map(|path| crate::queue_selection::key(path))
            .collect();
        self.failures
            .iter()
            .filter_map(|row| row.source.as_deref().map(PathBuf::from))
            .filter(|path| !pending.contains(&crate::queue_selection::key(path)))
            .collect()
    }
}

fn deferred_return_sources<'a>(
    typed: impl Iterator<Item = &'a Path>,
    failures: &[FailedVideo],
) -> Vec<PathBuf> {
    let legacy = failures
        .iter()
        .filter(|row| {
            row.reason
                .as_deref()
                .is_some_and(|reason| reason.to_ascii_lowercase().contains("return pending"))
        })
        .filter_map(|row| row.source.as_deref().map(Path::new));
    let mut seen = std::collections::BTreeSet::new();
    typed
        .map(Path::to_owned)
        .chain(legacy.map(Path::to_owned))
        .filter(|path| !path.as_os_str().is_empty())
        .filter(|path| seen.insert(crate::queue_selection::key(path)))
        .collect()
}

fn reconcile_resolved_returns(
    review: &backend::move_recovery::Review,
    deferred: &mut Vec<PathBuf>,
    failures: &mut Vec<FailedVideo>,
    recorded_count: &mut Option<usize>,
    error: &mut Option<String>,
    file_review_only: bool,
) {
    use crate::queue_selection::key;
    use backend::move_recovery::Status;
    use std::collections::BTreeSet;
    if !review.retried || error.is_none() {
        return;
    }
    let current = deferred_return_sources(deferred.iter().map(PathBuf::as_path), failures);
    let pending: BTreeSet<_> = current.iter().map(|path| key(path)).collect();
    // Multiple job IDs can share one original. Keep the banner for that path
    // until all its reviewed and unselected returns are resolved.
    let (resolved, still_pending): (Vec<_>, Vec<_>) = review
        .rows
        .iter()
        .partition(|row| matches!(row.status, Status::Returned | Status::NoLongerPending));
    let mut resolved: BTreeSet<_> = resolved
        .into_iter()
        .map(|row| key(&row.source))
        .filter(|source| pending.contains(source))
        .collect();
    for row in still_pending {
        resolved.remove(&key(&row.source));
    }
    if resolved.is_empty() {
        return;
    }
    *deferred = current
        .into_iter()
        .filter(|source| !resolved.contains(&key(source)))
        .collect();
    let mut independent = BTreeSet::new();
    failures.retain(|row| {
        let Some(source) = row.source.as_deref().map(Path::new).map(key) else {
            return true;
        };
        if !resolved.contains(&source) {
            return true;
        }
        if row.reason.as_deref().is_none_or(|reason| {
            reason.trim().is_empty() || reason.to_ascii_lowercase().contains("return pending")
        }) {
            return false;
        }
        independent.insert(source);
        true
    });
    if let Some(count) = recorded_count {
        *count = count.saturating_sub(resolved.len() - independent.len());
    }
    if !file_review_only {
        return;
    }
    let remaining = recorded_count
        .unwrap_or(0)
        .max(failures.len())
        .max(deferred.len());
    *error = if remaining == 0 {
        None
    } else if deferred.is_empty() {
        Some(format!(
            "Original returns resolved. {remaining} video(s) still need review."
        ))
    } else {
        Some(format!(
            "{remaining} video(s) need review, including {} pending original return(s).",
            deferred.len()
        ))
    };
}

// Keep the latest terminal result for each video. In particular, a late error
// event cannot turn an already verified completion back into a failure.
fn record_failed_video(failures: &mut Vec<FailedVideo>, result: &Value, already_complete: bool) {
    let Some(status) = result["Status"].as_str() else {
        return;
    };
    let source = result["SourcePath"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);
    let key = source
        .as_deref()
        .map(|path| crate::queue_selection::key(Path::new(path)));
    if status == "Failed" {
        if already_complete {
            return;
        }
        let reason = result["Reason"]
            .as_str()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned);
        let video = FailedVideo { source, reason };
        if let Some(index) = failures
            .iter()
            .position(|entry| match (&entry.source, &key) {
                (Some(path), Some(key)) => crate::queue_selection::key(Path::new(path)) == *key,
                (None, None) => entry.reason == video.reason,
                _ => false,
            })
        {
            failures[index] = video;
        } else {
            failures.push(video);
        }
    } else if matches!(status, "Kept" | "Replaced" | "Skipped")
        && result["QueueComplete"] == true
        && let Some(key) = key
    {
        failures.retain(|entry| {
            entry
                .source
                .as_deref()
                .is_none_or(|path| crate::queue_selection::key(Path::new(path)) != key)
        });
    }
}

#[derive(Default)]
struct BatchVerificationDisplay {
    checked: usize,
    total: usize,
    verified_bytes: Option<u64>,
    total_bytes: Option<u64>,
    media_percent: Option<f32>,
}

impl BatchVerificationDisplay {
    fn status(&self) -> String {
        format!(
            "Checking saved results · {} of {} videos checked",
            self.checked, self.total
        )
    }
    fn read_label(&self) -> Option<String> {
        self.verified_bytes
            .zip(self.total_bytes)
            .map(|(done, total)| format!("{} / {} read", format_bytes(done), format_bytes(total)))
    }
}

fn batch_verification_fixture(value: &Value) -> Option<BatchVerificationProgress> {
    let phase = match value["phase"].as_str()? {
        "started" => BatchVerificationPhase::Started,
        "item-started" => BatchVerificationPhase::ItemStarted,
        "item-checked" => BatchVerificationPhase::ItemChecked,
        "finished" => BatchVerificationPhase::Finished,
        _ => return None,
    };
    let checked = usize::try_from(value["checked"].as_u64()?).ok()?;
    let total = usize::try_from(value["total"].as_u64()?).ok()?;
    (checked <= total && total <= 20_000).then_some(BatchVerificationProgress {
        phase,
        checked,
        total,
    })
}

fn batch_verification_progress(
    ui: &mut egui::Ui,
    checking: &BatchVerificationDisplay,
    width: f32,
    height: f32,
) {
    if let Some(percent) = checking.media_percent {
        ui.label("Verifying file contents").on_hover_text(
            "The bar shows how much of the current file has been read for its content hash.",
        );
        crate::progress_ui::show(ui, percent / 100.0, width, height);
        if let Some(bytes) = checking.read_label() {
            ui.label(RichText::new(bytes).monospace());
        }
    } else {
        crate::pixel_activity::show(ui);
    }
}

#[cfg(test)]
mod batch_verification_display_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resumed_counter_lifecycle_restores_history_and_hides_partial_replay_counts() {
        let items: Vec<_> = (0..1625)
            .map(|index| MediaItem {
                path: PathBuf::from(format!(r"C:\generated\nested\{index}.mkv")),
                ..Default::default()
            })
            .collect();
        let history: Vec<_> = (0..1021)
            .map(|index| {
                json!({"SourcePath":items[index].path,
            "Status":if index<743{"Skipped"}else{"Kept"},"QueueComplete":true})
            })
            .collect();
        let mut progress = ProgressDisplay {
            run_results: Some(restored_run_progress(
                &items,
                &Settings::default(),
                &history,
            )),
            ..Default::default()
        };
        let counts = |progress: &ProgressDisplay| {
            displayed_batch_counts(progress, Some(RunKind::Library), || (604, 1625))
        };
        assert_eq!(counts(&progress), (604, 1625));
        progress.observe_verification(&event(BatchVerificationPhase::Started, 0, 1625));
        for (index, item) in items.iter().take(1346).enumerate() {
            progress.observe_verification(&event(BatchVerificationPhase::ItemStarted, index, 1625));
            progress.observe_verification_path(&item.path);
            assert_eq!(progress.file, item.path.to_string_lossy());
            if let Some(row) = history.get(index) {
                progress
                    .run_results
                    .as_mut()
                    .unwrap()
                    .result(row, crate::cpu_budget::revision());
            }
            progress.observe_verification(&event(
                BatchVerificationPhase::ItemChecked,
                index + 1,
                1625,
            ));
            assert_eq!(
                counts(&progress),
                (604, 1625),
                "Replay changed the restored count at item {index}"
            );
            assert_eq!(
                queue_counter_caption(progress.verification.is_some(), counts(&progress).0),
                "Queue"
            );
        }
        assert_eq!(
            progress.verification.as_ref().unwrap().status(),
            "Checking saved results · 1346 of 1625 videos checked"
        );
        progress.observe_verification(&event(BatchVerificationPhase::Finished, 1625, 1625));
        assert!(progress.file.is_empty());
        assert_eq!(
            queue_counter_caption(progress.verification.is_some(), counts(&progress).0),
            "Queue (604)"
        );
        let result = json!({"SourcePath":items[1021].path,"Status":"Failed","QueueComplete":false});
        progress
            .run_results
            .as_mut()
            .unwrap()
            .result(&result, crate::cpu_budget::revision());
        assert_eq!(counts(&progress), (603, 1625));
        assert_eq!(
            queue_counter_caption(false, counts(&progress).0),
            "Queue (603)"
        );
        assert_eq!(
            displayed_batch_counts(&progress, None, || panic!(
                "active run must not rebuild the fallback"
            )),
            (603, 1625)
        );
        assert_eq!(
            displayed_batch_counts(&progress, Some(RunKind::Sample), || (604, 1625)),
            (604, 1625)
        );
    }
    #[test]
    fn verification_path_is_full_and_cannot_leak_into_later_processing() {
        let path = PathBuf::from(r"C:\generated\a long folder name\another folder\video.mkv");
        let mut progress = ProgressDisplay::default();
        progress.observe_verification_path(&path);
        assert!(progress.file.is_empty());
        progress.observe_verification(&event(BatchVerificationPhase::Started, 0, 1));
        progress.observe_verification(&event(BatchVerificationPhase::ItemStarted, 0, 1));
        progress.observe_verification_path(&path);
        assert_eq!(progress.file, path.to_string_lossy());
        progress.observe_verification(&event(BatchVerificationPhase::Finished, 1, 1));
        progress.observe_verification_path(&path);
        assert!(progress.file.is_empty());
    }
    fn event(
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
    fn media(file: &str, done: u64, total: u64) -> Value {
        json!({"Event":"ResumeVerification","ProgressVersion":2,"Phase":"Verify","File":file,
            "VerifiedBytes":done,"TotalBytes":total,"PhasePercent":100.0*done as f64/total as f64,
            "BatchPercent":null,"FilePercent":null,"CpuBudgetRevision":0})
    }

    #[test]
    fn the_last_check_counts_finished_videos_and_each_media_read_separately() {
        let mut progress = ProgressDisplay::default();
        progress.observe_verification(&event(BatchVerificationPhase::Started, 0, 337));
        progress.observe_verification(&event(BatchVerificationPhase::ItemStarted, 336, 337));
        assert!(progress.accept_verification_media(&media("generated-source", 99, 100), 0));
        let checking = progress.verification.as_ref().unwrap();
        assert_eq!(
            checking.status(),
            "Checking saved results · 336 of 337 videos checked"
        );
        assert_eq!(checking.media_percent, Some(99.0));
        assert!(
            checking
                .read_label()
                .unwrap()
                .contains("99.00 B / 100.00 B")
        );
        assert!(progress.work_snapshot.is_none());
        assert!(
            progress
                .overall_finish_eta(None, false, false, true, std::time::Instant::now())
                .is_none()
        );
        // Keep-mode validation can read the original and then its output.
        progress.accept_verification_media(&media("generated-output", 43, 100), 0);
        let checking = progress.verification.as_ref().unwrap();
        assert_eq!(checking.checked, 336);
        assert_eq!(checking.media_percent, Some(43.0));
        progress.observe_verification(&event(BatchVerificationPhase::ItemChecked, 337, 337));
        let checking = progress.verification.as_ref().unwrap();
        assert_eq!(checking.checked, 337);
        assert!(checking.media_percent.is_none());
        progress.observe_verification(&event(BatchVerificationPhase::Finished, 337, 337));
        assert!(progress.verification.is_none());
        assert!(progress.work_snapshot.is_none());
    }

    #[test]
    fn verification_summary_survives_worker_handoff_and_clears_on_next_check() {
        let mut progress = ProgressDisplay {
            verification_summary: Some("2 held for review".into()),
            ..Default::default()
        };
        progress.begin_batch(4);
        assert_eq!(
            progress.verification_summary.as_deref(),
            Some("2 held for review")
        );
        progress.observe_verification(&event(BatchVerificationPhase::Started, 0, 3));
        assert!(progress.verification_summary.is_none());
    }

    #[test]
    fn verification_handoff_resets_progress_producers_and_floors_but_retains_run_history() {
        let now = std::time::Instant::now();
        let item = MediaItem {
            path: r"F:\generated\completed.mkv".into(),
            duration_seconds: 10.0,
            width: 320,
            height: 180,
            fps: 25.0,
            ..Default::default()
        };
        let mut progress = ProgressDisplay::default();
        progress.run_timer.start(now);
        progress.run_timer.carried = Duration::from_secs(90);
        progress.run_results = Some(crate::run_progress::RunProgress::new(
            std::slice::from_ref(&item),
            &Settings::default(),
        ));
        progress.run_results.as_mut().unwrap().result(
            &json!({"SourcePath":item.path,"Status":"Kept","QueueComplete":true}),
            0,
        );
        progress.failed_videos.push(FailedVideo {
            source: Some("generated-review".into()),
            reason: Some("Retain review details".into()),
        });
        progress.work_snapshot=Some(progress.work_tracker.update(&json!({"Event":"Progress","ProgressVersion":2,
            "File":"generated-old-read","ProgressStep":"old-read","Phase":"Verify","BatchPercent":99.9,
            "FilePercent":99.9,"PhasePercent":99.9}),0,10.0));
        progress.producer_sequence = Some(99);
        progress.batch_eta = Some(900);
        progress.file_eta = Some(90);
        progress.observe_verification(&event(BatchVerificationPhase::Started, 0, 1));
        assert!(progress.producer_sequence.is_none());
        assert!(progress.work_snapshot.is_none());
        assert!(progress.file_eta.is_none() && progress.batch_eta.is_none());
        progress.observe_verification(&event(BatchVerificationPhase::ItemStarted, 0, 1));
        progress.accept_verification_media(&media("generated-final-check", 99, 100), 0);
        progress.observe_verification(&event(BatchVerificationPhase::ItemChecked, 1, 1));
        progress.observe_verification(&event(BatchVerificationPhase::Finished, 1, 1));
        assert!(
            progress.accepts_versioned(&json!({"ProgressSequence":1,"CpuBudgetRevision":0}), 0)
        );
        let fresh=progress.work_tracker.update(&json!({"Event":"Progress","ProgressVersion":2,"ProgressSequence":1,
            "File":"generated-pending-video","ProgressStep":"encode","Phase":"Encode","PhasePercent":12.0,
            "FilePercent":15.0,"BatchPercent":17.0}),0,1.0);
        assert_eq!(fresh.stage_percent, Some(12.0));
        assert_eq!(fresh.batch_percent, Some(17.0));
        assert_eq!(
            progress.run_timer.elapsed(now + Duration::from_secs(5)),
            Some(Duration::from_secs(95))
        );
        assert_eq!(
            progress.run_results.as_ref().unwrap().counts(0).completed,
            1
        );
        assert_eq!(progress.failed_videos.len(), 1);
        assert_eq!(
            progress.failed_videos[0].reason.as_deref(),
            Some("Retain review details")
        );
    }

    #[test]
    fn cancelled_and_no_work_verification_finish_clear_hash_labels_and_reject_late_updates() {
        for complete in [false, true] {
            let mut progress = ProgressDisplay::default();
            progress.observe_verification(&event(BatchVerificationPhase::Started, 0, 1));
            progress.accept_verification_media(&media("generated-last-read", 99, 100), 0);
            if complete {
                progress.observe_verification(&event(BatchVerificationPhase::ItemChecked, 1, 1));
                progress.observe_verification(&event(BatchVerificationPhase::Finished, 1, 1));
            }
            progress.finish(complete);
            assert!(progress.verification.is_none());
            assert!(progress.work_snapshot.is_none());
            assert!(progress.file.is_empty());
            assert!(progress.terminal);
            assert!(progress.file_eta.is_none() && progress.batch_eta.is_none());
            assert!(progress.accept_verification_media(&media("generated-late-read", 100, 100), 0));
            assert!(progress.verification.is_none());
            assert!(progress.file.is_empty());
            assert!(progress.last_update.is_none());
        }
    }

    #[test]
    fn a_queued_hash_from_an_old_cpu_epoch_cannot_replace_the_current_check() {
        let mut progress = ProgressDisplay::default();
        progress.observe_verification(&event(BatchVerificationPhase::Started, 0, 2));
        progress.observe_verification(&event(BatchVerificationPhase::ItemStarted, 1, 2));
        assert!(progress.accept_verification_media(&media("generated-old-epoch", 99, 100), 1));
        let checking = progress.verification.as_ref().unwrap();
        assert_eq!(checking.checked, 1);
        assert!(checking.media_percent.is_none());
        assert!(progress.file.is_empty());
    }
}

#[derive(Default)]
struct ProgressDisplay {
    verification: Option<BatchVerificationDisplay>,
    verification_summary: Option<String>,
    run_timer: RunTimer,
    run_results: Option<crate::run_progress::RunProgress>,
    failed_videos: Vec<FailedVideo>,
    work_tracker: crate::work_progress::Tracker,
    work_snapshot: Option<crate::work_progress::Snapshot>,
    producer_sequence: Option<u64>,
    terminal: bool,
    file: String,
    directory: String,
    operation: String,
    phase: String,
    file_percent: f32,
    batch_percent: f32,
    file_eta: Option<i64>,
    file_eta_range: Option<(i64, i64)>,
    batch_eta_range: Option<(i64, i64)>,
    last_update: Option<std::time::Instant>,
    batch_eta: Option<i64>,
    batch_files: usize,
    phase_done: usize,
    active_files: usize,
    completed_files: usize,
    total_files: usize,
}

impl ProgressDisplay {
    fn reset_operation_progress(&mut self) {
        // Verification and encoding have unrelated counters and producers.
        // Preserve the durable run summary and timer across this boundary.
        *self = Self {
            run_timer: std::mem::take(&mut self.run_timer),
            run_results: self.run_results.take(),
            failed_videos: std::mem::take(&mut self.failed_videos),
            ..Default::default()
        };
    }
    fn end_verification(&mut self) {
        if self.verification.is_some() {
            self.reset_operation_progress();
        }
    }
    fn observe_verification(&mut self, progress: &BatchVerificationProgress) -> Option<String> {
        use BatchVerificationPhase::*;
        match progress.phase {
            Started => {
                self.reset_operation_progress();
                self.verification = Some(BatchVerificationDisplay {
                    checked: progress.checked.min(progress.total),
                    total: progress.total,
                    ..Default::default()
                });
            }
            ItemStarted => {
                if self.verification.is_none() {
                    self.reset_operation_progress();
                    self.verification = Some(BatchVerificationDisplay::default());
                }
                let checking = self.verification.as_mut().unwrap();
                checking.checked = progress.checked.min(progress.total);
                checking.total = progress.total;
                checking.verified_bytes = None;
                checking.total_bytes = None;
                checking.media_percent = None;
                self.file.clear();
                self.directory.clear();
            }
            ItemChecked => {
                let checking = self.verification.as_mut()?;
                checking.checked = progress.checked.min(progress.total);
                checking.total = progress.total;
                checking.verified_bytes = None;
                checking.total_bytes = None;
                checking.media_percent = None;
                self.file.clear();
                self.directory.clear();
            }
            Finished => {
                self.end_verification();
                return Some("Saved batch check complete".into());
            }
        }
        self.last_update = Some(std::time::Instant::now());
        self.verification
            .as_ref()
            .map(BatchVerificationDisplay::status)
    }
    fn observe_verification_path(&mut self, path: &Path) {
        if self.verification.is_some() {
            self.file = path.to_string_lossy().into_owned();
        }
    }
    fn accept_verification_media(&mut self, value: &Value, revision: u64) -> bool {
        if value["Event"] != "ResumeVerification" {
            return false;
        }
        if value["CpuBudgetRevision"]
            .as_u64()
            .is_some_and(|producer| producer != revision)
        {
            return true;
        }
        if let Some(checking) = &mut self.verification {
            checking.verified_bytes = value["VerifiedBytes"].as_u64();
            checking.total_bytes = value["TotalBytes"].as_u64();
            if let Some((done, total)) = checking.verified_bytes.zip(checking.total_bytes) {
                checking.verified_bytes = Some(done.min(total));
                checking.media_percent =
                    (total > 0).then(|| (100.0 * done.min(total) as f64 / total as f64) as f32);
            } else {
                checking.media_percent = value["PhasePercent"]
                    .as_f64()
                    .filter(|percent| percent.is_finite())
                    .map(|percent| percent.clamp(0.0, 100.0) as f32);
            }
            if let Some(file) = value["File"].as_str() {
                self.file = file.into();
            }
            self.last_update = Some(std::time::Instant::now());
        }
        // A late hash update must never seed compression's progress floors.
        true
    }
    fn begin_batch(&mut self, count: usize) {
        // A run can contain several transfer/encoding batches. Its timer spans all of them.
        *self = Self {
            run_timer: std::mem::take(&mut self.run_timer),
            run_results: self.run_results.take(),
            failed_videos: std::mem::take(&mut self.failed_videos),
            verification_summary: self.verification_summary.take(),
            batch_files: count,
            ..Default::default()
        };
    }
    fn active_batch_counts(&self, kind: Option<RunKind>) -> Option<(usize, usize)> {
        if kind != Some(RunKind::Library) {
            return None;
        }
        self.run_results
            .as_ref()
            .map(crate::run_progress::RunProgress::remaining_and_total)
    }
    fn queue_count_based(&self) -> bool {
        self.run_results
            .as_ref()
            .is_some_and(|run| run.remaining_and_total().1 != 1)
    }
    fn queue_percent(&self) -> Option<f64> {
        let run = self.run_results.as_ref()?;
        if run.remaining_and_total().1 == 1 {
            self.work_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.batch_percent)
                .and_then(|percent| display_overall_percent(percent, self.terminal))
                .or_else(|| self.terminal.then(|| run.processed_percent(true)).flatten())
        } else {
            run.processed_percent(self.terminal)
        }
    }
    fn elapsed_text(&self) -> Option<String> {
        self.run_timer
            .elapsed(std::time::Instant::now())
            .map(format_run_elapsed)
    }
    /// Only an overall estimate can predict a batch finish. A current-stage
    /// estimate is useful in the header, but is not a whole-run finish time.
    fn overall_finish_eta(
        &self,
        analysis: Option<&Value>,
        paused: bool,
        stopping: bool,
        busy: bool,
        now: std::time::Instant,
    ) -> Option<crate::work_progress::Eta> {
        use crate::work_progress::Eta;
        if self.verification.is_some() || self.terminal || paused || stopping {
            return None;
        }
        if (busy || analysis.is_some()) && !estimate_is_fresh(self.last_update, now) {
            return None;
        }
        if let Some(progress) = analysis {
            return progress["EtaSeconds"]
                .as_i64()
                .filter(|seconds| *seconds >= 0)
                .map(|seconds| Eta {
                    seconds,
                    range: None,
                });
        }
        if let Some(snapshot) = &self.work_snapshot {
            if snapshot.relearning_eta {
                return None;
            }
            return if let Some(run) = &self.run_results {
                run.overall_eta()
            } else {
                snapshot.batch_eta
            };
        }
        if let Some(run) = &self.run_results {
            return run.overall_eta();
        }
        if let Some((low, high)) = self.batch_eta_range.filter(|(low, high)| {
            *low >= 0
                && high >= low
                && self
                    .batch_eta
                    .is_none_or(|seconds| seconds >= *low && seconds <= *high)
        }) {
            return Some(Eta {
                seconds: self
                    .batch_eta
                    .filter(|seconds| *seconds >= 0)
                    .unwrap_or(low + (high - low) / 2),
                range: Some((low, high)),
            });
        }
        self.batch_eta
            .filter(|seconds| *seconds >= 0)
            .map(|seconds| Eta {
                seconds,
                range: None,
            })
    }
    fn accepts_versioned(&mut self, value: &Value, revision: u64) -> bool {
        if value["CpuBudgetRevision"]
            .as_u64()
            .is_some_and(|producer| producer != revision)
        {
            return false;
        }
        if let Some(sequence) = value["ProgressSequence"].as_u64() {
            if self
                .producer_sequence
                .is_some_and(|previous| sequence <= previous)
            {
                return false;
            }
            self.producer_sequence = Some(sequence);
        }
        true
    }
    fn clear_estimates(&mut self, relearning: bool) {
        self.file_eta = None;
        self.batch_eta = None;
        self.file_eta_range = None;
        self.batch_eta_range = None;
        if let Some(snapshot) = &mut self.work_snapshot {
            snapshot.stage_eta = None;
            snapshot.file_eta = None;
            snapshot.batch_eta = None;
            snapshot.known_remaining_seconds = None;
            snapshot.relearning_eta = relearning && !self.terminal;
        }
    }
    fn finish(&mut self, complete: bool) {
        self.end_verification();
        self.run_timer.finish(std::time::Instant::now());
        self.clear_estimates(false);
        self.terminal = true;
        self.active_files = 0;
        if complete {
            self.file_percent = 100.0;
            self.batch_percent = 100.0;
        }
        if let Some(snapshot) = &mut self.work_snapshot {
            snapshot.active_files = Some(0);
            snapshot.remaining_stages_estimating = false;
            snapshot.unknown_remaining_phases.clear();
            if complete {
                snapshot.stage_percent = Some(100.0);
                snapshot.file_percent = Some(100.0);
                snapshot.batch_percent = Some(100.0);
            }
        }
    }
}

struct GuiSampleTest {
    root: PathBuf,
    started: std::time::Instant,
    launched: bool,
    progress_seen: bool,
    frames_started: bool,
    analysis_started: bool,
    timed_out: bool,
    finished: bool,
    restore_started: bool,
    restored_without_processing: bool,
    measurement_rendered: bool,
}
struct GuiPreferencesTest {
    root: PathBuf,
    mode: String,
    started: std::time::Instant,
    applied: bool,
    frames: u8,
    finished: bool,
}
struct GuiComparisonTest {
    root: PathBuf,
    started: std::time::Instant,
    phase: u8,
    advanced: bool,
    seeked: bool,
    fullscreen: bool,
    navigation_paused: bool,
    no_automatic_batch: bool,
    finished: bool,
}
struct GuiTrayTest {
    hidden_while_busy: bool,
    root: PathBuf,
    started: std::time::Instant,
    phase: u8,
    phase_at: std::time::Instant,
    hides: u8,
    hidden_frames: u8,
    settings_restored: bool,
    show_restored: bool,
    disabled: bool,
    finished: bool,
}
struct GuiBatchTest {
    root: PathBuf,
    started: std::time::Instant,
    launched: bool,
    started_without_sample: bool,
    completed: bool,
    finished: bool,
    save_close: bool,
    close_phase: u8,
}

// Populated layout checks run only from an explicit isolated smoke fixture.
#[derive(Default)]
struct SmokeDock {
    delayed_queue: Option<(u32, Vec<MediaItem>)>,
    toggle_frames: Vec<u32>,
    capture_frame: u32,
    toggles: usize,
    delayed_loaded: bool,
    context_menu: bool,
    context_target: Option<egui::Pos2>,
    context_input: u8,
    context_opened: bool,
    context_rect: Option<egui::Rect>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ComparisonPane {
    #[default]
    Original,
    Compressed,
}

impl ComparisonPane {
    fn texture_range(self) -> std::ops::Range<f32> {
        match self {
            Self::Original => 0.0..0.5,
            Self::Compressed => 0.5..1.0,
        }
    }
}

fn single_comparison_pane(available_width: f32) -> bool {
    available_width < 680.0
}

#[derive(Default)]
struct TrayRetry {
    failures: u8,
    next: Option<std::time::Instant>,
}

impl TrayRetry {
    fn failed(&mut self, now: std::time::Instant) {
        self.next = (self.failures < 5).then(|| now + Duration::from_secs(1 << self.failures));
        self.failures = self.failures.saturating_add(1);
    }
    fn ready(&self, now: std::time::Instant) -> bool {
        self.failures == 0 || self.next.is_some_and(|t| now >= t)
    }
}

#[test]
fn notification_retry_waits_then_stops_until_reset() {
    let mut retry = TrayRetry::default();
    let mut now = std::time::Instant::now();
    for delay in [1, 2, 4, 8, 16] {
        assert!(retry.ready(now));
        retry.failed(now);
        assert!(!retry.ready(now));
        now += Duration::from_secs(delay);
    }
    assert!(retry.ready(now));
    retry.failed(now);
    assert!(!retry.ready(now + Duration::from_secs(600)));
    retry = TrayRetry::default();
    assert!(retry.ready(now));
}

pub struct CompressionApp {
    settings: Settings,
    preferences: PreferenceState,
    app_preferences: crate::preferences::AppPreferences,
    encoding_profile_selected: String,
    encoding_profile_name: String,
    encoding_profile_message: Option<String>,
    startup: Option<crate::startup::Startup>,
    settings_jump: Option<crate::settings_guide::Destination>,
    settings_browser: SettingsBrowser,
    media_tools: crate::media_tools_ui::MediaToolsUi,
    accessibility: crate::accessibility::Runtime,
    watched_folders: crate::watch_folders_ui::WatchFoldersUi,
    subtitle_providers: crate::subtitle_providers_ui::ProviderSettingsUi,
    media_close_dialog: bool,
    media_close_when_stopped: bool,
    media_save_error: Option<String>,
    media_discard_on_close: bool,
    tray: Option<crate::tray::Tray>,
    tray_allowed: bool,
    tray_retry: TrayRetry,
    tray_error: Option<String>,
    hidden_to_tray: bool,
    primary_instance: Option<crate::instance::Primary>,
    force_exit: bool,
    tray_restore_until: Option<std::time::Instant>,
    controller: Controller,
    welcome: Option<crate::onboarding::Wizard>,
    updates: crate::updates::Checker,
    setup: crate::setup_ui::SetupUi,
    setup_close_dialog: bool,
    health: crate::health_ui::HealthUi,
    queue: Vec<MediaItem>,
    queue_selection: crate::queue_selection::Selection,
    queue_has_snapshot: bool,
    queue_revision: u64,
    queue_details_open: bool,
    file_review: analysis_workspace::AnalysisWorkspace,
    queue_column_reset: DeferredQueueColumnReset,
    effective_right_dock: bool,
    queue_cache: std::cell::RefCell<crate::queue_presentation::Cache>,
    queue_undo: Option<crate::queue_presentation::UndoRemoval>,
    open_task: crate::open_actions::OpenTask,
    explicit_sources: Option<SelectedSources>,
    explicit_source_root: Option<String>,
    source_requires_choice: bool,
    selection_persistence_warning: Option<String>,
    restored_source_queue: bool,
    review_defaults: Option<(Settings, Settings)>,
    scan_selected_pending: bool,
    saved_batches: Vec<crate::batch_resume::SavedBatch>,
    saved_batch_notices: SavedBatchNotices,
    saved_batch_selected: usize,
    saved_batch_review: Option<SavedBatchReview>,
    pending_batch_clear: Option<(String, u64)>,
    completed_index: std::cell::RefCell<Option<crate::queue_presentation::CompletedIndex>>,
    scan_continuation: Option<ScanContinuation>,
    return_scan_active: bool,
    return_scan_paths: Option<Vec<PathBuf>>,
    queue_validation: Option<QueueValidation>,
    queue_add_pending: VecDeque<PathBuf>,
    queue_append_scan: bool,
    queue_outputs: std::collections::BTreeMap<String, PathBuf>,
    queue_result_status: std::collections::BTreeMap<String, String>,
    return_ui: crate::return_outputs_ui::ReturnOutputsUi,
    return_discovery: Option<crate::return_dispatch::Discovery>,
    return_from_media_tools: bool,
    return_indices: Vec<usize>,
    return_stage_started: Option<(
        usize,
        crate::return_outputs::ReturnPhase,
        std::time::Instant,
    )>,
    inventory: Value,
    selected_item: Option<usize>,
    logs: VecDeque<String>,
    sample: Option<SampleReview>,
    sample_started_signature: Option<String>,
    last_settings_signature: String,
    reviewed: bool,
    comparison_invalidated: bool,
    comparison_player: ComparisonPlayer,
    comparison_preview: Option<ComparisonPreview>,
    previous_excerpt: Option<ComparisonPreview>,
    scroll_to_file_preview: bool,
    comparison_texture: Option<TextureHandle>,
    comparison_pane: ComparisonPane,
    comparison_generation: u64,
    comparison_playing: bool,
    comparison_is_estimate: bool,
    comparison_fullscreen: bool,
    comparison_pending: bool,
    comparison_error: Option<String>,
    comparison_options: PreviewOptions,
    comparison_seek_dragging: bool,
    comparison_after_stop: Option<Action>,
    close_after_comparison: bool,
    close_after_watch_save: bool,
    theme_editor: crate::themes::EditorState,
    theme_close_prompt: bool,
    discard_theme_on_close: Option<crate::themes::CustomTheme>,
    watch_close_prompt: bool,
    discard_watch_on_close: bool,
    active_kind: Option<RunKind>,
    state: String,
    error: Option<String>,
    error_failed_videos: Vec<FailedVideo>,
    error_deferred_returns: Vec<PathBuf>,
    error_deferred_work: PathBuf,
    error_file_review_only: bool,
    move_return_view: move_recovery_ui::MoveReturnView,
    error_failed_count: Option<usize>,
    error_saved_batch: Option<String>,
    error_review_open: bool,
    progress: ProgressDisplay,
    source_folder_picker: Option<std::sync::mpsc::Receiver<Result<Option<Vec<PathBuf>>, String>>>,
    skipped_videos: std::collections::BTreeMap<String, SkippedVideo>,
    skipped_search: String,
    skipped_selected: Option<String>,
    skipped_table: crate::ui_table::TableState,
    skip_view: Option<SkipView>,
    paused: bool,
    pause_requested: bool,
    stop_requested: bool,
    work_stop_owner: Option<WorkOwner>,
    controller_work_page: Page,
    tab: DetailTab,
    dock_scope: DockScope,
    dock_visibility: crate::dock_layout::Visibility,
    last_dock_page: Page,
    health_work_roots: std::collections::BTreeSet<PathBuf>,
    dock_table: crate::ui_table::TableState,
    dock_layout: crate::dock_layout::Runtime,
    smoke_dock: Option<SmokeDock>,
    smoke_settings_locked: bool,
    page: Page,
    guide: crate::settings_guide::Guide,
    manual_batch_gib: f64,
    seek_seconds: f64,
    frame_seconds: Option<f64>,
    analysis: Option<Value>,
    analysis_progress: Option<Value>,
    scroll_to_progress: bool,
    scroll_to_analysis: bool,
    close_dialog: bool,
    close_after_stop: bool,
    close_after_pause: bool,
    close_completion_seen: bool,
    rendered_frames: u32,
    screenshot_requested: bool,
    screenshot_saved: bool,
    gui_sample_test: Option<GuiSampleTest>,
    gui_preferences_test: Option<GuiPreferencesTest>,
    gui_comparison_test: Option<GuiComparisonTest>,
    gui_tray_test: Option<GuiTrayTest>,
    gui_batch_test: Option<GuiBatchTest>,
    power_guard: crate::power::PowerGuard,
    power_error: Option<String>,
    display_off: crate::power::DisplayOffRequest,
    display_off_error: Option<String>,
    completion_sound: crate::completion_sound::SoundUi,
    cpu_budget_error: Option<String>,
    cpu_retry_choice: Option<crate::preferences::AppPreferences>,
    shutdown_after_completion: bool,
    shutdown_countdown: crate::power::ShutdownCountdown,
    completion_shutdown: CompletionShutdownState,
    automation_enabled: bool,
}

impl CompressionApp {
    pub(crate) fn open_welcome(&mut self) {
        self.welcome = Some(Default::default());
    }
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut style = (*cc.egui_ctx.style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 8.0);
        style.spacing.interact_size.y = 32.0;
        style.spacing.button_padding = Vec2::new(10.0, 6.0);
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(23.0));
        cc.egui_ctx.set_style(style);
        // Test fixtures must never replace the user's real preferences.
        let preferences_enabled = std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_none()
            && !std::env::args().any(|argument| {
                argument == "--gui-sample-self-test"
                    || argument == "--comparison-gui-self-test"
                    || argument == "--tray-gui-self-test"
                    || argument == "--batch-gui-self-test"
            });
        let loaded = if preferences_enabled {
            crate::preferences::load()
        } else {
            crate::preferences::LoadedPreferences {
                preferences: crate::preferences::SavedPreferences::default(),
                warning: None,
                writable: false,
            }
        };
        let preferences_signature = serde_json::to_string(&loaded.preferences).unwrap_or_default();
        let setup = crate::setup_ui::SetupUi::new(&loaded.preferences.setup);
        let manual_batch_gib = loaded.preferences.manual_batch_gib;
        let mut app_preferences = loaded.preferences.application.clone();
        // Queue contents belong to the session. A saved expanded rectangle
        // must not occupy the workspace before any new items are available.
        app_preferences.queue_dock_collapsed = true;
        crate::ui_table::seed_saved_layouts(&cc.egui_ctx, &app_preferences.table_layouts);
        crate::themes::apply_saved(
            &cc.egui_ctx,
            &app_preferences.theme,
            &app_preferences.custom_themes,
        );
        let mut accessibility = crate::accessibility::Runtime::default();
        accessibility.bind_window(cc);
        accessibility.apply(&cc.egui_ctx, &app_preferences.accessibility);
        let tray_allowed = std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_none()
            && !std::env::args().any(|argument| {
                argument.contains("self-test")
                    && argument != "--tray-gui-self-test"
                    && argument != "--single-instance-gui-self-test"
            });
        let settings = loaded.preferences.settings;
        let health_work_roots = if preferences_enabled && !settings.work.trim().is_empty() {
            std::collections::BTreeSet::from([PathBuf::from(settings.work.trim())])
        } else {
            Default::default()
        };
        let signature = settings_signature(&settings);
        let mut app = Self {
            settings,
            preferences: PreferenceState {
                enabled: preferences_enabled,
                writable: loaded.writable,
                observed: preferences_signature.clone(),
                saved: preferences_signature,
                changed_at: None,
                attempted: None,
                warning: loaded.warning,
            },
            controller: Controller::new(),
            welcome: None,
            updates: Default::default(),
            setup,
            setup_close_dialog: false,
            health: crate::health_ui::HealthUi::new(),
            queue: Vec::new(),
            inventory: Value::Null,
            accessibility,
            watched_folders: crate::watch_folders_ui::WatchFoldersUi::new(preferences_enabled),
            app_preferences,
            encoding_profile_selected: String::new(),
            encoding_profile_name: String::new(),
            encoding_profile_message: None,
            startup: if preferences_enabled {
                Some(crate::startup::Startup::load())
            } else {
                None
            },
            settings_jump: None,
            settings_browser: SettingsBrowser::default(),
            media_tools: crate::media_tools_ui::MediaToolsUi::new(),
            subtitle_providers: crate::subtitle_providers_ui::ProviderSettingsUi::default(),
            media_close_dialog: false,
            media_close_when_stopped: false,
            media_save_error: None,
            media_discard_on_close: false,
            tray: None,
            tray_allowed,
            tray_retry: TrayRetry::default(),
            tray_error: None,
            hidden_to_tray: false,
            primary_instance: None,
            force_exit: false,
            tray_restore_until: None,
            queue_selection: Default::default(),
            queue_has_snapshot: false,
            queue_revision: 0,
            queue_details_open: false,
            queue_column_reset: Default::default(),
            effective_right_dock: false,
            queue_cache: Default::default(),
            queue_undo: None,
            open_task: Default::default(),
            explicit_sources: None,
            explicit_source_root: None,
            source_requires_choice: false,
            selection_persistence_warning: None,
            restored_source_queue: false,
            review_defaults: None,
            scan_selected_pending: false,
            queue_validation: None,
            queue_add_pending: VecDeque::new(),
            queue_append_scan: false,
            queue_outputs: Default::default(),
            queue_result_status: Default::default(),
            saved_batches: Vec::new(),
            saved_batch_notices: Default::default(),
            saved_batch_selected: 0,
            saved_batch_review: None,
            pending_batch_clear: None,
            completed_index: Default::default(),
            scan_continuation: None,
            return_scan_active: false,
            return_scan_paths: None,
            selected_item: None,
            logs: VecDeque::new(),
            sample: None,
            return_ui: Default::default(),
            return_discovery: None,
            return_from_media_tools: false,
            return_indices: Vec::new(),
            return_stage_started: None,
            file_review: Default::default(),
            sample_started_signature: None,
            last_settings_signature: signature,
            reviewed: false,
            comparison_invalidated: false,
            active_kind: None,
            state: "Ready".into(),
            error: None,
            error_failed_videos: Vec::new(),
            error_failed_count: None,
            error_saved_batch: None,
            error_review_open: false,
            error_deferred_returns: Vec::new(),
            error_deferred_work: Default::default(),
            error_file_review_only: false,
            move_return_view: Default::default(),
            comparison_player: ComparisonPlayer::new(),
            comparison_preview: None,
            previous_excerpt: None,
            scroll_to_file_preview: false,
            comparison_texture: None,
            comparison_pane: ComparisonPane::Original,
            comparison_generation: 0,
            comparison_playing: false,
            comparison_is_estimate: false,
            comparison_fullscreen: false,
            comparison_pending: false,
            comparison_error: None,
            comparison_options: PreviewOptions::default(),
            comparison_seek_dragging: false,
            comparison_after_stop: None,
            close_after_comparison: false,
            close_after_watch_save: false,
            theme_editor: Default::default(),
            theme_close_prompt: false,
            discard_theme_on_close: None,
            watch_close_prompt: false,
            discard_watch_on_close: false,
            progress: ProgressDisplay::default(),
            source_folder_picker: None,
            skipped_videos: Default::default(),
            skipped_search: String::new(),
            skipped_selected: None,
            skipped_table: Default::default(),
            skip_view: None,
            paused: false,
            pause_requested: false,
            stop_requested: false,
            work_stop_owner: None,
            controller_work_page: Page::Compression,
            tab: DetailTab::Queue,
            dock_scope: DockScope::Compression,
            dock_visibility: Default::default(),
            last_dock_page: Page::Compression,
            health_work_roots,
            dock_table: Default::default(),
            dock_layout: Default::default(),
            smoke_dock: None,
            smoke_settings_locked: false,
            page: Page::Compression,
            guide: Default::default(),
            manual_batch_gib,
            seek_seconds: 0.0,
            frame_seconds: None,
            analysis: None,
            analysis_progress: None,
            scroll_to_progress: false,
            scroll_to_analysis: false,
            close_dialog: false,
            close_after_stop: false,
            close_after_pause: false,
            close_completion_seen: false,
            rendered_frames: 0,
            screenshot_requested: false,
            screenshot_saved: false,
            gui_sample_test: None,
            gui_preferences_test: None,
            gui_comparison_test: None,
            gui_tray_test: None,
            gui_batch_test: None,
            power_guard: crate::power::PowerGuard::default(),
            power_error: None,
            display_off: Default::default(),
            display_off_error: None,
            completion_sound: Default::default(),
            cpu_budget_error: None,
            cpu_retry_choice: None,
            shutdown_after_completion: false,
            shutdown_countdown: crate::power::ShutdownCountdown::default(),
            completion_shutdown: CompletionShutdownState::default(),
            automation_enabled: std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_none()
                && !std::env::args().any(|argument| argument.contains("self-test")),
        };
        if app.automation_enabled {
            // Retained historical records never interrupt startup. Source-bound
            // notices appear only after an explicit scan or processing attempt.
            if let Err(error) = app.controller.start_saved_batches_load() {
                app.log(format!("Saved batches could not be loaded: {error}"));
            }
        }
        app.dock_layout.restore(
            crate::dock_layout::Axis::Bottom,
            app.app_preferences.queue_dock_height,
            app.app_preferences.queue_dock_height_manual,
        );
        app.dock_layout.restore(
            crate::dock_layout::Axis::Right,
            app.app_preferences.queue_dock_width,
            app.app_preferences.queue_dock_width_manual,
        );
        let requested = requested_cpu_limit(&app.app_preferences);
        if app.automation_enabled
            && let Err(error) =
                crate::cpu_budget::set_policy(requested, app.app_preferences.background_processing)
        {
            app.cpu_budget_error = Some(error);
            app.cpu_retry_choice = Some(app.app_preferences.clone());
        }
        // A smoke fixture changes display state only. It never starts a worker.
        if let Ok(path) = std::env::var("VIDEO_COMPRESSION_SMOKE_JSON")
            && let Ok(text) = std::fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
        {
            if value["encoding_sections_open"] == true {
                cc.egui_ctx.data_mut(|data| {
                    data.insert_temp(egui::Id::new("sidebar-probe-open-groups"), true);
                    data.insert_temp(egui::Id::new("encoding-smoke-open"), true);
                });
            }
            if let Some(name) = value["encoding_profile_name"].as_str() {
                app.encoding_profile_name = name.chars().take(64).collect();
            }
            app.apply_smoke_fixture(value, &cc.egui_ctx);
        }
        crate::themes::apply_saved(
            &cc.egui_ctx,
            &app.app_preferences.theme,
            &app.app_preferences.custom_themes,
        );
        if let Some(warning) = app.preferences.warning.clone() {
            app.log(format!("Preferences: {warning}"));
        }
        if std::env::args().any(|argument| argument == "--preferences-gui-self-test") {
            if let (Some(root), Ok(mode)) = (
                std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_TEST_ROOT"),
                std::env::var("VIDEO_COMPRESSION_PREFERENCES_TEST_MODE"),
            ) {
                let root = PathBuf::from(root);
                if root.is_absolute()
                    && root.is_dir()
                    && ["write-close", "write-debounce", "read"].contains(&mode.as_str())
                    && std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT").is_some()
                {
                    app.gui_preferences_test = Some(GuiPreferencesTest {
                        root,
                        mode,
                        started: std::time::Instant::now(),
                        applied: false,
                        frames: 0,
                        finished: false,
                    });
                }
            }
            if app.gui_preferences_test.is_none() {
                panic!(
                    "The preferences GUI self-test requires an explicit isolated root and valid mode."
                );
            }
        }
        if std::env::args().any(|argument| argument == "--tray-gui-self-test") {
            let root = std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_TEST_ROOT")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && path.is_dir())
                .expect("The notification-area GUI self-test requires an isolated existing root.");
            app.app_preferences = crate::preferences::AppPreferences {
                allow_multiple_instances: app.app_preferences.allow_multiple_instances,
                show_notification_icon: true,
                minimise_to_tray: true,
                close_to_tray: true,
                ..Default::default()
            };
            app.gui_tray_test = Some(GuiTrayTest {
                hidden_while_busy: false,
                root,
                started: std::time::Instant::now(),
                phase: 0,
                phase_at: std::time::Instant::now(),
                hides: 0,
                hidden_frames: 0,
                settings_restored: false,
                show_restored: false,
                disabled: false,
                finished: false,
            });
        }
        app
    }

    fn tray_gui_test(&mut self, ctx: &egui::Context) {
        let Some(mut test) = self.gui_tray_test.take() else {
            return;
        };
        if !test.finished {
            if self.hidden_to_tray {
                test.hidden_frames = test.hidden_frames.saturating_add(1);
                if self.controller.is_busy() && crate::tray::ui_window_visible() == Some(false) {
                    test.hidden_while_busy = true;
                }
            }
            let scheduled = match test.phase {
                0 if self.tray.is_some() => {
                    let result = self.tray.as_ref().unwrap().self_test_action_after(
                        crate::tray::TrayAction::Settings,
                        Duration::from_millis(1600),
                    );
                    if result.is_ok() {
                        if std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_BUSY_TEST").is_some()
                            && let Err(error) = self.controller.start_close_to_tray_probe()
                        {
                            self.tray_error = Some(error);
                        }
                        test.phase = 1;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    result
                }
                1 if test.hides >= 1 && !self.hidden_to_tray && self.page == Page::AppSettings => {
                    test.settings_restored = true;
                    test.phase = 2;
                    test.phase_at = std::time::Instant::now();
                    Ok(())
                }
                2 if test.phase_at.elapsed() > Duration::from_millis(700) => {
                    let external =
                        std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_EXTERNAL_RESTORE").is_some();
                    let result = if external {
                        Ok(())
                    } else {
                        self.tray.as_ref().unwrap().self_test_action_after(
                            crate::tray::TrayAction::ShowApp,
                            Duration::from_millis(700),
                        )
                    };
                    if result.is_ok() {
                        test.phase = 3;
                        test.phase_at = std::time::Instant::now();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                    result
                }
                3 if test.hides >= 2
                    && self.hidden_to_tray
                    && test.phase_at.elapsed() > Duration::from_millis(700)
                    && std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_EXTERNAL_RESTORE")
                        .is_some() =>
                {
                    // Only the isolated GUI self-test restores this owned window.
                    // Deliberately do not call show_app or use a tray action.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    test.phase = 7;
                    Ok(())
                }
                7 if !self.hidden_to_tray => {
                    test.show_restored = true;
                    self.app_preferences.show_notification_icon = false;
                    test.phase = 4;
                    Ok(())
                }
                3 if test.hides >= 2 && !self.hidden_to_tray => {
                    test.show_restored = true;
                    self.app_preferences.show_notification_icon = false;
                    test.phase = 4;
                    Ok(())
                }
                4 if self.tray.is_none() => {
                    test.disabled = !self.hidden_to_tray;
                    self.app_preferences.show_notification_icon = true;
                    test.phase = 5;
                    Ok(())
                }
                5 if self.tray.is_some() && !self.controller.is_busy() => {
                    test.phase = 6;
                    self.tray
                        .as_ref()
                        .unwrap()
                        .self_test_action(crate::tray::TrayAction::Exit)
                }
                _ => Ok(()),
            };
            let timed_out = test.started.elapsed() > Duration::from_secs(12);
            if (test.phase == 6 && self.force_exit)
                || timed_out
                || scheduled.is_err()
                || self.tray_error.is_some()
            {
                let successful = test.hides >= 2
                    && test.hidden_frames > 0
                    && ctx
                        .data(|data| data.get_temp::<u64>(egui::Id::new("hidden-ui-skips")))
                        .unwrap_or(0)
                        > 0
                    && test.settings_restored
                    && test.show_restored
                    && test.disabled
                    && self.force_exit
                    && !timed_out
                    && scheduled.is_ok()
                    && self.tray_error.is_none();
                let report = serde_json::json!({"Language":"en-GB","Status":if successful {"Passed"} else {"Failed"},"CloseHidWindow":test.hides>=1,"HiddenUiRefreshed":test.hidden_frames>0,"HiddenUiDrawingSkipped":ctx.data(|data|data.get_temp::<u64>(egui::Id::new("hidden-ui-skips"))).unwrap_or(0)>0,"SettingsRestoredHiddenWindow":test.settings_restored,"MinimiseHidWindow":test.hides>=2,"ShowRestoredHiddenWindow":test.show_restored,"ExternalRestoreWithoutTrayAction":std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_EXTERNAL_RESTORE").is_some()&&test.show_restored,"IconDisableRestoredWindow":test.disabled,"IconReenabled":self.tray.is_some(),"ExitBypassedCloseToTray":self.force_exit,"NoWorkerStarted":!self.controller.is_busy()&&self.sample.is_none()&&std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_BUSY_TEST").is_none(),"HiddenWhileBusy":test.hidden_while_busy,"NoMediaWorkerStarted":self.sample.is_none(),"BusyCloseProbe":std::env::var_os("VIDEO_COMPRESSION_TRAY_GUI_BUSY_TEST").is_some(),"BusyCloseProbeCompleted":self.logs.iter().any(|line|line.contains("Generated close-to-tray probe completed without cancellation")),"NoStopRequested":!self.stop_requested&&!self.close_after_stop&&!self.close_after_pause,"NoCloseDialogue":!self.close_dialog&&!self.media_close_dialog&&!self.setup_close_dialog,"TimedOut":timed_out,"Error":scheduled.err().or(self.tray_error.clone())});
                let _ = std::fs::write(
                    test.root.join("tray-gui-test-en-GB.json"),
                    serde_json::to_vec_pretty(&report).unwrap_or_default(),
                );
                test.finished = true;
                self.force_exit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        self.gui_tray_test = Some(test);
        ctx.request_repaint_after(Duration::from_millis(16));
    }

    fn preferences_gui_test(&mut self, ctx: &egui::Context) {
        let Some(mut test) = self.gui_preferences_test.take() else {
            return;
        };
        if !test.applied {
            test.applied = true;
            if test.mode != "read" {
                self.settings = Settings {
                    source: test
                        .root
                        .join("offline-source")
                        .to_string_lossy()
                        .into_owned(),
                    work: test
                        .root
                        .join("selected-job-storage")
                        .to_string_lossy()
                        .into_owned(),
                    output: test
                        .root
                        .join("selected-output")
                        .to_string_lossy()
                        .into_owned(),
                    container: "mkv".into(),
                    crf: 24,
                    preset: "slow".into(),
                    reserve_gib: 175.0,
                    max_batch_gib: 65.0,
                    min_saving_percent: 15.5,
                    move_originals: false,
                    replace_originals: false,
                    open_when_done: true,
                    include_efficient_codecs: true,
                    max_height: 720,
                    excluded_paths: vec![
                        test.root
                            .join("session-only.mp4")
                            .to_string_lossy()
                            .into_owned(),
                    ],
                    ..Default::default()
                };
                self.manual_batch_gib = 65.0;
                self.app_preferences = crate::preferences::AppPreferences {
                    show_notification_icon: false,
                    minimise_to_tray: true,
                    close_to_tray: true,
                    remember_source: true,
                    remember_output: true,
                    ..Default::default()
                };
                self.setup
                    .apply_test_preferences(&crate::preferences::SetupPreferences {
                        destination: test
                            .root
                            .join("selected-install-folder")
                            .to_string_lossy()
                            .into_owned(),
                        desktop_shortcut: false,
                        start_menu_shortcut: true,
                    });
            }
        }
        test.frames = test.frames.saturating_add(1);
        let close = test.frames >= 2
            && (test.mode != "write-debounce"
                || self.preferences.saved == self.preferences.observed
                    && self.preferences.changed_at.is_none());
        if !test.finished
            && (close || test.started.elapsed() > Duration::from_secs(10))
            && !self.setup.is_busy()
        {
            let snapshot = self.preference_snapshot();
            let no_automatic_processing = !self.controller.is_busy() && self.active_kind.is_none();
            let report = serde_json::json!({"Language":"en-GB","Mode":test.mode,"Preferences":snapshot,"Warning":self.preferences.warning,
                "NoAutomaticProcessing":no_automatic_processing,"NoSessionStateRestored":self.sample.is_none()&&!self.reviewed&&self.queue.is_empty()&&self.inventory.is_null()&&!self.controller.is_busy(),
                "AutosavedBeforeClose":self.preferences.saved==self.preferences.observed&&self.preferences.changed_at.is_none(),"TimedOut":test.started.elapsed()>Duration::from_secs(10)});
            let _ = std::fs::write(
                test.root.join(format!("{}-en-GB.json", test.mode)),
                serde_json::to_vec_pretty(&report).unwrap_or_default(),
            );
            test.finished = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(16));
        self.gui_preferences_test = Some(test);
    }

    fn preference_snapshot(&self) -> crate::preferences::SavedPreferences {
        let review = self.review_defaults.as_ref();
        let mut settings = review.map_or_else(
            || self.settings.clone(),
            |(defaults, loaded)| reviewed_preferences(defaults, loaded, &self.settings),
        );
        settings.excluded_paths.clear();
        if review.is_none() && self.explicit_sources.is_some() {
            settings.source.clear();
            if settings.output_scope == "selected-folders" {
                settings.output_scope = "source-root".into();
            }
        }
        crate::preferences::SavedPreferences {
            settings,
            manual_batch_gib: self.manual_batch_gib,
            setup: self.setup.preferences(),
            application: self.app_preferences.clone(),
        }
    }

    fn forget_saved_source_for_selection(&mut self) -> bool {
        if !self.preferences.enabled {
            return true;
        }
        if !self.preferences.writable {
            self.fail("Multiple selection is unavailable because the remembered source cannot be safely updated.".into());
            return false;
        }
        let signature =
            match save_forgotten_source(self.preference_snapshot(), crate::preferences::save) {
                Ok(signature) => signature,
                Err(error) => {
                    self.fail(error);
                    return false;
                }
            };
        self.preferences.saved = signature.clone();
        self.preferences.observed = signature;
        self.preferences.attempted = None;
        self.preferences.changed_at = None;
        self.preferences.warning = None;
        true
    }

    fn save_preferences(&mut self, force: bool) {
        if !self.preferences.enabled || !self.preferences.writable {
            return;
        }
        let snapshot = self.preference_snapshot();
        let signature = match serde_json::to_string(&snapshot) {
            Ok(value) => value,
            Err(error) => {
                self.preferences.warning = Some(format!("Settings could not be saved: {error}"));
                return;
            }
        };
        if signature != self.preferences.observed {
            self.preferences.observed = signature.clone();
            self.preferences.changed_at = Some(std::time::Instant::now());
            self.preferences.attempted = None;
        }
        if signature == self.preferences.saved
            || (!force
                && (self.preferences.attempted.as_ref() == Some(&signature)
                    || !self
                        .preferences
                        .changed_at
                        .is_some_and(|changed| changed.elapsed() >= Duration::from_millis(600))))
        {
            return;
        }
        self.preferences.attempted = Some(signature.clone());
        match crate::preferences::save(&snapshot) {
            Ok(()) => {
                self.preferences.saved = signature;
                self.preferences.changed_at = None;
                self.preferences.warning = None;
                self.selection_persistence_warning = None;
            }
            Err(error) => {
                let message = format!("Settings could not be saved: {error}");
                self.preferences.warning = Some(message.clone());
                self.log(message.clone());
                crate::diagnostics::record("preferences-error", &message);
            }
        }
    }

    pub fn enable_gui_sample_test(&mut self, settings: Settings, root: PathBuf) {
        self.settings = settings;
        self.last_settings_signature = settings_signature(&self.settings);
        self.gui_sample_test = Some(GuiSampleTest {
            root,
            started: std::time::Instant::now(),
            launched: false,
            progress_seen: false,
            frames_started: false,
            analysis_started: false,
            timed_out: false,
            finished: false,
            restore_started: false,
            restored_without_processing: false,
            measurement_rendered: false,
        });
    }

    pub fn enable_gui_batch_test(&mut self, settings: Settings, root: PathBuf) {
        self.settings = Settings {
            replace_originals: false,
            move_originals: false,
            ..settings
        };
        self.last_settings_signature = settings_signature(&self.settings);
        self.gui_batch_test = Some(GuiBatchTest {
            root,
            started: std::time::Instant::now(),
            launched: false,
            started_without_sample: false,
            completed: false,
            finished: false,
            save_close: std::env::var("VIDEO_COMPRESSION_GUI_BATCH_SAVE_CLOSE").as_deref()
                == Ok("1"),
            close_phase: 0,
        });
    }

    fn batch_close_gui_test(&mut self, ctx: &egui::Context) {
        let Some(mut test) = self.gui_batch_test.take() else {
            return;
        };
        if test.save_close && test.launched && !test.finished {
            match test.close_phase {
                0 if self.controller.can_pause() => {
                    self.run_action(Action::Pause);
                    test.close_phase = 1;
                }
                1 if !self.controller.is_busy() && self.close_completion_seen => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    test.close_phase = 3;
                }
                2 if self.close_dialog => {
                    self.save_batch_and_close();
                    test.close_phase = 3;
                }
                _ => {}
            }
        }
        self.gui_batch_test = Some(test);
    }

    pub fn enable_gui_comparison_test(
        &mut self,
        settings: Settings,
        item: MediaItem,
        root: PathBuf,
    ) {
        self.comparison_options.audio = crate::comparison::AudioSide::Off;
        self.settings = settings;
        self.last_settings_signature = settings_signature(&self.settings);
        self.queue = vec![item];
        self.invalidate_queue_cache();
        self.selected_item = Some(0);
        self.gui_comparison_test = Some(GuiComparisonTest {
            root,
            started: std::time::Instant::now(),
            phase: 0,
            advanced: false,
            seeked: false,
            fullscreen: false,
            navigation_paused: false,
            no_automatic_batch: false,
            finished: false,
        });
    }

    fn comparison_gui_test(&mut self, ctx: &egui::Context) {
        let Some(mut test) = self.gui_comparison_test.take() else {
            return;
        };
        if !test.finished {
            match test.phase {
                0 if !self.setup.is_busy() => {
                    if let Some(item) = self.queue.first() {
                        self.run_action(Action::Estimate(item.path.clone()));
                        test.phase = 1;
                    }
                }
                1 if self.comparison_texture.is_some()
                    && self.comparison_player.is_idle()
                    && !self.controller.is_busy() =>
                {
                    test.no_automatic_batch = self.sample.is_none()
                        && self.active_kind != Some(RunKind::Library)
                        && !self.controller.is_busy();
                    self.run_action(Action::PlayComparison);
                    test.phase = 2;
                }
                2 if self.seek_seconds > 0.4 => {
                    test.advanced = true;
                    self.page = Page::SettingsGuide;
                    test.phase = 3;
                }
                3 if self.comparison_player.is_idle() => {
                    test.navigation_paused = !self.comparison_playing;
                    self.page = Page::Analysis;
                    self.comparison_fullscreen = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                    test.phase = 4;
                }
                4 if ctx.input(|input| input.viewport().fullscreen == Some(true))
                    && self.comparison_player.is_idle() =>
                {
                    test.fullscreen = true;
                    self.seek_seconds = 4.0;
                    self.run_action(Action::SeekComparison);
                    test.phase = 5;
                }
                5 if self.comparison_player.is_idle()
                    && self
                        .frame_seconds
                        .is_some_and(|seconds| (seconds - 4.0).abs() < 0.1) =>
                {
                    test.seeked = true;
                    self.rendered_frames = 0;
                    self.screenshot_requested = false;
                    self.screenshot_saved = false;
                    test.phase = 6;
                }
                6 if self.screenshot_saved => {
                    self.exit_comparison_fullscreen(ctx);
                    self.run_action(Action::PlayComparison);
                    test.phase = 7;
                }
                _ => {}
            }
            let timed_out = test.started.elapsed() > Duration::from_secs(120);
            if test.phase == 7
                || timed_out
                || self.comparison_error.is_some()
                || self.error.is_some()
            {
                let aligned_offset = self.comparison_preview.as_ref().is_some_and(|preview| {
                    (preview.source_offset_seconds - 10.0).abs() < 0.1
                        && (preview.duration_seconds - 8.0).abs() < 0.1
                });
                let passed = test.phase == 7
                    && test.advanced
                    && test.seeked
                    && test.fullscreen
                    && test.navigation_paused
                    && test.no_automatic_batch
                    && aligned_offset
                    && self.comparison_error.is_none()
                    && self.error.is_none();
                let report = serde_json::json!({"Language":"en-GB","Status":if passed {"Passed"} else {"Failed"},"EstimateFrameLoaded":self.comparison_texture.is_some(),"EstimateHasCorrectOriginalOffset":aligned_offset,
                    "PlaybackAdvanced":test.advanced,"NavigationPausedPlayback":test.navigation_paused,"PausedSeekSucceeded":test.seeked,"NativeFullScreenRendered":test.fullscreen,"EstimateDidNotStartBatch":test.no_automatic_batch,
                    "CloseRequestedDuringPlayback":!self.comparison_player.is_idle(),"TimedOut":timed_out,"Error":self.error,"ComparisonError":self.comparison_error});
                let _ = std::fs::write(
                    test.root.join("comparison-gui-test-en-GB.json"),
                    serde_json::to_vec_pretty(&report).unwrap_or_default(),
                );
                test.finished = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if !test.finished {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        self.gui_comparison_test = Some(test);
    }

    fn apply_smoke_fixture(&mut self, value: Value, ctx: &egui::Context) {
        if !self.automation_enabled
            && let Some(preview) = value.get("close_dialog_preview").and_then(Value::as_str)
        {
            ctx.data_mut(|data| {
                data.insert_temp(egui::Id::new("close-dialog-preview"), preview.to_owned())
            });
        }

        self.invalidate_queue_cache();
        if let Some(larger) = value.get("larger_controls").and_then(Value::as_bool) {
            self.app_preferences.accessibility.larger_controls = larger;
        }
        if let Some(records) = value.get("saved_batches").and_then(Value::as_array) {
            self.saved_batches = records
                .iter()
                .filter_map(|record| serde_json::from_value(record.clone()).ok())
                .collect();
        }
        self.smoke_settings_locked = value
            .get("settings_locked")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(settings) = value.get("settings")
            && let Ok(settings) = serde_json::from_value::<Settings>(settings.clone())
        {
            self.settings = settings;
        }
        if let Some(queue) = value.get("queue")
            && let Ok(queue) = serde_json::from_value::<Vec<MediaItem>>(queue.clone())
        {
            self.queue = queue;
        }
        if value["track_run_results"] == true {
            let items = value
                .get("run_items")
                .and_then(|items| serde_json::from_value::<Vec<MediaItem>>(items.clone()).ok())
                .unwrap_or_else(|| self.queue.clone());
            self.progress.run_results = Some(crate::run_progress::RunProgress::new(
                &items,
                &self.settings,
            ));
        }
        self.queue_has_snapshot = value.get("queue").is_some();
        if !self.automation_enabled && value["paused"] == true {
            self.paused = true;
        }
        if let Some(inventory) = value.get("inventory") {
            self.inventory = inventory.clone();
        }
        if let Some(state) = value.get("state").and_then(Value::as_str) {
            self.state = state.into();
        }
        self.last_settings_signature = settings_signature(&self.settings);
        if let Some(summary) = value.get("summary") {
            self.accept_sample(summary, self.last_settings_signature.clone());
        }
        if let Some(analysis) = value.get("analysis") {
            self.analysis = Some(analysis.clone());
        }
        if let Some(progress) = value.get("analysis_progress") {
            self.progress.last_update = Some(std::time::Instant::now());
            self.analysis_progress = Some(progress.clone());
        }
        if value["detail_tab"] == "analysis" {
            self.tab = DetailTab::Analysis;
            self.scroll_to_analysis = true;
        }
        if value["detail_tab"] == "activity" {
            self.tab = DetailTab::Activity;
        }
        if value["detail_tab"] == "completed" {
            self.tab = DetailTab::Completed;
        }
        if value["detail_tab"] == "skipped" {
            self.tab = DetailTab::Skipped;
        }
        if value["detail_tab"] == "log" {
            self.tab = DetailTab::Log;
        }
        if let Some(fixture) = value.get("return_preview") {
            self.return_ui.apply_fixture(fixture);
        }
        if let Some(estimate) = value.get("estimate")
            && let Some(path) = estimate["SourcePath"].as_str()
            && let Some(item) = self.queue.iter().find(|item| item.path == Path::new(path))
        {
            self.file_review.input.select_item(item.clone());
            self.file_review.remember(&self.settings, estimate);
        }
        if value["page"] == "analysis" {
            self.page = Page::Analysis;
        }
        if !self.automation_enabled
            && let Some(events) = value.get("shutdown_events").and_then(Value::as_array)
        {
            self.shutdown_after_completion = value["shutdown_enabled"].as_bool().unwrap_or(false);
            for event in events.iter().take(16) {
                match event["event"].as_str() {
                    Some("complete") => {
                        let kind = if event["kind"] == "sample" {
                            RunKind::Sample
                        } else {
                            RunKind::Library
                        };
                        self.stop_requested = event["stop_requested"].as_bool().unwrap_or(false);
                        self.handle_engine_finished(
                            ctx,
                            kind,
                            event["exit_code"].as_i64().unwrap_or(0) as i32,
                            event["summary"].clone(),
                        );
                    }
                    Some("fatal") => self.fail("Generated blocking failure".into()),
                    Some("cancel") => {
                        self.shutdown_after_completion = false;
                        self.shutdown_countdown.cancel();
                    }
                    Some("new-work") => self
                        .completion_shutdown
                        .cancel(&mut self.shutdown_countdown),
                    Some("due") => {
                        if self.shutdown_countdown.is_armed() {
                            let now = std::time::Instant::now();
                            let _ = self
                                .shutdown_countdown
                                .arm(now - Duration::from_secs(61), Duration::from_secs(60));
                        }
                    }
                    Some("sync") => self.sync_power(ctx),
                    _ => {}
                }
            }
        }
        // Explicit smoke fixtures exercise the same handlers as worker events.
        if let Some(progress) = value
            .get("batch_verification")
            .and_then(batch_verification_fixture)
        {
            self.accept_batch_verification(&progress);
        }
        if let Some(events) = value
            .get("batch_verification_events")
            .and_then(Value::as_array)
        {
            for event in events.iter().take(32) {
                if let Some(progress) = batch_verification_fixture(event) {
                    self.accept_batch_verification(&progress);
                }
                if let Some(progress) = event.get("progress") {
                    self.accept_progress(progress);
                }
                if let Some(state) = event.get("state").and_then(Value::as_str) {
                    self.accept_state(state.into());
                }
            }
        }
        if let Some(progress) = value.get("progress") {
            self.accept_progress(progress);
        }
        if let Some(seconds) = value["run_elapsed_seconds"].as_u64() {
            let now = std::time::Instant::now();
            if let Some(started) = now.checked_sub(Duration::from_secs(seconds)) {
                self.progress.run_timer.start(started);
                if value["run_finished"] == true {
                    self.progress.finish(true);
                }
            }
        }
        if value.get("page").and_then(Value::as_str) == Some("watched-folders") {
            self.page = Page::WatchedFolders;
        }
        if let Some(root) = value.get("watch_fixture").and_then(Value::as_str) {
            self.watched_folders.gui_test_load(Path::new(root));
            if let Some(index) = value.get("watch_subtab").and_then(Value::as_u64) {
                self.watched_folders.select_subtab(index as usize);
            }
        }
        if value.get("page").and_then(Value::as_str) == Some("accessibility") {
            self.page = Page::AppSettings;
            self.settings_browser.open(AppSettingsTab::Accessibility);
        }
        if let Some(zoom) = value.get("zoom_percent").and_then(Value::as_u64) {
            self.app_preferences.accessibility.zoom_percent = zoom.clamp(75, 200) as u16;
        }
        if let Some(show) = value.get("navigation_hints").and_then(Value::as_bool) {
            self.app_preferences.accessibility.navigation_hints = show;
        }
        if let Some(value) = value.get("custom_themes")
            && let Ok(themes) =
                serde_json::from_value::<Vec<crate::themes::CustomTheme>>(value.clone())
            && crate::themes::validate_custom_themes(&themes).is_ok()
        {
            self.app_preferences.custom_themes = themes;
        }
        if let Some(theme) = value.get("theme").and_then(Value::as_str)
            && crate::themes::selected_valid(theme, &self.app_preferences.custom_themes)
        {
            self.app_preferences.theme = theme.into();
        }
        if value.get("page").and_then(Value::as_str) == Some("settings-guide") {
            self.page = Page::SettingsGuide;
        }
        if value.get("page").and_then(Value::as_str) == Some("format-container") {
            self.page = Page::SettingsGuide;
            self.guide.open_topic(crate::settings_guide::FORMAT);
        }
        if value.get("page").and_then(Value::as_str) == Some("about") {
            self.page = Page::AppSettings;
            self.settings_browser.open(AppSettingsTab::About);
        }
        if value.get("page").and_then(Value::as_str) == Some("media-tools") {
            self.page = Page::MediaTools;
        }
        if value.get("page").and_then(Value::as_str) == Some("appearance") {
            self.page = Page::AppSettings;
            self.settings_browser.open(AppSettingsTab::Appearance);
        }
        if value.get("page").and_then(Value::as_str) == Some("subtitle-providers") {
            self.page = Page::AppSettings;
            self.settings_browser
                .open(AppSettingsTab::SubtitleProviders);
        }
        if value.get("page").and_then(Value::as_str) == Some("install-setup") {
            self.page = Page::AppSettings;
            self.settings_browser.open(AppSettingsTab::Setup);
        }
        if value.get("page").and_then(Value::as_str) == Some("app-settings") {
            self.page = Page::AppSettings;
        }
        if value.get("page").and_then(Value::as_str) == Some("integrity") {
            self.page = Page::Integrity;
        }
        if let Some(report) = value.get("health_report") {
            self.health.apply_fixture(report);
        }
        if let Some(position) = value
            .get("dock_position")
            .and_then(Value::as_str)
            .filter(|position| ["bottom", "right"].contains(position))
        {
            self.app_preferences.queue_dock_position = position.into();
        }
        if let Some(collapsed) = value.get("dock_collapsed").and_then(Value::as_bool) {
            self.app_preferences.queue_dock_collapsed = collapsed;
        }
        if let Some(height) = value
            .get("dock_height")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        {
            self.app_preferences.queue_dock_height = (height as f32).clamp(140.0, 1600.0);
        }
        if let Some(width) = value
            .get("dock_width")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        {
            self.app_preferences.queue_dock_width = (width as f32).clamp(280.0, 2400.0);
        }
        if let Some(manual) = value.get("dock_height_manual").and_then(Value::as_bool) {
            self.app_preferences.queue_dock_height_manual = manual;
        }
        if let Some(manual) = value.get("dock_width_manual").and_then(Value::as_bool) {
            self.app_preferences.queue_dock_width_manual = manual;
        }
        let mut smoke = SmokeDock {
            capture_frame: value
                .get("smoke_capture_frame")
                .and_then(Value::as_u64)
                .unwrap_or(4)
                .clamp(4, 60) as u32,
            ..Default::default()
        };
        smoke.context_menu = value
            .get("queue_context_menu")
            .or_else(|| value.get("integrity_context_menu"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if smoke.context_menu {
            smoke.capture_frame = smoke.capture_frame.max(16);
        }
        if let Some(delay) = value
            .get("queue_load_delay_frames")
            .and_then(Value::as_u64)
            .filter(|delay| *delay > 0 && *delay < 50)
        {
            smoke.delayed_queue = Some((delay as u32, std::mem::take(&mut self.queue)));
        }
        if let Some(frames) = value.get("dock_toggle_frames").and_then(Value::as_array) {
            smoke.toggle_frames = frames
                .iter()
                .filter_map(Value::as_u64)
                .filter(|frame| *frame > 0 && *frame < 50)
                .map(|frame| frame as u32)
                .collect();
        }
        self.smoke_dock = Some(smoke);
        self.dock_layout.restore(
            crate::dock_layout::Axis::Bottom,
            self.app_preferences.queue_dock_height,
            self.app_preferences.queue_dock_height_manual,
        );
        self.dock_layout.restore(
            crate::dock_layout::Axis::Right,
            self.app_preferences.queue_dock_width,
            self.app_preferences.queue_dock_width_manual,
        );
        self.dock_scope = match value.get("dock_scope").and_then(Value::as_str) {
            Some("integrity") => DockScope::Integrity,
            Some("media-tools") => DockScope::MediaTools,
            Some("compression") => DockScope::Compression,
            _ => DockScope::All,
        };
        if value.get("dock_auto_visibility").and_then(Value::as_bool) != Some(true) {
            self.dock_visibility.seed([
                self.queue.len() + self.health.queue_count() + self.media_tools.queue_count(),
                self.queue.len(),
                self.health.queue_count(),
                self.media_tools.queue_count(),
            ]);
        }
        if value["use_available_space"] == true {
            ctx.data_mut(|data| data.insert_temp(egui::Id::new("queue-use-available-space"), true));
        }
        if value["scroll_main_to_bottom"] == true {
            ctx.data_mut(|data| data.insert_temp(egui::Id::new("compression-scroll-bottom"), true));
        }
        if let Some(open) = value["locations_open"].as_bool() {
            ctx.data_mut(|data| data.insert_temp(egui::Id::new("locations-probe-open"), open));
        }
        if value["display_off_pending"] == true {
            let _ = self.display_off.arm(std::time::Instant::now());
        }
        self.last_dock_page = self.page;
        if value["select_all_rows"] == true {
            self.queue_selection.all(
                &self
                    .queue
                    .iter()
                    .map(|item| item.path.clone())
                    .collect::<Vec<_>>(),
            );
        }
        if let Some(results) = value["completion_results"].as_array() {
            for result in results {
                self.accept_video_result(result);
            }
        }
        if value["select_skipped_first"] == true {
            self.skipped_selected = self.skipped_videos.keys().next().cloned();
        }
        self.track_health_work();
        self.reviewed = false;
        self.comparison_invalidated = false;
    }

    fn log(&mut self, line: impl Into<String>) {
        if self.logs.len() >= 1_000 {
            self.logs.pop_front();
        }
        self.logs.push_back(line.into());
    }

    fn handle_engine_finished(
        &mut self,
        ctx: &egui::Context,
        kind: RunKind,
        exit_code: i32,
        summary: Value,
    ) {
        if let Some(results) = summary["Results"]
            .as_array()
            .filter(|_| kind == RunKind::Library)
        {
            for result in results {
                self.accept_video_result(result);
            }
        }
        let typed_returns = summary["DeferredReturnSources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(Path::new);
        self.error_file_review_only = false;
        self.error_saved_batch = None;
        let deferred = if kind == RunKind::Library {
            deferred_return_sources(typed_returns, &self.progress.failed_videos)
        } else {
            Vec::new()
        };
        let natural_completion = shutdown_eligible(kind, exit_code, &summary, self.stop_requested);
        if kind == RunKind::Library
            && exit_code == 0
            && let Some(test) = &mut self.gui_batch_test
        {
            test.completed = true;
        }
        let summary_stopped = summary
            .get("Status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.eq_ignore_ascii_case("Stopped"));
        let summary_failed = summary
            .get("Status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.eq_ignore_ascii_case("Failed"));
        let completed_with_errors = summary
            .get("Status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.eq_ignore_ascii_case("CompleteWithErrors"));
        let stopped = self.stop_requested || summary_stopped;
        self.progress.finish(
            natural_completion
                || !stopped && !summary_failed && exit_code == 0 && !completed_with_errors,
        );
        self.active_kind = None;
        self.paused = false;
        self.pause_requested = false;
        self.stop_requested = false;
        if kind == RunKind::Library && completed_with_errors && !stopped && natural_completion {
            self.close_completion_seen = true;
            self.state = "Processing complete; review failed videos".into();
            self.progress.file_percent = 100.0;
            self.progress.batch_percent = 100.0;
            self.progress.file_eta = None;
            self.progress.batch_eta = None;
            self.progress.file_eta_range = None;
            self.progress.batch_eta_range = None;
            let pending_returns = deferred.len();
            let notice = if pending_returns > 0 {
                format!(
                    "Processing finished with {} video(s) needing attention. {pending_returns} are awaiting return. Original files and recovery records are retained in job storage. Select Review for details.",
                    u64_field(&summary["Counts"], "Failed")
                )
            } else {
                format!(
                    "Processing finished with {} failed video(s). Results and review details were saved. Review the results before retrying.",
                    u64_field(&summary["Counts"], "Failed")
                )
            };
            self.log(format!("WARNING: {notice}"));
            self.completion_shutdown.review(&mut self.error, notice);
            self.error_file_review_only = true;
            self.error_failed_videos = self.progress.failed_videos.clone();
            self.error_failed_count = summary["Counts"]["Failed"]
                .as_u64()
                .and_then(|count| usize::try_from(count).ok());
        } else if (exit_code != 0 && !safe_requested_stop(exit_code, &summary))
            || summary_failed
            || completed_with_errors && !natural_completion
        {
            self.fail(engine_failure_message(exit_code, &summary));
            if kind == RunKind::Library {
                self.error_failed_videos = self.progress.failed_videos.clone();
                self.error_failed_count = summary["Counts"]["Failed"]
                    .as_u64()
                    .and_then(|count| usize::try_from(count).ok());
            }
            self.state = "Needs attention".into();
        } else if stopped {
            self.close_completion_seen = true;
            self.state = if summary["RestoredPending"].as_u64().unwrap_or_default() > 0 {
                "Originals restored safely. Choose Resume Batch to process the remaining videos."
            } else if summary["StopAfterCurrentVideo"] == true {
                "Stopped after active videos; progress saved. Safe to close."
            } else {
                "Stopped safely; check the log for restoration details"
            }
            .into();
            self.reviewed = false;
            if summary["StopAfterCurrentVideo"] == true
                && u64_field(&summary["Counts"], "Failed") > 0
            {
                let notice = format!(
                    "Stopped after active videos; progress saved. {} video(s) need review. Safe to close.",
                    u64_field(&summary["Counts"], "Failed")
                );
                self.completion_shutdown.review(&mut self.error, notice);
                self.error_file_review_only = true;
                self.error_failed_videos = self.progress.failed_videos.clone();
                self.error_failed_count = summary["Counts"]["Failed"]
                    .as_u64()
                    .and_then(|count| usize::try_from(count).ok());
            }
        } else if kind == RunKind::Sample {
            let signature = self.sample_started_signature.take().unwrap_or_default();
            if self.accept_sample(&summary, signature) {
                self.state = "Sample ready for review".into();
            } else {
                self.state = "No reviewable sample".into();
                self.fail("No suitable sample was produced. Check the skip reason in the log or choose another video.".into());
            }
        } else {
            self.close_completion_seen = true;
            self.state = if self.close_after_stop {
                "Stopped safely".into()
            } else {
                "Run complete".into()
            };
            self.progress.file_percent = 100.0;
            self.progress.batch_percent = 100.0;
        }
        if kind == RunKind::Library {
            self.error_deferred_returns = deferred;
            self.error_deferred_work = PathBuf::from(self.settings.work.trim());
            if !self.error_deferred_returns.is_empty() && self.error.is_none() {
                self.completion_shutdown.review(&mut self.error,format!("{} original return(s) need review. The files and their recovery records are retained in job storage.",self.error_deferred_returns.len()));
                self.error_file_review_only = true;
            }
        }
        if self.error_file_review_only
            && self.error.is_some()
            && let Some(id) = summary["SavedBatchId"].as_str()
            && self.saved_batches.iter().any(|batch| {
                batch.id == id
                    && has_saved_failure_review(
                        batch,
                        &self.error_failed_videos,
                        &self.error_deferred_returns,
                        self.error_failed_count,
                    )
            })
        {
            self.error_saved_batch = Some(id.to_owned());
        }
        if natural_completion && kind == RunKind::Library {
            self.completion_sound
                .notify(&self.app_preferences.completion_sound);
        }
        if self.shutdown_after_completion
            && natural_completion
            && !self.completion_shutdown.blocks(self.error.as_deref())
        {
            self.shutdown_after_completion = false;
            if let Err(error) = self.arm_completion_shutdown(WorkOwner::Controller) {
                self.fail(error);
            } else {
                self.show_app(ctx);
            }
        }
    }

    fn fail(&mut self, message: String) {
        self.completion_shutdown
            .cancel(&mut self.shutdown_countdown);
        self.log(format!("ERROR: {message}"));
        self.error = Some(message);
        self.error_failed_videos.clear();
        self.error_deferred_returns.clear();
        self.error_file_review_only = false;
        self.error_deferred_work = PathBuf::from(self.settings.work.trim());
        self.error_failed_count = None;
        self.error_saved_batch = None;
        self.error_review_open = false;
        self.close_after_stop = false;
    }

    fn dismiss_error_review(&mut self) {
        self.error = None;
        self.error_review_open = false;
        self.error_file_review_only = false;
        self.error_failed_videos.clear();
        self.error_deferred_returns.clear();
        self.error_failed_count = None;
        self.error_saved_batch = None;
    }

    fn show_error_review(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if !self.error_review_open {
            return;
        }
        let Some(error) = self.error.clone() else {
            self.error_review_open = false;
            return;
        };
        let deferred = deferred_return_sources(
            self.error_deferred_returns.iter().map(PathBuf::as_path),
            &self.error_failed_videos,
        );
        let pending_keys: std::collections::BTreeSet<_> = deferred
            .iter()
            .map(|path| crate::queue_selection::key(path))
            .collect();
        let mut failures = self.error_failed_videos.clone();
        let recorded: std::collections::BTreeSet<_> = failures
            .iter()
            .filter_map(|row| row.source.as_deref())
            .map(|source| crate::queue_selection::key(Path::new(source)))
            .collect();
        for path in &deferred {
            if !recorded.contains(&crate::queue_selection::key(path)) {
                failures.push(FailedVideo {
                    source: Some(path.display().to_string()),
                    reason: Some(
                        "Original return pending. The protected file is retained in job storage."
                            .into(),
                    ),
                });
            }
        }
        let failed_count = self.error_failed_count;
        let mut open = self.error_review_open;
        let mut view_log = false;
        let mut view_reports = false;
        let screen = ctx.content_rect();
        egui::Window::new("Review Error").id(egui::Id::new("review-error-window"))
            .open(&mut open).collapsible(false).resizable(true).constrain_to(screen)
            .default_width((screen.width()-32.0).clamp(160.0,720.0)).show(ctx,|ui|{
                (view_log, view_reports) = error_review_content(ui, &error);
                if !failures.is_empty() {
                    let enabled = saved_batch_controls_enabled(
                        self.is_busy(),
                        self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
                    );
                    let saved_batch = self.error_saved_batch.as_deref().and_then(|id| {
                        self.saved_batches.iter().find(|batch| batch.id == id && batch.pending())
                    });
                    ui.horizontal_wrapped(|ui| {
                        if !deferred.is_empty()
                            && ui.add_enabled(enabled, egui::Button::new(format!("Review Pending Original Returns ({})", deferred.len())).wrap()).clicked() {
                            let work = if self.error_deferred_work.as_os_str().is_empty() {
                                PathBuf::from(self.settings.work.trim())
                            } else {
                                self.error_deferred_work.clone()
                            };
                            actions.push(Action::ReviewMoveReturns { work, paths: deferred.clone() });
                        }
                        let fixable: Vec<_> = failures.iter().filter_map(|row| row.source.as_deref().map(PathBuf::from))
                            .filter(|source| !pending_keys.contains(&crate::queue_selection::key(source))).collect();
                        if let Some(retry) = saved_batch.and_then(|batch| retry_compression_buttons(ui, batch, enabled)) {
                            actions.push(retry);
                        }
                        if !fixable.is_empty()
                            && ui.add_enabled(enabled, egui::Button::new("Review & Fix"))
                                .on_hover_text("Recover failed videos and apply the Compression settings to the validated copies.").clicked() {
                            actions.push(Action::ReviewAndFix { paths: fixable, saved_batch: saved_batch.map(|batch| batch.id.clone()) });
                        }
                        if let Some(batch) = saved_batch
                            && save_review_later_button(ui, enabled).clicked() {
                            actions.push(Action::DeferSavedReview(batch.id.clone()));
                        }
                    });
                }
                failed_video_list(ui, &failures, failed_count, screen.height());
            });
        if view_log {
            self.page = Page::Compression;
            self.tab = DetailTab::Log;
            self.dock_scope = DockScope::Compression;
            self.app_preferences.queue_dock_collapsed = false;
            open = false;
        }
        if view_reports {
            actions.push(Action::OpenReports);
            open = false;
        }
        self.error_review_open = open;
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        for event in self.controller.poll() {
            match event {
                Event::Log(message) => {
                    if let Some(summary) = message.strip_prefix("Batch checks: ") {
                        self.progress.verification_summary = Some(summary.to_owned());
                    }
                    self.log(message);
                }
                Event::Inventory(value) => {
                    if self.controller_work_page != Page::Analysis
                        && !self.queue_append_scan
                        && !self.return_scan_active
                    {
                        self.inventory = value;
                    }
                }
                Event::SourceDropReady(sources) => {
                    if self.page == Page::Compression
                        && !self.stop_requested
                        && !self.close_dialog
                        && !self.close_after_stop
                        && !ctx.input(|input| input.viewport().close_requested())
                    {
                        self.error = None;
                        if self.apply_source_selection(sources) {
                            self.scan_selected_pending = self.source_and_work_set();
                        }
                    } else {
                        self.stop_requested = false;
                        self.close_completion_seen = true;
                        self.state = "Source selection cancelled".into();
                    }
                }
                Event::ScanFinished(items) => {
                    if self.close_after_stop {
                        self.close_completion_seen = true;
                    }
                    self.stop_requested = false;
                    self.log(format!("Scan finished: {} video candidates.", items.len()));
                    if capture_return_scan(
                        &mut self.return_scan_active,
                        self.scan_continuation,
                        &mut self.return_scan_paths,
                        &items,
                    ) {
                        let completed =
                            self.scan_continuation == Some(ScanContinuation::ReviewReturns);
                        self.state = if completed {
                            "Source scan complete"
                        } else {
                            "Return scan stopped"
                        }
                        .into();
                        self.active_kind = None;
                        self.progress.finish(completed);
                        continue;
                    }
                    if self.queue_append_scan {
                        let existing: std::collections::BTreeSet<_> = self
                            .queue
                            .iter()
                            .map(|item| crate::queue_selection::key(&item.path))
                            .collect();
                        for item in &items {
                            let key = crate::queue_selection::key(&item.path);
                            // A rescan does not verify a prior output or prove that a same-path source is unchanged.
                            if existing.contains(&key) {
                                self.queue_result_status.remove(&key);
                                self.queue_outputs.remove(&key);
                                self.skipped_videos.remove(&key);
                                self.skip_view = None;
                            }
                        }
                    }
                    self.invalidate_queue_cache();
                    if !self.queue_append_scan {
                        self.queue_undo = None;
                    }
                    let refreshed_analysis = !self.file_review.external
                        && self
                            .file_review
                            .input
                            .item
                            .as_ref()
                            .is_some_and(|selected| {
                                !self.queue_append_scan
                                    || items.iter().any(|item| {
                                        crate::queue_selection::key(&item.path)
                                            == crate::queue_selection::key(&selected.path)
                                    })
                            });
                    update_scanned_queue(
                        &mut self.queue,
                        &mut self.queue_selection,
                        items,
                        self.queue_append_scan,
                    );
                    if refreshed_analysis {
                        let refreshed = self.file_review.input.item.as_ref().and_then(|selected| {
                            let key = crate::queue_selection::key(&selected.path);
                            self.queue
                                .iter()
                                .find(|item| crate::queue_selection::key(&item.path) == key)
                                .cloned()
                        });
                        self.reset_file_analysis();
                        self.file_review.input.clear();
                        if let Some(item) = refreshed {
                            self.file_review.input.select_item(item);
                        }
                    }
                    if !self.queue_append_scan {
                        self.queue_outputs.clear();
                        self.queue_result_status.clear();
                    }
                    refresh_saved_failure_rows(
                        &mut self.queue_result_status,
                        &self.saved_batches,
                        &Default::default(),
                    );
                    self.queue_append_scan = false;
                    self.dock_visibility.new_results(1);
                    self.queue_has_snapshot = true;
                    self.selected_item = None;
                    self.state = "Scan complete".into();
                    self.active_kind = None;
                    self.progress.finish(true);
                }
                Event::HealthStage(report) => {
                    self.health.accept_report(report);
                    self.dock_visibility.new_results(2);
                    self.save_health_decisions();
                }
                Event::HealthFinished(report) => {
                    let loaded = report.operation == "Saved video recoveries";
                    if !loaded && !report.stopped && report.completed && !report.rows.is_empty() {
                        self.completion_sound
                            .notify(&self.app_preferences.completion_sound);
                    }
                    self.health.set_active_recovery(None);
                    if self.page == Page::Integrity {
                        self.tab = DetailTab::Queue;
                    }
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    self.state = if report.stopped {
                        "Integrity operation stopped. Partial results were retained.".into()
                    } else if loaded {
                        if report.rows.is_empty() {
                            "No saved recovery copies found".into()
                        } else {
                            format!("{} saved recovery result(s) loaded", report.rows.len())
                        }
                    } else if report.operation == "Validated recovery copy" {
                        "Recovered copy verified. Ready to review for replacement.".into()
                    } else if report.operation == "Reviewed replacement" {
                        if report.rows.iter().any(|row| row.original_backup_removed) {
                            "Replacement verified. Original backup removed.".into()
                        } else if report.rows.iter().any(|row| row.original_backup.is_some()) {
                            "Replacement verified. Original backup retained.".into()
                        } else {
                            "Replacement verified.".into()
                        }
                    } else if report.operation == crate::health::compression::OPERATION
                        || report.operation == crate::health::AUTOMATIC_RECOVERY_OPERATION
                    {
                        let count = report
                            .rows
                            .iter()
                            .filter(|row| {
                                row.approved_replacement.is_none()
                                    && row.compressed_recovery().is_some()
                            })
                            .count();
                        if count == 0 {
                            "Review recovery results and compression details.".into()
                        } else {
                            format!(
                                "{count} compressed recovery {} ready for review.",
                                if count == 1 { "copy" } else { "copies" }
                            )
                        }
                    } else {
                        "Integrity operation complete. Review the results.".into()
                    };
                    self.progress.finish(!report.stopped);
                    if !report.stopped {
                        self.progress.file_percent = 100.0;
                        self.progress.batch_percent = 100.0;
                        self.progress.file_eta = None;
                        self.progress.batch_eta = None;
                        self.progress.file_eta_range = None;
                        self.progress.batch_eta_range = None;
                    }
                    if !report.report_path.as_os_str().is_empty() {
                        self.log(format!(
                            "Integrity report: {}",
                            report.report_path.display()
                        ));
                    }
                    self.health.accept_report(report);
                    self.dock_visibility.new_results(2);
                    self.save_health_decisions();
                    self.active_kind = None;
                }
                Event::EstimateReady { report, preview } => {
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    if let Ok(settings) =
                        serde_json::from_str::<Settings>(&preview.settings_signature)
                    {
                        self.file_review.remember(&settings, &report);
                    }
                    let copied = report["ContainerCopy"] == true;
                    self.set_comparison(preview, !copied);
                    self.state = if copied {
                        "MKV track copy planned. A full sample measures the final size."
                    } else {
                        "Saving estimate ready. A full sample measures the final size."
                    }
                    .into();
                    self.progress.finish(true);
                    self.progress.file_percent = 100.0;
                    self.progress.batch_percent = 100.0;
                    self.progress.file_eta = None;
                    self.progress.batch_eta = None;
                    self.progress.file_eta_range = None;
                    self.progress.batch_eta_range = None;
                }
                Event::SampleRestored {
                    summary,
                    settings_signature: signature,
                } => {
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    if signature == settings_signature(&self.file_review.settings(&self.settings))
                        && self.accept_sample(&summary, signature)
                    {
                        if let Some(test) = &mut self.gui_sample_test
                            && test.restore_started
                        {
                            test.restored_without_processing =
                                self.active_kind != Some(RunKind::Library);
                        }
                        self.state =
                            "Existing sample verified. Comparison controls are ready.".into();
                    } else {
                        self.sample = None;
                        self.reviewed = false;
                        self.state="The saved sample no longer matches the selected settings. Create a new sample.".into();
                    }
                }
                Event::SampleRestoreUnavailable(message) => {
                    self.file_review.notice = Some(message.clone());
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    self.sample = None;
                    self.reviewed = false;
                    self.state = message.clone();
                    self.log(message);
                }
                Event::CleanupFinished(report) => {
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    self.state = format!(
                        "Cleanup complete: {} temporary files removed ({})",
                        report.removed_files,
                        format_bytes(report.freed_bytes)
                    );
                    self.log(self.state.clone());
                    for reason in report.retained {
                        self.log(format!("Retained: {reason}"));
                    }
                    self.log("Original videos and reviewed samples were preserved. Finished records were moved to job history; pending recovery data remains protected.");
                }
                Event::EngineFinished {
                    kind,
                    exit_code,
                    summary,
                } => self.handle_engine_finished(ctx, kind, exit_code, summary),
                Event::MoveReturns(mut result) => {
                    if let Ok(review) = &mut result {
                        self.move_return_view.include_unselected(review);
                        if crate::queue_selection::key(&review.work)
                            == crate::queue_selection::key(&self.error_deferred_work)
                        {
                            reconcile_resolved_returns(
                                review,
                                &mut self.error_deferred_returns,
                                &mut self.error_failed_videos,
                                &mut self.error_failed_count,
                                &mut self.error,
                                self.error_file_review_only,
                            );
                        }
                    }
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    self.active_kind = None;
                    self.reset_pause_state();
                    self.state = result.as_ref().map_or_else(
                        |_| "Original returns need review".into(),
                        |review| review.summary(),
                    );
                    self.progress.finish(result.as_ref().is_ok_and(|review| {
                        !review.stopped
                            && review.warnings.is_empty()
                            && (!review.retried
                                || review.rows.iter().all(|row| {
                                    matches!(
                                        row.status,
                                        backend::move_recovery::Status::Returned
                                            | backend::move_recovery::Status::NoLongerPending
                                    )
                                }))
                    }));
                    if let Err(error) = &result {
                        self.log(format!("Original returns: {error}"));
                    }
                    self.move_return_view.accept(result);
                }
                Event::ReturnPreviewReady(discovery) => {
                    self.accept_return_discovery(discovery, false)
                }
                Event::ReturnProgress {
                    index,
                    total,
                    progress,
                } => {
                    let source = self
                        .return_indices
                        .get(index.saturating_sub(1))
                        .and_then(|selected| self.return_discovery.as_ref()?.rows.get(*selected))
                        .map_or_else(String::new, |row| {
                            row.original.to_string_lossy().into_owned()
                        });
                    let now = std::time::Instant::now();
                    if self
                        .return_stage_started
                        .as_ref()
                        .is_none_or(|(item, phase, _)| *item != index || *phase != progress.phase)
                    {
                        self.return_stage_started = Some((index, progress.phase, now));
                    }
                    let seconds = self
                        .return_stage_started
                        .as_ref()
                        .map_or(0.0, |(_, _, started)| {
                            now.duration_since(*started).as_secs_f64()
                        });
                    let eta = if seconds >= 2.0
                        && progress.bytes_done > 0
                        && progress.bytes_done < progress.bytes_total
                    {
                        let remaining = (progress.bytes_total - progress.bytes_done) as f64
                            * seconds
                            / progress.bytes_done as f64;
                        (remaining.is_finite() && remaining <= i32::MAX as f64).then_some(
                            crate::work_progress::Eta {
                                seconds: remaining.ceil() as i64,
                                range: None,
                            },
                        )
                    } else {
                        None
                    };
                    self.progress.work_snapshot = Some(crate::work_progress::Snapshot {
                        stage_label: crate::return_outputs_ui::phase_label(progress.phase).into(),
                        stage_percent: (progress.bytes_total > 0).then(|| {
                            100.0 * (progress.bytes_done.min(progress.bytes_total)) as f64
                                / progress.bytes_total as f64
                        }),
                        stage_eta: eta,
                        total_files: Some(total as u64),
                        completed_files: Some(index.saturating_sub(1) as u64),
                        active_files: Some(1),
                        unknown_remaining_phases: vec!["Remaining return steps".into()],
                        ..Default::default()
                    });
                    self.progress.file = source.clone();
                    self.progress.active_files = 1;
                    self.progress.total_files = total;
                    self.progress.completed_files = index.saturating_sub(1);
                    self.progress.last_update = Some(now);
                    self.state = format!("Returning completed outputs: {index} of {total}");
                    self.return_ui
                        .update_progress(index, total, source, progress);
                }
                Event::ReturnFinished(report) => {
                    self.invalidate_queue_cache();
                    for item in &report.items {
                        match &item.result {
                            Ok(returned) => {
                                self.return_ui.add_result(
                                    crate::return_outputs_ui::ResultRow::completed(returned),
                                );
                                self.media_tools.note_returned_track_copy(returned);
                                if !self.return_from_media_tools && returned.is_complete() {
                                    apply_video_result(
                                        &mut self.queue_selection,
                                        &mut self.queue_result_status,
                                        &mut self.queue_outputs,
                                        &serde_json::json!({"SourcePath":returned.original_path,"OutputPath":returned.target_path,
                                        "Status":if returned.original_removed || returned.original_backup.is_some() {"Replaced"}else{"Kept"},"QueueComplete":true}),
                                    );
                                }
                            }
                            Err(error) => {
                                let destination = self
                                    .return_discovery
                                    .as_ref()
                                    .and_then(|discovery| {
                                        discovery.rows.iter().find(|row| {
                                            crate::queue_selection::key(&row.original)
                                                == crate::queue_selection::key(&item.original)
                                        })
                                    })
                                    .and_then(|row| row.pair.as_ref())
                                    .map_or_else(String::new, |pair| {
                                        pair.target_path.to_string_lossy().into_owned()
                                    });
                                self.return_ui.add_result(
                                    crate::return_outputs_ui::ResultRow::needs_review(
                                        item.original.to_string_lossy().into_owned(),
                                        destination,
                                        error.clone(),
                                        None,
                                    ),
                                );
                            }
                        }
                    }
                    self.return_ui
                        .set_recovery_warnings(report.recovery_warnings);
                    self.return_ui.set_cleanup(report.cleanup);
                    self.return_ui.finish(report.stopped);
                    let outcome = self.return_ui.outcome();
                    self.progress.finish(outcome.clean());
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    self.active_kind = None;
                    self.reset_pause_state();
                    self.state = outcome.heading().into();
                }
                Event::VideoResult(value) => {
                    if self.controller_work_page != Page::Analysis
                        && crate::batch_resume::recovery::applies_to_queue(
                            &value,
                            &self.settings,
                            &self.saved_batches,
                        )
                    {
                        self.accept_video_result(&value);
                    }
                }
                Event::BatchSaved(batch) => {
                    ctx.data_mut(|data| {
                        data.remove::<SavedBatchDisplayCounts>(egui::Id::new(
                            "saved-batch-display-counts",
                        ))
                    });
                    if self.active_kind == Some(RunKind::Library) {
                        self.progress.run_timer.continue_saved(
                            std::time::Instant::now(),
                            Duration::from_millis(batch.elapsed_millis),
                        );
                    }
                    self.saved_batches.retain(|old| old.id != batch.id);
                    if batch.pending() {
                        self.saved_batches.insert(0, *batch);
                        if self.active_kind == Some(RunKind::Library) {
                            self.saved_batch_selected = 0;
                        }
                    }
                }
                Event::SavedBatchesLoaded(result) => {
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    match result {
                        Ok(loaded) => self.saved_batches = self.saved_batch_notices.load(loaded),
                        Err(error) => {
                            self.log(format!("Saved batches could not be loaded: {error}"))
                        }
                    }
                }
                Event::SavedBatchCleared(id) => {
                    let released = self
                        .saved_batches
                        .iter()
                        .find(|batch| batch.id == id)
                        .map(saved_failure_keys)
                        .unwrap_or_default();
                    apply_saved_batch_clear(
                        &mut self.saved_batches,
                        &mut self.saved_batch_selected,
                        &id,
                    );
                    refresh_saved_failure_rows(
                        &mut self.queue_result_status,
                        &self.saved_batches,
                        &released,
                    );
                    self.invalidate_queue_cache();
                    self.close_completion_seen = true;
                    self.stop_requested = false;
                    self.error = None;
                    self.state = "Saved batch cleared; media and job storage retained".into();
                }
                Event::BatchVerification(progress) => self.accept_batch_verification(&progress),
                Event::BatchVerificationPath(path) => {
                    self.progress.observe_verification_path(&path);
                }
                Event::Progress(value) => {
                    if let Some(test) = &mut self.gui_sample_test {
                        test.progress_seen = true;
                    }
                    self.health.apply_attempt_progress(&value);
                    if value["Event"] == "HealthAttemptStarted" {
                        self.progress = ProgressDisplay::default();
                        self.progress.operation = if value["RecoveryKind"] == "Salvage" {
                            "Salvage Starting"
                        } else {
                            "Container Repair Starting"
                        }
                        .into();
                    }
                    self.accept_progress(&value);
                }
                Event::FramesReady { .. } => {} // Standalone diagnostic only.
                Event::AnalysisReady(value) => {
                    if self.close_after_stop {
                        self.close_completion_seen = true;
                    }
                    self.stop_requested = false;
                    self.analysis = Some(value);
                    self.analysis_progress = None;
                    self.progress.finish(true);
                    self.scroll_to_analysis = true;
                    self.state = "Quality measurements ready".into();
                }
                Event::AnalysisProgress(value) => {
                    if let Some(message) = value["Message"].as_str() {
                        self.state = message.into();
                    }
                    self.progress.last_update = Some(std::time::Instant::now());
                    self.analysis_progress = Some(value);
                }
                Event::State(state) => self.accept_state(state),
                Event::Failed(message) => {
                    if self.move_return_view.working {
                        self.move_return_view.accept(Err(message.clone()));
                    }
                    if self.return_ui.is_busy() {
                        self.return_ui.preview_failed(message.clone());
                    }
                    self.scan_continuation = None;
                    self.return_scan_active = false;
                    self.return_scan_paths = None;
                    self.progress.finish(false);
                    self.analysis_progress = None;
                    self.reset_pause_state();
                    self.health.set_active_recovery(None);
                    self.queue_append_scan = false;
                    self.queue_validation = None;
                    self.queue_add_pending.clear();
                    let was_stopping = std::mem::take(&mut self.stop_requested);
                    if was_stopping
                        && self.active_kind.is_none()
                        && message.to_lowercase().contains("stopped")
                    {
                        self.state = "Operation stopped safely".into();
                        self.close_completion_seen = true;
                        continue;
                    }
                    let affected = if self.active_kind == Some(RunKind::Library) {
                        self.progress.failed_videos.clone()
                    } else {
                        Vec::new()
                    };
                    self.fail(message);
                    self.error_failed_videos = affected;
                    self.active_kind = None;
                    self.state = "Needs attention".into();
                }
            }
        }
    }

    fn accept_sample(&mut self, summary: &Value, signature: String) -> bool {
        let Some(results) = summary.get("Results").and_then(Value::as_array) else {
            return false;
        };
        let Some(result) = results.iter().find(|item| {
            let original = item
                .get("SourcePath")
                .and_then(Value::as_str)
                .map(Path::new);
            let sample = item
                .get("OutputPath")
                .and_then(Value::as_str)
                .map(Path::new);
            original.is_some_and(Path::is_file)
                && sample.is_some_and(Path::is_file)
                && item
                    .get("OriginalBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > 0
                && item.get("OutputBytes").and_then(Value::as_u64).unwrap_or(0) > 0
        }) else {
            return false;
        };
        let original = PathBuf::from(result["SourcePath"].as_str().unwrap_or_default());
        let sample = PathBuf::from(result["OutputPath"].as_str().unwrap_or_default());
        if self
            .file_review
            .input
            .item
            .as_ref()
            .is_some_and(|item| item.path != original)
        {
            return false;
        }
        let duration = number_at(
            result,
            &["DurationSeconds", "MediaDuration", "duration_seconds"],
        )
        .or_else(|| {
            self.file_review
                .input
                .item
                .as_ref()
                .filter(|item| item.path == original)
                .map(|item| item.duration_seconds)
        })
        .or_else(|| {
            self.queue
                .iter()
                .find(|item| item.path == original)
                .map(|item| item.duration_seconds)
        })
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(30.0);
        if self.file_review.input.item.is_none() {
            self.file_review.external = false;
            self.file_review.input.select_item(
                self.queue
                    .iter()
                    .find(|item| item.path == original)
                    .cloned()
                    .unwrap_or_else(|| MediaItem {
                        path: original.clone(),
                        size_bytes: u64_field(result, "OriginalBytes"),
                        duration_seconds: duration,
                        ..Default::default()
                    }),
            );
        }
        self.sample = Some(SampleReview {
            original,
            sample,
            original_bytes: result["OriginalBytes"].as_u64().unwrap_or(0),
            output_bytes: result["OutputBytes"].as_u64().unwrap_or(0),
            duration_seconds: duration,
            settings_signature: signature,
        });
        self.reviewed = false;
        self.comparison_invalidated = false;
        self.seek_seconds = duration.min(10.0) / 2.0;
        self.frame_seconds = None;
        self.analysis = None;
        if std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_none() {
            self.use_full_sample_comparison();
        }
        true
    }

    fn accept_video_result(&mut self, result: &Value) {
        self.skip_view = None;
        remember_skipped(
            &mut self.skipped_videos,
            result,
            result["RecordedHistory"] == true,
        );
        if let Some(run) = &mut self.progress.run_results {
            if result["RecordedHistory"] == true {
                run.restore_result(result, crate::cpu_budget::revision());
            } else {
                run.result(result, crate::cpu_budget::revision());
            }
        }
        let already_complete = result["SourcePath"].as_str().is_some_and(|source| {
            compression_row_complete(Path::new(source), &self.queue_result_status)
        });
        record_failed_video(&mut self.progress.failed_videos, result, already_complete);
        if apply_video_result(
            &mut self.queue_selection,
            &mut self.queue_result_status,
            &mut self.queue_outputs,
            result,
        ) {
            self.queue_revision = self.queue_revision.wrapping_add(1);
            if let (Some(index), Some(source)) = (
                self.completed_index.get_mut().as_mut(),
                result["SourcePath"].as_str(),
            ) {
                let key = crate::queue_selection::key(Path::new(source));
                if let Some(status) = self.queue_result_status.get(&key) {
                    index.record(&key, status);
                }
            }
        }
    }

    fn invalidate_queue_cache(&mut self) {
        self.queue_revision = self.queue_revision.wrapping_add(1);
        self.completed_index.get_mut().take();
    }
    fn completed_index(&self) -> std::cell::Ref<'_, crate::queue_presentation::CompletedIndex> {
        if self.completed_index.borrow().is_none() {
            *self.completed_index.borrow_mut() =
                Some(crate::queue_presentation::CompletedIndex::new(
                    &self.queue,
                    &self.queue_result_status,
                ));
        }
        std::cell::Ref::map(self.completed_index.borrow(), |index| {
            index.as_ref().unwrap()
        })
    }
    fn compression_rows(&self) -> std::sync::Arc<crate::queue_presentation::CompressionRows> {
        self.queue_cache.borrow_mut().compression(
            self.queue_revision,
            &self.queue,
            &self.settings,
            &self.queue_result_status,
        )
    }
    fn pending_compression_paths(&self) -> Vec<PathBuf> {
        self.compression_rows().pending.clone()
    }
    fn pending_compression_count(&self) -> usize {
        self.compression_rows().pending.len()
    }
    fn selected_compression_paths(&self) -> std::sync::Arc<Vec<PathBuf>> {
        let data = self.compression_rows();
        self.queue_cache
            .borrow_mut()
            .selected(&data, &self.queue_selection)
    }
    fn request_page(&mut self, page: Page) -> bool {
        if page != self.page && self.health.replacement_pending() {
            return false;
        }
        if page != Page::Integrity {
            self.health.close_frame_preview();
        }
        if self.page == Page::MediaTools
            && page != self.page
            && let Err(error) = self.media_tools.commit_pending_subtitle_timing()
        {
            self.fail(error);
            return false;
        }
        let entering = page == Page::Analysis && self.page != page;
        self.page = page;
        if entering
            && self.comparison_preview.is_some()
            && self.comparison_texture.is_none()
            && self.comparison_error.is_none()
            && !self.is_busy()
            && !self.hidden_to_tray
        {
            self.start_comparison(false);
        }
        true
    }
    fn open_location(&mut self, path: PathBuf) {
        if let Err(error) = self.open_task.start(path) {
            self.fail(error);
        }
    }
    fn collect_table_preferences(&mut self, ctx: &egui::Context) {
        if let Some(layouts) = crate::ui_table::take_changed_layouts(ctx) {
            self.app_preferences.table_layouts = layouts;
        }
    }

    fn set_comparison(&mut self, preview: ComparisonPreview, estimate: bool) {
        if preview.is_original() {
            if self.comparison_is_estimate {
                self.previous_excerpt = self.comparison_preview.take().filter(|old| {
                    old.original == preview.original
                        && old.settings_signature == preview.settings_signature
                });
            }
            if self.comparison_options.audio == crate::comparison::AudioSide::Compressed {
                self.comparison_options.audio = crate::comparison::AudioSide::Original;
            }
        } else {
            self.previous_excerpt = None;
        }
        self.scroll_to_file_preview = true;
        self.comparison_player.stop();
        self.comparison_texture = None;
        self.comparison_error = None;
        self.comparison_options.audio_track = None;
        self.comparison_options.original_subtitle = None;
        self.comparison_options.compressed_subtitle = None;
        self.comparison_options.loop_range = None;
        self.comparison_is_estimate = estimate;
        self.comparison_preview = Some(preview);
        self.seek_seconds = 0.0;
        self.comparison_playing = false;
        self.comparison_pending = false;
        if preview_visibility(self.page, self.hidden_to_tray).comparison {
            self.start_comparison(false);
        }
    }

    fn use_full_sample_comparison(&mut self) {
        if let Some(sample) = self
            .sample
            .clone()
            .filter(|_| self.sample_matches_settings())
        {
            self.set_comparison(
                ComparisonPreview::sample(
                    sample.original,
                    sample.sample,
                    sample.duration_seconds,
                    sample.settings_signature,
                ),
                false,
            );
        }
    }

    fn clear_comparison(&mut self) {
        self.previous_excerpt = None;
        self.scroll_to_file_preview = false;
        self.comparison_player.stop();
        self.comparison_playing = false;
        self.comparison_pending = false;
        self.comparison_preview = None;
        self.comparison_texture = None;
        self.comparison_error = None;
    }

    fn start_comparison(&mut self, playing: bool) {
        let Some(preview) = self.comparison_preview.clone() else {
            return;
        };
        if !analysis_workspace::matches_trial(
            &preview.settings_signature,
            &self.file_review.settings(&self.settings),
            self.comparison_is_estimate || preview.is_original(),
        ) || (!preview.is_original()
            && !self.comparison_is_estimate
            && self.comparison_invalidated)
        {
            return;
        }
        let duration = preview.duration_seconds;
        if playing && self.seek_seconds >= (duration - 0.15).max(0.0) {
            self.seek_seconds = self
                .comparison_options
                .loop_range
                .map(|(start, _)| start)
                .unwrap_or(0.0);
        }
        self.comparison_error = None;
        self.comparison_pending = true;
        self.comparison_playing = playing;
        let source = ComparisonSource {
            original: preview.original.clone(),
            compressed: preview.compressed.clone(),
            source_start: preview.source_offset_seconds,
            duration,
            preview_lease: Some(preview),
        };
        self.comparison_generation = self.comparison_player.request(
            source,
            self.seek_seconds,
            playing,
            self.comparison_options,
        );
    }

    fn poll_comparison(&mut self, ctx: &egui::Context) {
        while let Some(event) = self.comparison_player.try_recv() {
            match event {
                ComparisonEvent::Frame(frame)
                    if frame.generation == self.comparison_generation
                        && self.comparison_preview.is_some() =>
                {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    if let Some(texture) = &mut self.comparison_texture {
                        texture.set(image, egui::TextureOptions::LINEAR);
                    } else {
                        self.comparison_texture = Some(ctx.load_texture(
                            "synchronised-comparison",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                    self.frame_seconds = Some(frame.position);
                    self.comparison_pending = false;
                    if !self.comparison_seek_dragging {
                        self.seek_seconds = frame.position;
                    }
                }
                ComparisonEvent::Finished { generation }
                    if generation == self.comparison_generation =>
                {
                    self.comparison_playing = false;
                    self.comparison_pending = false;
                }
                ComparisonEvent::Failed {
                    generation,
                    message,
                } if generation == self.comparison_generation => {
                    self.comparison_playing = false;
                    self.comparison_pending = false;
                    self.comparison_error = Some(message.clone());
                    self.log(format!("Comparison: {message}"));
                }
                _ => {}
            }
        }
        if self.comparison_player.is_idle() {
            if self.actual_close_requested(ctx)
                || self.force_exit
                || self.close_after_comparison
                || self.close_dialog
                || self.setup_close_dialog
                || self.subtitle_providers.close_pending()
            {
                self.comparison_after_stop = None;
            } else if self
                .comparison_after_stop
                .as_ref()
                .is_some_and(|action| matches!(action, Action::ReviewTracks(_)))
                && self.media_tools.preview_active()
            {
                ctx.request_repaint_after(Duration::from_millis(50));
            } else if let Some(action) = self.comparison_after_stop.take() {
                self.run_action(action);
            }
        }
    }

    fn accept_state(&mut self, state: String) {
        let lower = state.to_lowercase();
        if lower.contains("paused") {
            self.paused = true;
            self.pause_requested = false;
        }
        if lower.contains("resum") || lower == "running" {
            self.paused = false;
            self.pause_requested = false;
        }
        if state == "Processing queued videos" || lower.starts_with("stopping") {
            self.progress.end_verification();
        }
        self.state = state;
    }

    fn accept_batch_verification(&mut self, progress: &BatchVerificationProgress) {
        if self.stop_requested {
            self.progress.end_verification();
            return;
        }
        if let Some(status) = self.progress.observe_verification(progress) {
            self.state = status;
        }
    }

    fn accept_progress(&mut self, value: &Value) {
        if self
            .progress
            .accept_verification_media(value, crate::cpu_budget::revision())
        {
            return;
        }
        if value["ProgressVersion"]
            .as_u64()
            .is_some_and(|version| version >= 2)
        {
            if !self
                .progress
                .accepts_versioned(value, crate::cpu_budget::revision())
            {
                return;
            }
            if let Some(run) = &mut self.progress.run_results {
                run.observe(value, crate::cpu_budget::revision());
            }
            let snapshot = self.progress.work_tracker.update(
                value,
                crate::cpu_budget::revision(),
                value["ActiveElapsedSeconds"].as_f64().unwrap_or(0.0),
            );
            self.progress.last_update = Some(std::time::Instant::now());
            if let Some(path) = value["File"].as_str() {
                self.progress.file = path.into();
            }
            if let Some(path) = value["Directory"].as_str() {
                self.progress.directory = path.into();
            }
            if let Some(phase) = value["Phase"].as_str() {
                self.progress.phase = phase.into();
            }
            if let Some(operation) = value["Operation"].as_str() {
                self.progress.operation = operation.into();
            }
            self.progress.file_percent = snapshot.stage_percent.unwrap_or(0.0) as f32;
            self.progress.batch_percent = snapshot.batch_percent.unwrap_or(0.0) as f32;
            self.progress.file_eta = snapshot.stage_eta.map(|eta| eta.seconds);
            self.progress.file_eta_range = snapshot.stage_eta.and_then(|eta| eta.range);
            self.progress.batch_eta = snapshot.batch_eta.map(|eta| eta.seconds);
            self.progress.batch_eta_range = snapshot.batch_eta.and_then(|eta| eta.range);
            if let Some(value) = snapshot.active_files {
                self.progress.active_files = value as usize;
            }
            if let Some(value) = snapshot.completed_files {
                self.progress.completed_files = value as usize;
            }
            if let Some(value) = snapshot.total_files {
                self.progress.total_files = value as usize;
            }
            self.progress.work_snapshot = Some(snapshot);
            return;
        }
        self.progress.last_update = Some(std::time::Instant::now());
        let range = |low: &str, high: &str| {
            value[low]
                .as_f64()
                .zip(value[high].as_f64())
                .filter(|(l, h)| l.is_finite() && h.is_finite() && *l >= 0.0 && h >= l)
                .map(|(l, h)| (l.ceil() as i64, h.ceil() as i64))
        };
        self.progress.file_eta_range = range("FileEtaLowerSeconds", "FileEtaUpperSeconds");
        self.progress.batch_eta_range = range("BatchEtaLowerSeconds", "BatchEtaUpperSeconds");
        if value
            .get("FileSecondsRemaining")
            .is_some_and(Value::is_null)
        {
            self.progress.file_eta = None;
        }
        if value
            .get("BatchSecondsRemaining")
            .is_some_and(Value::is_null)
        {
            self.progress.batch_eta = None;
        }

        let event = value
            .get("Event")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if event == "HealthProgress" || event == "EstimateProgress" || event == "ScanProgress" {
            self.progress.batch_percent = value
                .get("BatchPercent")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(0.0, 100.0) as f32;
            self.progress.file_eta = value
                .get("FileSecondsRemaining")
                .and_then(Value::as_i64)
                .filter(|value| *value >= 0);
            self.progress.batch_eta = value
                .get("BatchSecondsRemaining")
                .and_then(Value::as_i64)
                .filter(|value| *value >= 0);
        }
        if event == "ScanProgress" {
            self.progress.batch_files = 0;
        }
        if let Some(directory) = value.get("Directory").and_then(Value::as_str) {
            self.progress.directory = directory.into();
        } else if event != "ScanProgress" {
            self.progress.directory.clear();
        }
        if event == "BatchStarted" {
            self.progress.begin_batch(
                value
                    .get("BatchFileCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
            );
        }
        if let Some(phase) = value.get("Phase").and_then(Value::as_str) {
            if phase != self.progress.phase {
                self.progress.phase_done = 0;
            }
            self.progress.phase = phase.into();
        }
        if event == "PhaseStarted" {
            self.progress.phase_done = 0;
            self.progress.file_percent = 0.0;
        }
        if let Some(file) = value.get("File").and_then(Value::as_str) {
            self.progress.file = file.into();
        }
        if let Some(operation) = value.get("Operation").and_then(Value::as_str) {
            self.progress.operation = operation.into();
        }
        if let Some(percent) = value.get("Percent").and_then(Value::as_f64) {
            self.progress.file_percent = percent.clamp(0.0, 100.0) as f32;
        }
        if let Some(eta) = value.get("FileSecondsRemaining").and_then(Value::as_i64) {
            self.progress.file_eta = (eta >= 0).then_some(eta);
        }
        if let Some(eta) = value.get("BatchSecondsRemaining").and_then(Value::as_i64) {
            self.progress.batch_eta = (eta >= 0).then_some(eta);
        }
        if event == "FilePhaseCompleted" {
            self.progress.phase_done =
                (self.progress.phase_done + 1).min(self.progress.batch_files);
        }
        let moving = self.active_kind == Some(RunKind::Library) && self.settings.move_originals;
        let phase_count = if moving { 4 } else { 3 };
        let phase_index = match self.progress.phase.as_str() {
            "Stage" => 0,
            "Move" => 1,
            "Encode" => {
                if moving {
                    2
                } else {
                    1
                }
            }
            "Publish" => phase_count - 1,
            _ => 0,
        };
        if self.progress.batch_files > 0 {
            let fractional_file = if event == "Progress" {
                self.progress.file_percent / 100.0
            } else {
                0.0
            };
            self.progress.batch_percent = (100.0
                * (phase_index as f32
                    + (self.progress.phase_done as f32 + fractional_file)
                        / self.progress.batch_files as f32)
                / phase_count as f32)
                .clamp(0.0, 100.0);
        }
        if event == "BatchCompleted" {
            self.progress.batch_percent = 100.0;
        }
        if let Some(percent) = value
            .get("BatchPercent")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
        {
            self.progress.batch_percent = percent.clamp(0.0, 100.0) as f32;
        }
        if let Some(count) = value.get("ActiveFiles").and_then(Value::as_u64) {
            self.progress.active_files = count as usize;
        }
        if let Some(count) = value.get("CompletedFiles").and_then(Value::as_u64) {
            self.progress.completed_files = count as usize;
        }
        if let Some(count) = value.get("TotalFiles").and_then(Value::as_u64) {
            self.progress.total_files = count as usize;
        }
    }

    fn sample_matches_settings(&self) -> bool {
        !self.comparison_invalidated && self.sample.as_ref().is_some_and(|sample| {
            sample.settings_signature == settings_signature(&self.file_review.settings(&self.settings))
                // Media existence and hashes are checked by the worker before use.
                && !sample.original.as_os_str().is_empty() && !sample.sample.as_os_str().is_empty()
        })
    }

    fn sample_matches_file(&self, path: &Path) -> bool {
        self.sample
            .as_ref()
            .is_some_and(|sample| sample.original == path)
            && self.sample_matches_settings()
    }

    fn run_action(&mut self, action: Action) {
        if self.source_folder_picker.is_some() {
            return;
        }
        let review_action = matches!(
            action,
            Action::PreviewFile(_)
                | Action::Estimate(_)
                | Action::Sample
                | Action::SampleSelected(_)
                | Action::LoadSample
                | Action::FullSampleComparison
                | Action::Analyse
        );
        if matches!(
            action,
            Action::PreviewFile(_)
                | Action::Estimate(_)
                | Action::SampleSelected(_)
                | Action::Analyse
        ) && (self.is_busy()
            || self.close_dialog
            || self.setup_close_dialog
            || self.close_after_stop)
        {
            return;
        }

        if matches!(
            &action,
            Action::Scan
                | Action::Sample
                | Action::SampleSelected(_)
                | Action::LoadSample
                | Action::Estimate(_)
                | Action::Cleanup
                | Action::StartBatch
                | Action::StartSelected(_)
                | Action::ResumeBatch(_)
                | Action::ReturnSourcePreview
                | Action::ReviewPendingReturns
                | Action::ReviewMoveReturns { .. }
                | Action::RetryMoveReturns(_)
                | Action::ReviewAndFix { .. }
                | Action::RetryReturnCleanup
                | Action::ReturnVerifiedOutputs(_)
                | Action::Health(_)
                | Action::Analyse
                | Action::Frames
                | Action::PlayComparison
                | Action::QueueAddVideos
                | Action::QueueAddFolder
        ) {
            self.completion_shutdown
                .cancel(&mut self.shutdown_countdown);
        }
        if self.source_requires_choice
            && !(review_action && self.file_review.external)
            && matches!(
                &action,
                Action::Scan
                    | Action::Sample
                    | Action::SampleSelected(_)
                    | Action::LoadSample
                    | Action::Estimate(_)
                    | Action::StartBatch
                    | Action::StartSelected(_)
                    | Action::ReturnSourcePreview
                    | Action::ReturnVerifiedOutputs(_)
                    | Action::QueueAddVideos
                    | Action::QueueAddFolder
            )
        {
            self.fail("Choose the source again for Compression or Integrity & Repair.".into());
            return;
        }
        let controller_was_busy = self.controller.is_busy();
        let requested_page = if review_action {
            Page::Analysis
        } else if matches!(
            &action,
            Action::Health(health) if matches!(health.as_ref(),crate::health_ui::HealthAction::RetryCompression(_) | crate::health_ui::HealthAction::CompressOriginals(_))
        ) {
            Page::Compression
        } else if matches!(&action, Action::Health(_) | Action::ReviewAndFix { .. }) {
            Page::Integrity
        } else if matches!(&action, Action::Cleanup) {
            Page::AppSettings
        } else {
            Page::Compression
        };
        if (self.subtitle_providers.close_pending()
            || self.watch_close_prompt
            || self.watched_folders.modal_pending())
            && provider_close_blocks_action(&action)
        {
            return;
        }
        if review_action {
            if let Action::PreviewFile(path) | Action::Estimate(path) | Action::SampleSelected(path) =
                &action
                && self
                    .file_review
                    .input
                    .item
                    .as_ref()
                    .is_none_or(|item| item.path != *path)
            {
                let Some(index) = self.queue.iter().position(|item| item.path == *path) else {
                    return;
                };
                if !self.select_review_row(index) {
                    return;
                }
            }
            if !self.request_page(Page::Analysis) {
                return;
            }
            self.file_review.notice = None;
        }
        if matches!(
            &action,
            Action::Sample
                | Action::SampleSelected(_)
                | Action::LoadSample
                | Action::Estimate(_)
                | Action::StartBatch
                | Action::StartSelected(_)
                | Action::ResumeBatch(_)
                | Action::ReturnSourcePreview
                | Action::ReviewPendingReturns
                | Action::ReviewMoveReturns { .. }
                | Action::RetryMoveReturns(_)
                | Action::ReviewAndFix { .. }
                | Action::RetryReturnCleanup
                | Action::ReturnVerifiedOutputs(_)
                | Action::Cleanup
                | Action::Analyse
                | Action::Health(_)
                | Action::ReviewTracks(_)
        ) && !self.comparison_player.is_idle()
        {
            if matches!(&action, Action::ReviewTracks(_)) {
                self.media_tools.stop_preview();
            }
            self.comparison_player.stop();
            self.comparison_playing = false;
            self.comparison_after_stop = Some(action);
            return;
        }
        if self.setup.is_busy() && !matches!(&action, Action::Open(_) | Action::Licences) {
            self.fail("Wait for the setup operation to finish before starting media work.".into());
            return;
        }
        if matches!(
            &action,
            Action::Scan
                | Action::Sample
                | Action::SampleSelected(_)
                | Action::LoadSample
                | Action::Estimate(_)
                | Action::StartBatch
                | Action::StartSelected(_)
                | Action::ReturnSourcePreview
                | Action::ReviewPendingReturns
                | Action::ReviewMoveReturns { .. }
                | Action::RetryMoveReturns(_)
                | Action::RetryReturnCleanup
                | Action::ReturnVerifiedOutputs(_)
                | Action::Cleanup
                | Action::Health(_)
        ) {
            self.analysis_progress = None;
        }
        self.saved_batch_notices
            .observe_attempt(&action, Path::new(self.settings.source.trim()));
        match action {
            Action::BrowseSourceFolder => {
                if self.is_busy() {
                    return;
                }
                let (tx, rx) = std::sync::mpsc::channel();
                match std::thread::Builder::new()
                    .name("source-folder-picker".into())
                    .spawn(move || {
                        crate::diagnostics::record(
                            "source-picker",
                            "Opening source folder picker.",
                        );
                        let result = std::panic::catch_unwind(|| {
                            rfd::FileDialog::new()
                                .set_title("Select one or more source folders in the same location")
                                .pick_folders()
                        })
                        .map_err(|_| {
                            "The source folder picker failed. Retry the selection.".to_string()
                        });
                        crate::diagnostics::record(
                            "source-picker",
                            "Source folder picker returned.",
                        );
                        let _ = tx.send(result);
                    }) {
                    Ok(_) => {
                        self.source_folder_picker = Some(rx);
                        self.state = "Choosing source folder".into();
                    }
                    Err(error) => {
                        self.fail(format!("Cannot open the source folder picker: {error}"))
                    }
                }
            }
            Action::BrowseSourceFile => {
                if let Some(paths) = rfd::FileDialog::new()
                    .set_title("Select source videos")
                    .add_filter("Video Files", backend::VIDEO_INPUT_EXTENSIONS)
                    .pick_files()
                {
                    self.apply_source_selection(SelectedSources::Videos(paths));
                }
            }
            Action::DropSource(paths) => {
                if self.can_drop_source() {
                    match self.controller.prepare_source_drop(paths) {
                        Ok(()) => {
                            self.progress = ProgressDisplay::default();
                            self.state = "Checking dropped source".into();
                        }
                        Err(error) => self.fail(error),
                    }
                }
            }
            Action::BrowseWork => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Select a local working folder")
                    .pick_folder()
                {
                    self.settings.work = path.display().to_string();
                }
            }
            Action::BrowseOutput => {
                if let Some(path) = rfd::FileDialog::new()
                    .set_title("Select the sample/output folder")
                    .pick_folder()
                {
                    self.settings.output = path.display().to_string();
                    if self.settings.output_scope != "selected-folders" {
                        self.settings.output_scope = "source-root".into();
                    }
                }
            }
            Action::ReviewTracks(path) => {
                if !self.track_review_available() {
                    self.fail("Finish the active operation before reviewing tracks.".into());
                    return;
                }
                self.media_tools.stop_preview();
                if self.media_tools.preview_active() {
                    self.comparison_after_stop = Some(Action::ReviewTracks(path));
                    return;
                }
                if self.request_page(Page::MediaTools)
                    && let Err(error) = self.media_tools.review_disc_output(path)
                {
                    self.fail(error);
                }
            }
            Action::Open(path) => self.open_location(path),
            Action::QueueAddVideos => {
                if self.is_busy() {
                    return;
                }
                if let Some(paths) = rfd::FileDialog::new()
                    .set_title("Add videos within the selected source folder")
                    .set_directory(&self.settings.source)
                    .add_filter("Video Files", backend::VIDEO_INPUT_EXTENSIONS)
                    .pick_files()
                {
                    self.append_queue_paths(paths);
                }
            }
            Action::QueueAddFolder => {
                if self.is_busy() {
                    return;
                }
                if let Some(paths) = rfd::FileDialog::new()
                    .set_title("Add subfolders within the selected source folder")
                    .set_directory(&self.settings.source)
                    .pick_folders()
                {
                    self.append_queue_paths(paths);
                }
            }
            Action::RemoveQueueRows(paths) => {
                if self.is_busy() {
                    return;
                }
                self.queue_undo = crate::queue_presentation::UndoRemoval::capture(
                    &self.settings.source,
                    &self.queue,
                    &paths,
                    &self.queue_selection,
                );
                let removed: std::collections::BTreeSet<_> = paths
                    .iter()
                    .map(|path| crate::queue_selection::key(path))
                    .collect();
                self.invalidate_queue_cache();
                self.queue
                    .retain(|item| !removed.contains(&crate::queue_selection::key(&item.path)));
                let remaining: Vec<_> = self.queue.iter().map(|item| item.path.clone()).collect();
                self.queue_selection.retain(&remaining);
                self.selected_item = None;
                self.queue_details_open = false;
                self.queue_has_snapshot = true;
                self.state = if self.queue_undo.is_some() {
                    "Rows removed from the queue. Undo is available in Queue Actions."
                } else {
                    "Rows removed from the queue. This selection exceeds the Undo size limit."
                }
                .into();
            }
            Action::UndoQueueRemoval => {
                if self.is_busy() {
                    return;
                }
                if let Some(undo) = self.queue_undo.take() {
                    let focus = self
                        .selected_item
                        .and_then(|i| self.queue.get(i))
                        .map(|row| row.path.clone());
                    let count = undo.restore(
                        &self.settings.source,
                        &mut self.queue,
                        &mut self.queue_selection,
                    );
                    self.selected_item =
                        focus.and_then(|path| self.queue.iter().position(|row| row.path == path));
                    self.invalidate_queue_cache();
                    self.queue_has_snapshot = true;
                    self.state = format!("Restored {count} queue rows.");
                }
            }
            Action::Licences => {
                if let Err(error) = backend::open_licences() {
                    self.fail(error);
                }
            }
            Action::UseAppFolder => self.settings.work = crate::model::default_work_location(),
            Action::OpenReports => match backend::reports_folder() {
                Ok(path) => self.open_location(path),
                Err(error) => self.fail(error),
            },
            Action::Cleanup => {
                self.error = None;
                match self
                    .controller
                    .start_cleanup(PathBuf::from(self.settings.work.trim()))
                {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.state="Checking inactive temporary files; originals and recovery data remain protected".into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            Action::Health(action) => self.health_action(*action),
            Action::Scan => {
                self.error = None;
                if self.explicit_sources.is_some() {
                    self.clear_source_queue();
                    self.queue_has_snapshot = true;
                }
                let started = if let Some(paths) = self.explicit_sources.clone() {
                    self.controller
                        .start_selected_scan(self.settings.clone(), paths)
                } else {
                    self.controller.start_scan(self.settings.clone())
                };
                match started {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.progress = ProgressDisplay::default();
                        self.state = "Scanning files and reading metadata".into();
                        self.tab = DetailTab::Queue;
                    }
                    Err(error) => self.fail(error),
                }
            }
            Action::ReviewAndFix { paths, saved_batch } => {
                if self.is_busy() {
                    self.fail(
                        "Wait for the current operation to finish before trying repairs.".into(),
                    );
                    return;
                }
                let (settings, queue) = if let Some(id) = &saved_batch {
                    let Some(batch) = self.saved_batches.iter().find(|batch| batch.id == *id)
                    else {
                        return;
                    };
                    (&batch.settings, &batch.items)
                } else {
                    (&self.settings, &self.queue)
                };
                let keys: std::collections::BTreeSet<_> = paths
                    .iter()
                    .map(|path| crate::queue_selection::key(path))
                    .collect();
                let items: Vec<_> = queue
                    .iter()
                    .filter(|item| keys.contains(&crate::queue_selection::key(&item.path)))
                    .cloned()
                    .collect();
                let work = PathBuf::from(settings.work.trim());
                match self.controller.start_review_and_fix_for_batch(
                    settings.clone(),
                    items,
                    saved_batch,
                ) {
                    Ok(()) => {
                        self.error = None;
                        self.error_review_open = false;
                        self.reset_pause_state();
                        self.track_health_work_at(work);
                        self.health.set_active_recovery(None);
                        self.page = Page::Integrity;
                        self.tab = DetailTab::Activity;
                        self.app_preferences.queue_dock_collapsed = false;
                        self.active_kind = None;
                        self.progress = ProgressDisplay::default();
                        self.state = "Review & Fix: checking selected videos".into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            Action::PreviewFile(path) => {
                let Some(item) = self
                    .file_review
                    .input
                    .item
                    .as_ref()
                    .filter(|item| item.path == path)
                else {
                    return;
                };
                if !item.duration_seconds.is_finite() || item.duration_seconds <= 0.0 {
                    self.fail("The scan could not read this video's duration. Scan the file again before opening the player.".into());
                    return;
                }
                let preview = ComparisonPreview::original(
                    item.path.clone(),
                    item.duration_seconds,
                    settings_signature(&self.file_review.settings(&self.settings)),
                );
                self.set_comparison(preview, false);
            }
            Action::Estimate(path) => {
                let Some(item) = self
                    .file_review
                    .input
                    .item
                    .as_ref()
                    .filter(|item| item.path == path)
                    .cloned()
                else {
                    return;
                };
                self.error = None;
                self.clear_comparison();
                match self
                    .controller
                    .start_estimate(self.file_review.settings(&self.settings).into_owned(), item)
                {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.progress = ProgressDisplay::default();
                        self.state =
                            "Encoding short excerpts to estimate saving for the selected video"
                                .into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            sample_action @ (Action::Sample | Action::SampleSelected(_)) => {
                self.clear_comparison();
                self.error = None;
                self.reviewed = false;
                let settings = self.file_review.settings(&self.settings).into_owned();
                let signature = settings_signature(&settings);
                let result = match sample_action {
                    Action::SampleSelected(path) => {
                        self.controller.start_sample_selected(settings, path)
                    }
                    _ if self.file_review.input.item.is_some() => {
                        self.controller.start_sample_selected(
                            settings,
                            self.file_review.input.item.as_ref().unwrap().path.clone(),
                        )
                    }
                    _ if self.explicit_sources.is_some() => match self
                        .queue
                        .first()
                        .map(|item| item.path.clone())
                        .or_else(|| {
                            self.explicit_sources
                                .as_ref()
                                .and_then(|sources| sources.groups().1.first().cloned())
                        }) {
                        Some(path) => self
                            .controller
                            .start_sample_selected(self.settings.clone(), path),
                        None => Err("Select a video for the sample.".into()),
                    },
                    _ => self
                        .controller
                        .start_engine(self.settings.clone(), RunKind::Sample),
                };
                match result {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.stop_requested = false;
                        self.sample_started_signature = Some(signature);
                        self.active_kind = Some(RunKind::Sample);
                        self.state = "Creating one sample; source original retained".into();
                        self.progress = ProgressDisplay::default();
                    }
                    Err(error) => self.fail(error),
                }
            }
            Action::LoadSample => {
                let target = self
                    .file_review
                    .input
                    .item
                    .as_ref()
                    .map(|item| item.path.clone());
                if self.explicit_sources.is_some() && target.is_none() {
                    self.fail("Choose a video on Analysis to load its saved sample.".into());
                    return;
                }
                self.clear_comparison();
                self.sample = None;
                self.reviewed = false;
                self.error = None;
                match self.controller.restore_sample_for(
                    self.file_review.settings(&self.settings).into_owned(),
                    target,
                ) {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.progress = ProgressDisplay::default();
                        self.state = "Checking the saved sample and original before review…".into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            Action::StartBatch => {
                if !self.queue_has_snapshot
                    && let Some(id) = self
                        .saved_batches
                        .iter()
                        .find(|batch| {
                            batch.pending()
                                && crate::queue_selection::key(Path::new(&batch.settings.source))
                                    == crate::queue_selection::key(Path::new(&self.settings.source))
                        })
                        .map(|batch| batch.id.clone())
                {
                    self.resume_matching_batch(id);
                    return;
                }
                let paths = self
                    .queue_has_snapshot
                    .then(|| self.pending_compression_paths());
                self.start_library_paths(paths);
            }
            Action::StartSelected(paths) => self.start_library_paths(Some(paths)),
            Action::ReturnSourcePreview => self.start_source_return_preview(),
            Action::ReviewPendingReturns => self.start_return_recovery(false),
            Action::ReviewMoveReturns { work, paths } => {
                if self.is_busy() {
                    return;
                }
                let result = self.controller.preview_move_returns(work, paths);
                self.start_move_return_view(result, "Reading pending original returns", false);
            }
            Action::RetryMoveReturns(review) => {
                if self.is_busy() {
                    return;
                }
                let result = self.controller.retry_move_returns(review);
                self.start_move_return_view(result, "Retrying verified original returns", true);
            }
            Action::RetryReturnCleanup => self.start_return_recovery(true),
            Action::ReturnVerifiedOutputs(paths) => self.start_return_preview(paths),
            Action::ReviewBatch(id) => {
                if !self.is_busy()
                    && let Some(batch) = self
                        .saved_batches
                        .iter()
                        .find(|batch| batch.id == id)
                        .cloned()
                {
                    self.load_saved_batch_view(&batch);
                }
            }
            Action::ReviewHeldBatch(id) => {
                if !saved_batch_controls_enabled(
                    self.is_busy(),
                    self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
                ) {
                    return;
                }
                if let Some(batch) = self.saved_batches.iter().find(|batch| batch.id == id) {
                    let mut view = batch.clone();
                    backend::inherit_saved_failure_holds(&mut view, &self.saved_batches);
                    let review = SavedBatchReview::new(&view);
                    if !review.failures.is_empty() {
                        self.saved_batch_review = Some(review);
                    }
                }
            }
            Action::DeferSavedReview(id) => {
                if !saved_batch_controls_enabled(
                    self.is_busy(),
                    self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
                ) {
                    return;
                }
                if let Some(index) = self.saved_batches.iter().position(|batch| batch.id == id) {
                    self.saved_batch_selected = index;
                    self.saved_batch_review = None;
                    if self.error_saved_batch.as_ref() == Some(&id) {
                        self.dismiss_error_review();
                    }
                    self.state =
                        "Review saved. Reopen it from Saved Batch > Review Held Videos.".into();
                }
            }
            Action::ClearSavedBatch(id) => {
                if !saved_batch_controls_enabled(
                    self.is_busy(),
                    self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
                ) {
                    return;
                }
                self.pending_batch_clear = self
                    .saved_batches
                    .iter()
                    .find(|batch| batch.id == id)
                    .map(|batch| (id, batch.generation));
            }
            Action::ConfirmClearSavedBatch(id, generation) => {
                if !saved_batch_controls_enabled(
                    self.is_busy(),
                    self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
                ) {
                    return;
                }
                let Some(batch) = self
                    .saved_batches
                    .iter()
                    .find(|batch| batch.id == id && batch.generation == generation)
                else {
                    return;
                };
                match self.controller.start_saved_batch_clear(batch.clone()) {
                    Ok(()) => {
                        self.error = None;
                        self.state = "Archiving saved batch records".into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            Action::ResumeBatch(id) => {
                if !self.is_busy()
                    && let Some(mut batch) = self
                        .saved_batches
                        .iter()
                        .find(|batch| batch.id == id)
                        .cloned()
                {
                    let omit_data_settings = self
                        .settings
                        .enables_data_track_omission_for(&batch.settings)
                        .then(|| self.settings.clone());
                    if let Some(settings) = &omit_data_settings
                        && let Err(error) =
                            backend::enable_saved_batch_data_omission(&mut batch, settings)
                    {
                        self.fail(error);
                        return;
                    }
                    if !self.load_saved_batch_view(&batch) {
                        return;
                    }
                    match self.controller.resume_saved_batch(id, omit_data_settings) {
                        Ok(()) => self.begin_saved_batch_progress(
                            &batch.settings,
                            &batch.items,
                            &batch.results,
                            batch.elapsed_millis,
                            "Validating saved batch before continuing",
                        ),
                        Err(error) => self.fail(error),
                    }
                }
            }
            Action::Frames | Action::SeekComparison => self.start_comparison(false),
            Action::PlayComparison if self.comparison_playing => self.pause_comparison(),
            Action::PlayComparison => self.start_comparison(true),
            Action::RestoreExcerpt => {
                if !self.is_busy()
                    && let Some(excerpt) = self.previous_excerpt.take()
                    && self.comparison_preview.as_ref().is_some_and(|current| {
                        current.is_original()
                            && current.original == excerpt.original
                            && current.settings_signature == excerpt.settings_signature
                    })
                {
                    self.set_comparison(excerpt, true);
                }
            }
            Action::FullSampleComparison => self.use_full_sample_comparison(),
            Action::Analyse => {
                if self.comparison_invalidated {
                    self.fail("The library run may have replaced the original. Create a fresh sample before comparing again.".into());
                    return;
                }
                let Some(sample) = self
                    .sample
                    .clone()
                    .filter(|_| self.sample_matches_settings())
                else {
                    return;
                };
                let result = self.controller.analyse(
                    sample.original,
                    sample.sample,
                    PathBuf::from(&self.settings.work),
                );
                match result {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.analysis = None;
                        self.progress = Default::default();
                        self.analysis_progress = Some(
                            serde_json::json!({"Phase":"Probing","FilePercent":null,"BatchPercent":null}),
                        );
                        self.scroll_to_progress = true;
                        self.state = "Reading sample details before quality measurement".into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            Action::Pause
                if self.active_kind == Some(RunKind::Library) && !self.can_finish_current() =>
            {
                self.state =
                    "Wait for saved results to finish checking and processing to start.".into();
            }
            Action::Pause => match if self.active_kind == Some(RunKind::Library) {
                self.controller.stop_after_current_video()
            } else {
                self.controller.pause()
            } {
                Ok(()) => {
                    self.pause_requested = true;
                    self.state =
                        "Stop requested after active videos finish verification and return".into();
                }
                Err(error) => self.fail(error),
            },
            Action::Resume => match self.controller.resume() {
                Ok(()) => {
                    self.pause_requested = false;
                    self.paused = false;
                    self.state = "Resuming".into();
                }
                Err(error) => self.fail(error),
            },
            Action::Stop => self.request_stop(),
        }
        if !controller_was_busy && self.controller.is_busy() {
            self.controller_work_page = requested_page;
            self.work_stop_owner = None;
        }
    }

    fn accept_return_discovery(
        &mut self,
        discovery: crate::return_dispatch::Discovery,
        media_tools: bool,
    ) {
        let rows = discovery
            .rows
            .iter()
            .map(|row| crate::return_outputs_ui::PreviewRow {
                source: row.original.to_string_lossy().into_owned(),
                output: row
                    .pair
                    .as_ref()
                    .map_or_else(String::new, |pair| pair.output_path.display().to_string()),
                destination: row
                    .pair
                    .as_ref()
                    .map_or_else(String::new, |pair| pair.target_path.display().to_string()),
                repaired_audio: row
                    .pair
                    .as_ref()
                    .is_some_and(|p| p.audio_repair_stream.is_some()),
                recorded_options: row.recorded_options,
                ready: row.pair.is_some(),
                reason: row.reason.clone(),
            })
            .collect();
        self.return_ui.set_preview(rows);
        self.return_ui.set_recovery_mode(discovery.recovery);
        self.return_ui
            .set_recovery_warnings(discovery.recovery_warnings.clone());
        if media_tools {
            self.return_ui.select_replacement();
        }
        self.return_discovery = Some(discovery);
        self.return_from_media_tools = media_tools;
        self.progress.finish(true);
        self.close_completion_seen = true;
        self.stop_requested = false;
        self.active_kind = None;
        self.state = "Return preview ready".into();
    }

    fn review_track_return(
        &mut self,
        work_path: PathBuf,
        pair: crate::return_outputs::RecordedPair,
    ) {
        if self.is_busy()
            || self.return_ui.is_busy()
            || self.close_dialog
            || self.setup_close_dialog
            || self.media_close_dialog
        {
            return;
        }
        self.media_tools.stop_preview();
        let row = crate::return_dispatch::PreviewRow {
            original: pair.original_path.clone(),
            pair: Some(pair),
            reason: "Verified track copy ready. Both files will be checked again before returning."
                .into(),
            recorded_options: None,
        };
        self.accept_return_discovery(
            crate::return_dispatch::Discovery {
                rows: vec![row],
                work_path,
                recovery: false,
                recovery_warnings: Vec::new(),
            },
            true,
        );
    }

    fn start_return_preview(&mut self, paths: Vec<PathBuf>) {
        if self.is_busy() || paths.is_empty() {
            return;
        }
        self.error = None;
        self.return_discovery = None;
        self.return_indices.clear();
        self.return_stage_started = None;
        self.return_ui.start_preview();
        match self
            .controller
            .preview_verified_returns(self.settings.clone(), paths)
        {
            Ok(()) => {
                self.reset_pause_state();
                self.stop_requested = false;
                self.active_kind = None;
                self.analysis_progress = None;
                self.progress = Default::default();
                self.progress.run_timer.start(std::time::Instant::now());
                self.state = "Reading completed output records".into();
                self.controller_work_page = Page::Compression;
            }
            Err(error) => {
                self.return_ui.preview_failed(error.clone());
                self.fail(error);
            }
        }
    }

    fn start_return_recovery(&mut self, cleanup_only: bool) {
        if self.is_busy() || self.settings.work.trim().is_empty() {
            return;
        }
        self.error = None;
        self.return_discovery = None;
        self.return_indices.clear();
        self.return_stage_started = None;
        self.return_ui.start_preview();
        let started = if cleanup_only {
            self.controller.retry_return_cleanup(self.settings.clone())
        } else {
            self.controller
                .preview_return_recovery(self.settings.clone())
        };
        match started {
            Ok(()) => {
                self.reset_pause_state();
                self.stop_requested = false;
                self.active_kind = None;
                self.analysis_progress = None;
                self.progress = Default::default();
                self.progress.run_timer.start(std::time::Instant::now());
                self.state = if cleanup_only {
                    "Retrying verified folder cleanup"
                } else {
                    "Reading pending return records"
                }
                .into();
                self.controller_work_page = Page::Compression;
            }
            Err(error) => {
                self.return_ui.preview_failed(error.clone());
                self.fail(error);
            }
        }
    }

    fn start_move_return_view(&mut self, result: Result<(), String>, state: &str, retry: bool) {
        self.move_return_view.start(retry);
        self.error_review_open = false;
        if let Err(error) = result {
            self.move_return_view.accept(Err(error));
            return;
        }
        self.reset_pause_state();
        self.stop_requested = false;
        self.active_kind = None;
        self.analysis_progress = None;
        self.progress = Default::default();
        self.progress.run_timer.start(std::time::Instant::now());
        self.state = state.to_owned();
        self.controller_work_page = Page::Compression;
    }

    fn apply_source_selection(&mut self, mut selection: SelectedSources) -> bool {
        selection.sort_and_deduplicate();
        let Some(first) = selection.paths().next() else {
            return false;
        };
        let (folders, videos) = selection.groups();
        let multiple = folders.len() + videos.len() > 1;
        let root = if multiple {
            let Some(parent) = first.parent() else {
                self.fail("Select items within one parent folder.".into());
                return false;
            };
            if selection.paths().any(|path| path.parent() != Some(parent)) {
                self.fail("Select items within one parent folder.".into());
                return false;
            }
            if !self.forget_saved_source_for_selection() {
                return false;
            }
            parent
        } else {
            first.as_path()
        };
        if let Some((defaults, loaded)) = self.review_defaults.take() {
            self.settings = reviewed_preferences(&defaults, &loaded, &self.settings);
        }
        self.settings.source = root.display().to_string();
        self.settings.output_scope = if multiple && !folders.is_empty() {
            "selected-folders"
        } else {
            "source-root"
        }
        .into();
        self.explicit_source_root = multiple.then(|| self.settings.source.clone());
        self.explicit_sources = multiple.then_some(selection);
        self.media_tools
            .invalidate_external_source_selection(multiple);
        self.source_requires_choice = false;
        self.clear_source_queue();
        self.queue_has_snapshot = multiple;
        self.scan_selected_pending = multiple && self.page == Page::Compression;
        self.state = if self.page == Page::Integrity {
            "Source selected for integrity scan"
        } else {
            "Source selected. Scan to add videos."
        }
        .into();
        true
    }

    fn clear_source_queue(&mut self) {
        if !self.file_review.external {
            self.file_review.input.clear();
            self.reset_file_analysis();
        }
        self.invalidate_queue_cache();
        self.queue_undo = None;
        self.skipped_videos.clear();
        self.skip_view = None;
        self.skipped_selected = None;
        self.skipped_search.clear();
        self.health.clear();
        self.queue.clear();
        self.queue_selection.clear();
        self.queue_has_snapshot = false;
        self.queue_validation = None;
        self.queue_add_pending.clear();
        self.queue_append_scan = false;
        self.queue_outputs.clear();
        self.queue_result_status.clear();
        self.selected_item = None;
        self.queue_details_open = false;
        self.progress.run_results = None;
    }

    fn start_source_return_preview(&mut self) {
        let closing = self.close_dialog
            || self.setup_close_dialog
            || self.media_close_dialog
            || self.close_after_stop;
        if !return_source_ready(&self.settings, self.is_busy(), closing) {
            return;
        }
        match return_source_plan(self.queue_has_snapshot, self.queue.len()) {
            ReturnSourcePlan::ReviewListed => {
                self.start_return_preview(source_return_paths(&self.queue))
            }
            ReturnSourcePlan::ScanSource => {
                self.scan_continuation = Some(ScanContinuation::ReviewReturns);
                self.return_scan_active = true;
                self.return_scan_paths = None;
                self.run_action(Action::Scan);
                if self.controller.is_busy() {
                    self.state = "Scanning the source before reviewing completed outputs".into();
                } else {
                    self.scan_continuation = None;
                    self.return_scan_active = false;
                }
            }
        }
    }

    fn return_request(&mut self, request: crate::return_outputs_ui::ReturnUiAction) {
        use crate::return_outputs_ui::ReturnUiAction;
        match request {
            ReturnUiAction::Execute {
                selected_indices,
                options,
            } => {
                if self.is_busy() {
                    self.return_ui
                        .execution_rejected("Finish or stop the active operation first.".into());
                    return;
                }
                let Some(discovery) = self.return_discovery.clone() else {
                    self.return_ui.execution_rejected(
                        "Read completed output records again before returning media.".into(),
                    );
                    return;
                };
                let count = selected_indices.len();
                self.return_indices = selected_indices.clone();
                match self
                    .controller
                    .start_verified_returns(discovery, selected_indices, options)
                {
                    Ok(()) => {
                        self.return_ui.start_execution(count);
                        self.error = None;
                        self.reset_pause_state();
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.progress = Default::default();
                        self.return_stage_started = None;
                        self.progress.run_timer.start(std::time::Instant::now());
                        self.state = "Returning verified outputs".into();
                    }
                    Err(error) => {
                        self.return_ui.execution_rejected(error.clone());
                        self.fail(error);
                    }
                }
            }
            ReturnUiAction::RetryCleanup => self.start_return_recovery(true),
            ReturnUiAction::Stop => {
                self.return_ui.set_stopping();
                self.request_stop();
            }
            ReturnUiAction::Close => {
                if !self.controller.is_busy() {
                    self.return_ui.close();
                    self.return_discovery = None;
                    self.return_from_media_tools = false;
                }
            }
            ReturnUiAction::Open(path) => self.open_location(path),
        }
    }

    fn resume_matching_batch(&mut self, id: String) {
        let Some(index) = self.saved_batches.iter().position(|batch| batch.id == id) else {
            return;
        };
        let batch = &self.saved_batches[index];
        if self.settings != batch.settings
            && !self
                .settings
                .enables_data_track_omission_for(&batch.settings)
        {
            self.saved_batch_selected = index;
            let fields = differing_saved_settings(&self.settings, &batch.settings)
                .into_iter()
                .map(|(label, _, _)| label)
                .collect::<Vec<_>>();
            let differences = if fields.is_empty() {
                String::new()
            } else {
                format!(" Differences include {}.", fields.join(", "))
            };
            self.fail(format!("This selection matches a saved batch with different settings.{differences} Review the comparison in Saved Batch before resuming, or clear the saved batch to start with your current settings."));
            return;
        }
        self.log("Continuing the matching saved queue.");
        self.run_action(Action::ResumeBatch(id));
    }

    fn start_library_paths(&mut self, paths: Option<Vec<PathBuf>>) {
        if !self.can_start_processing() {
            if let Some(message) = new_copy_destination_message(&self.settings) {
                self.fail(message.into());
            } else {
                self.fail("Choose a source and local job storage, add queue items if the list is empty, then finish or stop any active operation before processing.".into());
            }
            return;
        }
        if paths.is_none() {
            self.scan_continuation = Some(ScanContinuation::StartProcessing);
            self.run_action(Action::Scan);
            return;
        }
        let listed: std::collections::BTreeSet<_> = self
            .pending_compression_paths()
            .iter()
            .map(|path| crate::queue_selection::key(path))
            .collect();
        if paths.as_ref().is_some_and(|paths| {
            paths.is_empty()
                || paths
                    .iter()
                    .any(|path| !listed.contains(&crate::queue_selection::key(path)))
        }) {
            self.fail("The selected rows are no longer in the queue. Scan or add them again before processing.".into());
            return;
        }
        if let Some(id) = paths
            .as_ref()
            .and_then(|paths| {
                selected_saved_continuation(&self.saved_batches, &self.settings, paths)
            })
            .map(str::to_owned)
        {
            self.resume_matching_batch(id);
            return;
        }
        self.error = None;
        self.clear_comparison();
        let selected: std::collections::BTreeSet<_> = paths
            .unwrap_or_default()
            .iter()
            .map(|path| crate::queue_selection::key(path))
            .collect();
        let items: Vec<MediaItem> = self
            .queue
            .iter()
            .filter(|item| selected.contains(&crate::queue_selection::key(&item.path)))
            .cloned()
            .collect();
        let run_results = crate::run_progress::RunProgress::new(&items, &self.settings);
        let result = self
            .controller
            .start_saved_batch(self.settings.clone(), items);
        match result {
            Ok(()) => {
                self.queue_undo = None;
                self.reset_pause_state();
                self.stop_requested = false;
                self.active_kind = Some(RunKind::Library);
                self.comparison_invalidated = true;
                if self.settings.omit_auxiliary_data_tracks {
                    self.queue_result_status.retain(|key, status| {
                        status != crate::queue_presentation::AUXILIARY_DATA_SKIP
                            || !selected.contains(key)
                    });
                    self.invalidate_queue_cache();
                }
                self.frame_seconds = None;
                self.analysis = None;
                self.skipped_videos.clear();
                self.skip_view = None;
                self.skipped_selected = None;
                self.skipped_search.clear();
                self.state = "Processing queued videos".into();
                self.progress = ProgressDisplay::default();
                self.reviewed = false;
                self.tab = DetailTab::Activity;
                self.app_preferences.queue_dock_collapsed = false;
                self.progress.run_timer.start(std::time::Instant::now());
                self.progress.run_results = Some(run_results);
            }
            Err(error) => self.fail(error),
        }
    }

    fn append_queue_paths(&mut self, paths: Vec<PathBuf>) {
        if self.is_busy() || paths.is_empty() {
            return;
        }
        self.stop_requested = false;
        match QueueValidation::start(self.settings.source.clone(), paths) {
            Ok(v) => self.queue_validation = Some(v),
            Err(e) => {
                self.fail(e);
                return;
            }
        }
        self.state = "Checking added locations".into();
        self.error = None;
        self.page = Page::Compression;
        self.tab = DetailTab::Queue;
        self.dock_scope = DockScope::Compression;
        self.app_preferences.queue_dock_collapsed = false;
    }

    fn poll_queue_add(&mut self, ctx: &egui::Context) {
        if let Some(check) = &self.queue_validation {
            if check.source != self.settings.source
                || self.stop_requested
                || self.close_dialog
                || self.actual_close_requested(ctx)
            {
                self.queue_validation = None;
                self.state = "Checking added locations cancelled".into();
                return;
            }
            match check.result.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(75));
                    return;
                }
                Ok(Ok(paths)) => self.queue_add_pending = paths,
                result => {
                    self.queue_validation = None;
                    self.fail(match result {
                        Ok(Err(e)) => e,
                        _ => "The location check ended unexpectedly.".into(),
                    });
                    return;
                }
            }
            self.queue_validation = None;
        }
        if self.controller.is_busy() || self.queue_add_pending.is_empty() {
            return;
        }
        if self.stop_requested
            || self.close_dialog
            || self.close_after_stop
            || self.actual_close_requested(ctx)
            || self.subtitle_providers.close_pending()
        {
            self.queue_validation = None;
            self.queue_add_pending.clear();
            return;
        }
        if self.media_tools.is_busy()
            || self.watched_folders.queue_active()
            || self.setup.is_busy()
            || self.shutdown_countdown.is_armed()
        {
            return;
        }
        if let Some(path) = self.queue_add_pending.pop_front() {
            let mut settings = self.settings.clone();
            settings.source = path.display().to_string();
            self.queue_append_scan = true;
            match self.controller.start_scan(settings) {
                Ok(()) => {
                    self.reset_pause_state();
                    self.active_kind = None;
                    self.state = "Reading added queue items".into();
                    self.progress = Default::default();
                }
                Err(error) => {
                    self.queue_append_scan = false;
                    self.queue_validation = None;
                    self.queue_add_pending.clear();
                    self.fail(error);
                }
            }
        }
    }

    fn request_stop(&mut self) {
        self.scan_continuation = None;
        self.return_scan_paths = None;
        self.queue_validation = None;
        self.queue_add_pending.clear();
        match self.controller.stop() {
            Ok(()) => {
                self.stop_requested = true;
                self.progress.end_verification();
                self.state = "Stopping safely and restoring originals where required".into();
            }
            Err(error) => self.fail(error),
        }
    }

    fn can_finish_current(&self) -> bool {
        self.progress.verification.is_none()
            && self.active_kind == Some(RunKind::Library)
            && self.controller.can_pause()
            && !self.stop_requested
    }
    fn reset_pause_state(&mut self) {
        self.paused = false;
        self.pause_requested = false;
    }

    fn track_health_work(&mut self) {
        self.track_health_work_at(PathBuf::from(self.settings.work.trim()));
    }

    fn track_health_work_at(&mut self, work: PathBuf) {
        // Isolated fixtures may retire reports only within their own jobs
        // directory, never at a default or unrelated storage location.
        let fixture_work = std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON")
            .map(PathBuf::from)
            .and_then(|fixture| fixture.parent().map(|parent| parent.join("jobs")));
        if !work.as_os_str().is_empty()
            && (self.preferences.enabled || fixture_work.as_ref() == Some(&work))
        {
            self.health_work_roots.insert(work);
        }
    }

    fn start_health_activity(&mut self, started: Result<(), String>, state: &str) {
        match started {
            Ok(()) => {
                self.error = None;
                self.reset_pause_state();
                self.track_health_work();
                self.health.set_active_recovery(None);
                self.active_kind = None;
                self.stop_requested = false;
                self.progress = ProgressDisplay::default();
                self.tab = DetailTab::Activity;
                self.state = state.into();
            }
            Err(error) => self.fail(error),
        }
    }

    fn health_action(&mut self, action: crate::health_ui::HealthAction) {
        use crate::health_ui::HealthAction;
        match action {
            HealthAction::BrowseSourceFolder => self.run_action(Action::BrowseSourceFolder),
            HealthAction::BrowseSourceFile => self.run_action(Action::BrowseSourceFile),
            HealthAction::Open(path) => {
                let backup = self.health.report.as_ref().and_then(|report| {
                    report
                        .rows
                        .iter()
                        .chain(&report.retained_backup_rows)
                        .find(|row| row.original_backup.as_ref() == Some(&path))
                });
                if let Some(row) = backup {
                    // Repair backups have a .backup suffix which has no media
                    // association. Our player probes the actual container.
                    let duration = row.duration_seconds;
                    if self.request_page(Page::Analysis) {
                        self.reset_file_analysis();
                        self.file_review.external = true;
                        self.file_review.input.select_path(path.clone());
                        if duration.is_finite() && duration > 0.0 {
                            let signature =
                                settings_signature(&self.file_review.settings(&self.settings));
                            self.set_comparison(
                                ComparisonPreview::original(path, duration, signature),
                                false,
                            );
                        }
                    }
                } else {
                    self.run_action(Action::Open(path));
                }
            }
            HealthAction::Scan => {
                if self.source_requires_choice {
                    self.fail("Choose the source again for Integrity & Repair.".into());
                    return;
                }
                self.error = None;
                let started = if let Some(paths) = self.explicit_sources.clone() {
                    self.controller
                        .start_health_scan_selected(self.settings.clone(), Some(paths))
                } else {
                    self.controller.start_health_scan(self.settings.clone())
                };
                match started {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.track_health_work();
                        self.health.set_active_recovery(None);
                        self.tab = DetailTab::Activity;
                        self.app_preferences.queue_dock_collapsed = false;
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.progress = ProgressDisplay::default();
                        self.state =
                            "Scanning metadata, then decoding video and audio for errors".into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            HealthAction::DeferReplacement => {
                self.state = "Recovery saved. Reopen it with Review Saved Recoveries.".into();
            }
            HealthAction::LoadRecoveries => {
                if self.is_busy() {
                    return;
                }
                let started = self
                    .controller
                    .load_health_recoveries(self.settings.clone());
                self.start_health_activity(started, "Reading saved recovery results");
            }
            HealthAction::RecheckUnavailable(items) => {
                if self.is_busy() {
                    return;
                }
                let started = self
                    .controller
                    .recheck_unavailable_health_files(self.settings.clone(), items);
                self.start_health_activity(started, "Rechecking unavailable originals");
            }
            HealthAction::LocateSource(original) => {
                if self.is_busy() {
                    return;
                }
                let mut picker =
                    rfd::FileDialog::new().set_title("Locate the missing original video");
                if let Some(parent) = original.parent() {
                    picker = picker.set_directory(parent);
                }
                if let Some(path) = picker.pick_file() {
                    let started = self
                        .controller
                        .scan_located_health_file(self.settings.clone(), path);
                    self.start_health_activity(started, "Checking the located video");
                }
            }
            HealthAction::VerifyRecovery { row, output } => {
                if self.is_busy() {
                    return;
                }
                let started =
                    self.controller
                        .validate_health_recovery(self.settings.clone(), row, output);
                self.start_health_activity(started, "Validating the recovered copy for review");
            }
            HealthAction::ApproveReplacement {
                mut row,
                output,
                remove_backup,
            } => {
                if self.is_busy() {
                    return;
                }
                if self
                    .saved_batch_notices
                    .loaded
                    .as_ref()
                    .is_some_and(|loaded| loaded.issues.is_empty())
                {
                    crate::batch_resume::recovery::bind_unique(
                        &mut row,
                        &self.saved_batches,
                        &self.settings,
                    );
                }
                let started = self.controller.approve_health_replacement(
                    self.settings.clone(),
                    row,
                    output,
                    remove_backup,
                );
                self.start_health_activity(started, "Verifying reviewed replacement");
            }
            HealthAction::RemoveOriginalBackup(row) => {
                if self.is_busy() {
                    return;
                }
                let started = self
                    .controller
                    .remove_health_original_backup(self.settings.clone(), row);
                self.start_health_activity(
                    started,
                    "Checking the approved replacement and original backup",
                );
            }
            HealthAction::RetryCompression(retry) => {
                if !saved_batch_controls_enabled(
                    self.is_busy(),
                    self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
                ) {
                    return;
                }
                let Some(index) = self
                    .saved_batches
                    .iter()
                    .position(|batch| batch.id == retry.batch_id())
                else {
                    self.fail(
                        "The saved batch is unavailable. Reopen its review before retrying.".into(),
                    );
                    return;
                };
                let mut batch = self.saved_batches[index].clone();
                let indices = match retry.prepare(&mut batch) {
                    Ok(indices) => indices,
                    Err(error) => {
                        self.fail(error);
                        return;
                    }
                };
                let items: Vec<_> = indices
                    .iter()
                    .map(|&index| batch.items[index].clone())
                    .collect();
                match self.controller.retry_saved_compression(retry) {
                    Ok(()) => {
                        self.saved_batch_selected = index;
                        self.load_saved_batch_view(&batch);
                        self.begin_saved_batch_progress(
                            &batch.settings,
                            &items,
                            &batch.results,
                            batch.elapsed_millis,
                            "Checking selected videos before retrying",
                        );
                    }
                    Err(error) => self.fail(error),
                }
            }
            HealthAction::CompressOriginals(items) => {
                if !saved_batch_controls_enabled(
                    self.is_busy(),
                    self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
                ) {
                    return;
                }
                let settings = match backend::reviewed_original_settings(&self.settings, &items) {
                    Ok(settings) => settings,
                    Err(error) => {
                        self.fail(error);
                        return;
                    }
                };
                match self
                    .controller
                    .start_saved_batch(settings.clone(), items.clone())
                {
                    Ok(()) => {
                        self.review_defaults = None;
                        self.load_compression_queue_view(&settings, &items, &[]);
                        self.begin_saved_batch_progress(
                            &settings,
                            &items,
                            &[],
                            0,
                            "Checking the selected originals before processing",
                        );
                    }
                    Err(error) => self.fail(error),
                }
            }
            HealthAction::RecoverSelected(rows) => {
                if self.is_busy() {
                    return;
                }
                let started = self
                    .controller
                    .start_health_recover(self.settings.clone(), rows);
                self.start_health_activity(started, "Recovering selected videos");
            }
            HealthAction::CompressRecoveries(rows) => {
                if self.is_busy() {
                    return;
                }
                let started = self
                    .controller
                    .start_health_compression(self.settings.clone(), rows);
                self.start_health_activity(started, "Compressing selected recovery copies");
            }
            HealthAction::RepairSelected(rows) => {
                if self.is_busy() || rows.is_empty() {
                    return;
                }
                self.reviewed = false;
                self.error = None;
                let paths: Vec<_> = rows.iter().map(|row| row.path.clone()).collect();
                match self
                    .controller
                    .start_health_repair(self.settings.clone(), rows)
                {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.track_health_work();
                        self.health
                            .mark_requested(crate::health::RecoveryKind::ContainerRepair, &paths);
                        self.health.set_active_recovery(Some(
                            crate::health::RecoveryKind::ContainerRepair,
                        ));
                        self.tab = DetailTab::Activity;
                        self.app_preferences.queue_dock_collapsed = false;
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.progress = ProgressDisplay::default();
                        self.state =
                            "Container Repair Running; creating and validating separate copies"
                                .into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            HealthAction::SalvageSelected {
                rows,
                conceal_short_gaps,
            } => {
                if self.is_busy() || rows.is_empty() {
                    return;
                }
                self.reviewed = false;
                self.error = None;
                let paths: Vec<_> = rows.iter().map(|row| row.path.clone()).collect();
                match self.controller.start_health_salvage(
                    self.settings.clone(),
                    rows,
                    conceal_short_gaps,
                ) {
                    Ok(()) => {
                        self.reset_pause_state();
                        self.track_health_work();
                        self.health
                            .mark_requested(crate::health::RecoveryKind::Salvage, &paths);
                        self.health
                            .set_active_recovery(Some(crate::health::RecoveryKind::Salvage));
                        self.tab = DetailTab::Activity;
                        self.app_preferences.queue_dock_collapsed = false;
                        self.stop_requested = false;
                        self.active_kind = None;
                        self.progress = ProgressDisplay::default();
                        self.state =
                            "Salvage Running; re-encoding and validating readable content".into();
                    }
                    Err(error) => self.fail(error),
                }
            }
            HealthAction::FillShortVideoGaps(row) => {
                if self.is_busy() {
                    return;
                }
                let started = self
                    .controller
                    .start_health_frame_repair(self.settings.clone(), row);
                self.start_health_activity(
                    started,
                    "Checking short picture gaps for AI frame repair",
                );
            }
            HealthAction::AvoidSelected(paths) => {
                if self.is_busy() {
                    return;
                }
                for path in paths {
                    self.avoid_path(&path);
                }
                self.reviewed = false;
                self.log(format!(
                    "Avoid list: {} exact file paths excluded from samples and compression.",
                    self.settings.excluded_paths.len()
                ));
                self.save_health_decisions();
            }
            HealthAction::AllowSelected(paths) => {
                if self.is_busy() {
                    return;
                }
                self.settings.excluded_paths.retain(|excluded| {
                    !paths
                        .iter()
                        .any(|path| path.to_string_lossy().eq_ignore_ascii_case(excluded))
                });
                self.reviewed = false;
                self.log(
                    "Selected paths allowed again. Any new batch uses the current avoid list.",
                );
                self.save_health_decisions();
            }
        }
    }

    fn avoid_path(&mut self, path: &Path) {
        self.invalidate_queue_cache();
        let value = path.to_string_lossy().into_owned();
        if !self
            .settings
            .excluded_paths
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(&value))
        {
            self.settings.excluded_paths.push(value);
        }
    }

    fn save_health_decisions(&mut self) {
        if let Some(report) = &self.health.report {
            if report.report_path.as_os_str().is_empty() {
                return;
            }
            if let Err(error) = crate::health::save_report(report, &self.settings.excluded_paths) {
                self.fail(format!("Could not update the integrity report: {error}"));
            }
        }
    }

    fn priority_dialog_pending(&self) -> bool {
        self.close_dialog
            || self.media_close_dialog
            || self.setup_close_dialog
            || self.media_save_error.is_some()
            || self.subtitle_providers.close_pending()
            || self.watch_close_prompt
            || self.watched_folders.modal_pending()
            || self.health.replacement_pending()
            || self.pending_batch_clear.is_some()
            || self.theme_close_prompt
            || self.theme_editor.pending()
    }

    fn navigation_shortcut(&mut self, ctx: &egui::Context, action: crate::accessibility::Action) {
        use crate::accessibility::Action as Shortcut;
        // Modal close/recovery flows retain focus and cannot be hidden by navigation.
        if self.priority_dialog_pending()
            || (self.updates.prompt_pending() && ctx.memory(|m| m.top_modal_layer().is_some()))
            || (self.comparison_fullscreen && egui::Popup::is_any_open(ctx))
        {
            return;
        }
        match action {
            Shortcut::TopTab(index) => {
                if let Some(page) = TOP_PAGES.get(index) {
                    if self.comparison_fullscreen {
                        self.exit_comparison_fullscreen(ctx);
                    }
                    self.request_page(*page);
                }
            }
            Shortcut::SubTab(index) => match self.page {
                Page::Compression => {
                    if let Some(tab) = [
                        DetailTab::Queue,
                        DetailTab::Activity,
                        DetailTab::Skipped,
                        DetailTab::Analysis,
                        DetailTab::Log,
                        DetailTab::Completed,
                    ]
                    .get(index)
                    {
                        self.tab = *tab;
                        self.app_preferences.queue_dock_collapsed = false;
                    }
                }
                Page::Integrity => {
                    if let Some(tab) =
                        [DetailTab::Queue, DetailTab::Activity, DetailTab::Log].get(index)
                    {
                        self.tab = *tab;
                        self.app_preferences.queue_dock_collapsed = false;
                    }
                }
                Page::MediaTools => self.media_tools.select_subtab(index),
                Page::AppSettings => {
                    if let Some(&tab) = crate::settings_browser::SHORTCUTS.get(index) {
                        self.settings_browser.open(tab);
                    }
                }
                Page::WatchedFolders => self.watched_folders.select_subtab(index),
                _ => {}
            },
            Shortcut::OpenFormatGuide => {
                if self.comparison_fullscreen {
                    self.exit_comparison_fullscreen(ctx);
                }
                if self.request_page(Page::SettingsGuide) {
                    self.guide.open_topic(crate::settings_guide::FORMAT);
                }
            }
            Shortcut::OpenSettings | Shortcut::OpenShortcuts => {
                if self.comparison_fullscreen {
                    self.exit_comparison_fullscreen(ctx);
                }
                if !self.request_page(Page::AppSettings) {
                    return;
                }
                self.settings_browser
                    .open(if action == Shortcut::OpenShortcuts {
                        AppSettingsTab::Accessibility
                    } else {
                        AppSettingsTab::General
                    });
            }
            Shortcut::OpenInstallSetup | Shortcut::OpenAbout => {
                if self.comparison_fullscreen {
                    self.exit_comparison_fullscreen(ctx);
                }
                if !self.request_page(Page::AppSettings) {
                    return;
                }
                self.settings_browser
                    .open(if action == Shortcut::OpenInstallSetup {
                        AppSettingsTab::Setup
                    } else {
                        AppSettingsTab::About
                    });
            }
            Shortcut::ZoomIn | Shortcut::ZoomOut | Shortcut::ZoomReset => {}
        }
    }

    fn can_drop_source(&self) -> bool {
        self.page == Page::Compression
            && self.queue.is_empty()
            && !self.compression_workspace_busy()
            && !self.close_dialog
            && !self.setup_close_dialog
            && !self.media_close_dialog
            && !self.close_after_stop
            && !self.error_review_open
            && self.saved_batch_review.is_none()
            && self.pending_batch_clear.is_none()
            && !self.return_ui.is_open()
    }

    fn source_and_work_set(&self) -> bool {
        !self.source_requires_choice
            && !self.settings.source.trim().is_empty()
            && !self.settings.work.trim().is_empty()
    }
    fn track_review_available(&self) -> bool {
        self.source_folder_picker.is_none()
            && !self.controller.is_busy()
            && self.queue_validation.is_none()
            && self.queue_add_pending.is_empty()
            && !self.watched_folders.queue_active()
            && !self.media_tools.work_active_except_preview()
            && !self.setup.is_busy()
            && !self.subtitle_providers.close_pending()
            && self.comparison_after_stop.is_none()
            && !self.close_after_comparison
            && !self.shutdown_countdown.is_armed()
    }
    fn is_busy(&self) -> bool {
        self.file_review.input.pending() || self.other_work_busy()
    }
    fn other_work_busy(&self) -> bool {
        self.source_folder_picker.is_some()
            || self.controller.is_busy()
            || self.queue_validation.is_some()
            || !self.queue_add_pending.is_empty()
            || self.watched_folders.queue_active()
            || self.media_tools.is_busy()
            || self.setup.is_busy()
            || self.subtitle_providers.close_pending()
            || self.comparison_after_stop.is_some()
            || self.close_after_comparison
            || self.shutdown_countdown.is_armed()
    }

    fn work_target(&self, owner: WorkOwner) -> crate::tray::WorkTarget {
        use crate::tray::WorkTarget;
        match owner {
            WorkOwner::Controller => WorkTarget::Controller(self.controller.work_generation),
            WorkOwner::MediaTools => WorkTarget::MediaTools(self.media_tools.work_generation()),
            WorkOwner::WatchFolders => {
                WorkTarget::WatchFolders(self.watched_folders.work_generation())
            }
        }
    }

    fn active_work(&self) -> Option<ActiveWork> {
        let display_only = !self.controller.is_busy()
            && self.smoke_settings_locked
            && (self.progress.work_snapshot.is_some() || self.progress.verification.is_some());
        let media_work = self.media_tools.is_busy() && !self.media_tools.preview_active();
        let owner = active_work_owner(
            self.controller.is_busy() || display_only,
            media_work,
            self.watched_folders.queue_active(),
        )?;
        let (status, can_pause, paused, pause_pending) = match owner {
            WorkOwner::Controller => (
                self.state.clone(),
                self.can_finish_current(),
                self.paused,
                self.pause_requested,
            ),
            WorkOwner::MediaTools => (
                if self.media_tools.queue_active() {
                    self.media_tools.queue_status()
                } else {
                    "Preparing Media Tools".into()
                },
                self.media_tools.queue_active(),
                self.media_tools.queue_paused(),
                self.media_tools.queue_stop_pending(),
            ),
            WorkOwner::WatchFolders => (
                self.watched_folders.queue_status(),
                true,
                self.watched_folders.queue_paused(),
                false,
            ),
        };
        Some(ActiveWork {
            owner,
            status,
            can_pause,
            paused,
            pause_pending,
            stopping: self.work_stop_owner == Some(owner)
                || (owner == WorkOwner::Controller && self.stop_requested),
            interactive: !display_only,
            concurrent_drain: owner == WorkOwner::Controller
                && self.settings.processing_mode == "concurrent",
            stop_after_title: owner == WorkOwner::MediaTools && self.media_tools.disc_processing(),
        })
    }

    fn apply_work_control(&mut self, owner: WorkOwner, control: WorkControl) {
        let Some(work) = self
            .active_work()
            .filter(|work| work.owner == owner && work.interactive)
        else {
            return;
        };
        if control != WorkControl::Stop && (!work.can_pause || work.stopping) {
            return;
        }
        if control == WorkControl::Stop {
            self.work_stop_owner = Some(owner);
        }
        match (owner, control) {
            (WorkOwner::Controller, WorkControl::Pause) => self.run_action(Action::Pause),
            (WorkOwner::Controller, WorkControl::Resume) => self.run_action(Action::Resume),
            (WorkOwner::Controller, WorkControl::Stop) => self.run_action(Action::Stop),
            (WorkOwner::MediaTools, WorkControl::Pause) => self.media_tools.pause_queue(),
            (WorkOwner::MediaTools, WorkControl::Resume) => self.media_tools.resume_queue(),
            (WorkOwner::MediaTools, WorkControl::Stop) => self.media_tools.stop(),
            (WorkOwner::WatchFolders, WorkControl::Pause) => self.watched_folders.pause_queue(),
            (WorkOwner::WatchFolders, WorkControl::Resume) => self.watched_folders.resume_queue(),
            (WorkOwner::WatchFolders, WorkControl::Stop) => self.watched_folders.stop(),
        }
    }

    fn show_work_details(&mut self, owner: WorkOwner) {
        let page = match owner {
            WorkOwner::Controller => self.controller_work_page,
            WorkOwner::MediaTools => Page::MediaTools,
            WorkOwner::WatchFolders => Page::WatchedFolders,
        };
        if !self.request_page(page) {
            return;
        }
        match page {
            Page::WatchedFolders => self.watched_folders.select_subtab(1),
            Page::AppSettings => self.settings_browser.open(AppSettingsTab::General),
            Page::Analysis => self.scroll_to_progress = true,
            _ => {
                self.tab = DetailTab::Activity;
                self.dock_scope = scope_for_page(page);
                self.app_preferences.queue_dock_collapsed = false;
            }
        }
    }

    fn active_work_strip(&mut self, ctx: &egui::Context) {
        let Some(work) = self.active_work() else {
            self.work_stop_owner = None;
            return;
        };
        if self
            .work_stop_owner
            .is_some_and(|owner| owner != work.owner)
        {
            self.work_stop_owner = None;
        }
        let mut control = None;
        let mut details = false;
        let mut rects: Vec<(&str, egui::Rect)> = Vec::new();
        egui::TopBottomPanel::top("active-work-strip")
        .show_separator_line(false)
            .frame(egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(WORKSPACE_SIDE_INSET,8)))
            .show(ctx,|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode=Some(egui::TextWrapMode::Extend);
                let label=match work.owner{WorkOwner::Controller=>"Processing",WorkOwner::MediaTools=>"Media Tools",WorkOwner::WatchFolders=>"Watch Folders"};
                ui.label(RichText::new(label).strong().color(crate::themes::current(ui.ctx()).accent));
                let cpu=self.cpu_budget_menu(ui,"active-work-cpu-budget",true);rects.push(("CPU",cpu.rect));
                let (action,probe)=work_buttons(ui,&work);control=action;
                if let Some(rect)=probe.pause_rect{rects.push(("Pause/Resume",rect));}
                if let Some(rect)=probe.stop_rect{rects.push(("Stop",rect));}
                ui.ctx().data_mut(|data|data.insert_temp(egui::Id::new("active-work-controls-probe"),(probe.pause,probe.stop)));
                let response=ui.button("Details").on_hover_text("Open the active operation's progress and results.");
                rects.push(("Details",response.rect));details=response.clicked();
            });
            ui.horizontal_wrapped(|ui| {
                if work.owner != WorkOwner::Controller {
                    ui.add(egui::Label::new(&work.status).wrap());
                    return;
                }
                if let Some(checking) = &self.progress.verification {
                    ui.label(checking.status());
                    batch_verification_progress(ui, checking, 90.0, 10.0);
                    return;
                }
                if work.paused {
                    activity_indicator(ui, true);
                } else if !work.stopping && !work.pause_pending {
                    if let Some(percent) = self.header_percent() {
                        crate::progress_ui::show(ui, percent / 100.0, 72.0, 10.0);
                    } else {
                        crate::pixel_activity::show(ui);
                    }
                }
                let phase = active_operation_label(&work, &self.progress);
                ui.add(egui::Label::new(&phase).wrap());
                if !work.paused && !work.stopping && !work.pause_pending && !self.progress.file.is_empty() {
                    let name = Path::new(&self.progress.file).file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
                    if !name.is_empty() {
                        ui.add(egui::Label::new(truncate(&name, 45)).wrap()).on_hover_text(&self.progress.file);
                    }
                }
                if let Some((remaining, total)) = self.progress.active_batch_counts(self.active_kind) {
                    ui.label(remaining_count_text(ui, remaining, total));
                }
                if let Some(finish) = self.progress.overall_finish_eta(self.analysis_progress.as_ref(), work.paused,
                    work.stopping || work.pause_pending, true, std::time::Instant::now())
                    .and_then(|eta| crate::finish_estimate::format(std::time::SystemTime::now(), eta))
                {
                    ui.add(egui::Label::new(RichText::new(finish).monospace()).wrap())
                        .on_hover_text("Local date and time based on the overall ETA. It can change and excludes future pauses.");
                } else if self.active_kind == Some(RunKind::Library) && !work.paused && !work.stopping && !work.pause_pending {
                    ui.weak("Estimating finish time");
                }
            });
        });
        let viewport = ctx.content_rect();
        let fits = !rects.is_empty()
            && rects.iter().all(|(_, rect)| {
                rect.is_finite()
                    && rect.width() > 0.0
                    && rect.height() > 0.0
                    && viewport.expand(0.5).contains_rect(*rect)
            });
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::new("active-work-controls-fit"), fits);
            data.insert_temp(
                egui::Id::new("active-work-control-rects"),
                rects
                    .into_iter()
                    .map(|(name, rect)| {
                        (
                            name.to_owned(),
                            [rect.min.x, rect.min.y, rect.max.x, rect.max.y],
                        )
                    })
                    .collect::<Vec<_>>(),
            );
        });
        if let Some(control) = control {
            self.apply_work_control(work.owner, control);
        }
        if details {
            self.show_work_details(work.owner);
        }
    }

    pub(crate) fn set_update_session(&mut self, session: crate::updates::Session) {
        if self.preferences.enabled && self.preferences.writable {
            self.updates.enable(session);
        }
    }

    pub fn set_primary_instance(&mut self, primary: Option<crate::instance::Primary>) {
        self.primary_instance = primary;
    }

    fn show_app(&mut self, ctx: &egui::Context) {
        crate::tray::restore_ui_window();
        self.tray_restore_until = Some(std::time::Instant::now() + Duration::from_millis(500));
        self.hidden_to_tray = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        if crate::tray::ui_window_minimized() != Some(false) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() {
            return;
        }
        self.pause_comparison();
        self.media_tools.stop_preview();
        // Hide the validated native window now; the viewport command is
        // retained as a fallback and keeps the renderer's state in sync.
        self.tray_restore_until = Some(std::time::Instant::now() + Duration::from_millis(100));
        self.hidden_to_tray = true;
        crate::tray::hide_ui_window();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        if let Some(test) = &mut self.gui_tray_test {
            test.hides = test.hides.saturating_add(1);
        }
    }

    /// Navigation pauses readers and sound while retaining the last picture,
    /// playhead and editable subtitle document. Processing queues are separate.
    fn schedule_worker_repaint(&self, ctx: &egui::Context) {
        // Complete channel delivery even when a worker finishes during this frame.
        let millis = if !self.comparison_player.is_idle() {
            16
        } else if self.is_busy() || self.close_after_stop || self.close_after_comparison {
            100
        } else {
            500
        };
        ctx.request_repaint_after(Duration::from_millis(millis));
    }

    fn pause_comparison(&mut self) {
        self.comparison_player.stop();
        self.comparison_playing = false;
        self.comparison_pending = false;
        self.comparison_seek_dragging = false;
    }

    fn stop_hidden_previews(&mut self) {
        let visibility = preview_visibility(self.page, self.hidden_to_tray);
        if !visibility.comparison && (self.comparison_playing || !self.comparison_player.is_idle())
        {
            self.pause_comparison();
        }
        if !visibility.media && self.media_tools.preview_active() {
            self.media_tools.stop_preview();
        }
    }

    fn hide_on_close(&self) -> bool {
        self.app_preferences.close_to_tray && self.tray.is_some() && !self.force_exit
    }
    fn handle_close_to_tray(&mut self, ctx: &egui::Context) -> bool {
        if !ctx.input(|input| input.viewport().close_requested()) || !self.hide_on_close() {
            return false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if !self.hidden_to_tray {
            self.hide_to_tray(ctx);
        }
        true
    }
    fn actual_close_requested(&self, ctx: &egui::Context) -> bool {
        ctx.input(|input| input.viewport().close_requested()) && !self.hide_on_close()
    }

    fn sync_tray(&mut self, ctx: &egui::Context) {
        let mut settling = self
            .tray_restore_until
            .is_some_and(|until| std::time::Instant::now() < until);
        // Taskbar activation can focus a stranded native window without a tray
        // command. Restore that exact foreground window; never reveal a merely
        // hidden background window because of stale egui focus/minimise flags.
        if !settling && crate::tray::foreground_window_needs_restore() {
            self.show_app(ctx);
            settling = true;
        }

        if externally_restored(
            self.hidden_to_tray,
            settling,
            if self.hidden_to_tray && !settling {
                crate::tray::ui_window_visible()
            } else {
                None
            },
        ) {
            self.hidden_to_tray = false;
            self.tray_restore_until = Some(std::time::Instant::now() + Duration::from_millis(500));
            // Windows already restored the window. Resume drawing without
            // stealing focus or issuing another show/minimise command.
            ctx.request_repaint();
        }

        if !self.tray_allowed {
            return;
        }
        if !self.app_preferences.show_notification_icon {
            self.tray = None;
            self.tray_retry = TrayRetry::default();
            self.tray_error = None;
            if self.hidden_to_tray {
                self.show_app(ctx);
            }
            return;
        }
        if self.tray.is_none() && self.tray_retry.ready(std::time::Instant::now()) {
            let repaint = ctx.clone();
            match crate::tray::Tray::new(std::sync::Arc::new(move || repaint.request_repaint())) {
                Ok(tray) => {
                    self.tray_retry = TrayRetry::default();
                    self.tray = Some(tray);
                    self.tray_error = None;
                }
                Err(error) => {
                    self.tray_error = Some(error);
                    if self.tray_retry.failures == 0 || self.hidden_to_tray {
                        self.show_app(ctx);
                    }
                    self.tray_retry.failed(std::time::Instant::now());
                }
            }
        }
        let mut actions = Vec::new();
        if let Some(tray) = &self.tray {
            let work = self.active_work();
            let state = crate::tray::TrayState {
                #[cfg(windows)]
                colours: crate::themes::current(ctx).into(),
                target: work
                    .as_ref()
                    .map(|w| self.work_target(w.owner))
                    .unwrap_or_default(),
                busy: work.is_some(),
                can_pause: work
                    .as_ref()
                    .is_some_and(|work| work.can_pause && !work.stopping),
                paused: work.as_ref().is_some_and(|work| work.paused),
                pause_pending: work.as_ref().is_some_and(|work| work.pause_pending),
                pause_mode: work.as_ref().map_or(crate::tray::PauseMode::Queue, |work| {
                    if work.stop_after_title {
                        crate::tray::PauseMode::CurrentTitle
                    } else if work.owner != WorkOwner::Controller {
                        crate::tray::PauseMode::Queue
                    } else if work.concurrent_drain {
                        crate::tray::PauseMode::ActiveVideos
                    } else {
                        crate::tray::PauseMode::CurrentVideo
                    }
                }),
                stopping: work.as_ref().is_some_and(|work| work.stopping),
                status: work.map_or_else(|| self.state.clone(), |work| work.status),
            };
            if let Err(error) = tray.update(state) {
                actions.push(crate::tray::TrayAction::Unavailable(error));
            }
            while let Some(action) = tray.try_recv() {
                actions.push(action);
            }
        }
        for action in actions {
            match action {
                crate::tray::TrayAction::ShowApp => self.show_app(ctx),
                crate::tray::TrayAction::ToggleApp => {
                    if !self.hidden_to_tray && crate::tray::ui_window_visible() == Some(true) {
                        self.hide_to_tray(ctx);
                    } else {
                        self.show_app(ctx);
                    }
                }
                crate::tray::TrayAction::Settings => {
                    if !self.theme_editor.pending()
                        && !self.theme_close_prompt
                        && !self.watched_folders.modal_pending()
                        && !self.subtitle_providers.close_pending()
                        && self.request_page(Page::AppSettings)
                        && self.comparison_fullscreen
                    {
                        self.exit_comparison_fullscreen(ctx);
                    }
                    self.show_app(ctx);
                }
                crate::tray::TrayAction::Pause(target) => {
                    if let Some(work) = self
                        .active_work()
                        .filter(|work| self.work_target(work.owner) == target)
                        && !work.paused
                        && !work.pause_pending
                    {
                        self.apply_work_control(work.owner, WorkControl::Pause);
                    }
                }
                crate::tray::TrayAction::Resume(target) => {
                    if let Some(work) = self
                        .active_work()
                        .filter(|work| self.work_target(work.owner) == target)
                        && (work.paused || (work.stop_after_title && work.pause_pending))
                    {
                        self.apply_work_control(work.owner, WorkControl::Resume);
                    }
                }
                crate::tray::TrayAction::Stop(target) => {
                    if let Some(work) = self
                        .active_work()
                        .filter(|work| self.work_target(work.owner) == target)
                    {
                        self.apply_work_control(work.owner, WorkControl::Stop);
                    }
                }
                crate::tray::TrayAction::OpenReports => self.run_action(Action::OpenReports),
                crate::tray::TrayAction::Exit => {
                    self.force_exit = true;
                    self.comparison_after_stop = None;
                    self.show_app(ctx);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                crate::tray::TrayAction::Unavailable(error) => {
                    self.tray = None;
                    self.tray_error = Some(error);
                    if self.tray_retry.failures == 0 || self.hidden_to_tray {
                        self.show_app(ctx);
                    }
                    self.tray_retry.failed(std::time::Instant::now());
                }
            }
        }
        if let Some(next) = self.tray_retry.next {
            ctx.request_repaint_after(next.saturating_duration_since(std::time::Instant::now()));
        }
        if self.app_preferences.minimise_to_tray
            && self.tray.is_some()
            && !self.hidden_to_tray
            && !self
                .tray_restore_until
                .is_some_and(|until| std::time::Instant::now() < until)
            && ctx.input(|input| input.viewport().minimized == Some(true))
            && crate::tray::ui_window_minimized() != Some(false)
        {
            self.hide_to_tray(ctx);
        }
    }

    fn persist_theme(
        &mut self,
        ctx: &egui::Context,
        editor: crate::themes::EditorState,
        previous: Vec<crate::themes::CustomTheme>,
        name: String,
    ) -> bool {
        if self.preferences.enabled && self.preferences.writable {
            self.save_preferences(true);
            if self.preferences.saved == self.preferences.observed
                && self.preferences.warning.is_none()
            {
                return true;
            }
        }
        self.app_preferences.custom_themes = previous;
        self.app_preferences.theme = name;
        self.theme_editor = editor;
        self.theme_editor.save_failed();
        ctx.request_discard("Keep the draft visible when theme persistence fails");
        crate::themes::apply_saved(
            ctx,
            &self.app_preferences.theme,
            &self.app_preferences.custom_themes,
        );
        false
    }

    fn app_settings_page(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if let Some(error) = &self.cpu_budget_error {
            ui.colored_label(ui.visuals().error_fg_color, format!("CPU Limit: {error}"));
        }
        let Some(pane) = self
            .settings_browser
            .show(ui, &self.app_preferences.accessibility)
        else {
            return;
        };
        ui.scope_builder(pane.builder(), |ui| {
            let mut scroll = egui::ScrollArea::vertical()
                .id_salt("settings-scroll")
                .min_scrolled_height(1.0)
                .auto_shrink([false, false]);
            if pane.reset {
                scroll = scroll.vertical_scroll_offset(0.0);
            }
            scroll.show(ui, |ui| {
                if pane.compact {
                    if !pane.only_match || pane.rect.height() >= 100.0 {
                        self.settings_browser
                            .compact_selector(ui, &mut self.app_preferences.accessibility);
                    }
                } else {
                    ui.heading(pane.section.title());
                }
                if !pane.compact {
                    ui.add_space(6.0);
                }
                self.settings_controls(ui, actions, pane.section, pane.reset);
            });
        });
    }

    fn settings_controls(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Vec<Action>,
        section: AppSettingsTab,
        reveal: bool,
    ) {
        use crate::settings_guide::Destination;
        let jump = self.settings_jump.take();
        match section {
            AppSettingsTab::Appearance => {
                let old = self.app_preferences.custom_themes.clone();
                let editor = self.theme_editor.clone();
                let name = self.app_preferences.theme.clone();
                crate::themes::show_preferences(
                    ui,
                    &mut self.app_preferences.theme,
                    &mut self.app_preferences.custom_themes,
                    &mut self.theme_editor,
                );
                if self.app_preferences.custom_themes != old {
                    self.persist_theme(ui.ctx(), editor, old, name);
                }
            }
            AppSettingsTab::Zoom => {
                crate::accessibility::show_appearance(
                    ui,
                    &mut self.app_preferences.accessibility,
                    reveal || jump == Some(Destination::Zoom),
                );
            }
            AppSettingsTab::SubtitleProviders => {
                self.subtitle_providers.show(ui);
            }
            AppSettingsTab::Accessibility => {
                self.accessibility
                    .show_settings(ui, &mut self.app_preferences.accessibility);
            }
            AppSettingsTab::Setup => {
                if ui
                    .add_enabled(!self.is_busy(), egui::Button::new("Open Setup Wizard"))
                    .clicked()
                {
                    self.open_welcome();
                }
                self.updates
                    .show(ui, &mut self.app_preferences.automatic_updates);
                ui.add_space(8.);
                self.media_tools.disc_settings_ui(ui);
                ui.separator();
                self.setup.show(
                    ui,
                    self.controller.is_busy()
                        || self.watched_folders.queue_active()
                        || self.media_tools.is_busy()
                        || self.shutdown_countdown.is_armed()
                        || self.close_dialog
                        || self.setup_close_dialog,
                );
            }
            AppSettingsTab::About => {
                self.updates
                    .show(ui, &mut self.app_preferences.automatic_updates);
                if crate::about::show(ui) {
                    actions.push(Action::Licences);
                }
            }
            AppSettingsTab::General => self.job_storage_settings(ui, actions),
            AppSettingsTab::Resources => card(ui, |ui| self.cpu_budget_controls(ui)),
            AppSettingsTab::Dock => card(ui, |ui| {
                egui::Grid::new("queue-dock-preferences")
                    .num_columns(2)
                    .spacing([16.0, 9.0])
                    .show(ui, |ui| {
                        ui.label("Position");
                        egui::ComboBox::from_id_salt("queue-dock-position")
                            .selected_text(if self.app_preferences.queue_dock_position == "right" {
                                "Right"
                            } else {
                                "Bottom"
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.app_preferences.queue_dock_position,
                                    "bottom".into(),
                                    "Bottom (Default)",
                                );
                                ui.selectable_value(
                                    &mut self.app_preferences.queue_dock_position,
                                    "right".into(),
                                    "Right",
                                );
                            });
                        ui.end_row();
                        ui.label("Visibility");
                        ui.add(Checkbox::new(
                            &mut self.app_preferences.queue_dock_collapsed,
                            "Collapsed",
                        ));
                        ui.end_row();
                    });
                muted(
                    ui,
                    "Starts collapsed and opens when items or results are added. Hide remains respected during ordinary progress updates. Drag the divider to set a preferred size. Position and preferred size are remembered. Compact windows use the bottom position to retain working space.",
                );
                if ui.button("Reset Dock Layout").clicked() {
                    self.app_preferences.queue_dock_position = "bottom".into();
                    self.app_preferences.queue_dock_height = 300.0;
                    self.app_preferences.queue_dock_width = 520.0;
                    self.app_preferences.queue_dock_height_manual = false;
                    self.app_preferences.queue_dock_width_manual = false;
                    self.app_preferences.queue_dock_collapsed = self.dock_row_count() == 0;
                    self.dock_layout = Default::default();
                    ui.ctx().data_mut(|data| {
                        data.remove::<egui::containers::panel::PanelState>(egui::Id::new(
                            "queue-dock-bottom",
                        ));
                        data.remove::<egui::containers::panel::PanelState>(egui::Id::new(
                            "queue-dock-right",
                        ));
                    });
                }
            }),
            AppSettingsTab::Startup => card(ui, |ui| {
                if let Some(startup) = &mut self.startup {
                    let mut enabled = startup.enabled();
                    if ui.add(Checkbox::new(&mut enabled,"Start With Windows")).on_hover_text("Open the app when this Windows account signs in. Applies to the current app location.").changed() {let _=startup.set_enabled(enabled);}
                    if let Some(error) = startup.error() {
                        ui.colored_label(ui.visuals().warn_fg_color, error);
                    }
                    if startup.error().is_some()
                        && ui.small_button("Refresh Startup Status").clicked()
                    {
                        *startup = crate::startup::Startup::load();
                    }
                } else {
                    ui.add_enabled(false, Checkbox::new(&mut false, "Start With Windows"));
                }
                muted(
                    ui,
                    "Saved compression batches wait for Resume Batch after reopening. Enabled automatic watched-folder profiles can process new media while the app is open.",
                );
                muted(
                    ui,
                    "Windows Startup Apps can also disable automatic launch. Moving the app can require updating its startup registration.",
                );
                ui.separator();
                if jump == Some(Destination::Instances) {
                    ui.scroll_to_cursor(Some(egui::Align::TOP));
                }
                ui.add(Checkbox::new(&mut self.app_preferences.allow_multiple_instances,"Allow Multiple Instances")).on_hover_text("Allow separate application windows on new launches. Off by default. Existing windows stay open. Windows share saved preferences; the last saved choices apply to new launches. Shared recovery locks still prevent concurrent changes to saved batches.");
                if ui
                    .add(Checkbox::new(
                        &mut self.app_preferences.show_notification_icon,
                        "Show Notification-Area Icon",
                    ))
                    .changed()
                {
                    self.tray_retry = TrayRetry::default();
                }
                ui.add_enabled_ui(self.app_preferences.show_notification_icon,|ui|{
                ui.add(Checkbox::new(&mut self.app_preferences.minimise_to_tray,"Minimise To Notification Area"));
                ui.add(Checkbox::new(&mut self.app_preferences.close_to_tray,"Hide to notification area when clicking X"))
                    .on_hover_text("Closing the window hides it in the notification area and keeps work running. Use Show EncBy to restore it, or Exit to close safely.")
                    .on_disabled_hover_text("Enable Show Notification-Area Icon first so the hidden window can be restored.");
            });
                muted(
                    ui,
                    "Click the icon to hide or restore the window. Right-click for Show EncBy, App Settings, Open Job Reports and Exit. Pause and stop commands depend on the active job.",
                );
                muted(
                    ui,
                    "Minimise and close keep their existing behaviour until these options are enabled. Exit in the icon menu uses the safe-close flow for active work.",
                );
                if let Some(error) = &self.tray_error {
                    ui.colored_label(ui.visuals().warn_fg_color, error);
                    if ui.button("Retry Notification Icon").clicked() {
                        self.tray_retry = TrayRetry::default();
                    }
                } else if self.tray.is_some() {
                    ui.colored_label(
                        crate::themes::current(ui.ctx()).accent,
                        "Notification icon is active. Windows may put it in the hidden-icons menu.",
                    );
                }
            }),
            AppSettingsTab::Sound => card(ui, |ui| {
                self.completion_sound
                    .show(ui, &mut self.app_preferences.completion_sound)
            }),
            AppSettingsTab::Power => card(ui, |ui| {
                ui.add(Checkbox::new(&mut self.app_preferences.prevent_sleep,"Prevent Sleep While Processing (Recommended)"))
                .on_hover_text("Keep Windows awake during active media work and restoration. The screen may turn off. Normal sleep behaviour resumes when work stops, finishes or pauses safely.");
                muted(
                    ui,
                    "Use Shut down when done in the queue bar, footer or compact Power menu.",
                );
                muted(
                    ui,
                    "Shutdown is off by default and is not saved between sessions. Finished batches include safely retained or restored failed items. A 60-second countdown allows cancellation. Windows may block shutdown for unsaved work.",
                );
                muted(
                    ui,
                    "Continuous watched-folder monitoring does not trigger shutdown.",
                );
                if let Some(error) = &self.power_error {
                    ui.colored_label(ui.visuals().warn_fg_color, error);
                }
            }),
            AppSettingsTab::Preferences => card(ui, |ui| {
                ui.label("Job storage, compression controls, installer choices and notification-area settings are saved locally. Source and output selections are remembered only when their Remember This Location checkbox is ticked.");
                ui.label("Reopening offers saved compression batches for review and continuation. Resume Batch restores saved progress before continuing. Enabled automatic watched-folder profiles run while the app is open.");
            }),
        }
    }

    fn global_header(&mut self, ctx: &egui::Context) {
        let frame = egui::Frame::side_top_panel(&ctx.style())
            .inner_margin(egui::Margin::symmetric(WORKSPACE_SIDE_INSET, 10));
        let header = egui::TopBottomPanel::top("header")
            .show_separator_line(false)
            .frame(frame)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if compact_header(ctx) && !self.comparison_fullscreen {
                        use crate::accessibility::{TOP_TAB_LABELS, TOP_TAB_ORDER};
                        if !self.display_off.is_pending() {
                            let width = (ui.available_width()
                                - button_width(
                                    ui,
                                    if self.shutdown_after_completion {
                                        "Power · On"
                                    } else {
                                        "Power"
                                    },
                                )
                                - ui.spacing().item_spacing.x)
                                .clamp(65.0, 235.0);
                            let label = TOP_PAGES
                                .iter()
                                .position(|&page| page == self.page)
                                .map(|i| TOP_TAB_LABELS[i])
                                .unwrap_or("Pages");
                            egui::ComboBox::from_id_salt("compact-page")
                                .width(width)
                                .truncate()
                                .selected_text(label)
                                .show_ui(ui, |ui| {
                                    for index in TOP_TAB_ORDER {
                                        if ui
                                            .selectable_label(
                                                self.page == TOP_PAGES[index],
                                                TOP_TAB_LABELS[index],
                                            )
                                            .clicked()
                                        {
                                            self.request_page(TOP_PAGES[index]);
                                        }
                                    }
                                });
                            ui.menu_button(
                                if self.shutdown_after_completion {
                                    "Power · On"
                                } else {
                                    "Power"
                                },
                                |ui| {
                                    if !self.shutdown_countdown.is_armed() {
                                        self.shutdown_control(ui);
                                    }
                                    let (response, error) =
                                        display_off_control(ui, &mut self.display_off);
                                    if let Some(error) = error {
                                        self.display_off_error = Some(error);
                                    }
                                    if response.clicked() {
                                        ui.close();
                                    }
                                },
                            );
                            return;
                        }
                    }
                    if !self.comparison_fullscreen
                        && !compact_header(ctx)
                        && let Some(page) =
                            header_navigation(ui, self.page, &self.app_preferences.accessibility)
                    {
                        self.request_page(page);
                    }
                    let (displays, error) = display_off_control(ui, &mut self.display_off);
                    if let Some(error) = error {
                        self.display_off_error = Some(error);
                    }
                    ctx.data_mut(|data| {
                        data.insert_temp(egui::Id::new("display-off-control-rect"), displays.rect);
                        data.insert_temp(
                            egui::Id::new("display-off-control-enabled"),
                            displays.enabled(),
                        );
                    });
                });
                // Keep cancellation above dialogs and process it before sync_power checks the deadline.
                if self.shutdown_countdown.is_armed() {
                    ui.horizontal_wrapped(|ui| {
                        self.shutdown_control(ui);
                        ui.label("Work complete. Your PC will shut down when the countdown ends.");
                    });
                }
                if let Some(error) = self.display_off_error.clone() {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                        if ui.small_button("Dismiss").clicked() {
                            self.display_off_error = None;
                        }
                    });
                }
            });
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::new("global-header-rect"), header.response.rect)
        });
    }

    fn sync_display_off(&mut self, ctx: &egui::Context) {
        if !self.automation_enabled {
            return;
        }
        if self.force_exit || self.actual_close_requested(ctx) {
            self.display_off.cancel();
            return;
        }
        if self.display_off.is_pending() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.display_off.take_due(std::time::Instant::now()) {
            match crate::power::request_display_off() {
                Ok(()) => {
                    self.display_off_error = None;
                    self.log("Display sleep requested; processing continues.");
                }
                Err(error) => {
                    self.log(format!("Display power: {error}"));
                    self.display_off_error = Some(error);
                }
            }
        }
    }

    fn ensure_shutdown_safe(&mut self) -> Result<(), String> {
        if self.theme_editor.dirty(&self.app_preferences.custom_themes) {
            return Err("Automatic shutdown cancelled. Save or discard the theme in App Settings > Themes & Colours.".into());
        }
        if self.watched_folders.shutdown_blocked() {
            return Err(
                "Automatic shutdown cancelled. Check unsaved Watch Folders changes.".into(),
            );
        }
        if self.subtitle_providers.has_unsaved_changes() || self.subtitle_providers.close_pending()
        {
            return Err("Automatic shutdown cancelled. Save or discard subtitle provider edits in App Settings.".into());
        }
        self.media_tools
            .save_draft()
            .map_err(|err| format!("Automatic shutdown cancelled. Check the subtitle draft. {err}"))
    }
    fn arm_completion_shutdown(&mut self, owner: WorkOwner) -> Result<(), String> {
        self.ensure_shutdown_safe()?;
        self.completion_shutdown.arm(
            &mut self.shutdown_countdown,
            std::time::Instant::now(),
            owner,
        )
    }
    fn sync_power(&mut self, ctx: &egui::Context) {
        if self.force_exit || self.actual_close_requested(ctx) {
            self.shutdown_countdown.cancel();
            self.shutdown_after_completion = false;
        } else if self.shutdown_countdown.is_armed()
            && ctx.input(|input| input.viewport().close_requested())
        {
            self.shutdown_countdown.cancel();
        }
        let restoring =
            self.controller.is_busy() && self.progress.phase.eq_ignore_ascii_case("Restore");
        let required = self.automation_enabled
            && self.app_preferences.prevent_sleep
            && ((self.controller.is_busy() && !self.paused)
                || self.media_tools.keep_awake()
                || self.watched_folders.keep_awake()
                || restoring
                || self.shutdown_countdown.is_armed());
        match self.power_guard.set_required(required) {
            Ok(()) => self.power_error = None,
            Err(error) => {
                if self.power_error.as_ref() != Some(&error) {
                    self.log(format!("Power setting: {error}"));
                }
                self.power_error = Some(error);
            }
        }
        if self.shutdown_countdown.is_armed() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let other_work = self.watched_folders.queue_active()
            || self.setup.is_busy()
            || !self.comparison_player.is_idle()
            || self.subtitle_providers.close_pending();
        let (owner_busy, other_busy) = shutdown_work_state(
            self.completion_shutdown.owner,
            self.controller.is_busy(),
            self.media_tools.queue_active(),
            self.media_tools.auxiliary_work_active(),
            other_work,
        );
        if self.shutdown_countdown.is_armed() {
            if let Err(reason) = self.ensure_shutdown_safe() {
                self.completion_shutdown
                    .cancel(&mut self.shutdown_countdown);
                self.state = reason;
                self.log(self.state.clone());
                return;
            } else if self.watched_folders.shutdown_pending()
                && !other_busy
                && !owner_busy
                && !self.completion_shutdown.blocks(self.error.as_deref())
            {
                return;
            }
        }
        if self.completion_shutdown.take_due(
            &mut self.shutdown_countdown,
            self.error.as_deref(),
            owner_busy,
            other_busy,
            std::time::Instant::now(),
        ) {
            if self.automation_enabled {
                if crate::instance::other_application_window() {
                    self.log("Automatic shutdown cancelled because another EncBy window is open.");
                    self.state =
                        "Automatic shutdown cancelled: another EncBy window is open".into();
                } else if let Err(error) = crate::power::request_shutdown() {
                    self.fail(error);
                }
            } else {
                self.log("Shutdown was suppressed for isolated verification.");
            }
        }
    }

    fn settings_panel(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if self.page != Page::Compression {
            return;
        }
        ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::new("compression-sidebar-probe"),
                SidebarProbe::default(),
            )
        });
        // Give a narrow window its own temporary choice. Restoring the window
        // must also restore the user's normal workspace preference.
        let compact = ctx.available_rect().width() < 640.0;
        let compact_id = egui::Id::new("compact-compression-sidebar");
        let collapsed = if compact {
            ctx.data(|data| data.get_temp::<bool>(compact_id))
                .unwrap_or(true)
        } else {
            self.app_preferences.compression_sidebar_collapsed
        };
        let next_collapsed = show_compression_sidebar(ctx, collapsed, |ui| {
            let editable = !self.is_busy() && !self.close_dialog && !self.smoke_settings_locked;
            let retained = (!editable).then(|| self.settings.clone());
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            let mut scroll = egui::ScrollArea::vertical();
            if std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_some()
                && let Some(offset) = std::env::var("VIDEO_COMPRESSION_SIDEBAR_SCROLL")
                    .ok()
                    .and_then(|v| v.parse::<f32>().ok())
                    .filter(|v| v.is_finite())
            {
                scroll = scroll.vertical_scroll_offset(offset.clamp(0.0, 3000.0));
            }
            scroll.show(ui,|ui|{
                sidebar_group_with_default(ui,"Files & folders","","compression-locations-settings",true,|ui|{
                sidebar_section(ui,"Source");
                location_picker(ui,&mut self.settings.source,"Choose a source",editable,|ui|source_selection_menu(ui,actions));
                let remember=ui.add_enabled(self.explicit_sources.is_none(),Checkbox::new(&mut self.app_preferences.remember_source,"Remember source"))
                    .on_hover_text("Restore this source when reopening.")
                    .on_disabled_hover_text("Multiple selections apply to this session. Saved batches retain their video list.");
                remember.widget_info(||egui::WidgetInfo::selected(egui::WidgetType::Checkbox,remember.enabled(),self.app_preferences.remember_source,"Remember source location"));
                if self.source_requires_choice{ui.weak("Choose the source again.");}
                if let Some(sources)=&self.explicit_sources { crate::ui_help::selected_sources(ui, sources); }
                if !self.settings.replace_originals{
                    sidebar_section(ui,"Destination");
                    if location_picker(ui,&mut self.settings.output,"Choose an output folder",editable,|ui|{
                        if ui.button("Folder…").clicked(){actions.push(Action::BrowseOutput);ui.close();}
                    })&& self.settings.output_scope!="selected-folders" {self.settings.output_scope="source-root".into();}
                    let remember=ui.add(Checkbox::new(&mut self.app_preferences.remember_output,"Remember destination")).on_hover_text("Restore this output location after reopening. Unticked locations are used for this session only.");
                    remember.widget_info(||egui::WidgetInfo::selected(egui::WidgetType::Checkbox,true,self.app_preferences.remember_output,"Remember destination location"));
                    if let Some(message)=new_copy_destination_message(&self.settings){ui.weak(message);}
                }
                sidebar_section(ui,"File handling");
                let mut handling=if !self.settings.replace_originals{2}else if self.settings.move_originals{0}else{1};
                ui.add_enabled_ui(editable,|ui|{
                    egui::ComboBox::from_id_salt("handling").selected_text(handling_short(handling)).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                        for mode in [2, 0, 1] {
                            ui.selectable_value(&mut handling, mode, handling_short(mode))
                                .on_hover_text(handling_help(mode));
                        }
                    }).response.on_hover_text(handling_help(handling));
                });
                self.settings.replace_originals=handling!=2;self.settings.move_originals=handling==0;
                if self.settings.replace_originals {
                    let source = self.settings.source.trim();
                    let destination = if source.is_empty() { "Source folder" } else { source };
                    ui.weak("Replaces the original in its folder after verification.")
                        .on_hover_text(format!("Destination: {destination}\n{}",handling_help(handling)));
                }
                });
                let encoding = sidebar_encoding_summary(&self.settings);
                sidebar_group(ui,"Encoding",&encoding,"compression-video-settings",|ui|{
                    setting_heading(ui,"Container","","A container holds the selected video codec and retained tracks. Matroska is flexible; MP4 has wider player compatibility. Existing unsupported tracks cause a safe failure.");
                    ui.add_enabled_ui(editable,|ui|{
                        egui::ComboBox::from_id_salt("sidebar-output-container").selected_text(match self.settings.container.as_str(){"mkv"=>"Matroska (.mkv)","mp4"=>"MP4 (.mp4)",_=>"Keep Original"}).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                            ui.selectable_value(&mut self.settings.container,"original".into(),"Keep Original");ui.selectable_value(&mut self.settings.container,"mkv".into(),"Matroska (.mkv)");ui.selectable_value(&mut self.settings.container,"mp4".into(),"MP4 (.mp4)");
                        });
                    });
                    setting_heading(ui,"Resolution","","Maximum output height. Smaller sources are not enlarged; aspect ratio is preserved.");
                    ui.add_enabled_ui(editable,|ui|{
                        egui::ComboBox::from_id_salt("output-max-height").selected_text(resolution_label(self.settings.max_height)).width(ui.available_width()).wrap().show_ui(ui,|ui|{for height in[0,2160,1440,1080,720,480]{ui.selectable_value(&mut self.settings.max_height,height,resolution_label(height));}});
                    });
                    setting_heading(ui,"Frame Rate","","Keep Original preserves source timing. A maximum reduces faster progressive video without increasing slower sources. Interlaced footage requires review.");
                    ui.add_enabled_ui(editable,|ui|{
                        egui::ComboBox::from_id_salt("maximum-frame-rate").selected_text(crate::model::frame_rate_label(&self.settings.max_frame_rate)).width(ui.available_width()).wrap().show_ui(ui,|ui|{for &(value,label)in crate::model::FRAME_RATE_OPTIONS{ui.selectable_value(&mut self.settings.max_frame_rate,value.into(),label);}});
                    });
                    self.encoding_controls(ui,editable);
                    egui::CollapsingHeader::new("Profiles").id_salt("compression-encoding-profiles").show(ui,|ui|self.encoding_profiles_ui(ui,editable));
                });
                let mode = if self.settings.processing_mode=="concurrent" {
                    format!("Up to {} at once",self.settings.max_concurrent_files)
                } else { "Sequential".to_owned() };
                let processing = format!("{mode} · {}% min. saving",self.settings.min_saving_percent);
                sidebar_group(ui,"Processing",&processing,"compression-processing-settings",|ui|{
                    setting_heading(ui,"Mode","","Sequential finishes one video at a time. Concurrent runs a bounded number of independent videos. The CPU budget is shared by all processing tools.");
                    ui.add_enabled_ui(editable,|ui|{
                        egui::ComboBox::from_id_salt("processing-mode").selected_text(if self.settings.processing_mode=="concurrent"{"Concurrent"}else{"Sequential"}).width(ui.available_width()).wrap().show_ui(ui,|ui|{ui.selectable_value(&mut self.settings.processing_mode,"sequential".into(),"Sequential");ui.selectable_value(&mut self.settings.processing_mode,"concurrent".into(),"Concurrent");});
                        if self.settings.processing_mode=="concurrent"{ui.horizontal_wrapped(|ui|{ui.label("Active Video Limit");ui.add(egui::DragValue::new(&mut self.settings.max_concurrent_files).range(2..=4));});}
                        ui.add(Checkbox::new(&mut self.settings.open_when_done,"Open Result Folder"));
                        ui.horizontal_wrapped(|ui|{crate::ui_help::label(ui,"minimum-saving-help","Minimum Saving","Required size reduction for re-encoded videos. Below-threshold results keep or restore the original. A container-only conversion can be similar in size.");ui.add(egui::DragValue::new(&mut self.settings.min_saving_percent).range(0.0..=99.9).suffix("%"));});
                    });
                });
                ui.add_space(10.0);
            });
            if let Some(settings) = retained {
                self.settings = settings;
            }
        });
        if compact {
            ctx.data_mut(|data| data.insert_temp(compact_id, next_collapsed));
        } else {
            self.app_preferences.compression_sidebar_collapsed = next_collapsed;
        }
    }

    fn encoding_controls(&mut self, ui: &mut egui::Ui, editable: bool) {
        let start = ui.cursor().min;
        let right = ui.max_rect().right();
        let smoke_open = ui
            .ctx()
            .data(|data| data.get_temp::<bool>(egui::Id::new("encoding-smoke-open")))
            .unwrap_or(false);
        ui.add_enabled_ui(editable,|ui|{
            setting_heading(ui,"Codec","","H.264 provides the widest playback compatibility. HEVC usually saves more space with slower software encoding. AV1 can be more efficient but needs newer players and can be much slower on the CPU. Compare a sample at the intended playback resolution.");
            egui::ComboBox::from_id_salt("encoding-codec").selected_text(match self.settings.advanced_encoding.video_codec.as_str(){"h264"=>"H.264 · Compatibility","av1"=>"AV1 · Smaller Output",_=>"HEVC · Balanced"}).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                for (key,label) in [("h264","H.264 · Compatibility"),("hevc","HEVC · Balanced"),("av1","AV1 · Smaller Output")] {ui.selectable_value(&mut self.settings.advanced_encoding.video_codec,key.into(),label);}
            });
            setting_heading(ui,"Encoder","","CPU encoding generally offers better compression efficiency at the same visual quality. GPU encoding is usually faster and leaves more CPU time available, but may produce larger output. Support depends on the installed hardware, driver and runtime tools; the selected combination is tested before source media is moved.");
            egui::ComboBox::from_id_salt("video-encoder").selected_text(match self.settings.encoder.as_str(){"nvidia"=>"NVIDIA GPU · NVENC","intel"=>"Intel GPU · Quick Sync","amd"=>"AMD GPU · AMF",_=>"CPU · Software"}).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                for (key,label) in [("cpu","CPU · Software"),("nvidia","NVIDIA GPU · NVENC"),("intel","Intel GPU · Quick Sync"),("amd","AMD GPU · AMF")] {ui.selectable_value(&mut self.settings.encoder,key.into(),label);}
            });
            ui.add(Checkbox::new(&mut self.settings.include_efficient_codecs,"Re-encode HEVC / AV1")).on_hover_text("Allow further compression of HEVC or AV1. With Matroska selected, compatible MP4 tracks can be copied directly. Changes such as resizing or audio conversion require encoding.");
            if ui.add(Checkbox::new(&mut self.settings.omit_auxiliary_data_tracks, "Omit Auxiliary Data Tracks"))
                .on_hover_text("Omit data tracks that can contain timecode or camera metadata. Check a video skipped solely for data tracks to include it in the next run.").changed() {
                self.invalidate_queue_cache();
            }
            if self.settings.advanced_encoding.rate_control=="quality" {
                let gpu=self.settings.encoder!="cpu";
                let quality=if gpu {&mut self.settings.gpu_quality}else{&mut self.settings.crf};
                setting_heading(ui,"Quality",&format!("{} {}",if gpu {"CQ"}else{"CRF"},quality),"Lower values retain more detail and normally produce larger output. The number is an encoder-specific target, not a percentage of retained quality. Values cannot be compared directly between codecs or CPU and GPU encoders.");
                ui.scope(|ui|{ui.spacing_mut().slider_width=(ui.available_width()-4.0).max(80.0);ui.add(egui::Slider::new(quality,if gpu {0..=51}else{18..=28}).clamping(egui::SliderClamping::Edits).show_value(false)).on_hover_text("Lower: higher quality and larger output. Higher: stronger compression and more detail loss. Review a sample when changing codec or encoder.");});
            } else {
                ui.horizontal_wrapped(|ui|{ui.label("Video Bitrate");ui.add(egui::DragValue::new(&mut self.settings.advanced_encoding.video_bitrate_kbps).range(100..=200_000).speed(50).suffix(" kbit/s")).on_hover_text("Average video bitrate target. Audio, subtitles and container overhead add to the final size. Very low values can visibly damage the picture.");});
            }
            if self.settings.encoder=="nvidia" {
                let mut effort=self.settings.gpu_preset.strip_prefix('p').and_then(|value|value.parse::<u8>().ok()).unwrap_or(6).clamp(1,7);
                setting_heading(ui,"Effort",&self.settings.gpu_preset,"P1 favours speed; P7 spends more work on compression efficiency. These presets differ from software encoder speed presets.");
                let changed=ui.scope(|ui|{ui.spacing_mut().slider_width=(ui.available_width()-4.0).max(80.0);ui.add(egui::Slider::new(&mut effort,1..=7).show_value(false)).changed()}).inner;
                if changed{self.settings.gpu_preset=format!("p{effort}");}
            } else if self.settings.encoder=="cpu" {
                let mut speed=speed_index(&self.settings.preset);
                setting_heading(ui,"Speed",&self.settings.preset,"Slower software presets usually improve compression efficiency and take longer. CPU AV1 can take substantially longer than HEVC or H.264. This does not change playback speed.");
                let changed=ui.scope(|ui|{ui.spacing_mut().slider_width=(ui.available_width()-4.0).max(80.0);ui.add(egui::Slider::new(&mut speed,0..=4).show_value(false)).on_hover_text(speed_expectation(speed)).changed()}).inner;
                if changed{self.settings.preset=["veryfast","fast","medium","slow","slower"][speed].into();}
            } else {ui.weak("Speed: Automatic").on_hover_text("The hardware driver's default effort is used for this encoder. No unsupported speed control is applied.");}
            if self.settings.encoder!="cpu" || self.settings.advanced_encoding.video_codec!="h264" || self.settings.advanced_encoding.rate_control!="bitrate" {self.settings.advanced_encoding.multipass=false;}
            egui::CollapsingHeader::new("Rate Control").id_salt("advanced-rate-control").default_open(smoke_open).show(ui,|ui|{
                egui::ComboBox::from_id_salt("encoding-rate-control").selected_text(if self.settings.advanced_encoding.rate_control=="bitrate" {"Average Bitrate"}else{"Constant Quality (Recommended)"}).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                    ui.selectable_value(&mut self.settings.advanced_encoding.rate_control,"quality".into(),"Constant Quality (Recommended)");
                    ui.selectable_value(&mut self.settings.advanced_encoding.rate_control,"bitrate".into(),"Average Bitrate");
                });
                let supported=self.settings.encoder=="cpu" && self.settings.advanced_encoding.video_codec=="h264" && self.settings.advanced_encoding.rate_control=="bitrate";
                ui.add_enabled(supported,Checkbox::new(&mut self.settings.advanced_encoding.multipass,"Two-pass Encoding")).on_hover_text("Available for CPU H.264 with average bitrate. A first analysis pass can improve distribution of the bitrate, at the cost of extra processing time.");
                if !supported {self.settings.advanced_encoding.multipass=false;}
            });
            egui::CollapsingHeader::new("Audio").id_salt("compression-audio-options").default_open(smoke_open).show(ui,|ui|{
                egui::ComboBox::from_id_salt("compression-audio-mode").selected_text(match self.settings.advanced_encoding.audio_mode.as_str(){"aac"=>"AAC · Compatibility","opus"=>"Opus · Efficient",_=>"Passthrough (Recommended)"}).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                    for (key,label) in [("copy","Passthrough (Recommended)"),("aac","AAC · Compatibility"),("opus","Opus · Efficient")] {ui.selectable_value(&mut self.settings.advanced_encoding.audio_mode,key.into(),label);}
                }).response.on_hover_text("Passthrough copies audio without a generation of quality loss. AAC offers wide player support. Opus is efficient but requires a compatible container and player.");
                if self.settings.advanced_encoding.audio_mode=="copy" {self.settings.advanced_encoding.audio_channels="original".into();}
                if self.settings.advanced_encoding.audio_mode!="copy" {
                    ui.horizontal_wrapped(|ui|{ui.label("Bitrate");ui.add(egui::DragValue::new(&mut self.settings.advanced_encoding.audio_bitrate_kbps).range(32..=512).suffix(" kbit/s"));});
                    egui::ComboBox::from_id_salt("compression-audio-channels").selected_text(match self.settings.advanced_encoding.audio_channels.as_str(){"stereo"=>"Stereo","mono"=>"Mono",_=>"Keep Channels"}).width(ui.available_width()).show_ui(ui,|ui|{
                        for (key,label) in [("original","Keep Channels"),("stereo","Stereo"),("mono","Mono")] {ui.selectable_value(&mut self.settings.advanced_encoding.audio_channels,key.into(),label);}
                    });
                }
            });
            egui::CollapsingHeader::new("Picture Adjustments").id_salt("compression-picture-options").default_open(smoke_open).show(ui,|ui|{
                ui.weak("Crop (pixels)").on_hover_text("Remove an even number of pixels from each edge. Source dimensions are checked before processing. Leave all edges at zero to retain the full picture.");
                egui::Grid::new("compression-crop-grid").num_columns(2).show(ui,|ui|{
                    for (label,value) in [("Top",&mut self.settings.advanced_encoding.crop_top),("Bottom",&mut self.settings.advanced_encoding.crop_bottom),("Left",&mut self.settings.advanced_encoding.crop_left),("Right",&mut self.settings.advanced_encoding.crop_right)] {
                        ui.label(label);ui.add(egui::DragValue::new(value).range(0..=8192).speed(2).max_decimals(0)).on_hover_text("Even pixels only. Invalid crop values are rejected before processing.");ui.end_row();
                    }
                });
                ui.add(Checkbox::new(&mut self.settings.advanced_encoding.deinterlace,"Deinterlace")).on_hover_text("Convert interlaced footage to progressive frames. Enable only for interlaced sources; unnecessary processing can soften the picture.");
                egui::ComboBox::from_id_salt("compression-denoise").selected_text(match self.settings.advanced_encoding.denoise.as_str(){"light"=>"Noise Reduction: Light","medium"=>"Noise Reduction: Medium",_=>"Noise Reduction: Off"}).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                    for (key,label) in [("none","Noise Reduction: Off"),("light","Noise Reduction: Light"),("medium","Noise Reduction: Medium")] {ui.selectable_value(&mut self.settings.advanced_encoding.denoise,key.into(),label);}
                }).response.on_hover_text("Can improve compressibility of noisy footage, but may remove grain and fine detail. Off retains the original texture.");
            });
            if let Err(error)=self.settings.validate_encoding() {ui.colored_label(ui.visuals().warn_fg_color,error);}
        });
        let rect =
            egui::Rect::from_min_max(start, egui::pos2(ui.min_rect().right(), ui.cursor().min.y));
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new("encoding-controls-rect"), rect);
            data.insert_temp(
                egui::Id::new("encoding-controls-fit"),
                rect.right() <= right + 1.0,
            );
        });
    }

    fn encoding_profiles_ui(&mut self, ui: &mut egui::Ui, editable: bool) {
        let start = ui.cursor().min;
        let right = ui.max_rect().right();
        let mut profiles = crate::encoding_profiles::built_ins();
        profiles.extend(self.app_preferences.encoding_profiles.clone());
        let selected = profiles
            .iter()
            .find(|profile| profile.id == self.encoding_profile_selected)
            .cloned();
        ui.add_enabled_ui(editable,|ui|{
            egui::ComboBox::from_id_salt("encoding-profile-selector").selected_text(selected.as_ref().map(|profile|profile.name.as_str()).unwrap_or("Choose Profile")).width(ui.available_width()).wrap().show_ui(ui,|ui|{
                for profile in &profiles {
                    let label=if profile.id.starts_with("builtin-"){format!("{} (Built-in)",profile.name)}else{profile.name.clone()};
                    if ui.selectable_value(&mut self.encoding_profile_selected,profile.id.clone(),label).clicked(){self.encoding_profile_name=profile.name.clone();self.encoding_profile_message=None;}
                }
            });
            ui.horizontal_wrapped(|ui|{
                if ui.add_enabled(selected.is_some(),egui::Button::new("Apply")).on_hover_text("Apply encoding options. Locations, transfer policy, storage limits and queue selection are retained.").clicked() {
                    self.encoding_profile_message=Some(match selected.as_ref().unwrap().options.apply(&mut self.settings){Ok(())=>"Encoding profile applied.".into(),Err(error)=>error});
                }
                if ui.add_enabled(!self.app_preferences.encoding_profiles.is_empty(),egui::Button::new("Export")).on_hover_text("Export the custom profile library. Locations, credentials and job history are excluded.").clicked()
                    && let Some(path)=rfd::FileDialog::new().add_filter("Encoding profiles",&["json"]).set_file_name("encoding-profiles-en-GB.json").save_file() {
                        let result=crate::encoding_profiles::export(&self.app_preferences.encoding_profiles).and_then(|bytes|crate::preferences::save_document_bytes(&path,&bytes,crate::encoding_profiles::MAX_DOCUMENT_BYTES,|_|Ok(())));
                        self.encoding_profile_message=Some(match result {Ok(())=>"Custom profiles exported.".into(),Err(error)=>error});
                    }
                if ui.button("Import").on_hover_text("Import validated encoding profiles. Existing profiles are updated only when their stable identifier matches.").clicked()
                    && let Some(path)=rfd::FileDialog::new().add_filter("Encoding profiles",&["json"]).pick_file() {
                        let result=crate::preferences::read_document_bytes(&path,crate::encoding_profiles::MAX_DOCUMENT_BYTES)
                            .and_then(|bytes|bytes.ok_or("The selected profile document is unavailable.".into()))
                            .and_then(|bytes|crate::encoding_profiles::import(&bytes))
                            .and_then(|profiles|crate::encoding_profiles::merge(&self.app_preferences.encoding_profiles,profiles));
                        self.encoding_profile_message=Some(match result {Ok(profiles)=>{self.app_preferences.encoding_profiles=profiles;"Profiles imported.".into()},Err(error)=>error});
                    }
            });
            let name_label=ui.label("Profile Name");
            ui.add(egui::TextEdit::singleline(&mut self.encoding_profile_name).char_limit(64).desired_width(f32::INFINITY)).labelled_by(name_label.id);
            ui.horizontal_wrapped(|ui|{
                if ui.button("Save New").on_hover_text("Create a new named profile from the current encoding options. Existing profiles are retained.").clicked() {
                    let result=crate::encoding_profiles::EncodingProfile::create(&self.encoding_profile_name,&self.settings).and_then(|profile|{
                        let mut next=self.app_preferences.encoding_profiles.clone();next.push(profile.clone());crate::encoding_profiles::validate_profiles(&next)?;Ok((profile.id,next))
                    });
                    self.encoding_profile_message=Some(match result {Ok((id,profiles))=>{self.encoding_profile_selected=id;self.app_preferences.encoding_profiles=profiles;"Profile saved.".into()},Err(error)=>error});
                }
                let custom=self.app_preferences.encoding_profiles.iter().position(|profile|profile.id==self.encoding_profile_selected);
                if ui.add_enabled(custom.is_some(),egui::Button::new("Rename")).clicked() {
                    let mut next=self.app_preferences.encoding_profiles.clone();next[custom.unwrap()].name=self.encoding_profile_name.trim().into();
                    self.encoding_profile_message=Some(match crate::encoding_profiles::validate_profiles(&next){Ok(())=>{self.app_preferences.encoding_profiles=next;"Profile renamed.".into()},Err(error)=>error});
                }
                if ui.add_enabled(custom.is_some(),egui::Button::new("Delete")).on_hover_text("Remove the selected custom profile. Active settings and queued jobs are retained.").clicked() {
                    self.app_preferences.encoding_profiles.remove(custom.unwrap());self.encoding_profile_selected.clear();self.encoding_profile_name.clear();self.encoding_profile_message=Some("Profile removed.".into());
                }
            });
        });
        if let Some(message) = &self.encoding_profile_message {
            ui.weak(message);
        }
        let rect =
            egui::Rect::from_min_max(start, egui::pos2(ui.min_rect().right(), ui.cursor().min.y));
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new("encoding-profiles-rect"), rect);
            data.insert_temp(
                egui::Id::new("encoding-profiles-fit"),
                rect.right() <= right + 1.0,
            );
        });
    }

    fn job_storage_settings(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let editable = !self.is_busy()
            && !self.media_tools.keep_awake()
            && !self.comparison_playing
            && !self.close_dialog;
        card(ui, |ui| {
            ui.add_enabled_ui(editable,|ui|{
                    ui.label(RichText::new("Job Storage Location").strong());
                    ui.horizontal_wrapped(|ui| {
                        let field_width = crate::ui_help::location_field_width(ui, &["Browse", "Use Default"], 100.0);
                        ui.add(egui::TextEdit::singleline(&mut self.settings.work).desired_width(field_width));
                        if ui.button("Browse").on_hover_text("Choose a local fixed-drive folder, separate from source and output.").clicked() {
                            actions.push(Action::BrowseWork);
                        }
                        if ui.button("Use Default").on_hover_text("Use a dedicated Job Storage folder beside the application. Source and output folders must remain outside it.").clicked() {
                            actions.push(Action::UseAppFolder);
                        }
                    });
                    ui.weak("Changing this location does not move existing jobs.").on_hover_text("Select the previous location to resume pending recovery. Existing job data remains in its original location.");
                    egui::CollapsingHeader::new("Space Limits").id_salt("app-storage-limits").default_open(false).open(crate::settings_browser::reveal(ui,"Space Limits")).show(ui,|ui|{
                    setting_heading(ui, "Keep free on working drive", &format!("{:.1} GiB", self.settings.reserve_gib), "Free space reserved on the local working drive. Increasing it reduces the room available for each batch; it does not change video quality.");
                    ui.horizontal(|ui| {
                        ui.add(egui::Slider::new(&mut self.settings.reserve_gib, 50.0..=300.0).show_value(false))
                            .on_hover_text(format!("Keep {:.1} GiB free. Range: 50–300 GiB; default: 100 GiB. Higher values leave more room for other applications but make batches smaller.", self.settings.reserve_gib));
                        ui.add(egui::DragValue::new(&mut self.settings.reserve_gib).range(50.0..=300.0).speed(1.0).suffix(" GiB"))
                            .on_hover_text("Drag this value or double-click to enter the free-space reserve.");
                    });
                    let mut automatic = self.settings.max_batch_gib <= 0.0;
                    setting_heading(ui, "Batch size", &if automatic { "Automatic".into() } else { format!("{:.1} GiB", self.manual_batch_gib) }, "The maximum combined size of original videos admitted to one batch. Temporary files also need space. This is not an output-size target.");
                    if ui.add(Checkbox::new(&mut automatic, "Automatic batch size")).on_hover_text("Recommended starting point. The engine splits each folder into batches that fit the current free space after the reserve and temporary-file allowances.").changed() {
                        self.settings.max_batch_gib = if automatic { 0.0 } else { self.manual_batch_gib };
                    }
                    ui.add_enabled_ui(!automatic, |ui| {
                        ui.horizontal(|ui| {
                            if ui.add(egui::Slider::new(&mut self.manual_batch_gib, 1.0..=400.0).show_value(false))
                                .on_hover_text(format!("At most {:.1} GiB of original videos per batch. Range: 1–400 GiB. Free-space checks can reduce this further. A video larger than this cap is skipped, not split; use Automatic or raise the cap.", self.manual_batch_gib))
                                .on_disabled_hover_text("Automatic batch sizing is selected. Clear the checkbox to set a manual input limit.").changed() && !automatic { self.settings.max_batch_gib = self.manual_batch_gib; }
                            if ui.add(egui::DragValue::new(&mut self.manual_batch_gib).range(1.0..=400.0).suffix(" GiB"))
                                .on_hover_text("Drag this value or double-click to enter the maximum original size per batch.").changed() && !automatic { self.settings.max_batch_gib = self.manual_batch_gib; }
                        });
                    });
                    muted(ui, if automatic { "Batches grow only within the available space budget." } else { "Maximum original video size per batch; space checks still apply." });

                    });
                });
            ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(editable, egui::Button::new("Clean Temporary Files"))
                        .on_hover_text("Verify inactive originals and local copies before removing safe leftovers. Recovery data and reviewed outputs stay protected.")
                        .clicked()
                    {
                        actions.push(Action::Cleanup);
                    }
                    if ui.add_enabled(!self.setup.is_busy(), egui::Button::new("Open Job Reports")).clicked() {
                        actions.push(Action::OpenReports);
                    }
                });
            if self.state.starts_with("Cleanup complete:") {
                ui.colored_label(crate::themes::current(ui.ctx()).accent, &self.state);
            }
            egui::CollapsingHeader::new("Storage Details").id_salt("app-storage-details").open(crate::settings_browser::reveal(ui,"Storage Details")).default_open(false).show(ui,|ui|{
                    ui.label(format!("Staging: {}",Path::new(&self.settings.work).join("jobs").display()));
                    ui.label("Default: the app folder. Temporary data and finished job folders are cleared when safe; pending recovery data is retained.");
                });
            if !editable {
                muted(
                    ui,
                    "Finish active work before changing job storage or cleaning temporary files.",
                );
            }
            if let Some(warning) = &self.preferences.warning {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("Preferences: {warning}"),
                );
            }
        });
    }

    fn inventory_section(&self, ui: &mut egui::Ui, _actions: &mut Vec<Action>) {
        if self.inventory.is_null() {
            return;
        }

        egui::CollapsingHeader::new("Source Details").id_salt("compression-source-details").default_open(false).show(ui,|ui|{
            muted(ui,"Last scan snapshot");
            ui.horizontal_wrapped(|ui| {
                metric(ui, "All selected files", &format_bytes(u64_field(&self.inventory, "TotalSourceBytes")));
                metric(ui, "Video candidates", &format_bytes(u64_field(&self.inventory, "VideoBytes")));
                metric(ui, "Files / videos", &format!("{} / {}", u64_field(&self.inventory, "TotalFiles"), u64_field(&self.inventory, "VideoFiles")));
                metric(ui, "Ignored files", &u64_field(&self.inventory, "IgnoredFiles").to_string());
            });
            egui::CollapsingHeader::new("Drive Space And Source Details").show(ui, |ui| {
                for (key, label) in [("SourceDrive", "Source"), ("WorkDrive", "Working"), ("OutputDrive", "Output")] {
                    if let Some(drive) = self.inventory.get(key).filter(|value| !value.is_null()) {
                        ui.label(format!("{label}: {}  ·  {} free of {}  ·  {}",
                            drive.get("Root").and_then(Value::as_str).unwrap_or("Unknown drive"),
                            format_bytes(u64_field(drive, "FreeBytes")), format_bytes(u64_field(drive, "TotalBytes")),
                            drive.get("Kind").and_then(Value::as_str).unwrap_or_default()));
                    }
                }
                muted(ui, &format!("Skipped links: {}. Logical file sizes are shown; existing HEVC/AV1 and unsupported media can be skipped by the encoder.", u64_field(&self.inventory, "SkippedLinks")));
            });
            });
    }

    fn can_start_processing(&self) -> bool {
        !self.source_requires_choice
            && !self.is_busy()
            && processing_ready(
                &self.settings,
                self.queue_has_snapshot,
                self.pending_compression_count() == 0,
                false,
                self.close_dialog || self.setup_close_dialog || self.close_after_stop,
            )
    }

    fn can_create_sample(&self) -> bool {
        (!self.source_requires_choice || self.file_review.external)
            && sample_create_ready(
                &self.file_review.settings(&self.settings),
                self.is_busy(),
                self.close_dialog || self.setup_close_dialog || self.close_after_stop,
            )
    }

    fn can_load_sample(&self) -> bool {
        sample_load_ready(
            &self.file_review.settings(&self.settings),
            self.is_busy(),
            self.close_dialog || self.setup_close_dialog || self.close_after_stop,
        )
    }

    fn begin_saved_batch_progress(
        &mut self,
        settings: &Settings,
        items: &[MediaItem],
        results: &[Value],
        elapsed_millis: u64,
        state: &str,
    ) {
        self.reset_pause_state();
        self.stop_requested = false;
        self.active_kind = Some(RunKind::Library);
        self.dismiss_error_review();
        self.progress = ProgressDisplay::default();
        self.progress.run_timer.continue_saved(
            std::time::Instant::now(),
            Duration::from_millis(elapsed_millis),
        );
        self.progress.run_results = Some(restored_run_progress(items, settings, results));
        self.progress
            .observe_verification(&BatchVerificationProgress {
                phase: BatchVerificationPhase::Started,
                checked: 0,
                total: items.len(),
            });
        self.state = state.into();
        self.tab = DetailTab::Activity;
        self.controller_work_page = Page::Compression;
    }

    fn load_saved_batch_view(&mut self, batch: &crate::batch_resume::SavedBatch) -> bool {
        let defaults = self.preference_snapshot().settings;
        self.review_defaults = Some((defaults, batch.settings.clone()));
        let mut view = batch.clone();
        backend::inherit_saved_failure_holds(&mut view, &self.saved_batches);
        self.load_compression_queue_view(&view.settings, &view.items, &view.results);
        let now = std::time::Instant::now();
        self.progress
            .run_timer
            .continue_saved(now, Duration::from_millis(batch.elapsed_millis));
        self.progress.run_timer.finish(now);
        self.state = "Saved queue loaded for review".into();
        true
    }

    fn load_compression_queue_view(
        &mut self,
        settings: &Settings,
        items: &[MediaItem],
        results: &[Value],
    ) {
        if self.review_defaults.is_none() && !self.forget_saved_source_for_selection() {
            let error = self
                .error
                .take()
                .unwrap_or_else(|| "The remembered source could not be cleared.".into());
            self.selection_persistence_warning = Some(saved_batch_source_warning(&error));
        } else {
            self.selection_persistence_warning = None;
        }
        self.media_tools.invalidate_external_source_selection(true);
        self.source_requires_choice = false;
        let paths: Vec<_> = items.iter().map(|item| item.path.clone()).collect();
        self.explicit_source_root = Some(settings.source.clone());
        self.scan_selected_pending = false;
        self.restored_source_queue = true;
        self.file_review.input.clear();
        self.file_review.external = false;
        self.reset_file_analysis();
        self.settings = settings.clone();
        self.last_settings_signature = settings_signature(&self.settings);
        self.invalidate_queue_cache();
        self.queue_undo = None;
        self.queue = items.to_vec();
        self.queue_has_snapshot = true;
        self.queue_outputs.clear();
        self.queue_result_status.clear();
        self.skipped_videos.clear();
        self.skip_view = None;
        self.skipped_selected = None;
        self.skipped_search.clear();
        restore_saved_queue_results(
            &mut self.queue_selection,
            &mut self.queue_result_status,
            &mut self.queue_outputs,
            &paths,
            results,
        );
        self.explicit_sources = Some(SelectedSources::Videos(paths));
        for result in results {
            remember_skipped(&mut self.skipped_videos, result, true);
        }
        self.selected_item = None;
        self.inventory = Value::Null;
        self.page = Page::Compression;
        self.tab = DetailTab::Queue;
        self.dock_scope = DockScope::Compression;
        self.app_preferences.queue_dock_collapsed = false;
        self.progress = ProgressDisplay::default();
    }

    fn saved_batch_card(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if let Some(warning) = self
            .saved_batch_notices
            .warning_for_source(Path::new(self.settings.source.trim()))
        {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!("Saved batch recovery: {warning}"),
            );
        }
        let enabled = saved_batch_controls_enabled(
            self.is_busy(),
            self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
        );
        if self.saved_batches.is_empty() || self.is_busy() {
            return;
        }
        self.saved_batch_selected = self.saved_batch_selected.min(self.saved_batches.len() - 1);
        card(ui, |ui| {
            let wide = ui.available_width()
                >= if self.saved_batches.len() > 1 {
                    560.0
                } else {
                    320.0
                };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Saved Batch")
                        .strong()
                        .color(crate::themes::current(ui.ctx()).accent),
                );
                if self.saved_batches.len() > 1 {
                    let name = self.saved_batches[self.saved_batch_selected].display_name();
                    egui::ComboBox::from_id_salt("saved-batch-selector")
                        .width(ui.available_width().clamp(80.0, 220.0))
                        .selected_text(truncate(&name, 36))
                        .show_ui(ui, |ui| {
                            for (index, batch) in self.saved_batches.iter().enumerate() {
                                let name = batch.display_name();
                                ui.selectable_value(
                                    &mut self.saved_batch_selected,
                                    index,
                                    format!(
                                        "{} · {} videos",
                                        truncate(&name, 36),
                                        batch.items.len()
                                    ),
                                )
                                .on_hover_text(&batch.settings.source);
                            }
                        });
                }
                if wide {
                    saved_source_label(
                        ui,
                        &self.saved_batches[self.saved_batch_selected]
                            .settings
                            .source,
                    );
                }
            });
            if !wide {
                saved_source_label(
                    ui,
                    &self.saved_batches[self.saved_batch_selected]
                        .settings
                        .source,
                );
            }
            saved_batch_body(
                ui,
                &self.saved_batches[self.saved_batch_selected],
                &self.saved_batches,
                &self.settings,
                enabled,
                actions,
            );
        });
    }

    fn show_clear_saved_batch(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some((id, generation)) = self.pending_batch_clear.take() else {
            return;
        };
        if !saved_batch_controls_enabled(
            self.is_busy(),
            self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
        ) {
            return;
        }
        let Some(batch) = self
            .saved_batches
            .iter()
            .find(|batch| batch.id == id && batch.generation == generation)
        else {
            return;
        };
        let dialog = clear_saved_batch_dialog(ctx, &batch.settings.source, batch.items.len());
        if dialog.inner.0.clicked() {
            actions.push(Action::ConfirmClearSavedBatch(id, generation));
        } else if !dialog.inner.1.clicked() && !dialog.should_close() {
            self.pending_batch_clear = Some((id, generation));
        }
    }

    fn show_saved_batch_review(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let Some(review) = &self.saved_batch_review else {
            return;
        };
        let Some(batch) = self
            .saved_batches
            .iter()
            .find(|batch| batch.id == review.id && batch.generation == review.generation)
        else {
            self.saved_batch_review = None;
            return;
        };
        let enabled = saved_batch_controls_enabled(
            self.is_busy(),
            self.close_dialog || self.setup_close_dialog || self.media_close_dialog,
        );
        let screen = ctx.content_rect();
        let mut open = true;
        let mut action = None;
        egui::Window::new("Saved Videos Needing Review").id(egui::Id::new("saved-batch-review-window"))
            .open(&mut open).collapsible(false).resizable(true).constrain_to(screen)
            .default_width((screen.width() - 32.0).clamp(160.0, 720.0)).show(ctx, |ui| {
                ui.add(egui::Label::new(&batch.settings.source).truncate()).on_hover_text(&batch.settings.source);
                ui.horizontal_wrapped(|ui| {
                    if !review.pending_returns.is_empty()
                        && ui.add_enabled(enabled, egui::Button::new("Review Pending Original Returns"))
                            .on_hover_text("Find verified compressed copies or protected originals awaiting return.").clicked() {
                        action = Some(Action::ReviewMoveReturns {
                            work: PathBuf::from(&batch.settings.work),
                            paths: review.pending_returns.clone(),
                        });
                    }
                    if let Some(retry) = retry_compression_buttons(ui, batch, enabled) {
                        action = Some(retry);
                    }
                    if review.pending_returns.len() < review.failures.len()
                        && ui.add_enabled(enabled, egui::Button::new("Review & Fix"))
                            .on_hover_text("Recover the held videos and apply this batch's saved Compression settings to the validated copies.").clicked() {
                        action = Some(Action::ReviewAndFix {
                            paths: review.repair_paths(),
                            saved_batch: Some(batch.id.clone()),
                        });
                    }
                    if save_review_later_button(ui, enabled).clicked() {
                        action = Some(Action::DeferSavedReview(batch.id.clone()));
                    }
                });
                failed_video_list(ui, &review.failures, None, screen.height());
            });
        if let Some(action) = action {
            actions.push(action);
            open = false;
        }
        if !open {
            self.saved_batch_review = None;
        }
    }

    fn review_card(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, viewport_bottom: f32) {
        self.saved_batch_card(ui, actions);
        if ui
            .ctx()
            .data(|data| data.get_temp::<bool>(egui::Id::new("compression-toolbar-docked")))
            .unwrap_or(false)
        {
            let rect = egui::Rect::from_min_size(ui.ctx().content_rect().min, Vec2::ZERO);
            ui.ctx().data_mut(|data| {
                data.insert_temp(egui::Id::new("compression-controls-rect"), rect);
                data.insert_temp(egui::Id::new("compression-workspace-compact"), true);
            });
            return;
        }
        if self.queue_validation.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.label("Checking added locations");
                if ui.button("Cancel").clicked() {
                    self.queue_validation = None;
                    self.state = "Checking added locations cancelled".into();
                }
            });
            return;
        }
        let busy = self.compression_workspace_busy();
        let ready = !busy && self.can_start_processing();
        let selected = if busy {
            Default::default()
        } else {
            self.selected_compression_paths()
        };
        let pending = if busy {
            0
        } else {
            self.pending_compression_count()
        };
        let selection_ready = !self.queue_has_snapshot || !selected.is_empty();
        let source_missing = self.source_requires_choice || self.settings.source.trim().is_empty();
        let show_source_picker = !busy && source_missing;
        let can_drop = self.can_drop_source();
        let top = ui.cursor().top();
        if show_source_picker && can_drop {
            source_drop_area(ui, viewport_bottom, actions, |ui, actions| {
                self.compression_more_actions(ui, actions)
            });
        } else {
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui|{
                if show_source_picker {
                    if !self.saved_batches.is_empty() { ui.strong("New Batch"); }
                    let enabled = !self.close_dialog && !self.setup_close_dialog && !self.media_close_dialog;
                    ui.add_enabled_ui(enabled, |ui| ui.menu_button("Choose Source…", |ui| source_selection_menu(ui, actions)));
                } else if !busy {
                    let label=if self.queue_has_snapshot{format!("Process Selected ({})",selected.len())}else{"Process Source".into()};
                    let button=egui::Button::new(RichText::new(label).color(if ready&&selection_ready{crate::themes::current(ui.ctx()).on_accent}else{crate::themes::current(ui.ctx()).muted})).fill(if ready&&selection_ready{crate::themes::current(ui.ctx()).accent}else{crate::themes::current(ui.ctx()).button_disabled});
                    if ui.add_enabled(ready&&selection_ready,button).on_hover_text(if self.queue_has_snapshot{"Process checked, unfinished compression rows only."}else{"Discover and process videos beneath the selected source. Scan first to select individual rows."}).clicked(){actions.push(primary_processing_action(self.queue_has_snapshot,&selected));}
                }else{
                    ui.label(RichText::new(if self.shutdown_countdown.is_armed() {"Complete · shutdown pending"}else{"Processing"}).strong());
                    if !source_missing {
                        let handling = file_handling_summary(&self.settings);
                        let details = (!self.settings.replace_originals).then(|| destination_summary(&self.settings, source_is_file(&self.settings, &self.queue, self.explicit_sources.as_ref()))).flatten()
                            .map_or_else(|| handling.to_owned(), |folder| format!("{handling}\nOutput folder: {folder}"));
                        ui.weak(handling).on_hover_text(details);
                    }
                }
                if !busy && !show_source_picker && ui.add_enabled(self.source_and_work_set(), egui::Button::new("Scan Source"))
                    .on_hover_text("List videos without starting compression.").clicked() {
                    actions.push(Action::Scan);
                }
                if !busy { self.compression_more_actions(ui, actions); }
                if can_drop { source_drop_hint(ui, actions); }
            });
                if !busy && !source_missing {
                    ui.horizontal_wrapped(|ui| {
                        ui.menu_button("Change source…", |ui| source_selection_menu(ui, actions));
                        if let Some(sources) = &self.explicit_sources {
                            let (folders, videos) = sources.groups();
                            ui.label(format!(
                                "{} folders · {} videos",
                                folders.len(),
                                videos.len()
                            ));
                        }
                        let path = &self.settings.source;
                        if ui.available_width() < 155.0 {
                            ui.end_row();
                        }
                        ui.add(egui::Label::new(path).truncate())
                            .on_hover_text(path);
                    });
                    if let Some(sources) = &self.explicit_sources {
                        ui.collapsing("Selected paths", |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("chosen-paths")
                                .max_height(150.0)
                                .show_rows(
                                    ui,
                                    ui.text_style_height(&egui::TextStyle::Body),
                                    sources.groups().0.len() + sources.groups().1.len(),
                                    |ui, range| {
                                        for path in
                                            sources.paths().skip(range.start).take(range.len())
                                        {
                                            let full = path.display().to_string();
                                            ui.add(egui::Label::new(&full).truncate())
                                                .on_hover_text(full);
                                        }
                                    },
                                );
                        });
                    }
                }
                if !busy && !source_missing {
                    let shape =
                        source_is_file(&self.settings, &self.queue, self.explicit_sources.as_ref());
                    let scope = if self.queue_has_snapshot {
                        format!("{} selected of {} remaining", selected.len(), pending)
                    } else {
                        "File count available after scan".to_string()
                    };
                    let handling = file_handling_summary(&self.settings);
                    ui.add(egui::Label::new(format!("{scope} · {handling}")).wrap());
                    if let Some(folder) = destination_summary(&self.settings, shape) {
                        let label = format!("Output folder: {folder}");
                        ui.add(egui::Label::new(&label).truncate())
                            .on_hover_text(label);
                    }
                }
                if busy || source_missing {
                    return;
                }
                if self.settings.work.trim().is_empty() {
                    ui.weak(
                        "Choose a job storage location in App Settings > Job Storage & Cleanup.",
                    );
                } else if let Some(reason) = new_copy_destination_message(&self.settings) {
                    ui.colored_label(ui.visuals().warn_fg_color, reason);
                } else if let Err(reason) =
                    crate::backend::validate_processing_settings(&self.settings)
                {
                    ui.colored_label(ui.visuals().warn_fg_color, reason);
                } else if self.queue_has_snapshot && pending == 0 {
                    if self.queue.iter().any(|item| {
                        self.queue_result_status
                            .get(&crate::queue_selection::key(&item.path))
                            .is_some_and(|status| status == "Failed")
                    }) {
                        ui.weak("No videos ready to process. Review held failures in the queue.");
                    } else {
                        ui.weak("No videos remaining. Review completed outputs or scan again for new work.");
                    }
                } else if self.queue_has_snapshot && selected.is_empty() {
                    ui.weak("Tick unfinished videos in the queue to process them.");
                }

                ui.add_space(4.0);
                self.inventory_section(ui, actions);
            });
        }
        if ui
            .ctx()
            .data(|data| data.get_temp::<bool>(egui::Id::new("compression-scroll-bottom")))
            .unwrap_or(false)
        {
            ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
        }
        let rect = egui::Rect::from_min_max(
            egui::pos2(ui.min_rect().left(), top),
            egui::pos2(ui.min_rect().right(), ui.cursor().top()),
        );
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new("compression-controls-rect"), rect);
            data.insert_temp(egui::Id::new("compression-workspace-compact"), busy);
        });
    }

    fn compression_more_actions(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let menu = egui::Button::new((
            "More Actions",
            egui::Atom::custom(ui.id().with("more-chevron"), Vec2::splat(14.0)),
        ))
        .frame_when_inactive(false);
        let (response, _) = egui::containers::menu::MenuButton::from_button(menu).ui(ui, |ui| {
            let data = self.compression_rows();
            let ready = self.can_start_processing();
            if ui.add_enabled(ready && !data.pending.is_empty(), egui::Button::new(format!("Process All Remaining ({})", data.pending.len()))).clicked() {
                actions.push(Action::StartBatch);
                ui.close();
            }
            ui.separator();
            let review = self.queue_cache.borrow_mut().selected_for_review(&data, &self.queue_selection);
            if ui.add_enabled(!review.is_empty(), egui::Button::new(format!("Return Selected ({})…", review.len()))).clicked() {
                actions.push(Action::ReturnVerifiedOutputs(review.as_ref().clone()));
                ui.close();
            }
            if ui.add_enabled(self.source_and_work_set(), egui::Button::new("Review All Completed Outputs…"))
                .on_hover_text("Review recorded output copies for all listed videos, or scan the source if no list is loaded.").clicked()
            {
                actions.push(Action::ReturnSourcePreview);
                ui.close();
            }
            let work = self.settings.work.trim();
            for (caption, action) in [
                ("Review Pending Original Returns…", Action::ReviewMoveReturns { work: PathBuf::from(work), paths: Vec::new() }),
                ("Review Manual Output Returns…", Action::ReviewPendingReturns),
                ("Retry Folder Cleanup", Action::RetryReturnCleanup),
            ] {
                if ui.add_enabled(!work.is_empty(), egui::Button::new(caption)).clicked() {
                    actions.push(action);
                    ui.close();
                }
            }
        });
        let centre = egui::pos2(
            response.rect.right() - ui.spacing().button_padding.x - 7.0,
            response.rect.center().y,
        );
        ui.painter().add(egui::Shape::line(
            vec![
                centre + egui::vec2(-4.0, -2.0),
                centre + egui::vec2(0.0, 2.0),
                centre + egui::vec2(4.0, -2.0),
            ],
            egui::Stroke::new(1.5_f32, crate::themes::current(ui.ctx()).muted),
        ));
    }

    fn compression_workspace_busy(&self) -> bool {
        self.is_busy() || !self.automation_enabled && self.smoke_settings_locked
    }

    fn cpu_budget_menu(&mut self, ui: &mut egui::Ui, id: &str, compact: bool) -> egui::Response {
        ui.push_id(id,|ui|{
            ui.scope(|ui|{
                if compact {ui.spacing_mut().button_padding=Vec2::new(6.0,2.0);}
                let caption=if id=="collapsed-right-cpu-budget" {"CPU".to_owned()}else{format!("CPU {}%",crate::cpu_budget::limit())};
                ui.style_mut().wrap_mode=Some(egui::TextWrapMode::Extend);
                if ui.layout().main_wrap() && ui.available_rect_before_wrap().width()<button_width(ui,&caption){ui.end_row();}
                let response=ui.menu_button(caption,|ui|{ui.set_min_width(240.0);self.cpu_budget_controls(ui);})
                    .response.on_hover_text(format!("CPU Limit: {}%. Adjust the shared processing budget without restarting active work.",crate::cpu_budget::limit()));
                ui.ctx().data_mut(|data|{data.get_temp_mut_or_default::<Vec<bool>>(egui::Id::new("cpu-menu-enabled-probe")).push(response.enabled());});
                response
            }).inner
        }).inner
    }

    fn cpu_budget_controls(&mut self, ui: &mut egui::Ui) {
        let mut choice = self.app_preferences.clone();
        let mut changed=ui.add(Checkbox::new(&mut choice.background_processing,"Background Processing")).on_hover_text("Give other apps priority over processing tools and bulk file transfers. Each mode remembers its own CPU limit.").changed();
        let percent = if choice.background_processing {
            &mut choice.background_cpu_limit_percent
        } else {
            &mut choice.cpu_limit_percent
        };
        crate::ui_help::label(
            ui,
            "cpu-limit-help",
            "CPU Limit",
            "Maximum combined CPU use for processing tools. Changes apply during a run. At 100% the CPU cap is removed. Background Processing still gives playback and other foreground apps priority.",
        );
        ui.horizontal(|ui|{
            ui.spacing_mut().slider_width=(ui.available_width()-74.0).clamp(70.0,240.0);
            changed|=ui.add(egui::Slider::new(percent,10..=100).step_by(5.0).show_value(false)).on_hover_text("CPU budget from 10% to 100%. Shared by processing tools, including concurrent encoders. The interface, previews and Rust copy/hash workers are outside this cap.").changed();
            changed|=ui.add(egui::DragValue::new(percent).range(10..=100).suffix("%").speed(1.0)).changed();
        });
        if changed {
            match apply_cpu_choice(
                &mut self.app_preferences,
                choice.clone(),
                (
                    crate::cpu_budget::limit(),
                    crate::cpu_budget::background_enabled(),
                ),
                crate::cpu_budget::set_policy,
            ) {
                Ok(applied) => {
                    self.cpu_budget_error = None;
                    self.cpu_retry_choice = None;
                    if applied {
                        self.cpu_estimates_changed();
                        if let Err(error) = self.controller.sync_cpu_budget() {
                            self.cpu_budget_error = Some(format!(
                                "Processing priority applied. The worker control update needs a retry: {error}"
                            ));
                        }
                    }
                }
                Err(error) => {
                    self.log(format!("CPU Limit: {error}"));
                    self.cpu_budget_error = Some(error);
                    self.cpu_retry_choice = Some(choice);
                }
            }
        }
        if let Some(error) = self.cpu_budget_error.clone() {
            ui.colored_label(ui.visuals().error_fg_color, error);
            let applied_mode = if crate::cpu_budget::background_enabled() {
                "Background"
            } else {
                "Active"
            };
            ui.label(format!(
                "Applied: {applied_mode} at {}% CPU",
                crate::cpu_budget::limit()
            ));
            if ui
                .button(if self.cpu_retry_choice.is_some() {
                    "Retry CPU Limit"
                } else {
                    "Retry Worker Update"
                })
                .clicked()
            {
                let choice = self
                    .cpu_retry_choice
                    .clone()
                    .unwrap_or_else(|| self.app_preferences.clone());
                match apply_cpu_choice(
                    &mut self.app_preferences,
                    choice.clone(),
                    (
                        crate::cpu_budget::limit(),
                        crate::cpu_budget::background_enabled(),
                    ),
                    crate::cpu_budget::set_policy,
                ) {
                    Ok(applied) => {
                        self.cpu_retry_choice = None;
                        if applied {
                            self.cpu_estimates_changed();
                        }
                        self.cpu_budget_error = self.controller.sync_cpu_budget().err();
                    }
                    Err(error) => {
                        self.cpu_budget_error = Some(error);
                        self.cpu_retry_choice = Some(choice);
                    }
                }
            }
        }
    }

    fn cpu_estimates_changed(&mut self) {
        self.progress.clear_estimates(true);
        if let Some(progress) = &mut self.analysis_progress {
            for key in [
                "EtaSeconds",
                "FileSecondsRemaining",
                "BatchSecondsRemaining",
            ] {
                progress[key] = Value::Null;
            }
        }
    }

    fn progress_card(&mut self, ui: &mut egui::Ui, _actions: &mut Vec<Action>) {
        let busy = self.controller.is_busy();
        if self.scroll_to_progress {
            ui.scroll_to_cursor(Some(egui::Align::Center));
            self.scroll_to_progress = false;
        }
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if busy { activity_indicator(ui,self.paused); }
                else if self.state.starts_with("Stopped") {crate::pixel_activity::show_status(ui,crate::pixel_activity::Status::Stopped);}
                ui.label(RichText::new(if busy&&self.paused {"Paused"}else if busy {"Progress Details"}else{&self.state}).strong().color(if self.error.is_some() { ui.visuals().warn_fg_color } else { crate::themes::current(ui.ctx()).accent }));
                if let Some(elapsed)=self.progress.elapsed_text(){
                    ui.add(egui::Label::new(RichText::new(format!("Elapsed {elapsed}")).monospace()).wrap())
                        .on_hover_text("Total run time, including pauses and restoration. Saved time continues after reopening; time with the app closed is excluded.");
                }
            });
            if let Some(summary) = &self.progress.verification_summary {
                egui::CollapsingHeader::new("Before processing began").id_salt("resume-check-at-start").default_open(false).show(ui,|ui|{
                    ui.add(egui::Label::new(summary).wrap()).on_hover_text("Reused files have existing completed results carried forward without another encode. Batch total includes every file, including those still awaiting work.");
                    ui.weak("Use the live progress totals for the current remaining count.");
                });
            }
            if let Some(progress) = &self.analysis_progress {
                if let Some(test) = &mut self.gui_sample_test {
                    test.measurement_rendered = true;
                }
                let recent =
                    estimate_is_fresh(self.progress.last_update, std::time::Instant::now());
                let mut displayed = progress.clone();
                if !recent {
                    displayed["FileSecondsRemaining"] = Value::Null;
                    displayed["EtaSeconds"] = Value::Null;
                    ui.weak(
                        "Waiting for measurement updates. ETA will resume when progress arrives.",
                    );
                }
                let progress = &displayed;
                let phase = progress["Phase"].as_str().unwrap_or("Probing");
                let current = progress["FilePercent"].as_f64().and_then(|value| {
                    display_measurement_percent(
                        value,
                        progress["Status"].as_str() == Some("Running"),
                    )
                });
                let overall = progress["BatchPercent"]
                    .as_f64()
                    .and_then(|value| display_measurement_percent(value, true));
                ui.label(if phase == "Probing" {
                    "Verifying sample/original hashes and reading comparison details…".into()
                } else {
                    format!(
                        "{phase}  ·  {}",
                        eta_text(progress["FileSecondsRemaining"].as_i64())
                    )
                });
                ui.label(current.map_or_else(
                    || "Preparing measurement…".into(),
                    |percent| format!("Current Pass  ·  {percent:.1}%"),
                ));
                ui.add(
                    egui::ProgressBar::new((current.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0) as f32)
                        .fill(crate::themes::current(ui.ctx()).progress)
                        .desired_height(14.0)
                        .animate(busy && current.is_none()),
                );
                ui.label(overall.map_or_else(
                    || "Overall Measurement  ·  Waiting for measured progress…".into(),
                    |percent| {
                        format!(
                            "Overall Measurement  ·  {percent:.1}%  ·  {}",
                            eta_text(progress["EtaSeconds"].as_i64())
                        )
                    },
                ));
                ui.add(
                    egui::ProgressBar::new((overall.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0) as f32)
                        .fill(crate::themes::current(ui.ctx()).progress)
                        .desired_height(14.0)
                        .animate(busy && overall.is_none()),
                );
                muted(
                    ui,
                    "Two passes: SSIM, then VMAF. Overall progress assigns half to each pass; they can take different amounts of time. Overall ETA becomes available during VMAF.",
                );
            } else if let Some(checking) = &self.progress.verification {
                ui.label(checking.status());
                if !self.progress.file.is_empty() {
                    ui.add(egui::Label::new(&self.progress.file).wrap())
                        .on_hover_text("Full path of the saved file currently being checked.");
                }
                ui.horizontal_wrapped(|ui| batch_verification_progress(ui, checking, 160.0, 12.0));
            } else if busy
                || (self.page != Page::Compression
                    && (!self.progress.file.is_empty() || !self.progress.directory.is_empty()))
            {
                let name = Path::new(&self.progress.file)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let operation = if self.progress.operation.is_empty() {
                    self.progress.phase.clone()
                } else {
                    self.progress.operation.clone()
                };
                if self.page != Page::Compression && !self.progress.directory.is_empty() {
                    ui.add(
                        egui::Label::new(format!("Directory: {}", self.progress.directory)).wrap(),
                    )
                    .on_hover_text(&self.progress.directory);
                }
                match (operation.is_empty(), name.is_empty()) {
                    (false, false) => {
                        ui.label(format!("{operation}  ·  {name}"))
                            .on_hover_text(&self.progress.file);
                    }
                    (false, true) => {
                        ui.label(operation);
                    }
                    (true, false) => {
                        ui.label(name).on_hover_text(&self.progress.file);
                    }
                    (true, true) => {}
                }
                if let Some(snapshot) = &self.progress.work_snapshot {
                    progress_eta_line(
                        ui,
                        format!(
                            "{}{}",
                            snapshot.stage_label,
                            snapshot
                                .stage_percent
                                .map_or_else(String::new, |percent| format!(
                                    "  {:.0}%",
                                    percent.floor()
                                ))
                        ),
                        self.progress_eta(false),
                    );
                    if let Some(percent) = snapshot.stage_percent {
                        ui.add(
                            egui::ProgressBar::new((percent / 100.0) as f32)
                                .fill(crate::themes::current(ui.ctx()).progress)
                                .desired_height(12.0),
                        );
                    }
                    let single_file = self
                        .progress
                        .run_results
                        .as_ref()
                        .map_or(snapshot.total_files == Some(1), |run| {
                            run.counts(0).total == 1
                        });
                    if !single_file {
                        if let Some(percent) = snapshot.file_percent {
                            let eta = whole_file_eta_text(
                                snapshot,
                                self.paused,
                                busy,
                                self.progress.last_update,
                                std::time::Instant::now(),
                            );
                            progress_eta_line(
                                ui,
                                format!("Whole File  {:.0}%", percent.floor()),
                                eta,
                            );
                            ui.add(
                                egui::ProgressBar::new((percent / 100.0) as f32)
                                    .fill(crate::themes::current(ui.ctx()).progress)
                                    .desired_height(12.0),
                            );
                        } else if snapshot.batch_percent.is_some() {
                            ui.label(if self.progress.terminal {
                                "Whole File Progress: Unavailable"
                            } else {
                                "Whole File Progress: Remaining Stages Estimating"
                            });
                        }
                    }
                    let overall = if self.progress.run_results.is_some() {
                        self.progress.queue_percent()
                    } else {
                        snapshot.batch_percent.and_then(|percent| {
                            display_overall_percent(percent, self.progress.terminal)
                        })
                    };
                    if let Some(percent) = overall {
                        let caption = if self.progress.queue_count_based() {
                            "Videos processed"
                        } else if single_file {
                            "File & Overall"
                        } else {
                            "Overall"
                        };
                        let line = progress_eta_line(
                            ui,
                            format!("{}  {:.0}%", caption, percent.floor()),
                            self.progress_eta(true),
                        );
                        if self.progress.queue_count_based() {
                            line.on_hover_text("Counts completed, skipped and failed videos equally. The percentage is a count, not a measure of processing time.");
                        }
                        ui.add(
                            egui::ProgressBar::new((percent / 100.0) as f32)
                                .fill(crate::themes::current(ui.ctx()).progress)
                                .desired_height(12.0),
                        );
                    } else {
                        ui.label(if self.progress.terminal {
                            "Overall Progress: Incomplete"
                        } else if snapshot.file_percent.is_none() {
                            "Whole File & Overall Progress: Remaining Stages Estimating"
                        } else {
                            "Overall Progress: Remaining Stages Estimating"
                        });
                    }
                    if snapshot.relearning_eta {
                        muted(
                            ui,
                            "Updating estimates for the current CPU budget and active workers.",
                        );
                    }
                } else {
                    progress_eta_line(
                        ui,
                        format!(
                            "Current Operation  {:.0}%",
                            self.progress.file_percent.floor()
                        ),
                        self.progress_eta(false),
                    );
                    ui.add(
                        egui::ProgressBar::new(self.progress.file_percent / 100.0)
                            .fill(crate::themes::current(ui.ctx()).progress)
                            .desired_height(12.0),
                    );
                    let overall = if self.progress.run_results.is_some() {
                        self.progress.queue_percent()
                    } else {
                        display_overall_percent(
                            self.progress.batch_percent as f64,
                            self.progress.terminal,
                        )
                    };
                    if let Some(percent) = overall {
                        let caption = if self.progress.queue_count_based() {
                            "Videos processed"
                        } else {
                            "Overall"
                        };
                        let line = progress_eta_line(
                            ui,
                            format!("{caption}  {:.0}%", percent.floor()),
                            self.progress_eta(true),
                        );
                        if self.progress.queue_count_based() {
                            line.on_hover_text("Counts completed, skipped and failed videos equally. The percentage is a count, not a measure of processing time.");
                        }
                        ui.add(
                            egui::ProgressBar::new((percent / 100.0) as f32)
                                .fill(crate::themes::current(ui.ctx()).progress)
                                .desired_height(12.0),
                        );
                    } else {
                        ui.label("Overall Progress: Calculating");
                    }
                }
                if let Some(run) = &self.progress.run_results {
                    ui.add(egui::Label::new(progress_count_text(ui,&run.counts(self.progress.active_files).label())).wrap())
                        .on_hover_text("Completed counts verified outputs. Skipped and failed items are separate. Remaining includes active videos and excludes completed, skipped and failed items.");
                } else if self.progress.total_files > 0 {
                    muted(
                        ui,
                        &format!(
                            "{} of {} processed  ·  {} active",
                            self.progress.completed_files,
                            self.progress.total_files,
                            self.progress.active_files
                        ),
                    );
                }
                crate::ui_help::info(
                    ui,
                    "progress-method-help",
                    "Current-operation estimates use measured throughput. Overall estimates use the remaining eligible videos' duration, selected resolution and frame rate, with recent processing times. Ranges are planning estimates and can change with content, storage speed and CPU limits. Paused time is excluded.",
                );
            }
        });
    }

    fn preview_card(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if std::mem::take(&mut self.scroll_to_file_preview) {
            ui.scroll_to_cursor(Some(egui::Align::TOP));
        }
        card(ui, |ui| {
            self.comparison_contents(ui, actions, false);
        });
    }

    fn comparison_contents(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Vec<Action>,
        fullscreen: bool,
    ) {
        let original_only = self
            .comparison_preview
            .as_ref()
            .is_some_and(ComparisonPreview::is_original);
        let close_player = ui
            .horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(if original_only {
                        "Video Player"
                    } else {
                        "Picture Comparison"
                    })
                    .size(if fullscreen { 23.0 } else { 17.0 })
                    .strong(),
                );
                if fullscreen {
                    if ui
                        .button("Exit Full Screen")
                        .on_hover_text("Leave full screen. Escape also exits this view.")
                        .clicked()
                    {
                        self.exit_comparison_fullscreen(ui.ctx());
                    }
                } else if ui
                    .add_enabled(
                        self.comparison_preview.is_some() && !self.is_busy(),
                        egui::Button::new("Open Full Screen"),
                    )
                    .clicked()
                {
                    self.comparison_fullscreen = true;
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                }
                original_only && !fullscreen && ui.button("Close Player").clicked()
            })
            .inner;
        if close_player {
            self.clear_comparison();
            return;
        }
        if fullscreen && !self.comparison_fullscreen {
            return;
        }
        let single_pane = !original_only && single_comparison_pane(ui.available_width());
        let Some(preview) = self.comparison_preview.clone() else {
            if single_pane {
                frame_panel(ui, "PICTURE COMPARISON", None);
            } else {
                ui.columns(2, |columns| {
                    frame_panel(&mut columns[0], "ORIGINAL", None);
                    frame_panel(&mut columns[1], "COMPRESSED", None);
                });
            }
            muted(
                ui,
                "Run Estimate Saving for an excerpt comparison, or create a full sample. The matching pictures load automatically.",
            );
            return;
        };
        if original_only {
            let name = preview
                .original
                .file_name()
                .unwrap_or(preview.original.as_os_str())
                .to_string_lossy();
            ui.add(egui::Label::new(name.as_ref()).truncate())
                .on_hover_text(preview.original.display().to_string());
        } else {
            ui.label(
                RichText::new(if self.comparison_is_estimate {
                    "ESTIMATE EXCERPT"
                } else {
                    "FULL SAMPLE · Picture, Motion & Sound Review"
                })
                .color(if self.comparison_is_estimate {
                    ui.visuals().warn_fg_color
                } else {
                    crate::themes::current(ui.ctx()).accent
                }),
            );
        }
        if !self.comparison_invalidated
            && let Some(sample) = &self.sample
        {
            sample.show_measured_sizes(
                ui,
                &preview,
                &self.file_review.settings(&self.settings),
                self.comparison_is_estimate,
            );
        }
        if !original_only && self.comparison_is_estimate {
            muted(
                ui,
                &format!(
                    "This {:.1}-second excerpt starts at {} in the original.",
                    preview.duration_seconds,
                    format_duration(preview.source_offset_seconds)
                ),
            );
        }
        if let Some(error) = &self.comparison_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if self.comparison_pending {
            ui.horizontal(|ui| {
                crate::pixel_activity::show(ui);
                muted(
                    ui,
                    if original_only {
                        "Loading video…"
                    } else {
                        "Loading synchronised pictures…"
                    },
                );
            });
        }
        if single_pane {
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(
                    &mut self.comparison_pane,
                    ComparisonPane::Original,
                    "Original",
                );
                ui.selectable_value(
                    &mut self.comparison_pane,
                    ComparisonPane::Compressed,
                    "Compressed",
                );
                ui.label(format!("Sound · {}", self.comparison_options.audio.label()));
            });
        }
        let panel_width = if original_only || single_pane {
            ui.available_width()
        } else {
            (ui.available_width() - ui.spacing().item_spacing.x) / 2.0
        }
        .max(1.0);
        let panel_height = if fullscreen {
            (ui.ctx().content_rect().height() - 360.0).max(120.0)
        } else {
            (panel_width * 9.0 / 16.0).clamp(120.0, 240.0)
        };
        if fullscreen {
            let scale = ui.ctx().pixels_per_point();
            let width = ((panel_width * scale).clamp(2.0, 1920.0) as u32 / 2) * 2;
            let height = ((panel_height * scale).clamp(2.0, 1080.0) as u32 / 2) * 2;
            if width.abs_diff(self.comparison_options.panel_width) > 16
                || height.abs_diff(self.comparison_options.panel_height) > 16
            {
                self.comparison_options = PreviewOptions {
                    panel_width: width,
                    panel_height: height,
                    fps: 24,
                    ..self.comparison_options
                };
                self.start_comparison(self.comparison_playing);
            }
        }
        let texture = self.comparison_texture.as_ref();
        if original_only {
            comparison_panel(ui, None, texture, 0.0..1.0, panel_height);
        } else if single_pane {
            let title = match self.comparison_pane {
                ComparisonPane::Original => "ORIGINAL",
                ComparisonPane::Compressed if self.comparison_is_estimate => "COMPRESSED EXCERPT",
                ComparisonPane::Compressed => "COMPRESSED SAMPLE",
            };
            comparison_panel(
                ui,
                Some(title),
                texture,
                self.comparison_pane.texture_range(),
                panel_height,
            );
        } else {
            ui.columns(2, |columns| {
                comparison_panel(
                    &mut columns[0],
                    Some("ORIGINAL"),
                    texture,
                    0.0..0.5,
                    panel_height,
                );
                let compressed = if self.comparison_is_estimate {
                    "COMPRESSED EXCERPT"
                } else {
                    "COMPRESSED SAMPLE"
                };
                comparison_panel(
                    &mut columns[1],
                    Some(compressed),
                    texture,
                    0.5..1.0,
                    panel_height,
                );
            });
        }
        let enabled = !self.is_busy() && !self.close_dialog && !self.close_after_comparison;
        ui.add_enabled_ui(enabled, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(if self.comparison_playing {
                        "Pause"
                    } else {
                        "Play"
                    })
                    .clicked()
                {
                    actions.push(Action::PlayComparison);
                }
                if ui.button("Refresh Frame").clicked() {
                    actions.push(Action::Frames);
                }
                ui.label(format!(
                    "{} / {}",
                    format_duration(self.seek_seconds),
                    format_duration(preview.duration_seconds)
                ));
                if !original_only {
                    muted(
                        ui,
                        &format!(
                            "{} × {} per pane · 24 fps preview",
                            self.comparison_options.panel_width,
                            self.comparison_options.panel_height
                        ),
                    );
                }
            });
            ui.spacing_mut().slider_width = (ui.available_width() - 95.0).max(100.0);
            ui.horizontal(|ui| {
                let position_label = ui.label("Position");
                let response = ui
                    .add(
                        egui::Slider::new(
                            &mut self.seek_seconds,
                            0.0..=(preview.duration_seconds - 1.0 / 24.0).max(0.0),
                        )
                        .show_value(false),
                    )
                    .labelled_by(position_label.id)
                    .on_hover_text(if original_only {
                        "Drag to seek in the video."
                    } else {
                        "Drag to seek both pictures together."
                    });
                self.comparison_seek_dragging = response.dragged();
                if response.drag_started() {
                    self.comparison_player.stop();
                    self.comparison_playing = false;
                }
                if response.drag_stopped() || response.changed() && !response.dragged() {
                    actions.push(Action::SeekComparison);
                }
            });
            let tracks = self
                .comparison_player
                .tracks(&preview.original, &preview.compressed);
            let mut playback_changed = false;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().slider_width = 110.0;
                ui.label("Sound");
                if !original_only {
                    let previous = self.comparison_options.audio;
                    egui::ComboBox::from_id_salt("comparison-audio-side")
                        .selected_text(previous.label())
                        .show_ui(ui, |ui| {
                            for side in [
                                crate::comparison::AudioSide::Original,
                                crate::comparison::AudioSide::Compressed,
                                crate::comparison::AudioSide::Off,
                            ] {
                                ui.selectable_value(
                                    &mut self.comparison_options.audio,
                                    side,
                                    side.label(),
                                );
                            }
                        });
                    if previous != self.comparison_options.audio {
                        self.comparison_options.audio_track = None;
                        playback_changed = true;
                    }
                }
                let selected_tracks =
                    if self.comparison_options.audio == crate::comparison::AudioSide::Compressed {
                        &tracks.compressed
                    } else {
                        &tracks.original
                    };
                if original_only
                    || self.comparison_options.audio != crate::comparison::AudioSide::Off
                {
                    let silent = self.comparison_options.audio == crate::comparison::AudioSide::Off;
                    let label = if silent {
                        "Off"
                    } else {
                        self.comparison_options
                            .audio_track
                            .and_then(|index| {
                                selected_tracks
                                    .iter()
                                    .find(|track| track.kind == "audio" && track.index == index)
                            })
                            .map(|track| track.label.as_str())
                            .unwrap_or("Automatic Track")
                    };
                    egui::ComboBox::from_id_salt("comparison-audio-track")
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            if original_only
                                && ui.selectable_label(silent, "Off").clicked()
                                && !silent
                            {
                                self.comparison_options.audio = crate::comparison::AudioSide::Off;
                                self.comparison_options.audio_track = None;
                                playback_changed = true;
                            }
                            let mut select_track =
                                |ui: &mut egui::Ui, index: Option<u32>, label: &str| {
                                    let selected =
                                        !silent && self.comparison_options.audio_track == index;
                                    if ui.selectable_label(selected, label).clicked() && !selected {
                                        if original_only {
                                            self.comparison_options.audio =
                                                crate::comparison::AudioSide::Original;
                                        }
                                        self.comparison_options.audio_track = index;
                                        playback_changed = true;
                                    }
                                };
                            select_track(ui, None, "Automatic Track");
                            for track in
                                selected_tracks.iter().filter(|track| track.kind == "audio")
                            {
                                select_track(ui, Some(track.index), &track.label);
                            }
                        });
                }
                let mute_changed = ui
                    .add(Checkbox::new(&mut self.comparison_options.muted, "Mute"))
                    .changed();
                let volume_changed = ui
                    .add(
                        egui::Slider::new(&mut self.comparison_options.volume, 0..=100)
                            .text("Volume")
                            .suffix("%"),
                    )
                    .changed();
                if mute_changed || volume_changed {
                    self.comparison_player
                        .set_volume(if self.comparison_options.muted {
                            0
                        } else {
                            self.comparison_options.volume
                        });
                }
                playback_changed |= mute_changed;
                egui::ComboBox::from_id_salt("comparison-speed")
                    .selected_text(format!("{}×", self.comparison_options.speed))
                    .show_ui(ui, |ui| {
                        for speed in [0.5, 0.75, 1.0, 1.25, 1.5, 2.0] {
                            playback_changed |= ui
                                .selectable_value(
                                    &mut self.comparison_options.speed,
                                    speed,
                                    format!("{speed}×"),
                                )
                                .changed();
                        }
                    });
            });
            ui.horizontal_wrapped(|ui| {
                let selectors = [
                    (
                        "comparison-original-subtitle",
                        if original_only {
                            "Subtitles"
                        } else {
                            "Original Subtitles"
                        },
                        &tracks.original,
                        &mut self.comparison_options.original_subtitle,
                    ),
                    (
                        "comparison-compressed-subtitle",
                        "Compressed Subtitles",
                        &tracks.compressed,
                        &mut self.comparison_options.compressed_subtitle,
                    ),
                ];
                for (salt, label, available, selected) in selectors
                    .into_iter()
                    .take(if original_only { 1 } else { 2 })
                {
                    ui.label(label);
                    egui::ComboBox::from_id_salt(salt)
                        .selected_text(
                            selected
                                .and_then(|ordinal| {
                                    available.iter().find(|track| {
                                        track.kind == "subtitle" && track.ordinal == ordinal
                                    })
                                })
                                .map(|track| track.label.as_str())
                                .unwrap_or("Off"),
                        )
                        .show_ui(ui, |ui| {
                            playback_changed |=
                                ui.selectable_value(selected, None, "Off").changed();
                            for track in available.iter().filter(|track| track.text_subtitle()) {
                                playback_changed |= ui
                                    .selectable_value(selected, Some(track.ordinal), &track.label)
                                    .changed();
                            }
                        })
                        .response
                        .on_hover_text("Choose an embedded text subtitle track for this preview.");
                }
            });
            ui.horizontal_wrapped(|ui| {
                let mut loop_enabled = self.comparison_options.loop_range.is_some();
                if ui
                    .add(Checkbox::new(&mut loop_enabled, "Loop Range"))
                    .changed()
                {
                    self.comparison_options.loop_range =
                        loop_enabled.then_some((0.0, preview.duration_seconds));
                    playback_changed = true;
                }
                if let Some((mut start, mut end)) = self.comparison_options.loop_range {
                    if ui.button("Set Start Here").clicked() {
                        start = self.seek_seconds.min((end - 0.1).max(0.0));
                        playback_changed = true;
                    }
                    if ui.button("Set End Here").clicked() && self.seek_seconds > start + 0.1 {
                        end = self.seek_seconds;
                        playback_changed = true;
                    }
                    ui.label(format!(
                        "{} to {}",
                        format_duration(start),
                        format_duration(end)
                    ));
                    self.comparison_options.loop_range = Some((start, end));
                }
            });
            if playback_changed {
                self.start_comparison(self.comparison_playing);
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(if original_only {
                        "Open in Default Player"
                    } else {
                        "Open Original"
                    })
                    .clicked()
                {
                    actions.push(Action::Open(preview.original.clone()));
                }
                if !original_only
                    && ui
                        .button(if self.comparison_is_estimate {
                            "Open Excerpt"
                        } else {
                            "Open Sample"
                        })
                        .clicked()
                {
                    actions.push(Action::Open(preview.compressed.clone()));
                }
                if original_only
                    && self.previous_excerpt.as_ref().is_some_and(|excerpt| {
                        excerpt.original == preview.original
                            && excerpt.settings_signature == preview.settings_signature
                    })
                    && ui.button("Back to Comparison").clicked()
                {
                    actions.push(Action::RestoreExcerpt);
                }
                if (original_only || self.comparison_is_estimate)
                    && self.sample_matches_settings()
                    && self
                        .sample
                        .as_ref()
                        .is_some_and(|sample| sample.original == preview.original)
                    && ui.button("Compare Full Sample").clicked()
                {
                    actions.push(Action::FullSampleComparison);
                }
                if !original_only
                    && !self.comparison_is_estimate
                    && ui.button("Measure Quality").clicked()
                {
                    actions.push(Action::Analyse);
                }
            });
        });
        if !original_only {
            ui.weak("Choose Original, Compressed or Off under Sound. Switching pictures keeps your sound choice. Preview controls do not change the output.").on_hover_text("The audio device provides the playback clock. Late preview pictures are skipped to keep sound synchronised. Embedded text subtitles are supported; bitmap subtitles require the output review player.");
        }
    }

    fn exit_comparison_fullscreen(&mut self, ctx: &egui::Context) {
        self.comparison_fullscreen = false;
        self.comparison_player.stop();
        self.comparison_playing = false;
        self.comparison_options = PreviewOptions {
            panel_width: 640,
            panel_height: 360,
            fps: 24,
            ..self.comparison_options
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
    }

    fn header_percent(&self) -> Option<f32> {
        if let Some(checking) = &self.progress.verification {
            return checking.media_percent;
        }
        if let Some(progress) = &self.analysis_progress {
            return progress["BatchPercent"]
                .as_f64()
                .and_then(|percent| display_overall_percent(percent, false))
                .map(|percent| percent as f32);
        }
        if self.progress.run_results.is_some() {
            return self.progress.queue_percent().map(|percent| percent as f32);
        }
        if let Some(snapshot) = &self.progress.work_snapshot {
            return snapshot
                .batch_percent
                .and_then(|percent| display_overall_percent(percent, self.progress.terminal))
                .map(|percent| percent as f32);
        }
        if self.progress.phase == "Discovery" {
            return None;
        }
        self.progress
            .last_update
            .and_then(|_| {
                display_overall_percent(self.progress.batch_percent as f64, self.progress.terminal)
            })
            .map(|percent| percent as f32)
    }

    fn progress_eta(&self, overall: bool) -> String {
        if overall && self.pause_requested {
            return "Finishing active videos before stopping".into();
        }
        if self.progress.terminal {
            return "Finished".into();
        }
        if self.paused {
            return "Paused".into();
        }
        if self.progress.verification.is_some() {
            return "Checking saved media".into();
        }
        if self.analysis_progress.is_some()
            && !estimate_is_fresh(self.progress.last_update, std::time::Instant::now())
        {
            return "Measurement ETA Updating".into();
        }
        if let Some(progress) = &self.analysis_progress {
            return measurement_eta_text(progress, overall);
        }
        if self.controller.is_busy()
            && !estimate_is_fresh(self.progress.last_update, std::time::Instant::now())
        {
            return "ETA Calculating".into();
        }
        if let Some(snapshot) = &self.progress.work_snapshot {
            if snapshot.relearning_eta {
                return "ETA Updating".into();
            }
            if overall {
                if let Some(run) = &self.progress.run_results {
                    return queue_eta_text(run, self.stop_requested);
                }
                return snapshot.batch_eta.map_or_else(
                    || "Overall ETA Calculating".into(),
                    |eta| format!("Overall ETA {}", work_eta_text(eta)),
                );
            }
            return snapshot.stage_eta.map_or_else(
                || "ETA Calculating".into(),
                |eta| format!("ETA {}", work_eta_text(eta)),
            );
        }
        if overall && let Some(run) = &self.progress.run_results {
            return queue_eta_text(run, self.stop_requested);
        }
        let point = if overall {
            self.progress.batch_eta
        } else {
            self.progress.file_eta
        };
        let range = if overall {
            self.progress.batch_eta_range
        } else {
            self.progress.file_eta_range
        };
        if let Some((lower, upper)) = range
            .filter(|(low, high)| point.is_none_or(|seconds| seconds >= *low && seconds <= *high))
        {
            format!(
                "ETA {} to {}",
                format_duration(lower as f64),
                format_duration(upper as f64)
            )
        } else {
            eta_text(point)
        }
    }

    fn shutdown_control(&mut self, ui: &mut egui::Ui) {
        let response = shutdown_completion_control(
            ui,
            &mut self.shutdown_after_completion,
            &mut self.shutdown_countdown,
            std::time::Instant::now(),
        );
        ui.ctx().data_mut(|data| {
            data.insert_temp(egui::Id::new("shutdown-global-control-rect"), response.rect);
            data.insert_temp(
                egui::Id::new("shutdown-global-control-enabled"),
                response.enabled(),
            );
        });
    }

    // A right-hand queue can shrink to an icon. Keep the switch in the same
    // bottom corner there and on pages without a queue.
    fn shutdown_footer(&mut self, ctx: &egui::Context) {
        if !self.shutdown_countdown.is_armed()
            && (!compact_header(ctx) || self.comparison_fullscreen)
        {
            egui::TopBottomPanel::bottom("completion-footer")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(crate::themes::current(ctx).panel)
                        .inner_margin(egui::Margin::symmetric(WORKSPACE_SIDE_INSET, 8)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space((ui.available_width() - shutdown_width(ui)).max(0.0));
                        self.shutdown_control(ui);
                    });
                });
        }
    }

    fn queue_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        contents: impl FnOnce(&mut Self, &mut egui::Ui),
    ) {
        if compact_header(ui.ctx())
            || self.effective_right_dock
            || self.shutdown_countdown.is_armed()
        {
            contents(self, ui);
            return;
        }
        let width = ui.available_width() - shutdown_width(ui) - ui.spacing().item_spacing.x;
        if width < 340.0 {
            contents(self, ui);
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() - shutdown_width(ui)).max(0.0));
                self.shutdown_control(ui);
            });
        } else {
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(width, ui.spacing().interact_size.y),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_width(width);
                        contents(self, ui);
                    },
                );
                self.shutdown_control(ui);
            });
        }
    }

    fn queue_dock(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        ctx.data_mut(|data| data.insert_temp(egui::Id::new("compression-toolbar-docked"), false));
        if !matches!(
            self.page,
            Page::Compression | Page::Integrity | Page::MediaTools
        ) {
            self.shutdown_footer(ctx);
            return;
        }
        if self.page != self.last_dock_page {
            self.dock_scope = scope_for_page(self.page);
            self.last_dock_page = self.page;
            if matches!(
                self.tab,
                DetailTab::Analysis | DetailTab::Skipped | DetailTab::Completed
            ) && self.page != Page::Compression
            {
                self.tab = DetailTab::Queue;
            }
        }
        if let Some(smoke) = &mut self.smoke_dock {
            let frame = self.rendered_frames + 1;
            if smoke
                .delayed_queue
                .as_ref()
                .is_some_and(|(delay, _)| frame >= *delay)
                && let Some((_, queue)) = smoke.delayed_queue.take()
            {
                self.queue = queue;
                self.queue_revision = self.queue_revision.wrapping_add(1);
                self.completed_index.get_mut().take();
                smoke.delayed_loaded = true;
            }
            if smoke.toggle_frames.contains(&frame) {
                self.app_preferences.queue_dock_collapsed =
                    !self.app_preferences.queue_dock_collapsed;
                smoke.toggles += 1;
            }
        }
        use crate::dock_layout::{self, Axis, Request};
        let rows = self.dock_row_count();
        let scope = match self.dock_scope {
            DockScope::All => 0,
            DockScope::Compression => 1,
            DockScope::Integrity => 2,
            DockScope::MediaTools => 3,
        };
        self.app_preferences.queue_dock_collapsed = self.dock_visibility.observe(
            scope,
            rows,
            self.app_preferences.queue_dock_collapsed,
            self.tab == DetailTab::Queue,
        );
        let frame = egui::Frame::new()
            .fill(crate::themes::current(ctx).panel)
            .inner_margin(egui::Margin::symmetric(WORKSPACE_SIDE_INSET, 8));
        self.effective_right_dock = self.app_preferences.queue_dock_position == "right"
            && ctx.available_rect().width() >= 900.0;
        if self.effective_right_dock {
            self.shutdown_footer(ctx);
            if self.app_preferences.queue_dock_collapsed {
                let style = ctx.style();
                let text = crate::themes::current(ctx).text;
                let label_width = ctx.fonts_mut(|fonts| {
                    fonts
                        .layout_no_wrap("Queue".into(), egui::TextStyle::Body.resolve(&style), text)
                        .size()
                        .x
                });
                let width = (label_width.max(panel_toggle_size(&style))
                    + frame.total_margin().sum().x)
                    .ceil()
                    .max(72.0);
                egui::SidePanel::right("queue-dock-right-collapsed")
                    .show_separator_line(false)
                    .exact_width(width)
                    .resizable(false)
                    .frame(frame)
                    .show(ctx, |ui| {
                        paint_sidebar(ui, frame.inner_margin, true);
                        ui.vertical_centered(|ui| {
                            panel_visibility_toggle(
                                ui,
                                PanelToggle::RightDock,
                                &mut self.app_preferences.queue_dock_collapsed,
                            );
                            ui.label("Queue");
                            if self.checking_queue() {
                                ui.label("…").on_hover_text("Checking saved results");
                            } else {
                                ui.label(self.queue_rows().to_string())
                                    .on_hover_text("Rows in queue");
                            }
                            if self.active_work().is_none() {
                                let _ =
                                    self.cpu_budget_menu(ui, "collapsed-right-cpu-budget", true);
                                ui.label(format!("{}%", crate::cpu_budget::limit()));
                            }
                            if self.is_busy() && !self.shutdown_countdown.is_armed() {
                                activity_indicator(
                                    ui,
                                    self.active_work().is_some_and(|work| work.paused),
                                );
                            }
                        })
                    });
            } else {
                let available = ctx.available_rect().width();
                let plan = self.dock_layout.plan(Request {
                    axis: Axis::Right,
                    preferred: self.app_preferences.queue_dock_width,
                    available,
                    viewport_limit: available * 0.55,
                    minimum: 280.0,
                    rows,
                    populated_goal: 520.0,
                    populated_minimum: 360.0,
                });
                let id = egui::Id::new("queue-dock-right");
                dock_layout::apply_panel(ctx, id, plan);
                let response = egui::SidePanel::right(id)
                    .show_separator_line(false)
                    .default_width(plan.extent)
                    .width_range(plan.minimum..=plan.maximum)
                    .resizable(true)
                    .frame(frame)
                    .show(ctx, |ui| {
                        paint_sidebar(ui, frame.inner_margin, true);
                        dock_layout::fill_panel(ui, Axis::Right);
                        self.dock_contents(ui, actions, plan.extent < 916.0);
                    });
                paint_queue_grip(&response.response, Axis::Right);
                self.dock_layout.observe_resize(
                    ctx,
                    id,
                    Axis::Right,
                    response.response.rect.width(),
                );
                self.app_preferences.queue_dock_width = self
                    .dock_layout
                    .preferred(Axis::Right)
                    .unwrap_or(plan.preferred);
                self.app_preferences.queue_dock_width_manual = self.dock_layout.manual(Axis::Right);
            }
        } else if self.app_preferences.queue_dock_collapsed {
            show_collapsed_bottom_dock(ctx, frame, |ui| self.queue_toolbar(ui, Self::dock_heading));
        } else {
            let available = ctx.available_rect();
            let style = ctx.style();
            let text_height = ctx.fonts_mut(|fonts| {
                fonts
                    .row_height(&egui::TextStyle::Body.resolve(&style))
                    .max(fonts.row_height(&egui::TextStyle::Button.resolve(&style)))
            });
            let row_height = (text_height + 14.0)
                .max(style.spacing.interact_size.y)
                .max(text_height + style.spacing.button_padding.y * 2.0);
            let toolbar = (text_height + style.spacing.button_padding.y * 2.0)
                .max(style.spacing.interact_size.y)
                + style.spacing.item_spacing.y;
            let table_chrome = 16.0
                + text_height
                + 16.0
                + style.spacing.item_spacing.y * 2.0
                + 12.0
                + style.spacing.scroll.allocated_width();
            let queue_actions = usize::from(self.tab == DetailTab::Queue) as f32;
            let media_controls =
                if self.tab == DetailTab::Queue && self.dock_scope == DockScope::MediaTools {
                    if self.media_tools.is_busy() { 5.0 } else { 2.0 }
                } else {
                    0.0
                };
            let full_chrome = table_chrome + toolbar * (2.0 + queue_actions + media_controls);
            let compact = available.width() < 916.0
                || available.height() * 0.68 < full_chrome + 2.0 * row_height;
            // Reserve a compact toolbar line for wrapping and footer chrome.
            let chrome = if compact {
                table_chrome + toolbar * (2.0 + queue_actions + media_controls)
            } else {
                full_chrome
            };
            let (mut goal, minimum) = dock_layout::bottom_content(rows, chrome, row_height);
            if self.page == Page::Compression && self.tab == DetailTab::Queue && rows > 8 {
                goal = goal.max(available.height() * 0.65);
            }
            let fill_workspace = self.page == Page::Compression
                && self.compression_workspace_busy()
                && !self.queue.is_empty();
            let dock_summary = fill_workspace && available.height() < 360.0;
            ctx.data_mut(|data| {
                data.insert_temp(egui::Id::new("compression-toolbar-docked"), dock_summary)
            });
            let reserved = if dock_summary {
                0.0
            } else if fill_workspace {
                90.0
            } else if self.compression_workspace_busy() {
                132.0
            } else {
                196.0
            };
            let expanded_limit = (available.height() - reserved).max(minimum);
            let requested = ctx
                .data_mut(|data| {
                    data.remove_temp::<bool>(egui::Id::new("queue-use-available-space"))
                })
                .unwrap_or(false);
            if requested {
                self.dock_layout.restore(Axis::Bottom, expanded_limit, true);
            }
            let manual_expanded = self.dock_layout.manual(Axis::Bottom)
                && self
                    .dock_layout
                    .preferred(Axis::Bottom)
                    .is_some_and(|height| height > available.height() * 0.68);
            let limit = if available.height() < 280.0
                && self.tab == DetailTab::Queue
                && self.dock_scope == DockScope::Compression
                && rows > 0
            {
                available.height()
            } else if fill_workspace || requested || manual_expanded {
                expanded_limit
            } else {
                available.height() * 0.68
            };
            let mut plan = self.dock_layout.plan(Request {
                axis: Axis::Bottom,
                preferred: self.app_preferences.queue_dock_height,
                available: available.height(),
                viewport_limit: limit,
                minimum: chrome.max(140.0),
                rows,
                populated_goal: goal,
                populated_minimum: minimum,
            });
            // This is a temporary presentation choice. The saved preferred size
            // remains unchanged unless the panel's own handle is dragged.
            if fill_workspace && !plan.manual {
                plan.extent = plan.maximum;
            }

            let id = egui::Id::new("queue-dock-bottom");
            dock_layout::apply_panel(ctx, id, plan);
            let response = egui::TopBottomPanel::bottom(id)
                .show_separator_line(false)
                .default_height(plan.extent)
                .height_range(plan.minimum..=plan.maximum)
                .resizable(true)
                .frame(frame)
                .show(ctx, |ui| {
                    dock_layout::fill_panel(ui, Axis::Bottom);
                    self.dock_contents(ui, actions, compact);
                });
            paint_queue_grip(&response.response, Axis::Bottom);
            self.dock_layout
                .observe_resize(ctx, id, Axis::Bottom, response.response.rect.height());
            self.app_preferences.queue_dock_height = self
                .dock_layout
                .preferred(Axis::Bottom)
                .unwrap_or(plan.preferred);
            self.app_preferences.queue_dock_height_manual = self.dock_layout.manual(Axis::Bottom);
        }
        if self.dock_scope == DockScope::Integrity
            && let Some(smoke) = self
                .smoke_dock
                .as_mut()
                .filter(|smoke| smoke.context_menu && smoke.context_input == 0)
        {
            smoke.context_target = self.health.gui_context_target();
        }
    }

    fn dock_row_count(&self) -> usize {
        if self.tab == DetailTab::Completed {
            return self.completed_index().rows().len();
        }
        if self.tab == DetailTab::Skipped {
            return self.skipped_videos.len();
        }
        self.queue_rows()
    }

    fn queue_rows(&self) -> usize {
        match self.dock_scope {
            DockScope::Compression => self.queue.len(),
            DockScope::Integrity => self.health.visible_queue_count(),
            DockScope::MediaTools => self.media_tools.queue_row_count(),
            DockScope::All => scoped_dock_count(
                self.dock_scope,
                self.queue.len(),
                self.health.queue_count(),
                self.media_tools.queue_row_count(),
            ),
        }
    }
    fn compression_display_counts(&self) -> (usize, usize) {
        displayed_batch_counts(&self.progress, self.active_kind, || {
            (self.pending_compression_count(), self.queue.len())
        })
    }

    fn checking_queue(&self) -> bool {
        checking_queue(self.dock_scope, self.progress.verification.is_some())
    }

    fn dock_pending_count(&self) -> usize {
        match self.dock_scope {
            DockScope::Compression => self.compression_display_counts().0,
            DockScope::Integrity => self.health.visible_queue_count(),
            DockScope::MediaTools => self.media_tools.queue_count(),
            DockScope::All => scoped_dock_count(
                self.dock_scope,
                self.compression_display_counts().0,
                self.health.queue_count(),
                self.media_tools.queue_count(),
            ),
        }
    }

    fn dock_view_menu(&mut self, ui: &mut egui::Ui) {
        if self.page == Page::Compression && self.compression_workspace_busy() {
            if let Some(checking) = &self.progress.verification {
                ui.label(checking.status());
            } else {
                let (remaining, total) = self.compression_display_counts();
                ui.label(remaining_count_text(ui, remaining, total));
            }
            ui.label(format!(
                "{} · {} · {}",
                handling_short(if !self.settings.replace_originals {
                    2
                } else if self.settings.move_originals {
                    0
                } else {
                    1
                }),
                self.settings.advanced_encoding.video_codec.to_uppercase(),
                resolution_label(self.settings.max_height)
            ));
            ui.separator();
        }

        if self.page == Page::Compression && self.app_preferences.queue_dock_position == "bottom" {
            if ui.add_enabled(self.dock_row_count()>0,egui::Button::new("Use Available Space")).on_hover_text("Expand the bottom queue while retaining space for processing controls. The divider remains resizable.").clicked(){self.app_preferences.queue_dock_collapsed=false;ui.ctx().data_mut(|data|data.insert_temp(egui::Id::new("queue-use-available-space"),true));ui.close();}
            ui.separator();
        }

        if ui
            .selectable_label(self.dock_scope == scope_for_page(self.page), "Current Page")
            .clicked()
        {
            self.dock_scope = scope_for_page(self.page);
            ui.close();
        }
        if ui
            .selectable_label(self.dock_scope == DockScope::All, "All Operations")
            .clicked()
        {
            self.dock_scope = DockScope::All;
            ui.close();
        }
    }

    fn dock_heading(&mut self, ui: &mut egui::Ui) {
        let mut rects = Vec::new();
        ui.horizontal(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            let toggle = panel_visibility_toggle(
                ui,
                PanelToggle::BottomDock,
                &mut self.app_preferences.queue_dock_collapsed,
            );
            rects.push(toggle.rect);
            let short = ui.max_rect().width() < 540.0;
            let title = match self.dock_scope {
                DockScope::Integrity if short => "Results",
                _ if short => "Queue",
                DockScope::All => "All Operations",
                DockScope::Compression => "Compression Queue",
                DockScope::Integrity => "Integrity Results",
                DockScope::MediaTools => "Media Tools Queue",
            };
            let detail = if self.checking_queue() {
                if short {
                    "Checking…".to_owned()
                } else {
                    "Checking saved results".to_owned()
                }
            } else {
                match self.dock_scope {
                    DockScope::Compression
                        if !self.queue_has_snapshot
                            && self.queue.is_empty()
                            && !self.settings.source.is_empty()
                            && self.active_work().is_none() =>
                    {
                        "Not scanned".to_owned()
                    }
                    DockScope::Compression | DockScope::MediaTools => {
                        format!("{} remaining", self.dock_pending_count())
                    }
                    DockScope::Integrity => format!("{} results", self.queue_rows()),
                    DockScope::All => format!(
                        "{} rows · {} remaining",
                        self.queue_rows(),
                        self.compression_display_counts().0 + self.media_tools.queue_count()
                    ),
                }
            };
            let palette = crate::themes::current(ui.ctx());
            let gap = ui.spacing().item_spacing.x;
            let free = ui.available_width() - button_width(ui, "View") - 2.0 * gap;
            let title_width = button_width(ui, title) + gap;
            let compact_detail = if free < button_width(ui, &detail) {
                detail.replace(" remaining", " left")
            } else {
                detail.clone()
            };
            let detail_width = button_width(ui, &detail);
            let idle = self.active_work().is_none();
            let show_cpu =
                idle && free >= title_width + detail_width + button_width(ui, "CPU 100%") + gap;
            if free >= title_width + detail_width {
                ui.label(title)
                    .on_hover_text("Expand the queue to review videos and actions.");
            }
            ui.add_sized(
                [
                    free.min(detail_width).max(1.0),
                    ui.spacing().interact_size.y,
                ],
                egui::Label::new(RichText::new(&compact_detail).color(palette.accent)).truncate(),
            )
            .on_hover_text(&detail);
            rects.push(
                ui.menu_button("View", |ui| {
                    if idle && !show_cpu {
                        self.cpu_budget_menu(ui, "compact-dock-cpu", true);
                    }
                    self.dock_view_menu(ui);
                })
                .response
                .rect,
            );
            if show_cpu {
                rects.push(self.cpu_budget_menu(ui, "dock-cpu-budget", true).rect);
                if self.shutdown_countdown.is_armed() {
                    ui.weak("Complete");
                } else if self.is_busy() {
                    activity_indicator(ui, self.active_work().is_some_and(|work| work.paused));
                } else if self.state.starts_with("Stopped") {
                    crate::pixel_activity::show_status(ui, crate::pixel_activity::Status::Stopped);
                    ui.weak("Stopped");
                } else if !short {
                    ui.weak("Ready");
                }
            }
        });
        let fits = rects.iter().all(|rect| {
            rect.is_finite()
                && rect.width() > 0.0
                && rect.height() > 0.0
                && ui.clip_rect().expand(0.5).contains_rect(*rect)
        });
        ui.ctx()
            .data_mut(|data| data.insert_temp(egui::Id::new("dock-heading-controls-fit"), fits));
    }

    fn dock_contents(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, compact: bool) {
        if !self.app_preferences.queue_dock_collapsed {
            self.details_card(ui, actions, compact);
        }
    }

    fn compression_queue_menu(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Vec<Action>,
        clicked: Option<usize>,
    ) {
        let data = self.compression_rows();
        let selected = self.selected_compression_paths();
        let review_selected = self
            .queue_cache
            .borrow_mut()
            .selected_for_review(&data, &self.queue_selection);
        let blocked = self.is_busy() || self.close_dialog || self.setup_close_dialog;
        ui.set_max_width((ui.ctx().content_rect().width() - 32.0).clamp(180.0, 340.0));
        ui.menu_button("Selection", |ui| {
            if queue_selection_button_state(
                ui,
                &mut self.queue_selection,
                &data.all,
                review_selected.len() == data.all.len(),
            )
            .clicked()
            {
                ui.close();
            }
            if ui.button("Select Completed For Review").clicked() {
                self.queue_selection.clear();
                for row in data.rows.iter().filter(|row| row.complete) {
                    self.queue_selection.toggle(&row.path, true);
                }
                ui.close();
            }
        });
        ui.menu_button("Add & Source", |ui| {
            // Availability is lexical. The scan worker validates the actual
            // location after selection; repaint never waits for network I/O.
            let can_add = !blocked && !self.settings.source.trim().is_empty();
            if ui
                .add_enabled(!blocked, egui::Button::new("Choose Source Folders…"))
                .clicked()
            {
                actions.push(Action::BrowseSourceFolder);
                ui.close();
            }
            if ui
                .add_enabled(!blocked, egui::Button::new("Choose Source Videos…"))
                .clicked()
            {
                actions.push(Action::BrowseSourceFile);
                ui.close();
            }
            ui.separator();
            if ui
                .add_enabled(can_add, egui::Button::new("Add Videos…"))
                .clicked()
            {
                actions.push(Action::QueueAddVideos);
                ui.close();
            }
            if ui
                .add_enabled(can_add, egui::Button::new("Add Subfolder…"))
                .clicked()
            {
                actions.push(Action::QueueAddFolder);
                ui.close();
            }
        });
        ui.separator();
        let target = clicked
            .or_else(|| analysis_target(&self.queue, &review_selected, self.selected_item))
            .filter(|index| *index < self.queue.len());
        ui.menu_button("Return",|ui|{
        let can_return=!blocked&&!self.settings.work.trim().is_empty();
        if ui.add_enabled(can_return&&!review_selected.is_empty(),egui::Button::new(format!("Return Selected ({})…",review_selected.len())))
            .on_hover_text("Review completed outputs for the checked compression rows. A preview verifies every match before anything is returned.").clicked(){actions.push(Action::ReturnVerifiedOutputs(review_selected.as_ref().clone()));ui.close();}
        if let Some(item)=target.and_then(|index|self.queue.get(index)){
            ui.add(egui::Label::new(item.path.file_name().unwrap_or_default().to_string_lossy()).truncate()).on_hover_text(item.path.display().to_string());
            if ui.add_enabled(can_return,egui::Button::new("Return This Video…")).clicked(){actions.push(Action::ReturnVerifiedOutputs(vec![item.path.clone()]));ui.close();}
        }
        });
        ui.menu_button("Processing",|ui|{
        if ui.add_enabled(self.can_start_processing()&&!selected.is_empty(),egui::Button::new(format!("Process Selected ({})",selected.len())))
            .on_hover_text("Process checked, unfinished compression rows only. Completed rows can be selected for review and are never reprocessed by this action.").clicked(){actions.push(Action::StartSelected(selected.as_ref().clone()));ui.close();}
            if ui.add_enabled(self.can_start_processing()&&!data.pending.is_empty(),egui::Button::new(format!("Process All Remaining ({})",data.pending.len()))).clicked(){actions.push(Action::StartBatch);ui.close();}
            let recover: Vec<_> = review_selected.iter().filter(|path| {
                self.queue_result_status.get(&crate::queue_selection::key(path))
                    .is_none_or(|status| !matches!(status.as_str(), "Kept" | "Replaced"))
            }).cloned().collect();
            if !recover.is_empty() && ui.add_enabled(!blocked && !self.settings.work.trim().is_empty(),
                egui::Button::new(format!("Recover & Compress Selected ({})", recover.len())))
                .on_hover_text("Check the selected videos. Use existing verified recovery copies or recover new ones, then apply Compression settings for review.")
                .clicked()
            {
                actions.push(Action::ReviewAndFix { paths: recover, saved_batch: None });
                ui.close();
            }
            let running=self.controller.is_busy()&&self.active_kind==Some(RunKind::Library)&&!self.stop_requested;
            if ui.add_enabled(running&&self.can_finish_current()&&!self.paused&&!self.pause_requested,egui::Button::new(if self.settings.processing_mode=="concurrent"{"Stop After Active Videos"}else{"Stop After Current Video"})).clicked(){actions.push(Action::Pause);ui.close();}
            if ui.add_enabled(running&&self.paused,egui::Button::new("Resume")).clicked(){actions.push(Action::Resume);ui.close();}
            if ui.add_enabled(self.controller.is_busy()&&!self.stop_requested,egui::Button::new("Stop Safely")).clicked(){actions.push(Action::Stop);ui.close();}
        });
        if let Some(index) = target {
            let original = self.queue[index].path.clone();
            let output = self
                .queue_outputs
                .get(&crate::queue_selection::key(&original))
                .cloned();
            ui.menu_button("Review", |ui| {
                ui.add(
                    egui::Label::new(original.file_name().unwrap_or_default().to_string_lossy())
                        .truncate(),
                )
                .on_hover_text(original.display().to_string());
                if ui
                    .add_enabled(
                        self.can_analyse_row(index),
                        egui::Button::new("Analyse File"),
                    )
                    .on_disabled_hover_text(
                        "Finish the active analysis or replacement review before switching videos.",
                    )
                    .clicked()
                {
                    self.selected_item = Some(index);
                    self.queue_details_open = true;
                    ui.close();
                }
                if ui
                    .add_enabled(!blocked, egui::Button::new("Preview File"))
                    .clicked()
                {
                    actions.push(Action::PreviewFile(original.clone()));
                    ui.close();
                }
                if ui
                    .add_enabled(!blocked, egui::Button::new("Create Sample For This Video"))
                    .clicked()
                {
                    actions.push(Action::SampleSelected(original.clone()));
                    ui.close();
                }
                if ui
                    .add_enabled(!blocked, egui::Button::new("Estimate Saving"))
                    .clicked()
                {
                    actions.push(Action::Estimate(original.clone()));
                    ui.close();
                }
                if ui
                    .add_enabled(!blocked, egui::Button::new("Load Existing Sample"))
                    .clicked()
                    && self.select_review_row(index)
                {
                    actions.push(Action::LoadSample);
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !blocked && self.sample_matches_file(&original),
                        egui::Button::new("Measure Sample Quality"),
                    )
                    .clicked()
                {
                    actions.push(Action::Analyse);
                    ui.close();
                }
            });
            ui.menu_button("Open", |ui| {
                let available = !self.open_task.is_pending();
                if ui
                    .add_enabled(available, egui::Button::new("Open Original"))
                    .clicked()
                {
                    actions.push(Action::Open(original.clone()));
                    ui.close();
                }
                if ui
                    .add_enabled(
                        available && original.parent().is_some(),
                        egui::Button::new("Open Original Location"),
                    )
                    .clicked()
                {
                    if let Some(parent) = original.parent() {
                        actions.push(Action::Open(parent.into()));
                    }
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(
                        available && output.is_some(),
                        egui::Button::new("Open Output"),
                    )
                    .clicked()
                {
                    if let Some(path) = output.clone() {
                        actions.push(Action::Open(path));
                    }
                    ui.close();
                }
                if ui
                    .add_enabled(
                        available && output.as_ref().and_then(|path| path.parent()).is_some(),
                        egui::Button::new("Open Output Location"),
                    )
                    .clicked()
                {
                    if let Some(parent) = output.as_ref().and_then(|path| path.parent()) {
                        actions.push(Action::Open(parent.into()));
                    }
                    ui.close();
                }
            });
        }
        ui.separator();
        ui.menu_button("Queue Management",|ui|{
            let count=self.queue_undo.as_ref().map_or(0,crate::queue_presentation::UndoRemoval::len);
            if ui.add_enabled(!blocked&&count>0,egui::Button::new(format!("Undo Removal ({count})"))).clicked(){actions.push(Action::UndoQueueRemoval);ui.close();}
            if ui.add_enabled(!blocked&&!review_selected.is_empty(),egui::Button::new(format!("Remove Selected Rows ({})",review_selected.len()))).on_hover_text("Remove queue entries. Media and completed-output records are retained.").clicked(){actions.push(Action::RemoveQueueRows(review_selected.as_ref().clone()));ui.close();}
            if ui.add_enabled(!blocked&&!data.all.is_empty(),egui::Button::new("Clear Compression Queue")).clicked(){actions.push(Action::RemoveQueueRows(data.all.clone()));ui.close();}
            if ui.add_enabled(!blocked&&self.source_and_work_set(),egui::Button::new("Rescan Source")).clicked(){actions.push(Action::Scan);ui.close();}
            ui.separator();
        ui.menu_button("Columns",|ui|{
            ui.add(Checkbox::new(&mut self.app_preferences.queue_show_technical_columns,"Show Technical Columns"));
            let id=self.compression_table_id();
            if ui.button("Reset Columns").on_hover_text("Restore this table's automatic column widths and default sorting. Queue entries are retained.").clicked(){self.queue_column_reset.request(id);ui.close();}
        });
        });
    }

    fn compression_table_id(&self) -> &'static str {
        if self.app_preferences.queue_show_technical_columns {
            "shared-video-results-technical"
        } else if self.dock_scope == DockScope::All {
            "shared-video-results-summary-all"
        } else {
            "shared-video-results-summary"
        }
    }

    fn queue_contents(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, short: bool) {
        if self.dock_scope == DockScope::Integrity {
            let busy = self.is_busy() || self.close_dialog;
            actions.extend(
                self.health
                    .show_results(ui, &self.settings, busy, true, &self.saved_batches)
                    .into_iter()
                    .map(|action| Action::Health(Box::new(action))),
            );
            return;
        }
        if self.dock_scope == DockScope::MediaTools {
            let blocked = self.controller.is_busy()
                || self.watched_folders.queue_active()
                || self.setup.is_busy()
                || !self.comparison_player.is_idle()
                || self.shutdown_countdown.is_armed()
                || self.close_dialog;
            self.media_tools.queue_ui(ui, blocked);
            if self.media_tools.take_add_operations_requested() {
                self.request_page(Page::MediaTools);
            }
            return;
        }
        let data = self.compression_rows();
        if !short {
            let selected = self.selected_compression_paths();
            let review_selected = self
                .queue_cache
                .borrow_mut()
                .selected_for_review(&data, &self.queue_selection);
            ui.horizontal_wrapped(|ui|{
            ui.menu_button(if self.dock_scope==DockScope::All{"Compression Actions"}else{"Actions"},|ui|self.compression_queue_menu(ui,actions,None));
            if self.dock_scope==DockScope::Compression{
                let response=queue_selection_button_state(ui,&mut self.queue_selection,&data.all,review_selected.len()==data.all.len());
                ui.ctx().data_mut(|state|state.insert_temp(egui::Id::new("queue-select-all-rect"),response.rect));
                ui.weak(format!("{} selected",review_selected.len())).on_hover_text("Process Selected uses checked unfinished videos. Use Recover & Compress Selected to work with recovery copies.");
                if review_selected.len()>selected.len(){ui.weak(format!("{} for review",review_selected.len()-selected.len()));}
                let target=analysis_target(&self.queue, &review_selected, self.selected_item);
                let label=if review_selected.len()>1 {"Analyse focused file"}else{"Analyse File"};
                let response=ui.add_enabled(target.is_some_and(|i|self.can_analyse_row(i)),egui::Button::new(label)).on_disabled_hover_text("Finish the active analysis or replacement review before switching videos.");
                if let Some(index)=target {
                    let path=&self.queue[index].path;
                    if response.on_hover_text(path.display().to_string()).clicked() {
                        self.selected_item=Some(index);
                        self.queue_details_open=true;
                    }
                    if review_selected.len()>1{
                        ui.add(egui::Label::new(path.file_name().unwrap_or_default().to_string_lossy()).truncate()).on_hover_text(path.display().to_string());
                    }
                }
            }else{ui.weak("Mixed operations").on_hover_text("Compression Actions affects compression rows only. Right-click a row for the actions belonging to its operation.");}
            self.dock_table.first_column_button(ui);
        });
        }
        self.queue_column_reset
            .apply(ui.ctx(), &mut self.dock_table);
        use crate::queue_presentation::{Kind, Row};
        let rows = if self.dock_scope == DockScope::All {
            let revisions = (
                self.health.presentation_revision(),
                self.media_tools.presentation_revision(),
            );
            let mut cache = self.queue_cache.borrow_mut();
            cache.combined(&data, revisions, || {
                let mut extra = Vec::new();
                for row in self.health.queue_rows() {
                    extra.push(Row {
                        kind: Kind::Integrity,
                        index: None,
                        path: row.path.clone(),
                        key: crate::queue_selection::key(&row.path),
                        size: row.size_bytes,
                        duration: row.duration_seconds,
                        complete: false,
                        fields: vec![
                            row.path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned(),
                            "Integrity & Repair".into(),
                            format_bytes(row.size_bytes),
                            format_duration(row.duration_seconds),
                            String::new(),
                            String::new(),
                            String::new(),
                            crate::health_ui::display_status(row).to_owned(),
                        ],
                    });
                }
                for (path, size, operation, status) in self.media_tools.queue_snapshot() {
                    extra.push(Row {
                        kind: Kind::MediaTools,
                        index: None,
                        key: crate::queue_selection::key(&path),
                        fields: vec![
                            path.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned(),
                            operation,
                            if size > 0 {
                                format_bytes(size)
                            } else {
                                "Pending".into()
                            },
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                            status,
                        ],
                        path,
                        size,
                        duration: 0.0,
                        complete: false,
                    });
                }
                extra
            })
        } else {
            data.rows.clone()
        };
        if rows.is_empty() {
            ui.weak("Choose a source and scan, or add media operations.");
            return;
        }
        let technical = self.app_preferences.queue_show_technical_columns;
        let logical: Vec<usize> = if technical {
            (0..9).collect()
        } else if self.dock_scope == DockScope::All {
            vec![0, 1, 2, 3, 4, 8]
        } else {
            vec![0, 1, 3, 4, 8]
        };
        let sort = self
            .dock_table
            .sort
            .and_then(|(slot, ascending)| logical.get(slot).map(|column| (*column, ascending)));
        let media_selection =
            (self.dock_scope == DockScope::All).then(|| self.media_tools.checked_operations());
        let (order, selection_order) = self.queue_cache.borrow_mut().ordered(
            &rows,
            sort,
            &self.queue_selection,
            media_selection,
        );
        use crate::ui_table::{self, Column};
        let all_columns = [
            Column::selection(
                ui,
                if ui.available_width() < 260.0 {
                    ""
                } else {
                    "Select"
                },
            ),
            Column::new("Video", 280.0, 136.0, 2.0),
            Column::new("Operation", 130.0, 80.0, 0.0),
            Column::new("Size", 100.0, 70.0, 0.0),
            Column::new("Duration", 85.0, 70.0, 0.0),
            Column::new("Video Details", 220.0, 90.0, 0.0),
            Column::new("Audio", 95.0, 70.0, 0.0),
            Column::new("Colour", 100.0, 70.0, 0.0),
            Column::new("Status", 210.0, 100.0, 1.0),
        ];
        let columns: Vec<_> = logical
            .iter()
            .map(|column| all_columns[*column].clone())
            .collect();
        let mut table = std::mem::take(&mut self.dock_table);
        let id = self.compression_table_id();
        let mut navigate = None;
        let active_key = if self.controller.is_busy() {
            Some(crate::queue_selection::key(Path::new(&self.progress.file)))
        } else {
            None
        };
        let active_status = format!(
            "{} · {}%",
            self.progress.phase,
            self.progress.file_percent.floor() as u32
        );
        ui_table::show(
            ui,
            id,
            &columns,
            &mut table,
            order.len(),
            |ui, slot| {
                let column = logical[slot];
                if column == 0 {
                    58.0
                } else {
                    rows.iter()
                        .map(|row| ui_table::text_width(ui, &row.fields[column - 1]))
                        .fold(0.0_f32, f32::max)
                }
            },
            |ui, index, slot| {
                let row = &rows[order[index]];
                let column = logical[slot];
                let response = if column == 0 {
                    if row.kind == Kind::Compression {
                        let mut checked = self.queue_selection.contains_key(&row.key);
                        let data_skip =
                            self.queue_result_status
                                .get(&row.key)
                                .is_some_and(|status| {
                                    status == crate::queue_presentation::AUXILIARY_DATA_SKIP
                                });
                        let help = match (data_skip, row.complete) {
                            (true, false) => "Check to retry with data tracks omitted.",
                            (true, true) => {
                                "Enable Omit Auxiliary Data Tracks to retry this video."
                            }
                            (false, true) => {
                                "Completed rows can be selected for review and return."
                            }
                            (false, false)
                                if self
                                    .queue_result_status
                                    .get(&row.key)
                                    .is_some_and(|s| s == "Failed") =>
                            {
                                "Held for review. Check this video and use Recover & Compress Selected."
                            }
                            (false, false) => "Select for processing or review.",
                        };
                        let response = ui.add(Checkbox::new(&mut checked, "")).on_hover_text(help);
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                response.enabled(),
                                checked,
                                format!("Select {}", row.fields[0]),
                            )
                        });
                        if response.changed() {
                            self.queue_selection.toggle(&row.path, checked);
                            self.selected_item = row.index;
                        }
                        response
                    } else if row.kind == Kind::MediaTools {
                        self.media_tools.shared_checkbox(ui, &row.path)
                    } else {
                        ui.label("")
                    }
                } else if column == 1 {
                    let checked = match row.kind {
                        Kind::Compression => self.queue_selection.contains_key(&row.key),
                        Kind::MediaTools => {
                            self.media_tools.checked_operations().contains(&row.key)
                        }
                        Kind::Integrity => false,
                    };
                    let response = ui_table::filename_cell(ui, checked, &row.fields[0], &row.path);
                    if response.clicked() {
                        if row.kind == Kind::Compression {
                            let modifiers = ui.input(|input| input.modifiers);
                            self.queue_selection.click(
                                &row.path,
                                &selection_order,
                                modifiers.ctrl || modifiers.command,
                                modifiers.shift,
                            );
                            self.selected_item = row.index;
                        } else {
                            navigate = Some((row.kind, row.path.clone()));
                        }
                    }
                    if response.double_clicked() && row.kind == Kind::Compression {
                        self.selected_item = row.index;
                        self.queue_details_open = true;
                    }
                    response
                } else {
                    let text = if column == 8 && row.is_active_compression(active_key.as_deref()) {
                        &active_status
                    } else {
                        &row.fields[column - 1]
                    };
                    ui.add(egui::Label::new(text).sense(egui::Sense::click()))
                        .on_hover_text(text)
                };
                if row.kind == Kind::Compression {
                    if column == 1
                        && index == 0
                        && let Some(smoke) = self
                            .smoke_dock
                            .as_mut()
                            .filter(|smoke| smoke.context_menu && smoke.context_input == 0)
                    {
                        smoke.context_target = Some(response.rect.center());
                    }
                    if response.secondary_clicked() {
                        self.queue_selection.context(&row.path);
                        self.selected_item = row.index;
                    }
                    let menu = egui::Popup::context_menu(&response)
                        .id(egui::Id::new((
                            "compression-file-menu",
                            id,
                            &row.key,
                            column,
                        )))
                        .show(|ui| {
                            if let Some(smoke) = &mut self.smoke_dock {
                                smoke.context_opened = true;
                            }
                            self.queue_selection.context(&row.path);
                            self.selected_item = row.index;
                            self.queue_cache.borrow_mut().keep_menu_order();
                            self.compression_queue_menu(ui, actions, row.index);
                        });
                    if let (Some(menu), Some(smoke)) = (menu, self.smoke_dock.as_mut()) {
                        smoke.context_rect = Some(menu.response.rect);
                    }
                } else {
                    egui::Popup::context_menu(&response)
                        .id(egui::Id::new((
                            "operation-file-menu",
                            id,
                            &row.path,
                            column,
                            row.kind == Kind::Integrity,
                        )))
                        .show(|ui| {
                            self.queue_cache.borrow_mut().keep_menu_order();
                            if row.kind == Kind::Integrity {
                                let busy = self.is_busy() || self.close_dialog;
                                actions.extend(
                                    self.health
                                        .row_context_menu(
                                            ui,
                                            &row.path,
                                            &self.settings,
                                            busy,
                                            &self.saved_batches,
                                        )
                                        .into_iter()
                                        .map(|action| Action::Health(Box::new(action))),
                                );
                            } else {
                                let blocked = self.controller.is_busy()
                                    || self.watched_folders.queue_active()
                                    || self.setup.is_busy()
                                    || !self.comparison_player.is_idle()
                                    || self.shutdown_countdown.is_armed()
                                    || self.close_dialog;
                                self.media_tools.row_context_menu(ui, &row.path, blocked);
                            }
                        });
                }
            },
        );
        self.dock_table = table;
        self.queue_column_reset
            .apply(ui.ctx(), &mut self.dock_table);
        if let Some((kind, path)) = navigate {
            let (page, scope) = match kind {
                Kind::Integrity => (Page::Integrity, DockScope::Integrity),
                Kind::MediaTools => (Page::MediaTools, DockScope::MediaTools),
                Kind::Compression => return,
            };
            if self.request_page(page) {
                self.dock_scope = scope;
                match kind {
                    Kind::Integrity => {
                        self.health.focus_queue_path(&path);
                    }
                    Kind::MediaTools => {
                        self.media_tools.focus_queue_path(&path);
                    }
                    Kind::Compression => {}
                }
            }
        }
    }

    fn dock_tab_caption(&self, tab: DetailTab) -> String {
        match tab {
            DetailTab::Queue => queue_counter_caption(self.checking_queue(), self.queue_rows()),
            DetailTab::Activity => "Activity".into(),
            DetailTab::Completed => format!("Completed ({})", self.completed_index().rows().len()),
            DetailTab::Skipped => {
                if self.progress.verification.is_some() {
                    "Skipped".into()
                } else {
                    format!("Skipped ({})", self.skipped_videos.len())
                }
            }
            DetailTab::Analysis => "Measurements".into(),
            DetailTab::Log => format!("Log ({})", self.logs.len()),
        }
    }

    fn dock_navigation(
        &mut self,
        ui: &mut egui::Ui,
        compact: bool,
        actions: &mut Vec<Action>,
        short: bool,
    ) {
        let bounds = ui.available_rect_before_wrap();
        let mut accessibility = self.app_preferences.accessibility.clone();
        accessibility.navigation_hints &= matches!(self.page, Page::Compression | Page::Integrity);
        let tabs_width: f32 = dock_tab_order(self.page)
            .iter()
            .map(|&(tab, shortcut)| {
                let label = crate::accessibility::navigation_label(
                    ui.style(),
                    &accessibility,
                    crate::accessibility::Action::SubTab(shortcut),
                    &self.dock_tab_caption(tab),
                );
                label
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::TextStyle::Button,
                    )
                    .size()
                    .x
                    .ceil()
                    + 2.0 * ui.spacing().button_padding.x
                    + ui.spacing().item_spacing.x
            })
            .sum();
        let controls = button_width(ui, "CPU 100%")
            + button_width(ui, "View")
            + 4.0 * ui.spacing().item_spacing.x
            + ui.spacing().interact_size.y;
        let compact = compact || tabs_width + controls > bounds.width();
        let response = ui.horizontal(|ui| {
            let panel = if self.effective_right_dock {
                PanelToggle::RightDock
            } else {
                PanelToggle::BottomDock
            };
            panel_visibility_toggle(ui, panel, &mut self.app_preferences.queue_dock_collapsed);
            let selected = self.dock_tab_caption(self.tab);
            let tabs = |ui: &mut egui::Ui, app: &mut Self| {
                for &(tab, shortcut) in dock_tab_order(app.page) {
                    let caption = app.dock_tab_caption(tab);
                    let label = crate::accessibility::navigation_label(
                        ui.style(),
                        &accessibility,
                        crate::accessibility::Action::SubTab(shortcut),
                        &caption,
                    );
                    ui.selectable_value(&mut app.tab, tab, label);
                }
            };
            if short {
                ui.menu_button("View", |ui| {
                    ui.vertical(|ui| tabs(ui, self));
                    if self.active_work().is_none() {
                        self.cpu_budget_menu(ui, "short-navigation-cpu", true);
                    }
                    self.dock_view_menu(ui);
                });
                ui.menu_button("Actions", |ui| {
                    self.compression_queue_menu(ui, actions, None);
                    self.dock_table.first_column_button(ui);
                });
                return;
            }
            if compact {
                let response = egui::ComboBox::from_id_salt("dock-view-selector")
                    .selected_text(&selected)
                    .truncate()
                    .width(
                        (ui.available_width()
                            - button_width(ui, "View")
                            - ui.spacing().item_spacing.x)
                            .clamp(36.0, 120.0),
                    )
                    .show_ui(ui, |ui| tabs(ui, self))
                    .response;
                response.ctx.accesskit_node_builder(response.id, |node| {
                    node.set_label("Queue view");
                    node.set_value(selected);
                });
            } else {
                tabs(ui, self);
            }
            let idle = self.active_work().is_none();
            let inline = ui.available_width()
                >= button_width(ui, "View")
                    + button_width(ui, "CPU 100%")
                    + 2.0 * ui.spacing().item_spacing.x;
            ui.menu_button("View", |ui| {
                if idle && !inline {
                    self.cpu_budget_menu(ui, "compact-navigation-cpu", true);
                }
                self.dock_view_menu(ui);
            });
            if idle && inline {
                let _ = self.cpu_budget_menu(ui, "dock-navigation-cpu", true);
            }
        });
        let fits = bounds.expand(0.5).contains_rect(response.response.rect);
        ui.ctx()
            .data_mut(|data| data.insert_temp(egui::Id::new("dock-heading-controls-fit"), fits));
    }

    fn skipped_contents(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let review_enabled = self.track_review_available();
        ui.horizontal_wrapped(|ui| {
            if ui.available_width() > 650.0 {
                ui.label(format!("{} skipped videos", self.skipped_videos.len()));
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.skipped_search)
                    .hint_text("Search videos or reasons")
                    .desired_width(220.0),
            );
            if ui.button("Clear Search").clicked() {
                self.skipped_search.clear();
            }
        });
        let query = self.skipped_search.trim().to_lowercase();
        let sort = self.skipped_table.sort;
        if self
            .skip_view
            .as_ref()
            .is_none_or(|view| view.query != query || view.sort != sort)
        {
            let mut matches: Vec<_> = self
                .skipped_videos
                .iter()
                .filter(|(_, row)| row.search.contains(&query))
                .collect();
            if let Some((column, ascending)) = sort {
                matches.sort_by(|a, b| {
                    let order = if column == 0 {
                        a.1.path.file_name().cmp(&b.1.path.file_name())
                    } else {
                        a.1.display.cmp(&b.1.display)
                    }
                    .then_with(|| a.0.cmp(b.0));
                    if ascending { order } else { order.reverse() }
                });
            }
            self.skip_view = Some(SkipView {
                query,
                sort,
                keys: matches.into_iter().map(|(key, _)| key.clone()).collect(),
            });
        }
        let rows = &self.skip_view.as_ref().unwrap().keys;
        if rows.is_empty() {
            ui.weak(if self.skipped_videos.is_empty() {
                "No skipped videos recorded for this batch."
            } else {
                "No skipped videos match the search."
            });
            return;
        }
        if ui.available_height() > 180.0 {
            ui.weak("Select a video to view every recorded reason and location actions.");
        }
        use crate::ui_table::{self, Column};
        let columns = [
            Column::new("Video", 300.0, 120.0, 1.0),
            Column::new("Skip Reasons", 500.0, 150.0, 2.0),
        ];
        ui_table::show(
            ui,
            "skipped-videos",
            &columns,
            &mut self.skipped_table,
            rows.len(),
            |_, column| if column == 0 { 420.0 } else { 700.0 },
            |ui, index, column| {
                let key = &rows[index];
                let row = &self.skipped_videos[key];
                let response = if column == 0 {
                    ui.selectable_label(
                        self.skipped_selected.as_ref() == Some(key),
                        row.path.file_name().unwrap_or_default().to_string_lossy(),
                    )
                    .on_hover_text(row.path.display().to_string())
                } else {
                    ui.add(egui::Label::new(&row.display).sense(egui::Sense::click()))
                        .on_hover_text(row.reasons.join("\n"))
                };
                if response.clicked() {
                    self.skipped_selected = Some(key.to_string());
                }
                response.context_menu(|ui| {
                    if ui
                        .add_enabled(review_enabled, egui::Button::new("Review Tracks"))
                        .clicked()
                    {
                        actions.push(Action::ReviewTracks(row.path.clone()));
                        ui.close();
                    }
                    if ui.button("View All Reasons").clicked() {
                        self.skipped_selected = Some(key.to_string());
                        ui.close();
                    }
                    if ui.button("Open Video").clicked() {
                        actions.push(Action::Open(row.path.clone()));
                        ui.close();
                    }
                    if let Some(parent) = row.path.parent()
                        && ui.button("Open Location").clicked()
                    {
                        actions.push(Action::Open(parent.into()));
                        ui.close();
                    }
                    if ui.button("Copy Reasons").clicked() {
                        ui.ctx().copy_text(
                            row.reasons
                                .iter()
                                .map(|reason| clear_track_warning(reason))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        );
                        ui.close();
                    }
                });
            },
        );
    }

    fn skipped_details_window(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        let review_enabled = self.track_review_available();
        if self.tab != DetailTab::Skipped || self.page != Page::Compression {
            return;
        }
        let Some(row) = self
            .skipped_selected
            .as_ref()
            .and_then(|key| self.skipped_videos.get(key))
        else {
            return;
        };
        let mut open = true;
        let viewport = ctx.content_rect();
        egui::Window::new("Skipped Video Details").id(egui::Id::new("skipped-video-details")).open(&mut open).resizable(true)
            .default_width(480.0_f32.min((viewport.width()-48.0).max(120.0))).max_width((viewport.width()-32.0).max(120.0)).max_height((viewport.height()-48.0).max(120.0))
            .show(ctx,|ui|{
                ui.add(egui::Label::new(egui::RichText::new(row.path.file_name().unwrap_or_default().to_string_lossy()).strong()).wrap()).on_hover_text(row.path.display().to_string());
                if row.historical {ui.label("Recorded result from the saved batch. Completed media has not been checked again in this session.");}
                if !row.historical&&!row.complete {ui.label("This item remains pending; the skipped operation did not complete the video.");}
                ui.separator();
                egui::ScrollArea::vertical().id_salt("skipped-all-reasons").max_height((viewport.height()*0.45).max(60.0)).show(ui,|ui|{for reason in &row.reasons{ui.label(format!("• {}",clear_track_warning(reason)));}});
                ui.separator();ui.horizontal_wrapped(|ui|{
                    if ui.add_enabled(review_enabled,egui::Button::new("Review Tracks")).on_hover_text("Inspect every stream and choose tracks for a separate output copy. The original is retained.").clicked(){actions.push(Action::ReviewTracks(row.path.clone()));}
                    if ui.button("Open Video").clicked(){actions.push(Action::Open(row.path.clone()));}
                    if let Some(parent)=row.path.parent()&& ui.button("Open Location").clicked(){actions.push(Action::Open(parent.into()));}
                    if ui.button("Copy Reasons").clicked(){ui.ctx().copy_text(row.reasons.iter().map(|reason|clear_track_warning(reason)).collect::<Vec<_>>().join("\n"));}
                });
            });
        if !open {
            self.skipped_selected = None;
        }
    }

    fn quality_results(&mut self, ui: &mut egui::Ui) {
        if self.scroll_to_analysis {
            ui.scroll_to_cursor(Some(egui::Align::Center));
            self.scroll_to_analysis = false;
        }
        if let Some(analysis) = &self.analysis {
            ui.horizontal_wrapped(|ui| {
                metric(
                    ui,
                    "SSIM",
                    &metric_value(
                        analysis,
                        &["SSIM", "ssim", "ssim_mean", "/ssim/All", "/ssim/mean"],
                    ),
                );
                metric(
                    ui,
                    "VMAF",
                    &metric_value(
                        analysis,
                        &["VMAF", "vmaf", "vmaf_mean", "/pooled_metrics/vmaf/mean"],
                    ),
                );
            });
            ui.weak("Higher scores indicate a closer match to the original picture. Check movement and fine detail in the player.");
            if analysis["ReferenceFrameRateReduced"] == true {
                ui.colored_label(ui.visuals().warn_fg_color,"The reference uses the reduced output frame rate. These scores do not measure the motion smoothness lost by removing frames.");
            }
            if analysis["ReferenceResized"] == true {
                ui.colored_label(ui.visuals().warn_fg_color,"The reference is resized to the output resolution. These scores do not measure all detail lost by downscaling.");
            }
            for name in ["SSIM", "VMAF"] {
                if let Some(error) = analysis.get(format!("{name}Error")).and_then(Value::as_str) {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("{name} unavailable: {}", truncate(error, 300)),
                    );
                }
            }
            egui::CollapsingHeader::new("Measurement Details").show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(160.0)
                    .show(ui, |ui| {
                        ui.monospace(serde_json::to_string_pretty(analysis).unwrap_or_default());
                    });
            });
            if ui.small_button("Read the Quality Guide").clicked()
                && self.request_page(Page::SettingsGuide)
            {
                self.guide.open_topic(crate::settings_guide::QUALITY);
            }
        } else {
            muted(
                ui,
                if self.analysis_progress.is_some() && self.controller.is_busy() {
                    "Measurement is running. The progress card above shows the current pass, percentage and ETA."
                } else {
                    "Create or load a full sample, then choose Measure Quality beside its picture comparison. Available metrics depend on the installed FFmpeg filters."
                },
            );
        }
    }

    fn completed_contents(&self, ui: &mut egui::Ui) {
        let index = self.completed_index();
        let completed = index.rows();
        if completed.is_empty() {
            muted(ui, "No successful results in this queue yet.");
            return;
        }
        let row_height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
        egui::ScrollArea::vertical()
            .id_salt("dock-completed-scroll")
            .show_rows(ui, row_height, completed.len(), |ui, range| {
                for index in range {
                    let row = &self.queue[completed[index]];
                    let key = crate::queue_selection::key(&row.path);
                    let name = row
                        .path
                        .file_name()
                        .unwrap_or(row.path.as_os_str())
                        .to_string_lossy();
                    let replaced = self
                        .queue_result_status
                        .get(&key)
                        .is_some_and(|status| status == "Replaced");
                    let result = if replaced {
                        "Original replaced"
                    } else {
                        "Separate copy saved"
                    };
                    let details = self.queue_outputs.get(&key).map_or_else(
                        || row.path.display().to_string(),
                        |output| {
                            format!(
                                "Source: {}\nOutput: {}",
                                row.path.display(),
                                output.display()
                            )
                        },
                    );
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), row_height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_height(row_height);
                            ui.add(egui::Label::new(format!("{result} · {name}")).truncate())
                                .on_hover_text(details);
                        },
                    );
                }
            });
    }

    fn details_card(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, compact: bool) {
        ui.scope(|ui| {
            let short=self.tab==DetailTab::Queue && self.dock_scope==DockScope::Compression &&
                 (ui.available_height()<200.0 || (ui.available_height()<300.0 && ui.available_width()<500.0));
            self.queue_toolbar(ui, |app, ui| app.dock_navigation(ui, compact || ui.available_width() < 720.0, actions,short));
            if !short { ui.add_space(4.0); }
            match self.tab {
                DetailTab::Queue => {self.queue_contents(ui,actions,short);}
                DetailTab::Completed => self.completed_contents(ui),
                DetailTab::Activity => {
                    egui::ScrollArea::vertical()
                        .id_salt("dock-activity-scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if self.page != Page::MediaTools || self.controller.is_busy() {
                                self.progress_card(ui, actions);
                            }
                            if self.page == Page::MediaTools || self.media_tools.is_busy() {
                                self.media_tools.dock_activity(ui);
                            }
                        });
                }
                DetailTab::Analysis => {egui::ScrollArea::vertical().id_salt("dock-quality-scroll").auto_shrink([false,false]).show(ui,|ui|{
                    self.quality_results(ui);
                });}

                DetailTab::Skipped=>{self.skipped_contents(ui,actions);}
                DetailTab::Log => {
                    ui.horizontal_wrapped(|ui| {
                        muted(ui, "The most recent 1,000 messages are shown. Completed runs remove temporary engine logs. Failed or interrupted runs archive recovery details in this PC's local app data; use Open Reports to find them.");
                        if ui.small_button("Copy log").clicked() { ui.ctx().copy_text(self.logs.iter().cloned().collect::<Vec<_>>().join("\n")); }
                    });
                    egui::ScrollArea::vertical().id_salt("log-scroll").stick_to_bottom(true).auto_shrink([false,false]).max_height(ui.available_height()).show(ui, |ui| {
                        for line in &self.logs { ui.monospace(line); }
                    });
                }
            }
        });
    }

    // Cancelling any stage cancels the complete exit intent. In particular,
    // permission to discard a draft belongs to this close attempt only.
    fn keep_app_open(&mut self) {
        self.force_exit = false;
        self.close_dialog = false;
        self.setup_close_dialog = false;
        self.close_after_stop = false;
        self.close_completion_seen = false;
        self.close_after_comparison = false;
        self.watch_close_prompt = false;
        self.discard_theme_on_close = None;
        self.theme_close_prompt = false;
        self.discard_watch_on_close = false;
        self.close_after_watch_save = false;
        self.close_after_pause = false;
        self.media_close_dialog = false;
        self.media_close_when_stopped = false;
        self.media_save_error = None;
        self.media_discard_on_close = false;
        self.media_tools.set_draft_save_suppressed(false);
    }

    fn save_batch_and_close(&mut self) {
        if self.active_kind != Some(RunKind::Library) || !self.controller.is_busy() {
            return;
        }
        self.error = None;
        if !self.controller.can_pause() {
            self.close_after_stop = true;
            self.close_completion_seen = false;
            self.request_stop();
            return;
        }
        match self.controller.stop_after_current_video() {
            Ok(()) => {
                self.pause_requested = true;
                self.close_after_pause = false;
                self.close_after_stop = true;
                self.close_completion_seen = false;
            }
            Err(error) => self.fail(error),
        }
    }

    fn edit_watch_before_exit(&mut self, ctx: &egui::Context) {
        self.keep_app_open();
        if self.comparison_fullscreen {
            self.exit_comparison_fullscreen(ctx);
        }
        self.page = Page::WatchedFolders;
        self.watched_folders.select_subtab(0);
        ctx.request_repaint();
    }

    fn close_window(&mut self, ctx: &egui::Context) {
        if !self.automation_enabled
            && let Some(preview) =
                ctx.data(|data| data.get_temp::<String>(egui::Id::new("close-dialog-preview")))
        {
            let phase = match preview.as_str() {
                "finished" => CloseDialogPhase::Finished,
                "draining" => CloseDialogPhase::Closing { draining: true },
                "stopping" => CloseDialogPhase::Closing { draining: false },
                "concurrent" => CloseDialogPhase::Processing {
                    library: true,
                    concurrent: true,
                },
                _ => CloseDialogPhase::Processing {
                    library: true,
                    concurrent: false,
                },
            };
            let _ = close_dialog_ui(ctx, phase, None);
            return;
        }

        if self.handle_close_to_tray(ctx) {
            return;
        }
        let requested = self.actual_close_requested(ctx);
        if requested
            && self.discard_theme_on_close.as_ref() != Some(self.theme_editor.draft())
            && self.theme_editor.dirty(&self.app_preferences.custom_themes)
        {
            self.theme_editor.cancel_switch();
            self.theme_close_prompt = true;
        }
        if self.theme_close_prompt {
            if requested {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            let modal = egui::Modal::new(egui::Id::new("theme-before-exit")).show(ctx, |ui| {
                ui.set_max_width((ctx.content_rect().width() - 48.).clamp(120., 400.));
                ui.heading("Save your theme before exiting?");
                ui.label("Your draft contains changes to the theme.");
                if let Some(warning) = &self.preferences.warning {
                    ui.colored_label(ui.visuals().error_fg_color, warning);
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            self.preferences.enabled && self.preferences.writable,
                            egui::Button::new("Save & Exit"),
                        )
                        .clicked()
                    {
                        return Some(0);
                    }
                    if ui.button("Discard & Exit").clicked() {
                        return Some(1);
                    }
                    if ui.button("Keep Editing").clicked() {
                        return Some(2);
                    }
                    None
                })
                .inner
            });
            let decision = if modal.should_close() {
                Some(2)
            } else {
                modal.inner
            };
            if let Some(choice) = decision {
                let mut exit = choice == 1;
                if choice == 0 {
                    let editor = self.theme_editor.clone();
                    let old = self.app_preferences.custom_themes.clone();
                    if self
                        .theme_editor
                        .save_before_exit(&mut self.app_preferences.custom_themes)
                        .is_ok()
                    {
                        exit = self.persist_theme(
                            ctx,
                            editor,
                            old,
                            self.app_preferences.theme.clone(),
                        );
                    }
                }
                if exit {
                    self.discard_theme_on_close =
                        (choice == 1).then(|| self.theme_editor.draft().clone());
                    self.theme_close_prompt = false;
                    self.force_exit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    self.keep_app_open();
                    if self.comparison_fullscreen {
                        self.exit_comparison_fullscreen(ctx);
                    }
                    self.page = Page::AppSettings;
                    self.settings_browser.open(AppSettingsTab::Appearance);
                }
                ctx.request_repaint();
            }
            return;
        }
        if requested && self.watched_folders.saving() {
            self.close_after_watch_save = true;
        }
        if self.close_after_watch_save {
            if self.watched_folders.saving() {
                if requested {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
                ctx.request_repaint_after(Duration::from_millis(30));
                return;
            }
            self.close_after_watch_save = false;
            if !self.discard_watch_on_close && self.watched_folders.save_failed() {
                if requested {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                }
                self.edit_watch_before_exit(ctx);
                return;
            }
            if !requested {
                self.force_exit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }
        if requested
            && !self.discard_watch_on_close
            && (self.watched_folders.dirty_profile() || self.watched_folders.save_failed())
        {
            self.watch_close_prompt = true;
        }
        if self.watch_close_prompt {
            if requested {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            let modal = egui::Modal::new(egui::Id::new("watch-profile-exit")).show(ctx, |ui| {
                ui.heading("Unsaved Watch Folders changes");
                if self.watched_folders.save_failed() {
                    ui.label(
                        "A save failed. Keep editing to check the error, or exit without saving.",
                    );
                } else {
                    ui.label("Save the profile before exiting?");
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            self.watched_folders.dirty_profile()
                                && self.watched_folders.can_save_profile(),
                            egui::Button::new("Save & Exit"),
                        )
                        .clicked()
                    {
                        self.watched_folders.save_profile();
                        self.watch_close_prompt = false;
                        self.close_after_watch_save = true;
                    }
                    if ui.button("Discard & Exit").clicked() {
                        // Preserve the draft if another close guard cancels exit.
                        self.watch_close_prompt = false;
                        self.discard_watch_on_close = true;
                        self.close_after_watch_save = true;
                    }
                    if ui.button("Keep Editing").clicked() {
                        self.edit_watch_before_exit(ctx);
                    }
                });
            });
            if self.watch_close_prompt && modal.should_close() {
                self.edit_watch_before_exit(ctx);
            }
            if self.close_after_watch_save {
                ctx.request_repaint();
            }
            return;
        }
        match self
            .subtitle_providers
            .close_guard(ctx, ctx.input(|input| input.viewport().close_requested()))
        {
            crate::subtitle_providers_ui::CloseAction::Wait => return,
            crate::subtitle_providers_ui::CloseAction::KeepEditing => {
                self.keep_app_open();
                if self.comparison_fullscreen {
                    self.exit_comparison_fullscreen(ctx);
                }
                self.page = Page::AppSettings;
                self.settings_browser
                    .open(AppSettingsTab::SubtitleProviders);
                return;
            }
            crate::subtitle_providers_ui::CloseAction::Allow => {}
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            self.media_tools.stop_preview();
            if !self.media_discard_on_close
                && let Err(error) = self.media_tools.save_draft()
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.media_save_error = Some(error);
                self.page = Page::MediaTools;
                self.media_tools.show_editor();
            }
            if self.media_tools.is_busy() || self.watched_folders.queue_active() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.media_close_dialog = true;
            }
        }
        if let Some(error) = self.media_save_error.clone() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            egui::Window::new("Subtitle Draft Could Not Be Saved").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER,Vec2::ZERO).show(ctx,|ui|{
                ui.set_max_width(460.0);ui.label(error);ui.label("Unsaved edits remain open. Return to the editor to export them, or retry saving before closing.");
                if ui.button("Return To Editor").clicked(){self.keep_app_open();}
                if ui.button("Retry Save And Close").clicked(){self.media_save_error=None;ctx.send_viewport_cmd(egui::ViewportCommand::Close);}
                if ui.button("Discard Unsaved Changes And Close").clicked(){self.media_save_error=None;self.media_discard_on_close=true;self.media_tools.set_draft_save_suppressed(true);ctx.send_viewport_cmd(egui::ViewportCommand::Close);}
            });
            return;
        }
        if self.media_close_dialog {
            egui::Window::new("Close Active Media Safely").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER,Vec2::ZERO).show(ctx,|ui|{
                ui.set_max_width(440.0);
                if self.media_tools.is_busy() || self.watched_folders.queue_active() {
                    ui.label("Media work is active. Originals remain protected while the current operation stops.");
                    if !self.media_close_when_stopped && ui.button("Stop And Close").clicked() {
                        self.media_tools.stop();
                        self.watched_folders.stop();
                        self.media_close_when_stopped = true;
                    }
                    if ui.button("Keep App Open").clicked() {
                        self.keep_app_open();
                    }
                } else {
                    self.media_close_dialog = false;
                    if self.media_close_when_stopped {
                        self.media_close_when_stopped = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        self.keep_app_open();
                    }
                }
            });
            if self.media_tools.is_busy() || self.watched_folders.queue_active() {
                return;
            }
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            self.comparison_after_stop = None;
        }
        if ctx.input(|input| input.viewport().close_requested())
            && !self.comparison_player.is_idle()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.comparison_player.stop();
            self.comparison_playing = false;
            self.close_after_comparison = true;
        }
        if self.close_after_comparison && self.comparison_player.is_idle() {
            self.close_after_comparison = false;
            if self.setup.is_busy() {
                self.setup_close_dialog = true;
            } else if self.controller.is_busy() {
                self.close_dialog = true;
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if self.setup.is_busy() && ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.setup_close_dialog = true;
        }
        if self.setup_close_dialog {
            egui::Window::new("Finish setup before closing").collapsible(false).resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO).show(ctx, |ui| {
                    ui.set_max_width(440.0);
                    if self.setup.is_busy() {
                        ui.label("A setup operation is still active. Finish any installer prompts in its separate window, then wait for the result.");
                        ui.horizontal(|ui| { crate::pixel_activity::show(ui); ui.label("Waiting for setup to finish…"); });
                    } else {
                        ui.label("The setup operation has finished. The app can be closed.");
                        if ui.button("Close the app").clicked() { ctx.send_viewport_cmd(egui::ViewportCommand::Close); }
                    }
                    if ui.button("Keep App Open").clicked() { self.keep_app_open(); }
                });
        }
        if self.setup.is_busy() {
            return;
        }
        if ctx.input(|input| input.viewport().close_requested()) && self.controller.is_busy() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_dialog = true;
            // The existing stop owns restoration. Remember the X instead
            // of asking the user to start a second stop or quit while it drains.
            join_existing_stop(
                self.stop_requested,
                &mut self.close_after_stop,
                &mut self.close_completion_seen,
            );
        }
        if self.close_after_stop
            && self.close_completion_seen
            && !self.is_busy()
            && !self.completion_shutdown.blocks(self.error.as_deref())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.close_dialog {
            let phase = if !self.controller.is_busy() {
                CloseDialogPhase::Finished
            } else if self.close_after_pause {
                CloseDialogPhase::FinishingStep
            } else if self.close_after_stop {
                CloseDialogPhase::Closing {
                    draining: self.pause_requested,
                }
            } else {
                CloseDialogPhase::Processing {
                    library: self.active_kind == Some(RunKind::Library),
                    concurrent: self.settings.processing_mode == "concurrent",
                }
            };
            match close_dialog_ui(ctx, phase, self.error.as_deref()) {
                Some(CloseDialogChoice::KeepOpen) => self.keep_app_open(),
                Some(CloseDialogChoice::Finish) => self.save_batch_and_close(),
                Some(CloseDialogChoice::Stop) => {
                    self.close_after_stop = true;
                    self.close_completion_seen = false;
                    if !self.stop_requested {
                        self.error = None;
                        self.request_stop();
                    }
                }
                Some(CloseDialogChoice::Close) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                None => {}
            }
        }
    }

    fn screenshot_smoke(&mut self, ctx: &egui::Context) {
        let Ok(path) = std::env::var("VIDEO_COMPRESSION_SCREENSHOT") else {
            return;
        };
        if self
            .gui_sample_test
            .as_ref()
            .is_some_and(|test| !test.progress_seen)
        {
            return;
        }
        self.rendered_frames = self.rendered_frames.saturating_add(1);
        for event in ctx.input(|input| input.events.clone()) {
            if let egui::Event::Screenshot { image, .. } = event {
                let bytes = image
                    .pixels
                    .iter()
                    .flat_map(|pixel| pixel.to_array())
                    .collect::<Vec<_>>();
                let result = image::save_buffer(
                    &path,
                    &bytes,
                    image.size[0] as u32,
                    image.size[1] as u32,
                    image::ColorType::Rgba8,
                );
                match result {
                    Ok(()) => {
                        self.screenshot_saved = true;
                        self.log(format!("UI screenshot saved: {path}"));
                    }
                    Err(error) => {
                        self.fail(format!("Cannot save UI screenshot: {error}"));
                        self.screenshot_saved = true;
                    }
                }
            }
        }
        if self.rendered_frames
            >= self
                .smoke_dock
                .as_ref()
                .map_or(4, |smoke| smoke.capture_frame)
            && !self.screenshot_requested
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            self.screenshot_requested = true;
        }
        if !self.screenshot_saved {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
        if self.screenshot_saved
            && let (Some(fixture), Some(state)) = (
                std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON"),
                std::env::var_os("VIDEO_COMPRESSION_SMOKE_STATE"),
            )
        {
            let fixture = PathBuf::from(fixture);
            let state = PathBuf::from(state);
            if state.is_absolute() && state.parent() == fixture.parent() && !state.exists() {
                let right = self.effective_right_dock;
                let panel =
                    egui::Id::new(match (right, self.app_preferences.queue_dock_collapsed) {
                        (true, true) => "queue-dock-right-collapsed",
                        (true, false) => "queue-dock-right",
                        (false, true) => "queue-dock-bottom-collapsed",
                        (false, false) => "queue-dock-bottom",
                    });
                let rect = egui::containers::panel::PanelState::load(ctx, panel)
                    .map_or(egui::Rect::NOTHING, |state| state.rect);
                let value = serde_json::json!({"Language":"en-GB","QueueRows":self.queue.len(),"HealthRows":self.health.report.as_ref().map_or(0,|report|report.rows.len()),"MediaRows":self.media_tools.queue_count(),"DockPosition":self.app_preferences.queue_dock_position,"EffectiveDockPosition":if right{"right"}else{"bottom"},"DockCollapsed":self.app_preferences.queue_dock_collapsed,"ZoomPercent":self.app_preferences.accessibility.zoom_percent,"TopTabCount":TOP_PAGES.len(),"MaxFrameRate":self.settings.max_frame_rate,"DockHeight":rect.height(),"DockWidth":rect.width(),"PreferredDockHeight":self.app_preferences.queue_dock_height,"PreferredDockWidth":self.app_preferences.queue_dock_width,"DelayedQueueLoaded":self.smoke_dock.as_ref().is_some_and(|smoke|smoke.delayed_loaded),"DockToggleCount":self.smoke_dock.as_ref().map_or(0,|smoke|smoke.toggles),"VisibleTableRows":if self.app_preferences.queue_dock_collapsed{0}else{match self.dock_scope{DockScope::Integrity=>self.health.visible_rows(),DockScope::MediaTools=>self.media_tools.visible_rows(),_=>self.dock_table.visible_rows}}});
                let controls = ctx.data(|data| {
                    data.get_temp::<egui::Rect>(egui::Id::new("compression-controls-rect"))
                });
                let mut value = value;
                value["QueueContextOpened"] = serde_json::json!(
                    self.smoke_dock
                        .as_ref()
                        .is_some_and(|smoke| smoke.context_opened)
                );
                value["EstimateSelectorFits"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<bool>(egui::Id::new("estimate-selector-fits"))
                }));
                value["LocationsHeaderEnabled"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<bool>(egui::Id::new("locations-header-enabled"))
                }));
                value["LocationsExpanded"] =
                    serde_json::json!(ctx.data(|data| {
                        data.get_temp::<bool>(egui::Id::new("locations-expanded"))
                    }));
                value["CompressionToolbarDocked"] = serde_json::json!(
                    ctx.data(
                        |data| data.get_temp::<bool>(egui::Id::new("compression-toolbar-docked"))
                    )
                    .unwrap_or(false)
                );
                value["CompressionControlsHeight"] =
                    serde_json::json!(controls.map(|rect| rect.height()));
                value["CompressionControlsFit"] =
                    serde_json::json!(controls.is_some_and(|rect| {
                        ctx.content_rect().expand(1.0).contains_rect(rect)
                    }));
                value["CompressionWorkspaceCompact"] = serde_json::json!(
                    ctx.data(|data| data
                        .get_temp::<bool>(egui::Id::new("compression-workspace-compact")))
                        .unwrap_or(false)
                );
                let return_probe = self.return_ui.probe();
                value["ReturnPreview"] = serde_json::json!({"Open":self.return_ui.is_open(),"DialogFits":return_probe.dialog_fits,
                        "FooterFits":return_probe.footer_controls_fit,"ReadySelected":return_probe.selected_ready,"Blocked":return_probe.blocked_rows,
                        "ExecuteEnabled":return_probe.execute_enabled,"ReplacementConfirmed":return_probe.replacement_confirmed,
                        "PrimaryRect":return_probe.primary_rect,"ConfirmationRect":return_probe.confirmation_rect});
                let sidebar = ctx
                    .data(|data| {
                        data.get_temp::<SidebarProbe>(egui::Id::new("compression-sidebar-probe"))
                    })
                    .unwrap_or_default();
                value["SidebarSettingsLocked"] = serde_json::json!(self.smoke_settings_locked);
                value["SidebarGroupHeadersEnabled"] = serde_json::json!(sidebar.headers_enabled);
                value["SidebarHelpEnabled"] = serde_json::json!(sidebar.help_enabled);
                value["EncodingControlsFit"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<bool>(egui::Id::new("encoding-controls-fit"))
                }));
                value["EncodingProfilesFit"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<bool>(egui::Id::new("encoding-profiles-fit"))
                }));
                for (key, id) in [
                    ("EncodingControlsRect", "encoding-controls-rect"),
                    ("EncodingProfilesRect", "encoding-profiles-rect"),
                ] {
                    value[key] = serde_json::json!(
                        ctx.data(|data| data.get_temp::<egui::Rect>(egui::Id::new(id)))
                            .map(|rect| [rect.min.x, rect.min.y, rect.max.x, rect.max.y])
                    );
                }
                value["CpuMenusEnabled"] = serde_json::json!(
                    ctx.data(
                        |data| data.get_temp::<Vec<bool>>(egui::Id::new("cpu-menu-enabled-probe"))
                    )
                    .unwrap_or_default()
                );
                value["AppliedCpuLimitPercent"] = serde_json::json!(crate::cpu_budget::limit());
                value["CpuBudgetError"] = serde_json::json!(self.cpu_budget_error);
                value["IntegrityDetailsFits"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<bool>(egui::Id::new("integrity-details-fits"))
                }));
                value["BrandName"] = serde_json::json!("EncBy");
                value["CloseDialogFits"] = serde_json::json!(
                    ctx.data(|data| data.get_temp::<bool>(egui::Id::new("close-dialog-fit")))
                );
                value["CloseDialogButtons"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<usize>(egui::Id::new("close-dialog-buttons"))
                }));
                value["ActiveWorkStripVisible"] = serde_json::json!(self.active_work().is_some());
                value["ActiveWorkControls"] =
                    serde_json::json!(ctx.data(|data| data.get_temp::<(Option<bool>, bool)>(
                        egui::Id::new("active-work-controls-probe")
                    )));
                value["ActiveWorkControlsFit"] = serde_json::json!(
                    ctx.data(
                        |data| data.get_temp::<bool>(egui::Id::new("active-work-controls-fit"))
                    )
                    .unwrap_or(false)
                );
                value["ActiveWorkControlRects"] = serde_json::json!(
                    ctx.data(
                        |data| data.get_temp::<Vec<(String, [f32; 4])>>(egui::Id::new(
                            "active-work-control-rects"
                        ))
                    )
                    .unwrap_or_default()
                );
                value["ActiveWorkViewport"] = serde_json::json!([
                    ctx.content_rect().min.x,
                    ctx.content_rect().min.y,
                    ctx.content_rect().max.x,
                    ctx.content_rect().max.y
                ]);
                value["HiddenUiDrawingSkipped"] = serde_json::json!(
                    ctx.data(|data| data.get_temp::<u64>(egui::Id::new("hidden-ui-skips")))
                        .unwrap_or(0)
                );
                value["CanLoadExistingSample"] = serde_json::json!(self.can_load_sample());
                value["QueueHasSnapshot"] = serde_json::json!(self.queue_has_snapshot);
                value["CompressionRemainingRows"] =
                    serde_json::json!(self.pending_compression_count());
                value["CompressionCompletedRows"] =
                    serde_json::json!(self.queue.len() - self.pending_compression_count());
                value["QueueDisplayedCount"] =
                    serde_json::json!((!self.checking_queue()).then(|| self.dock_pending_count()));
                value["QueueSelectAllVisible"] = serde_json::json!(
                    ctx.data(
                        |data| data.get_temp::<egui::Rect>(egui::Id::new("queue-select-all-rect"))
                    )
                    .is_some_and(|rect| ctx.content_rect().contains_rect(rect))
                );
                value["DockHeadingControlsFit"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<bool>(egui::Id::new("dock-heading-controls-fit"))
                }));
                let display_rect = ctx.data(|data| {
                    data.get_temp::<egui::Rect>(egui::Id::new("display-off-control-rect"))
                });
                value["DisplayOffControlVisible"] = serde_json::json!(
                    display_rect.is_some_and(|rect| ctx.content_rect().contains_rect(rect))
                );
                value["DisplayOffControlRect"] = serde_json::json!(
                    display_rect.map(|rect| [rect.min.x, rect.min.y, rect.max.x, rect.max.y])
                );
                value["DisplayOffControlEnabled"] = serde_json::json!(
                    ctx.data(
                        |data| data.get_temp::<bool>(egui::Id::new("display-off-control-enabled"))
                    )
                    .unwrap_or(false)
                );
                value["DisplayOffPending"] = serde_json::json!(self.display_off.is_pending());
                let shutdown_rect = ctx.data(|data| {
                    data.get_temp::<egui::Rect>(egui::Id::new("shutdown-global-control-rect"))
                });
                value["ShutdownControlVisible"] = serde_json::json!(
                    shutdown_rect.is_some_and(|rect| ctx.content_rect().contains_rect(rect))
                );
                value["ShutdownControlRect"] = serde_json::json!(
                    shutdown_rect.map(|rect| [rect.min.x, rect.min.y, rect.max.x, rect.max.y])
                );
                value["ShutdownControlEnabled"] = serde_json::json!(
                    ctx.data(|data| data
                        .get_temp::<bool>(egui::Id::new("shutdown-global-control-enabled")))
                        .unwrap_or(false)
                );
                value["ShutdownArmed"] = serde_json::json!(self.shutdown_countdown.is_armed());
                value["ShutdownRemainingSeconds"] = serde_json::json!(
                    self.shutdown_countdown
                        .remaining_seconds(std::time::Instant::now())
                );
                value["ShutdownSelected"] = serde_json::json!(self.shutdown_after_completion);
                value["ShutdownDueAttempts"] =
                    serde_json::json!(self.completion_shutdown.due_attempts);
                value["ShutdownReviewWarning"] =
                    serde_json::json!(self.completion_shutdown.review_notice.is_some());
                value["BlockingErrorPresent"] =
                    serde_json::json!(self.completion_shutdown.blocks(self.error.as_deref()));
                value["ReviewErrorPresent"] = serde_json::json!(self.error.is_some());
                value["HostAutomationEnabled"] = serde_json::json!(self.automation_enabled);

                value["HeaderPercent"] = serde_json::json!(self.header_percent());
                value["HeaderETA"] = serde_json::json!(self.progress_eta(true));
                value["VerificationActive"] =
                    serde_json::json!(self.progress.verification.is_some());
                value["VerificationChecked"] = serde_json::json!(
                    self.progress
                        .verification
                        .as_ref()
                        .map(|checking| checking.checked)
                );
                value["VerificationTotal"] = serde_json::json!(
                    self.progress
                        .verification
                        .as_ref()
                        .map(|checking| checking.total)
                );
                value["VerificationCurrentPercent"] = serde_json::json!(
                    self.progress
                        .verification
                        .as_ref()
                        .and_then(|checking| checking.media_percent)
                );
                value["VerificationVerifiedBytes"] = serde_json::json!(
                    self.progress
                        .verification
                        .as_ref()
                        .and_then(|checking| checking.verified_bytes)
                );
                value["VerificationTotalBytes"] = serde_json::json!(
                    self.progress
                        .verification
                        .as_ref()
                        .and_then(|checking| checking.total_bytes)
                );
                value["ActiveWorkStatus"] =
                    serde_json::json!(self.active_work().map(|work| work.status));
                value["RunElapsedText"] = serde_json::json!(self.progress.elapsed_text());
                value["RunTimerFinished"] =
                    serde_json::json!(self.progress.run_timer.finished.is_some());
                value["SkippedVideoCount"] = serde_json::json!(self.skipped_videos.len());
                value["SkippedVisibleTableRows"] =
                    serde_json::json!(self.skipped_table.visible_rows);
                value["SkippedReasonCount"] = serde_json::json!(
                    self.skipped_videos
                        .values()
                        .map(|row| row.reasons.len())
                        .sum::<usize>()
                );
                value["SavedBatchCount"] = serde_json::json!(self.saved_batches.len());
                value["SavedBatchControlsFit"] = serde_json::json!(ctx.data(|data| {
                    data.get_temp::<bool>(egui::Id::new("saved-batch-controls-fit"))
                }));
                value["RunResultCounts"]=serde_json::json!(self.progress.run_results.as_ref().map(|run|{let counts=run.counts(self.progress.active_files);
                        serde_json::json!({"Completed":counts.completed,"Skipped":counts.skipped,"Failed":counts.failed,"Active":counts.active,"Total":counts.total,"Label":counts.label()})}));
                value["ProgressVersioned"] =
                    serde_json::json!(self.progress.work_snapshot.is_some());
                if let Some(snapshot) = &self.progress.work_snapshot {
                    value["StageLabel"] = serde_json::json!(snapshot.stage_label);
                    value["StagePercent"] = serde_json::json!(snapshot.stage_percent);
                    value["WholeFilePercent"] = serde_json::json!(snapshot.file_percent);
                    value["OverallPercent"] = serde_json::json!(snapshot.batch_percent);
                    value["PendingStages"] = serde_json::json!(snapshot.unknown_remaining_phases);
                }
                value["SelectedCompressionRows"] = serde_json::json!(
                    self.queue_selection
                        .selected(
                            &self
                                .queue
                                .iter()
                                .map(|item| item.path.clone())
                                .collect::<Vec<_>>()
                        )
                        .len()
                );
                value["ContextInputSteps"] = serde_json::json!(
                    self.smoke_dock
                        .as_ref()
                        .map_or(0, |smoke| smoke.context_input)
                );
                value["ContextTarget"] = serde_json::json!(
                    self.smoke_dock
                        .as_ref()
                        .and_then(|smoke| smoke.context_target)
                        .map(|position| [position.x, position.y])
                );
                value["HealthContextOpened"] = serde_json::json!(self.health.context_menu_opened());
                value["RecoveryButtonsVisible"] =
                    serde_json::json!(self.health.recovery_buttons_visible());
                value["RecoveryPanelRects"] =
                    serde_json::json!(self.health.recovery_panel_rects().map(|rects| {
                        rects.map(|rect| [rect.min.x, rect.min.y, rect.max.x, rect.max.y])
                    }));
                let context_rect = if self.dock_scope == DockScope::Integrity {
                    self.health.context_menu_rect()
                } else {
                    self.smoke_dock
                        .as_ref()
                        .and_then(|smoke| smoke.context_rect)
                };
                value["ContextMenuFits"] =
                    serde_json::json!(context_rect.is_some_and(|rect| {
                        ctx.content_rect().expand(1.0).contains_rect(rect)
                    }));
                value["HealthAttemptStates"]=serde_json::json!(self.health.report.iter().flat_map(|report|report.rows.iter()).map(|row|serde_json::json!({"ContainerRepair":row.container_repair.state,"Salvage":row.salvage.state})).collect::<Vec<_>>());
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(state)
                {
                    let _ = std::io::Write::write_all(
                        &mut file,
                        serde_json::to_string_pretty(&value)
                            .unwrap_or_default()
                            .as_bytes(),
                    );
                }
            }
        }
        if self.screenshot_saved
            && std::env::var_os("VIDEO_COMPRESSION_SMOKE_EXIT").is_some()
            && !self.is_busy()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl eframe::App for CompressionApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, input: &mut egui::RawInput) {
        self.accessibility.capture_native_input(input);
        if let Some(smoke) = self.smoke_dock.as_mut().filter(|smoke| smoke.context_menu) {
            input.focused = true;
            if let Some(viewport) = input.viewports.get_mut(&input.viewport_id) {
                viewport.focused = Some(true);
            }
            input.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::WindowFocused(_) | egui::Event::PointerGone
                )
            });
            if self.rendered_frames >= 6
                && smoke.context_input < 2
                && let Some(position) = smoke.context_target
            {
                input.events.push(egui::Event::PointerMoved(position));
                input.events.push(egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Secondary,
                    pressed: smoke.context_input == 0,
                    modifiers: egui::Modifiers::NONE,
                });
                smoke.context_input += 1;
            }
        }
    }
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.completion_sound.stop();
        self.shutdown_countdown.cancel();
        let _ = self.power_guard.set_required(false);
        self.comparison_player.stop();
        self.media_tools.stop_preview();
        self.watched_folders.stop();
        let draft_saved = self.media_tools.save_draft().is_ok();
        self.save_preferences(true);
        self.tray = None;
        if !self.controller.is_busy() {
            self.track_health_work();
            for work in std::mem::take(&mut self.health_work_roots) {
                if let Err(error) = crate::health::cleanup_finished_runs(
                    &work,
                    &std::sync::atomic::AtomicBool::new(false),
                ) {
                    self.log(format!("Integrity cleanup retained working data: {error}"));
                }
            }
        }
        if draft_saved
            && !self.is_busy()
            && self.preferences.warning.is_none()
            && self.preferences.saved == self.preferences.observed
        {
            self.updates.on_exit(self.app_preferences.automatic_updates);
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(primary) = &self.primary_instance {
            let activation = primary.take_activation();
            ctx.request_repaint_after(Duration::from_millis(500));
            if activation {
                self.show_app(ctx);
            }
        }

        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::new("cpu-menu-enabled-probe"), Vec::<bool>::new())
        });
        if self.page != Page::AppSettings
            || self.settings_browser.current() != AppSettingsTab::Accessibility
            || self.theme_close_prompt
            || self.theme_editor.pending()
            || self.actual_close_requested(ctx)
            || self.close_dialog
            || self.media_close_dialog
            || self.setup_close_dialog
            || self.media_save_error.is_some()
            || self.comparison_fullscreen
            || self.subtitle_providers.close_pending()
            || self.watch_close_prompt
            || self.watched_folders.modal_pending()
        {
            self.accessibility.cancel_capture();
        }
        let shortcuts = self
            .accessibility
            .begin_frame(ctx, &mut self.app_preferences.accessibility);
        for shortcut in shortcuts {
            self.navigation_shortcut(ctx, shortcut);
        }
        self.completion_sound
            .poll(ctx, &mut self.app_preferences.completion_sound);
        self.stop_hidden_previews();
        self.media_tools.set_external_preview_blocked(
            self.controller.is_busy()
                || self.watched_folders.queue_active()
                || self.setup.is_busy()
                || !self.comparison_player.is_idle()
                || self.shutdown_countdown.is_armed()
                || self.close_dialog,
        );
        self.media_tools.poll(ctx);
        for message in self.media_tools.drain_logs() {
            self.log(message);
        }
        if self.hidden_to_tray || self.actual_close_requested(ctx) || self.page != Page::Integrity {
            self.health.close_frame_preview();
        }
        let exit_prompt = self.theme_close_prompt
            || self.watch_close_prompt
            || self.close_after_watch_save
            || self.actual_close_requested(ctx);
        let watch_blocked = exit_prompt
            || self.file_review.input.pending()
            || self.controller.is_busy()
            || self.return_ui.is_open()
            || self.health.frame_preview_open()
            || self.queue_validation.is_some()
            || !self.queue_add_pending.is_empty()
            || self.media_tools.is_busy()
            || self.media_tools.keep_awake()
            || self.setup.is_busy()
            || !self.comparison_player.is_idle()
            || self.shutdown_countdown.is_armed()
            || self.close_dialog
            || self.setup_close_dialog
            || self.media_close_dialog
            || self.actual_close_requested(ctx)
            || self.subtitle_providers.close_pending();
        self.watched_folders
            .suspend_scans(self.shutdown_countdown.is_armed() || exit_prompt);
        self.watched_folders
            .poll(ctx, &self.settings, watch_blocked);
        // Continuous monitoring has no final completion boundary and never arms shutdown.
        let _ = self.watched_folders.take_completion();
        if let Some(finished) = self.media_tools.take_completion() {
            if finished {
                self.completion_sound
                    .notify(&self.app_preferences.completion_sound);
            }
            if !finished {
                self.completion_shutdown
                    .cancel(&mut self.shutdown_countdown);
            } else if self.shutdown_after_completion
                && !self.completion_shutdown.blocks(self.error.as_deref())
            {
                self.shutdown_after_completion = false;
                if let Err(error) = self.arm_completion_shutdown(WorkOwner::MediaTools) {
                    self.fail(error);
                } else {
                    self.show_app(ctx);
                }
            }
        }
        self.sync_tray(ctx);
        // Handle the native X before busy panels or close guards can intercept
        // it. Hiding is not a request to stop or save-and-close active work.
        let closing_to_tray = self.handle_close_to_tray(ctx);
        self.tray_gui_test(ctx);
        if self.actual_close_requested(ctx) {
            self.comparison_after_stop = None;
        }
        self.file_review.input.poll();
        if self.file_review.input.pending() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.poll_comparison(ctx);
        self.poll_events(ctx);
        if let Some(Err(error)) = self.open_task.poll() {
            self.fail(error);
        }
        self.batch_close_gui_test(ctx);
        let closing = exit_prompt
            || self.actual_close_requested(ctx)
            || self.close_dialog
            || self.setup_close_dialog
            || self.media_close_dialog
            || self.close_after_stop
            || self.subtitle_providers.close_pending();
        let busy = self.controller.is_busy();
        let next = take_scan_continuation(
            &mut self.scan_continuation,
            busy,
            closing,
            self.error.is_some(),
            self.queue_has_snapshot,
            self.return_scan_paths.is_some(),
        );
        if let Some(next) = next {
            match next {
                ScanContinuation::StartProcessing => {
                    self.start_library_paths(Some(self.pending_compression_paths()))
                }
                ScanContinuation::ReviewReturns => {
                    let paths = self.return_scan_paths.take().unwrap_or_default();
                    if paths.is_empty() {
                        self.fail("No videos were found in the selected source. Check the source and try again.".into());
                    } else {
                        self.start_return_preview(paths);
                    }
                }
            }
        }
        if !busy && self.scan_continuation.is_none() {
            self.return_scan_paths = None;
        }
        if self.close_after_pause {
            if self.paused && self.controller.is_busy() {
                self.close_after_pause = false;
                self.close_after_stop = true;
                self.close_completion_seen = false;
                self.request_stop();
            } else if !self.controller.is_busy() {
                self.close_after_pause = false;
                if self.error.is_none() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        self.poll_queue_add(ctx);
        if self.hidden_to_tray && self.shutdown_countdown.is_armed() {
            self.show_app(ctx);
        }
        if !self.hidden_to_tray {
            self.global_header(ctx);
        }
        self.sync_display_off(ctx);
        self.sync_power(ctx);
        self.setup.poll();
        self.updates
            .poll(ctx, self.app_preferences.automatic_updates);
        self.comparison_gui_test(ctx);
        if self.hidden_to_tray {
            let needs_attention = !closing_to_tray
                && (self.close_dialog
                    || self.setup_close_dialog
                    || self.media_close_dialog
                    || self.media_save_error.is_some()
                    || self.subtitle_providers.close_pending()
                    || self.watch_close_prompt
                    || self.watched_folders.modal_pending()
                    || self.shutdown_countdown.is_armed()
                    || self.actual_close_requested(ctx)
                    || self.close_after_comparison && self.comparison_player.is_idle());
            if needs_attention {
                self.show_app(ctx);
            } else {
                // Background queues, completion events and tray commands were
                // polled above. Hidden windows need no editor or table drawing.
                self.collect_table_preferences(ctx);
                self.save_preferences(false);
                self.preferences_gui_test(ctx);
                self.close_window(ctx);
                ctx.data_mut(|data| {
                    let count =
                        data.get_temp_mut_or_default::<u64>(egui::Id::new("hidden-ui-skips"));
                    *count = count.saturating_add(1);
                });
                ctx.request_repaint_after(Duration::from_millis(
                    if self.is_busy() || self.close_after_stop || self.close_after_comparison {
                        100
                    } else {
                        500
                    },
                ));
                return;
            }
        }
        let source_before_actions = self.settings.source.clone();
        let mut actions = Vec::new();
        if self
            .gui_batch_test
            .as_ref()
            .is_some_and(|test| !test.launched)
        {
            let ready = self.can_start_processing() && self.sample.is_none();
            if let Some(test) = &mut self.gui_batch_test {
                test.launched = true;
                test.started_without_sample = ready;
            }
            actions.push(Action::StartBatch);
        }
        if let Some(test) = &mut self.gui_sample_test {
            if !test.launched {
                test.launched = true;
                actions.push(Action::Sample);
            }
            if !test.timed_out && test.started.elapsed() > Duration::from_secs(120) {
                test.timed_out = true;
                actions.push(Action::Stop);
            }
            if self.sample.is_some() && !self.controller.is_busy() && self.error.is_none() {
                if !test.frames_started {
                    test.frames_started = true;
                    actions.push(Action::Frames);
                } else if self.comparison_texture.is_some()
                    && self.comparison_player.is_idle()
                    && !test.analysis_started
                {
                    test.analysis_started = true;
                    actions.push(Action::Analyse);
                }
            }
        }
        let player_shortcuts = self.comparison_fullscreen
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| m.top_modal_layer().is_none());
        if player_shortcuts
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.exit_comparison_fullscreen(ctx);
        }
        if self.comparison_fullscreen {
            self.shutdown_footer(ctx);
            self.active_work_strip(ctx);
        }
        if self.comparison_fullscreen {
            if !self.is_busy()
                && !self.close_dialog
                && player_shortcuts
                && ctx.memory(|m| m.focused().is_none())
                && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Space))
            {
                actions.push(Action::PlayComparison);
            }
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(crate::themes::current(ctx).background)
                        .inner_margin(WORKSPACE_SIDE_INSET),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("fullscreen-comparison-controls")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            self.comparison_contents(ui, &mut actions, true);
                        });
                });
            for action in actions {
                self.run_action(action);
            }
            self.close_window(ctx);
            self.screenshot_smoke(ctx);
            self.schedule_worker_repaint(ctx);
            return;
        }
        self.active_work_strip(ctx);
        self.stop_hidden_previews();
        self.settings_panel(ctx, &mut actions);
        self.queue_dock(ctx, &mut actions);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(crate::themes::current(ctx).background)
                    .inner_margin(WORKSPACE_SIDE_INSET),
            )
            .show(ctx, |ui| {
                if let Some(error) = self.error.as_deref() {
                    let colour = ui.visuals().error_fg_color;
                    let (review, dismiss) = egui::Frame::new()
                        .fill(crate::themes::current(ui.ctx()).card)
                        .stroke(egui::Stroke::new(1.0_f32, colour))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .corner_radius(6)
                        .show(ui, |ui| error_banner(ui, error))
                        .inner;
                    if review.clicked() {
                        self.error_review_open = true;
                    }
                    if dismiss.clicked() {
                        self.dismiss_error_review();
                    }
                }
                if self.page == Page::AppSettings {
                    self.app_settings_page(ui, &mut actions);
                    return;
                }
                if self.page == Page::SettingsGuide {
                    if let Some(error) = &self.cpu_budget_error {
                        ui.colored_label(
                            ui.visuals().error_fg_color,
                            format!("CPU Limit: {error}"),
                        );
                    }
                    self.guide.show(ui, &self.settings);
                    if let Some(target) = self.guide.destination.take()
                        && self.request_page(Page::AppSettings)
                    {
                        self.settings_browser.open(target.into());
                        self.settings_jump = Some(target);
                        ui.ctx().request_repaint();
                    }
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt(match self.page {
                        Page::WatchedFolders => "watch-folders-scroll",
                        Page::MediaTools => "media-tools-scroll",
                        Page::Integrity => "integrity-scroll",
                        Page::AppSettings => unreachable!("settings have their own scroll area"),
                        Page::Analysis => "analysis-scroll",
                        Page::Compression | Page::SettingsGuide => "main-scroll",
                    })
                    .show_viewport(ui, |ui, viewport| {
                        let viewport_bottom = ui.cursor().top() + viewport.height();
                        if let Some(error) = &self.cpu_budget_error {
                            ui.colored_label(
                                ui.visuals().error_fg_color,
                                format!("CPU Limit: {error}"),
                            );
                        }
                        if matches!(self.page, Page::Compression | Page::Integrity)
                            && let Some(warning) = &self.selection_persistence_warning
                        {
                            ui.colored_label(ui.visuals().warn_fg_color, warning);
                        }
                        if self.page == Page::WatchedFolders {
                            let blocked = self.controller.is_busy()
                                || self.media_tools.is_busy()
                                || self.media_tools.keep_awake()
                                || self.setup.is_busy()
                                || !self.comparison_player.is_idle()
                                || self.shutdown_countdown.is_armed()
                                || self.close_dialog
                                || self.media_close_dialog;
                            self.watched_folders.show(
                                ui,
                                &self.settings,
                                blocked,
                                &self.app_preferences.accessibility,
                            );
                        } else if self.page == Page::MediaTools {
                            let blocked = self.controller.is_busy()
                                || self.watched_folders.queue_active()
                                || self.setup.is_busy()
                                || !self.comparison_player.is_idle()
                                || self.shutdown_countdown.is_armed()
                                || self.close_dialog;
                            self.media_tools.show(
                                ui,
                                &mut self.settings,
                                &mut self.app_preferences,
                                blocked,
                                &self.subtitle_providers,
                            );
                        } else if self.page == Page::Integrity {
                            let busy = self.is_busy() || self.close_dialog;
                            actions.extend(
                                self.health
                                    .show(
                                        ui,
                                        &self.settings,
                                        &self.queue,
                                        busy,
                                        self.explicit_sources.as_ref(),
                                        &self.saved_batches,
                                    )
                                    .into_iter()
                                    .map(|action| Action::Health(Box::new(action))),
                            );
                        } else if self.page == Page::Analysis {
                            self.analysis_page(ui, &mut actions);
                        } else {
                            self.review_card(ui, &mut actions, viewport_bottom);
                        }
                    });
            });
        if std::mem::take(&mut self.queue_details_open)
            && let Some(index) = self.selected_item
        {
            self.select_review_row(index);
        }
        self.skipped_details_window(ctx, &mut actions);
        self.show_error_review(ctx, &mut actions);
        self.show_saved_batch_review(ctx, &mut actions);
        self.show_clear_saved_batch(ctx, &mut actions);
        actions.extend(
            self.health
                .show_details_window(ctx)
                .into_iter()
                .map(|action| Action::Health(Box::new(action))),
        );
        self.stop_hidden_previews();
        if self.page != Page::AppSettings
            || self.settings_browser.current() != AppSettingsTab::Accessibility
        {
            self.accessibility.cancel_capture();
        }
        let media_source_changed = self.media_tools.take_source_selection_changed();
        if media_source_changed {
            self.explicit_sources = None;
            self.explicit_source_root = None;
            self.source_requires_choice = true;
            self.scan_selected_pending = false;
            self.clear_source_queue();
        }
        for action in actions {
            self.run_action(action);
        }
        if let Some((work, pair)) = self.media_tools.take_track_return() {
            self.review_track_return(work, pair);
        }
        let mut disc_review_routed = false;
        if let Some(path) = self.media_tools.take_disc_review_source() {
            self.media_tools.stop_preview();
            if self.media_tools.preview_active() {
                self.media_tools.defer_disc_review(path);
                ctx.request_repaint_after(Duration::from_millis(50));
            } else if self.is_busy()
                || self.close_dialog
                || self.media_close_dialog
                || self.setup_close_dialog
            {
                self.fail(
                    "Finish or stop the active operation before reviewing imported tracks.".into(),
                );
            } else if self.request_page(Page::MediaTools) {
                match self.media_tools.review_disc_output(path.clone()) {
                    Ok(()) => {
                        self.explicit_sources = None;
                        self.explicit_source_root = None;
                        self.source_requires_choice = false;
                        self.scan_selected_pending = false;
                        self.settings.source = path.to_string_lossy().into_owned();
                        self.clear_source_queue();
                        disc_review_routed = true;
                    }
                    Err(error) => self.fail(error),
                }
            }
        }
        if let Some(picker) = &self.source_folder_picker {
            use std::sync::mpsc::TryRecvError;
            match picker.try_recv() {
                Ok(result) => {
                    self.source_folder_picker = None;
                    match result {
                        Ok(Some(paths)) => {
                            self.apply_source_selection(SelectedSources::Folders(paths));
                        }
                        Ok(None) => self.state = "Source selection cancelled".into(),
                        Err(error) => self.fail(error),
                    }
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100))
                }
                Err(TryRecvError::Disconnected) => {
                    self.source_folder_picker = None;
                    self.fail(
                        "The source folder picker closed unexpectedly. Retry the selection.".into(),
                    );
                }
            }
        }

        let return_blocked = self.is_busy();
        let return_requests =
            if self.close_dialog || self.setup_close_dialog || self.media_close_dialog {
                Vec::new()
            } else {
                self.return_ui.show(ctx, return_blocked)
            };
        for request in return_requests {
            self.return_request(request);
        }
        if !(self.close_dialog || self.setup_close_dialog || self.media_close_dialog)
            && let Some(request) = self.move_return_view.show(ctx, self.is_busy())
        {
            match request {
                move_recovery_ui::Request::Retry(review) => {
                    self.run_action(Action::RetryMoveReturns(review))
                }
                move_recovery_ui::Request::Stop => self.run_action(Action::Stop),
            }
        }
        if self.settings.source != source_before_actions {
            if !media_source_changed && !disc_review_routed {
                self.media_tools
                    .invalidate_external_source_selection(self.explicit_sources.is_some());
                self.source_requires_choice = false;
            }
            let selection_matches =
                self.explicit_source_root.as_deref() == Some(self.settings.source.as_str());
            if !selection_matches {
                self.explicit_sources = None;
                self.explicit_source_root = None;
                self.scan_selected_pending = false;
                if self.settings.output_scope == "selected-folders" {
                    self.settings.output_scope = "source-root".into();
                }
            }
            if !self.restored_source_queue {
                self.clear_source_queue();
                if selection_matches {
                    self.queue_has_snapshot = true;
                }
            }
        }
        self.restored_source_queue = false;
        if self.scan_selected_pending && !self.is_busy() {
            self.scan_selected_pending = false;
            self.run_action(Action::Scan);
        }
        let signature = settings_signature(&self.settings);
        if signature != self.last_settings_signature {
            if self.file_review.applied_signature.take().as_ref() != Some(&signature) {
                self.clear_comparison();
                self.file_review.reset_trials();
                self.analysis = None;
                self.analysis_progress = None;
            }
            self.reviewed = false;
            self.last_settings_signature = signature;
            self.inventory = Value::Null;
            self.invalidate_queue_cache();
        }
        if !self.close_dialog
            && !self.media_close_dialog
            && !self.setup_close_dialog
            && let Some(welcome) = &mut self.welcome
        {
            use crate::onboarding::Outcome;
            match welcome.show(ctx, &mut self.setup, &self.settings.work) {
                Outcome::Stay => {}
                Outcome::Done => self.welcome = None,
                Outcome::Open(section) => {
                    self.welcome = None;
                    if self.request_page(Page::AppSettings) {
                        if section == AppSettingsTab::Setup {
                            self.settings_browser.open_tools();
                        } else {
                            self.settings_browser.open(section);
                        }
                    }
                }
            }
        }
        // Defer the update prompt while another operation or decision needs focus.
        // Exit through the same save and close guards as the tray's Exit command.
        if self.updates.prompt_pending()
            && !self.is_busy()
            && self.comparison_player.is_idle()
            && !self.force_exit
            && !ctx.input(|input| input.viewport().close_requested())
            && !self.priority_dialog_pending()
            && self.welcome.is_none()
            && self
                .updates
                .show_prompt(ctx, self.app_preferences.automatic_updates)
        {
            self.force_exit = true;
            self.comparison_after_stop = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.collect_table_preferences(ctx);
        self.save_preferences(false);
        self.preferences_gui_test(ctx);
        self.close_window(ctx);
        self.screenshot_smoke(ctx);
        if self
            .gui_sample_test
            .as_ref()
            .is_some_and(|test| !test.restore_started)
            && self.analysis.is_some()
            && !self.is_busy()
            && self.comparison_player.is_idle()
            && self.error.is_none()
        {
            // Exercise reopening with a new backend and deliberately stale UI
            // state. Loading must restore review without starting a library run.
            self.clear_comparison();
            self.controller = Controller::new();
            self.sample = None;
            self.analysis = None;
            if let Some(test) = &mut self.gui_sample_test {
                test.restore_started = true;
                test.analysis_started = false;
            }
            self.run_action(Action::LoadSample);
        }
        if self
            .gui_sample_test
            .as_ref()
            .is_some_and(|test| test.launched && !test.finished)
            && !self.is_busy()
            && (self.analysis.is_some()
                || self.error.is_some()
                || self
                    .gui_sample_test
                    .as_ref()
                    .is_some_and(|test| test.timed_out))
        {
            let original_retained = Path::new(&self.settings.source).is_file();
            let aligned_metrics = self.analysis.as_ref().is_some_and(|analysis| {
                analysis["SSIM"].is_number() && analysis["ReferenceResized"] == true
            });
            let frames_loaded = self.comparison_texture.is_some();
            let preview_root = Path::new(&self.settings.work).join("app-previews");
            let preview_removed = !preview_root.exists()
                || std::fs::read_dir(preview_root)
                    .is_ok_and(|mut entries| entries.next().is_none());
            let successful = self.sample_matches_settings()
                && original_retained
                && aligned_metrics
                && frames_loaded
                && preview_removed
                && self.error.is_none()
                && self.gui_sample_test.as_ref().is_some_and(|test| {
                    test.progress_seen
                        && !test.timed_out
                        && test.restored_without_processing
                        && test.measurement_rendered
                });
            if let Some(test) = &mut self.gui_sample_test {
                let report = serde_json::json!({"Language":"en-GB","Status":if successful {"Passed"} else {"Failed"},"OriginalRetained":original_retained,"SampleReady":self.sample.is_some(),"LiveProgressRendered":test.progress_seen,"MeasurementProgressRendered":test.measurement_rendered,"ResolutionMetricAlignment":aligned_metrics,"ComparisonFramesLoaded":frames_loaded,"TemporaryComparisonImagesRemoved":preview_removed,"ExistingSampleRestoredWithoutStartingBatch":test.restored_without_processing,"TimedOut":test.timed_out,"Error":self.error});
                let _ = std::fs::write(
                    test.root.join("gui-sample-test-en-GB.json"),
                    serde_json::to_vec_pretty(&report).unwrap_or_default(),
                );
                test.finished = true;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if let Some(test) = &mut self.gui_batch_test {
            let timed_out = test.started.elapsed() > Duration::from_secs(120);
            if !test.finished
                && (test.completed
                    || self.error.is_some()
                    || timed_out
                    || test.save_close && test.close_phase == 3 && self.close_completion_seen)
                && !self.controller.is_busy()
            {
                let original_retained = if test.save_close {
                    !self.queue.is_empty() && self.queue.iter().all(|item| item.path.is_file())
                } else {
                    Path::new(&self.settings.source).is_file()
                };
                let saved = self
                    .saved_batches
                    .iter()
                    .find(|batch| batch.settings.source == self.settings.source && batch.pending());
                let completed = if test.save_close {
                    test.close_phase == 3 && self.close_completion_seen && saved.is_some()
                } else {
                    test.completed
                };
                let passed = test.started_without_sample
                    && completed
                    && original_retained
                    && self.sample.is_none()
                    && !timed_out
                    && self.error.is_none();
                let report = serde_json::json!({"Language":"en-GB","Status":if passed {"Passed"} else {"Failed"},"StartEnabledWithoutSample":test.started_without_sample,"BatchCompleted":test.completed,"OriginalRetained":original_retained,"NoSampleCreated":self.sample.is_none(),"TimedOut":timed_out,"Error":self.error});
                let _ = std::fs::write(
                    test.root.join("gui-batch-test-en-GB.json"),
                    serde_json::to_vec_pretty(&report).unwrap_or_default(),
                );
                if test.save_close
                    && passed
                    && let Some(batch) = saved
                {
                    let seed = serde_json::json!({"Language":"en-GB","Id":batch.id,"Mode":"gui-pause-close","MinimumEncoded":0,"MaximumEncoded":2,
                        "SavedElapsedMillis":batch.elapsed_millis,"PausedBeforeClose":true,"NativeCloseFlowCompleted":true});
                    let _ = std::fs::write(
                        test.root.join("seed-en-GB.json"),
                        serde_json::to_vec_pretty(&seed).unwrap_or_default(),
                    );
                }
                test.finished = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        self.schedule_worker_repaint(ctx);
    }
}

fn update_scanned_queue(
    queue: &mut Vec<MediaItem>,
    selection: &mut crate::queue_selection::Selection,
    items: Vec<MediaItem>,
    append: bool,
) {
    if !append {
        *queue = items;
        selection.all(
            &queue
                .iter()
                .map(|item| item.path.clone())
                .collect::<Vec<_>>(),
        );
        return;
    }
    let mut known: std::collections::BTreeMap<_, _> = queue
        .iter()
        .enumerate()
        .map(|(index, item)| (crate::queue_selection::key(&item.path), index))
        .collect();
    for item in items {
        selection.toggle(&item.path, true);
        let key = crate::queue_selection::key(&item.path);
        if let Some(&index) = known.get(&key) {
            queue[index] = item;
        } else {
            known.insert(key, queue.len());
            queue.push(item);
        }
    }
    queue.sort_by(|first, second| first.path.cmp(&second.path));
}

fn restore_saved_queue_results(
    selection: &mut crate::queue_selection::Selection,
    statuses: &mut std::collections::BTreeMap<String, String>,
    outputs: &mut std::collections::BTreeMap<String, PathBuf>,
    paths: &[PathBuf],
    results: &[Value],
) {
    statuses.clear();
    outputs.clear();
    selection.all(paths);
    for result in results {
        apply_video_result(selection, statuses, outputs, result);
    }
}

fn compression_row_complete(
    path: &Path,
    statuses: &std::collections::BTreeMap<String, String>,
) -> bool {
    statuses
        .get(&crate::queue_selection::key(path))
        .is_some_and(|status| crate::queue_presentation::finished_compression_status(status))
}

#[cfg(test)]
fn pending_compression_paths(
    queue: &[MediaItem],
    statuses: &std::collections::BTreeMap<String, String>,
) -> Vec<PathBuf> {
    queue
        .iter()
        .filter(|item| {
            !compression_row_complete(&item.path, statuses)
                && statuses
                    .get(&crate::queue_selection::key(&item.path))
                    .is_none_or(|status| status != "Failed")
        })
        .map(|item| item.path.clone())
        .collect()
}

fn apply_video_result(
    selection: &mut crate::queue_selection::Selection,
    statuses: &mut std::collections::BTreeMap<String, String>,
    outputs: &mut std::collections::BTreeMap<String, PathBuf>,
    result: &Value,
) -> bool {
    let (Some(source), Some(status)) = (
        result["SourcePath"]
            .as_str()
            .filter(|source| !source.is_empty()),
        result["Status"].as_str(),
    ) else {
        return false;
    };
    if !matches!(status, "Kept" | "Replaced" | "Skipped" | "Failed") {
        return false;
    }
    let source = Path::new(source);
    let key = crate::queue_selection::key(source);
    if status == "Failed" && compression_row_complete(source, statuses) {
        return false;
    }
    if status != "Failed" && result["QueueComplete"].as_bool() != Some(true) {
        if let std::collections::btree_map::Entry::Vacant(entry) = statuses.entry(key) {
            entry.insert("Needs Attention".into());
            return true;
        }
        return false;
    }
    let status = if backend::skipped_for_auxiliary_data(result) {
        crate::queue_presentation::AUXILIARY_DATA_SKIP
    } else {
        status
    };
    let changed = statuses.get(&key).is_none_or(|old| old != status);
    if changed {
        statuses.insert(key.clone(), status.into());
    }
    if let Some(output) = result["OutputPath"]
        .as_str()
        .filter(|output| !output.is_empty())
    {
        outputs.insert(key, PathBuf::from(output));
    }
    if crate::queue_presentation::finished_compression_status(status) {
        selection.deselect(source);
    }
    changed
}

fn estimate_is_fresh(at: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    at.is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(15))
}

#[cfg(test)]
fn queue_selection_buttons(
    ui: &mut egui::Ui,
    selection: &mut crate::queue_selection::Selection,
    paths: &[PathBuf],
) -> egui::Response {
    let all_selected = selection.all_selected(paths);
    queue_selection_button_state(ui, selection, paths, all_selected)
}
fn queue_selection_button_state(
    ui: &mut egui::Ui,
    selection: &mut crate::queue_selection::Selection,
    paths: &[PathBuf],
    all_selected: bool,
) -> egui::Response {
    let all_selected = all_selected && !paths.is_empty();
    let response = ui
        .add_enabled(
            !paths.is_empty(),
            egui::Button::new(if all_selected {
                "Select None"
            } else {
                "Select All"
            }),
        )
        .on_hover_text(if all_selected {
            "Deselect all listed compression videos."
        } else {
            "Select all listed compression videos."
        });
    if response.clicked() {
        if all_selected {
            selection.clear();
        } else {
            selection.all(paths);
        }
    }
    response
}

fn safe_requested_stop(exit_code: i32, summary: &Value) -> bool {
    summary["Status"] == "Stopped"
        && summary["SafetyStop"].as_bool() != Some(true)
        && (exit_code == 2
            || exit_code == 1
                && summary["SafetyStop"] == false
                && (summary["StopAfterCurrentVideo"] == true
                    || summary["Error"]
                        == "Stop requested; restoring moved originals before exit."))
}

fn engine_failure_message(exit_code: i32, summary: &Value) -> String {
    if summary["SafetyCategory"] == "Restoration" {
        return "Processing stopped: an original could not be restored safely. Keep job storage intact and select Review for recovery details.".into();
    }

    let failed_reason = summary["Results"].as_array().and_then(|rows| {
        rows.iter().rev().find_map(|row| {
            if row["Status"] != "Failed" {
                return None;
            }
            row["Reason"]
                .as_str()
                .or_else(|| row["Error"].as_str())
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
        })
    });
    if summary["Error"]
        .as_str()
        .is_none_or(|reason| reason.trim().is_empty())
    {
        if let Some(reason) = failed_reason {
            if reason.contains("OpenForVerifiedDelete") {
                return "Processing stopped: the source could not be opened safely for moving. Check that the source drive is connected and accessible. Select Review for the affected video and recovery details.".into();
            }
            return format!(
                "Processing stopped (code {exit_code}): {} Select Review for the affected video and recovery details.",
                truncate(reason, 320)
            );
        }
        match summary["SafetyCategory"].as_str().unwrap_or("") {
            "Storage"=>return "Processing stopped: the source or job storage could not be accessed safely. Check the drive connection and available space. Select Review for recovery details.".into(),
            "Restoration"=>return "Processing stopped: an original could not be restored safely. Keep job storage intact and select Review for recovery details.".into(),
            _=>{},
        }
    }

    if let Some(reason) = summary["Error"]
        .as_str()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        return format!(
            "Processing stopped (code {exit_code}): {}",
            truncate(reason, 320)
        );
    }
    format!(
        "The run stopped with code {exit_code}. Read the log and recovery details before continuing."
    )
}

fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(crate::themes::current(ui.ctx()).card)
        .inner_margin(12.0)
        .corner_radius(6.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

#[derive(Clone, Default)]
struct SidebarProbe {
    headers_enabled: Vec<bool>,
    help_enabled: Vec<bool>,
}

const POWER_ICON: f32 = 16.0;
const SWITCH_SIZE: egui::Vec2 = egui::vec2(32.0, 18.0);
const SHUTDOWN_LABEL: &str = "Shut down when done";

fn shutdown_width(ui: &egui::Ui) -> f32 {
    button_width(ui, SHUTDOWN_LABEL)
        + POWER_ICON
        + SWITCH_SIZE.x
        + 2.0 * ui.spacing().icon_spacing
        + 1.0
}

fn display_off_control(
    ui: &mut egui::Ui,
    request: &mut crate::power::DisplayOffRequest,
) -> (egui::Response, Option<String>) {
    display_off_control_at(ui, request, std::time::Instant::now())
}
fn display_off_control_at(
    ui: &mut egui::Ui,
    request: &mut crate::power::DisplayOffRequest,
    now: std::time::Instant,
) -> (egui::Response, Option<String>) {
    if ui.layout().is_horizontal() {
        let width = display_control_width(ui);
        if ui.available_rect_before_wrap().width() < width && ui.layout().main_wrap() {
            ui.end_row();
        }
        ui.add_space((ui.available_rect_before_wrap().width() - width).max(0.0));
    }
    ui.horizontal(|ui|{
    let armed=request.is_pending();let press=egui::Id::new("display-off-cancel-press");
    let icon=ui.id().with("monitor-off");
    let button=egui::Button::new((egui::Atom::custom(icon,Vec2::splat(POWER_ICON)),if armed{CANCEL_DISPLAY_OFF_LABEL}else{DISPLAY_OFF_LABEL})).min_size(egui::vec2(display_button_width(ui),0.0)).atom_ui(ui);
    if let Some(r)=button.rect(icon){
        let c=r.center();
        let p=ui.painter();
        let pen=egui::Stroke::new(1.3_f32,crate::themes::current(ui.ctx()).text);
        p.rect_stroke(egui::Rect::from_center_size(c-Vec2::Y*1.5,egui::vec2(14.0,10.0)),2.0,pen,egui::StrokeKind::Inside);
        p.line_segment([c+Vec2::Y*3.5,c+Vec2::Y*6.0],pen);
        p.line_segment([c+egui::vec2(-4.0,6.0),c+egui::vec2(4.0,6.0)],pen);
        p.line_segment([c-Vec2::splat(7.0),c+Vec2::splat(7.0)],pen);
    }
    let response = button.response.on_hover_text(if armed {
        "Cancel the pending display-off request."
    } else {
        "Turn off all displays after a two-second delay. Processing continues. Mouse or keyboard activity wakes the displays."
    });
    let suppressed=ui.ctx().data(|data|data.get_temp::<bool>(press)).unwrap_or(false);let mut error=None;
    if armed&&response.is_pointer_button_down_on(){request.cancel();ui.ctx().data_mut(|data|data.insert_temp(press,true));}
    else if response.clicked()&&!suppressed{if armed{request.cancel();}else{error=request.arm(now).err();}}
    if suppressed&&!ui.input(|input|input.pointer.primary_down()){ui.ctx().data_mut(|data|data.remove::<bool>(press));}
    if armed && let Some(seconds)=request.remaining_seconds(now){
        ui.label(RichText::new(seconds.to_string()).monospace().strong().color(crate::themes::current(ui.ctx()).accent))
            .on_hover_text(format!("Displays turn off in {seconds}s. Cancel Display Off stops the request."));
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }
    (response,error)
    }).inner
}

fn shutdown_completion_control(
    ui: &mut egui::Ui,
    selected: &mut bool,
    countdown: &mut crate::power::ShutdownCountdown,
    now: std::time::Instant,
) -> egui::Response {
    let armed = countdown.remaining_seconds(now);
    let enabled = *selected || armed.is_some();
    let label = if let Some(seconds) = armed {
        format!("Cancel Shutdown ({seconds}s)")
    } else {
        if enabled {
            "Shutdown: ON"
        } else {
            SHUTDOWN_LABEL
        }
        .to_owned()
    };
    let palette = crate::themes::current(ui.ctx());
    let text = if enabled {
        RichText::new(label).strong().color(palette.on_accent)
    } else {
        RichText::new(label)
    };
    let icon = ui.id().with("completion-power");
    let toggle = ui.id().with("completion-toggle");
    let mut button = if armed.is_some() {
        egui::Button::new(text)
    } else {
        egui::Button::new((
            egui::Atom::custom(icon, Vec2::splat(POWER_ICON)),
            text,
            egui::Atom::custom(toggle, SWITCH_SIZE),
        ))
        .min_size(egui::vec2(
            shutdown_width(ui).min(ui.available_width()),
            0.0,
        ))
        .frame_when_inactive(enabled)
    };
    if enabled {
        button = button.fill(palette.accent);
    }
    let result = button.wrap().atom_ui(ui);
    let colour = if enabled {
        palette.on_accent
    } else {
        palette.text
    };
    if let (Some(symbol), Some(track)) = (result.rect(icon), result.rect(toggle)) {
        let c = symbol.center();
        let p = ui.painter();
        let pen = egui::Stroke::new(1.5_f32, colour);
        let arc = (0..=24)
            .map(|i| {
                let angle = 0.7 + (std::f32::consts::TAU - 1.4) * i as f32 / 24.0;
                c + Vec2::Y + egui::vec2(angle.sin(), -angle.cos()) * 6.0
            })
            .collect();
        p.add(egui::Shape::line(arc, pen));
        p.line_segment([c - Vec2::Y * 7.0, c], pen);
        p.rect_stroke(
            track,
            9.0,
            egui::Stroke::new(1.2_f32, colour),
            egui::StrokeKind::Inside,
        );
        p.circle_filled(
            track.center() + Vec2::X * if enabled { 7.0 } else { -7.0 },
            5.5,
            colour,
        );
        result
            .response
            .ctx
            .accesskit_node_builder(result.response.id, |node| {
                node.set_role(egui::accesskit::Role::Switch);
                node.set_label(SHUTDOWN_LABEL);
                node.set_toggled(if enabled {
                    egui::accesskit::Toggled::True
                } else {
                    egui::accesskit::Toggled::False
                });
            });
    }
    let response = result.response.on_hover_text("Shut down this PC after compression or Media Tools finishes. This session only. You have 60 seconds to cancel. Safely retained or restored failures count as finished. Stops, recovery failures, samples and continuous monitoring do not trigger shutdown.");
    // Cancel at pointer-down so a due timer cannot outrun the mouse release.
    let press_id = egui::Id::new("cancelled-shutdown-press");
    let suppressed = ui
        .ctx()
        .data(|data| data.get_temp::<bool>(press_id))
        .unwrap_or(false);
    if armed.is_some() && response.is_pointer_button_down_on() {
        *selected = false;
        countdown.cancel();
        ui.ctx().data_mut(|data| data.insert_temp(press_id, true));
    } else if response.clicked() && !suppressed {
        if enabled {
            *selected = false;
            countdown.cancel();
        } else {
            *selected = true;
        }
    }
    if suppressed && !ui.input(|input| input.pointer.primary_down()) {
        ui.ctx().data_mut(|data| data.remove::<bool>(press_id));
    }
    response
}

fn requested_cpu_limit(preferences: &crate::preferences::AppPreferences) -> u8 {
    if preferences.background_processing {
        preferences.background_cpu_limit_percent
    } else {
        preferences.cpu_limit_percent
    }
}

fn sample_load_ready(settings: &Settings, busy: bool, closing: bool) -> bool {
    !settings.source.trim().is_empty() && !settings.work.trim().is_empty() && !busy && !closing
}

fn sample_create_ready(settings: &Settings, busy: bool, closing: bool) -> bool {
    sample_load_ready(settings, busy, closing)
        && crate::backend::validate_processing_settings(settings).is_ok()
}

fn return_source_ready(settings: &Settings, busy: bool, closing: bool) -> bool {
    sample_load_ready(settings, busy, closing)
}

#[cfg(test)]
fn return_source_button(
    ui: &mut egui::Ui,
    settings: &Settings,
    busy: bool,
    closing: bool,
) -> egui::Response {
    ui.add_enabled(return_source_ready(settings,busy,closing),egui::Button::new("Return Completed Videos…").wrap())
        .on_hover_text("Review recorded compressed copies for the listed source videos. If the queue is empty, the source is scanned first. Choose whether to keep or replace originals in the preview.")
        .on_disabled_hover_text("Choose a source and job storage, then finish or stop any active operation.")
}

fn new_copy_destination_message(settings: &Settings) -> Option<&'static str> {
    if settings.replace_originals {
        None
    } else if settings.output.trim().is_empty() {
        Some(
            "Choose an output folder. The selected source folder and its subfolders will be kept inside it.",
        )
    } else if settings.output_scope == "legacy" {
        Some(
            "Choose the output folder again for the current folder layout. Saved batches can still be resumed.",
        )
    } else {
        None
    }
}
fn processing_ready(
    settings: &Settings,
    has_snapshot: bool,
    queue_empty: bool,
    busy: bool,
    closing: bool,
) -> bool {
    sample_load_ready(settings, busy, closing)
        && new_copy_destination_message(settings).is_none()
        && (!has_snapshot || !queue_empty)
        && crate::backend::validate_processing_settings(settings).is_ok()
}

fn apply_cpu_choice(
    preferences: &mut crate::preferences::AppPreferences,
    choice: crate::preferences::AppPreferences,
    applied: (u8, bool),
    mut apply: impl FnMut(u8, bool) -> std::result::Result<(), String>,
) -> std::result::Result<bool, String> {
    if !(10..=100).contains(&choice.cpu_limit_percent)
        || !(10..=100).contains(&choice.background_cpu_limit_percent)
    {
        return Err("CPU limits must be between 10% and 100%.".into());
    }
    let requested = requested_cpu_limit(&choice);
    let changed = (requested, choice.background_processing) != applied;
    if changed {
        apply(requested, choice.background_processing)?;
    }
    preferences.cpu_limit_percent = choice.cpu_limit_percent;
    preferences.background_cpu_limit_percent = choice.background_cpu_limit_percent;
    preferences.background_processing = choice.background_processing;
    Ok(changed)
}

fn location_picker(
    ui: &mut egui::Ui,
    value: &mut String,
    hint: &str,
    editable: bool,
    menu: impl FnOnce(&mut egui::Ui),
) -> bool {
    location_picker_layout(ui, value, hint, editable, menu).0
}
fn location_picker_layout(
    ui: &mut egui::Ui,
    value: &mut String,
    hint: &str,
    editable: bool,
    menu: impl FnOnce(&mut egui::Ui),
) -> (bool, egui::Rect, egui::Rect) {
    ui.add_enabled_ui(editable, |ui| {
        let height = ui.spacing().interact_size.y.max(
            ui.text_style_height(&egui::TextStyle::Body)
                .max(ui.text_style_height(&egui::TextStyle::Button))
                + ui.spacing().button_padding.y * 2.0,
        );
        ui.horizontal_wrapped(|ui| {
            let width = crate::ui_help::location_field_width(ui, &["Choose"], 70.0);
            let field = ui.add_sized(
                egui::vec2(width, height),
                egui::TextEdit::singleline(value)
                    .hint_text(hint)
                    .desired_width(width)
                    .min_size(egui::vec2(width, height))
                    .horizontal_align(egui::Align::Min)
                    .vertical_align(egui::Align::Center),
            );
            let (changed, field_rect) = (field.changed(), field.rect);
            if !value.is_empty() {
                let full_path = |ui: &mut egui::Ui| {
                    ui.set_max_width(ui.spacing().tooltip_width);
                    ui.add(egui::Label::new(RichText::new(value.as_str()).monospace()).wrap());
                };
                if field.enabled() {
                    field.on_hover_ui(full_path);
                } else {
                    field.on_disabled_hover_ui(full_path);
                }
            }
            let button = ui.menu_button("Choose", menu).response;
            (changed, field_rect, button.rect)
        })
        .inner
    })
    .inner
}

fn scoped_dock_count(
    scope: DockScope,
    compression: usize,
    integrity: usize,
    media: usize,
) -> usize {
    match scope {
        DockScope::All => compression + integrity + media,
        DockScope::Compression => compression,
        DockScope::Integrity => integrity,
        DockScope::MediaTools => media,
    }
}

fn primary_processing_action(snapshot: bool, selected: &[PathBuf]) -> Action {
    if snapshot {
        Action::StartSelected(selected.to_vec())
    } else {
        Action::StartBatch
    }
}

#[cfg(test)]
mod expert_workflow_tests {
    use super::*;
    #[test]
    fn completed_media_rows_remain_visible_when_the_pending_badge_reaches_zero() {
        let mut visibility = crate::dock_layout::Visibility::default();
        assert!(!visibility.observe(
            3,
            scoped_dock_count(DockScope::MediaTools, 0, 0, 2),
            false,
            true
        ));
        let remaining = scoped_dock_count(DockScope::MediaTools, 0, 0, 0);
        assert_eq!(remaining, 0);
        assert!(!visibility.observe(
            3,
            scoped_dock_count(DockScope::MediaTools, 0, 0, 2),
            false,
            true
        ));
        assert_eq!(scoped_dock_count(DockScope::All, 4, 3, 2), 9);
    }

    #[test]
    fn row_column_reset_runs_after_table_writeback_and_keeps_other_view_preferences() {
        use crate::ui_table::{self, Column, SavedLayout, SavedLayouts, TableState};
        for id in [
            "shared-video-results-summary",
            "shared-video-results-summary-all",
            "shared-video-results-technical",
        ] {
            let ctx = egui::Context::default();
            let saved = SavedLayout {
                widths: vec![210.0, 220.0],
                manual: vec![true, true],
                sort: Some((0, true)),
            };
            let mut layouts = SavedLayouts::new();
            layouts.insert(id.into(), saved.clone());
            layouts.insert("unrelated-view".into(), saved.clone());
            ui_table::seed_saved_layouts(&ctx, &layouts);
            let mut host = TableState::default();
            let mut reset = DeferredQueueColumnReset::default();
            let mut requested = false;
            let mut reset_width = 0.0;
            for pass in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 500.0),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        reset.apply(ctx, &mut host);
                        let mut active = std::mem::take(&mut host);
                        ui_table::show(
                            ui,
                            id,
                            &[
                                Column::new("Video", 180.0, 90.0, 1.0),
                                Column::new("Size", 100.0, 70.0, 0.0),
                            ],
                            &mut active,
                            2,
                            |_, _| 200.0,
                            |ui, row, column| {
                                if row == 0 && column == 0 {
                                    if pass == 1 && !requested {
                                        reset.request(id);
                                        requested = true;
                                    }
                                    if pass == 2 {
                                        reset_width = ui.max_rect().width();
                                    }
                                }
                                ui.label("Generated row");
                            },
                        );
                        host = active;
                        reset.apply(ctx, &mut host);
                    });
                });
                if pass == 0 {
                    assert_eq!(host.sort, saved.sort);
                }
                if pass == 1 {
                    assert!(requested);
                    assert_eq!(host.sort, None);
                    assert!(reset.table_id.is_none());
                    let changed = ui_table::take_changed_layouts(&ctx)
                        .expect("Reset must save the removed preference");
                    assert!(!changed.contains_key(id));
                    assert_eq!(changed.get("unrelated-view"), Some(&saved));
                }
            }
            assert!(
                reset_width > saved.widths[0],
                "Reset kept the previous manual width for {id}"
            );
            assert_eq!(host.sort, None);
        }
    }
    #[test]
    fn combined_queue_never_borrows_another_operations_progress() {
        use crate::queue_presentation::{Kind, Row};
        for kind in [Kind::Integrity, Kind::MediaTools, Kind::Compression] {
            let mut row = Row {
                kind,
                index: None,
                path: "test.mkv".into(),
                key: "test.mkv".into(),
                size: 0,
                duration: 0.0,
                complete: false,
                fields: vec![],
            };
            assert_eq!(
                row.is_active_compression(Some("test.mkv")),
                kind == Kind::Compression
            );
            assert!(!row.is_active_compression(None));
            row.complete = true;
            assert!(!row.is_active_compression(Some("test.mkv")));
        }
    }

    #[test]
    fn verification_only_hides_counts_that_depend_on_compression() {
        for scope in [
            DockScope::Compression,
            DockScope::All,
            DockScope::Integrity,
            DockScope::MediaTools,
        ] {
            assert!(!checking_queue(scope, false));
            assert_eq!(
                checking_queue(scope, true),
                matches!(scope, DockScope::All | DockScope::Compression)
            );
        }
        assert_eq!(
            dock_tab_order(Page::Compression)
                .iter()
                .map(|&(_, k)| k)
                .collect::<Vec<_>>(),
            [0, 1, 5, 2, 3, 4]
        );
        assert!(dock_tab_order(Page::Integrity).last() == Some(&(DetailTab::Log, 2)));
    }

    fn label_rect(output: &egui::FullOutput, caption: &str) -> Option<egui::Rect> {
        output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == caption => {
                    Some(egui::Rect::from_min_size(text.pos, text.galley.size()))
                }
                _ => None,
            })
    }

    #[test]
    fn header_groups_power_actions_by_purpose_at_every_width() {
        let widths = [100.0; 7];
        assert_eq!(visible_top_tabs(&widths, 760.0, 120.0, 10.0), 7);
        assert_eq!(visible_top_tabs(&widths, 560.0, 120.0, 10.0), 4);
        assert_eq!(visible_top_tabs(&widths, 240.0, 120.0, 10.0), 2);
        for pending in [false, true] {
            for width in [480.0, 680.0, 860.0, 1024.0, 1240.0, 1600.0, 2560.0] {
                let ctx = egui::Context::default();
                crate::themes::apply(&ctx, "firefly-inspired");
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 300.0));
                let mut displays = crate::power::DisplayOffRequest::default();
                if pending {
                    displays.arm(std::time::Instant::now()).unwrap();
                }
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::TopBottomPanel::top("header").show(ctx, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                let right = ui.max_rect().right() - display_countdown_width(ui);
                                header_navigation(ui, Page::Compression, &Default::default());
                                let (off, _) = display_off_control(ui, &mut displays);
                                assert!(screen.contains_rect(off.rect), "{width} {:?}", off.rect);
                                assert!(
                                    (right - off.rect.right()).abs() <= 1.0,
                                    "{width} expected right edge {right}, got {:?}",
                                    off.rect
                                );
                                if width >= 860.0 {
                                    assert!(off.rect.top() < 32.0, "{width} {:?}", off.rect);
                                }
                            });
                        });
                    },
                );
                assert!(label_rect(&output, SHUTDOWN_LABEL).is_none());
                if width >= 1240.0 {
                    assert!(label_rect(&output, "App Settings").is_some());
                }
            }
        }
    }

    #[test]
    fn a_long_error_keeps_review_and_dismiss_within_the_header() {
        for width in [270.0, 640.0, 1000.0] {
            let ctx = egui::Context::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 150.0));
            let text = format!(
                "{}\nDetails: {}",
                "Missing file ".repeat(100),
                "detail ".repeat(100)
            );
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let top = ui.cursor().top();
                        let (review, dismiss) = error_banner(ui, &text);
                        assert!(
                            screen.contains_rect(review.rect) && screen.contains_rect(dismiss.rect)
                        );
                        assert!(ui.cursor().top() - top < 100.0);
                    });
                },
            );
        }
    }

    #[test]
    fn toolbar_column_reset_can_be_consumed_without_any_rows() {
        use crate::ui_table::{self, SavedLayout, SavedLayouts, TableState};
        let ctx = egui::Context::default();
        let id = "shared-video-results-summary";
        let mut layouts = SavedLayouts::new();
        layouts.insert(
            id.into(),
            SavedLayout {
                widths: vec![210.0],
                manual: vec![true],
                sort: Some((0, true)),
            },
        );
        ui_table::seed_saved_layouts(&ctx, &layouts);
        let mut host = TableState::default();
        host.sort = Some((0, true));
        let mut reset = DeferredQueueColumnReset::default();
        reset.request(id);
        reset.apply(&ctx, &mut host);
        assert_eq!(host.sort, None);
        assert!(reset.table_id.is_none());
        assert!(ui_table::take_changed_layouts(&ctx).unwrap().is_empty());
    }
    #[test]
    fn compression_destination_summary_matches_grouped_outputs_and_verified_replacement() {
        let mut settings = Settings {
            source: r"C:\generated\Series".into(),
            output: r"D:\output".into(),
            replace_originals: false,
            move_originals: false,
            ..Default::default()
        };
        assert_eq!(
            destination_summary(&settings, None).as_deref(),
            Some(r"Under D:\output · final folder shown after scan")
        );
        let item = MediaItem {
            path: r"C:\generated\Series\episode.mp4".into(),
            ..Default::default()
        };
        assert_eq!(
            source_is_file(&settings, std::slice::from_ref(&item), None),
            Some(false)
        );
        assert_eq!(
            destination_summary(&settings, Some(false)).as_deref(),
            Some(r"D:\output\Series")
        );
        settings.source = item.path.display().to_string();
        assert_eq!(
            source_is_file(&settings, std::slice::from_ref(&item), None),
            Some(true)
        );
        assert_eq!(
            destination_summary(&settings, Some(true)).as_deref(),
            Some(r"D:\output\Series")
        );
        settings.replace_originals = true;
        assert_eq!(destination_summary(&settings, Some(true)), None);
        assert_eq!(
            file_handling_summary(&settings),
            "Replace originals after verification"
        );
        settings.move_originals = true;
        assert_eq!(destination_summary(&settings, None), None);
        assert_eq!(
            file_handling_summary(&settings),
            "Replace originals after verification (staged in job storage)"
        );
    }

    #[test]
    fn saved_queue_summary_separates_held_failures_and_names_changes_to_resume_settings() {
        let settings = Settings {
            source: r"C:\generated\Series".into(),
            replace_originals: true,
            move_originals: false,
            ..Default::default()
        };
        let paths: Vec<_> = ["done", "skip", "failed", "pending"]
            .iter()
            .map(|name| Path::new(&settings.source).join(format!("{name}.mp4")))
            .collect();
        let items = paths
            .iter()
            .cloned()
            .map(|path| MediaItem {
                path,
                ..Default::default()
            })
            .collect();
        let saved = crate::batch_resume::SavedBatch {
            explicit_export: false,
            id: "generated".into(),
            settings: settings.clone(),
            items,
            source_stamps: vec![None; 4],
            results: vec![
                serde_json::json!({"SourcePath":paths[0],"Status":"Replaced","QueueComplete":true}),
                serde_json::json!({"SourcePath":paths[1],"Status":"Skipped","QueueComplete":true}),
                serde_json::json!({"SourcePath":paths[2],"Status":"Failed","QueueComplete":false}),
            ],
            state: "Stopped".into(),
            elapsed_millis: 0,
            generation: 1,
        };
        assert_eq!(saved.display_name(), "Series");
        assert_eq!(saved_batch_counts(&saved), (1, 1));
        let current = Settings {
            replace_originals: false,
            output: r"D:\new-output".into(),
            container: "mkv".into(),
            ..settings
        };
        let differences = differing_saved_settings(&current, &saved.settings);
        assert!(
            differences
                .iter()
                .any(|(field, current, saved)| *field == "File handling"
                    && current == "Keep originals"
                    && saved == "Replace originals after verification")
        );
        assert!(differences.iter().any(|(field, current, _)| *field == "Output folder" && current == r"D:\new-output"));
        assert!(
            differences
                .iter()
                .any(|(field, current, saved)| *field == "Container"
                    && current == "mkv"
                    && saved == "Keep original container")
        );
    }

    #[test]
    fn a_drop_behind_clear_confirmation_cannot_start_a_scan() {
        let ctx = egui::Context::default();
        let mut actions = Vec::new();
        for i in 0..3 {
            let mut input = egui::RawInput::default();
            if i > 0 {
                input.dropped_files.push(egui::DroppedFile {
                    path: Some(PathBuf::from("fixture.mp4")),
                    ..Default::default()
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    source_drop_hint(ui, &mut actions);
                });
                assert!(!clear_saved_batch_dialog(ctx, "Saved", 1).should_close());
            });
        }
        assert!(actions.is_empty());
    }

    #[test]
    fn compression_drop_area_routes_only_real_paths_to_source_selection() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(360.0, 200.0));
        let folder = PathBuf::from(r"C:\generated\Selected folder");
        let file = PathBuf::from(r"C:\generated\Video.mp4");
        let mut actions = Vec::new();
        let hovered = egui::RawInput {
            screen_rect: Some(screen),
            hovered_files: vec![egui::HoveredFile {
                path: Some(folder.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let output = ctx.run(hovered, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                source_drop_area(ui, screen.bottom(), &mut actions, |_, _| {});
            });
        });
        assert!(output.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.job.text == "Release to add to the queue")));
        assert!(actions.is_empty());
        let dropped = egui::RawInput {
            screen_rect: Some(screen),
            dropped_files: vec![
                egui::DroppedFile {
                    path: Some(file.clone()),
                    ..Default::default()
                },
                egui::DroppedFile {
                    path: Some(folder.clone()),
                    ..Default::default()
                },
                egui::DroppedFile {
                    name: "generated bytes without a path".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(dropped, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                source_drop_area(ui, screen.bottom(), &mut actions, |_, _| {});
                source_drop_hint(ui, &mut actions);
            });
        });
        assert!(matches!(&actions[..], [Action::DropSource(paths)] if paths == &[file, folder]));
    }

    #[test]
    fn drop_highlight_only_appears_during_a_file_drag_in_each_theme() {
        for (theme, _) in crate::themes::CHOICES {
            let ctx = egui::Context::default();
            crate::themes::apply(&ctx, theme);
            assert!(!ctx.style().visuals.indent_has_left_vline);
            let accent = crate::themes::current(&ctx).accent;
            for dragging in [false, true, false] {
                let mut input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(820.0, 560.0),
                    )),
                    ..Default::default()
                };
                if dragging {
                    input.hovered_files.push(egui::HoveredFile {
                        path: Some("preview.mp4".into()),
                        ..Default::default()
                    });
                }
                let mut actions = Vec::new();
                let output = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        source_drop_area(ui, ui.max_rect().bottom(), &mut actions, |_, _| {});
                    });
                });
                assert!(actions.is_empty());
                let outline = output.shapes.iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Rect(rect) if rect.rect.width() > 700.0 && rect.stroke.color == accent && rect.stroke.width >= 2.0));
                assert_eq!(outline, dragging, "{theme}");
                assert!(!output.shapes.iter().any(|s| matches!(&s.shape,
                    egui::Shape::LineSegment { points, .. } if (points[0].y < 24.0 || points[0].y > 536.0) && points[1].y == points[0].y
                )), "Unexpected drop area dashes in {theme}");
            }
        }
    }

    #[test]
    fn collapsed_encoding_summary_tracks_the_preset_and_opens_its_controls() {
        let mut settings = Settings::default();
        assert_eq!(
            sidebar_encoding_summary(&settings),
            "HEVC · Full resolution"
        );
        settings.container = "mkv".into();
        settings.advanced_encoding.video_codec = "h264".into();
        settings.max_height = 720;
        let summary = sidebar_encoding_summary(&settings);
        assert_eq!(summary, "H.264 · MKV · 720p max");
        let ctx = egui::Context::default();
        ctx.style_mut(|s| s.animation_time = 0.0);
        let frame = |events| {
            ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(260.0, 420.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        sidebar_group(
                            ui,
                            "Encoding",
                            &summary,
                            "compression-video-settings",
                            |ui| {
                                ui.label("Preset controls");
                            },
                        );
                    });
                },
            )
        };
        let first = frame(Vec::new());
        let pos = label_rect(&first, &summary).unwrap().center();
        for pressed in [true, false] {
            frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ]);
        }
        let expanded = frame(Vec::new());
        assert!(label_rect(&expanded, "Preset controls").is_some());
        assert!(label_rect(&expanded, &summary).is_none());
    }

    #[test]
    fn empty_compression_drop_area_centres_the_artwork_and_opens_the_source_picker_menu() {
        for (width, height, large_controls) in [(820.0, 560.0, false), (236.0, 340.0, true)] {
            let ctx = egui::Context::default();
            crate::themes::apply(&ctx, "firefly-inspired");
            if large_controls {
                ctx.style_mut(|style| {
                    style.spacing.interact_size.y = 44.0;
                    style.spacing.button_padding = egui::vec2(12.0, 9.0);
                });
            }
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
            let mut actions = Vec::new();
            let mut draw = |events| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            egui::ScrollArea::vertical().show_viewport(ui, |ui, viewport| {
                                let viewport_bottom = ui.cursor().top() + viewport.height();
                                source_drop_area(ui, viewport_bottom, &mut actions, |ui, _| {
                                    ui.menu_button("More Actions", |_| {});
                                });
                            });
                        });
                    },
                )
            };
            let output = draw(Vec::new());
            let title = label_rect(&output, "Drop videos or folders").expect("missing drop prompt");
            let picker = if large_controls {
                label_rect(&output, "Choose Source…").expect("missing compact source menu")
            } else {
                let videos = label_rect(&output, "Choose Videos…").expect("direct file picker");
                let folders = label_rect(&output, "Choose Folders…").expect("direct folder picker");
                assert!(screen.contains_rect(videos) && screen.contains_rect(folders));
                assert!(videos.right() < folders.left());
                assert!((videos.center().y - folders.center().y).abs() < 1.0);
                videos.union(folders)
            };
            let tools = label_rect(&output, "More Actions").expect("missing secondary menu");
            assert!(screen.contains_rect(title) && screen.contains_rect(picker));
            assert!(tools.bottom() < title.top() && title.bottom() < picker.top());
            assert!((title.center().x - screen.center().x).abs() < 1.0);
            assert!((picker.center().x - screen.center().x).abs() < 1.5);
            let p = crate::themes::current(&ctx);
            assert!(output.shapes.iter().any(|clipped| matches!(&clipped.shape,
                egui::Shape::Path(path) if path.closed && path.points.len() == 3 && path.fill == p.accent)));

            let pointer = |pos, pressed| egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            };
            if large_controls {
                let pos = picker.center();
                draw(vec![egui::Event::PointerMoved(pos), pointer(pos, true)]);
                draw(vec![pointer(pos, false)]);
                let menu = draw(Vec::new());
                let folder = label_rect(&menu, "Folders…").expect("missing folder chooser");
                assert!(label_rect(&menu, "Videos…").is_some());
                let pos = folder.center();
                draw(vec![egui::Event::PointerMoved(pos), pointer(pos, true)]);
                draw(vec![pointer(pos, false)]);
            } else {
                for label in ["Choose Videos…", "Choose Folders…"] {
                    let pos = label_rect(&output, label).unwrap().center();
                    draw(vec![egui::Event::PointerMoved(pos), pointer(pos, true)]);
                    draw(vec![pointer(pos, false)]);
                }
            }
            assert!(if large_controls {
                matches!(actions.as_slice(), [Action::BrowseSourceFolder])
            } else {
                matches!(
                    actions.as_slice(),
                    [Action::BrowseSourceFile, Action::BrowseSourceFolder]
                )
            });
        }
    }

    #[test]
    fn saved_batch_routes_held_videos_and_only_offers_resume_for_remaining_work() {
        let settings = Settings {
            source: r"C:\generated\Long batch path for layout verification".into(),
            ..Default::default()
        };
        let items: Vec<_> = ["decode", "return", "remaining"]
            .into_iter()
            .map(|name| MediaItem {
                path: Path::new(&settings.source).join(format!("{name}.mp4")),
                ..Default::default()
            })
            .collect();
        let mut batch = crate::batch_resume::SavedBatch {
            explicit_export: false,
            id: "generated".into(),
            settings,
            source_stamps: vec![None; items.len()],
            results: vec![
                serde_json::json!({"SourcePath":items[0].path,"Status":"Failed","Reason":"The video could not decode."}),
                serde_json::json!({"SourcePath":items[1].path,"Status":"Failed","Reason":"Original return pending: destination unavailable"}),
                serde_json::json!({"SourcePath":items[2].path,"Status":"Skipped","QueueComplete":true}),
            ],
            items,
            state: "Needs Attention".into(),
            elapsed_millis: 0,
            generation: 1,
        };
        let held = SavedBatchReview::new(&batch);
        assert_eq!(held.failures.len(), 2);
        assert_eq!(
            held.failures[0].reason.as_deref(),
            Some("The video could not decode.")
        );
        assert_eq!(held.repair_paths(), [batch.items[0].path.clone()]);
        assert_eq!(held.pending_returns, [batch.items[1].path.clone()]);

        assert!(has_saved_failure_review(
            &batch,
            &held.failures,
            &held.pending_returns,
            Some(2),
        ));
        assert!(!has_saved_failure_review(
            &batch,
            &held.failures,
            &held.pending_returns,
            Some(3),
        ));
        assert!(!has_saved_failure_review(
            &batch,
            &held.failures,
            &[batch.items[2].path.clone()],
            Some(2),
        ));
        assert!(!has_saved_failure_review(
            &batch,
            &[FailedVideo {
                source: None,
                reason: None
            }],
            &[],
            None,
        ));

        for remaining in [0, 1] {
            if remaining == 1 {
                batch.results.pop();
            }
            for (width, text_size) in [(640.0, 14.0), (242.0, 19.0)] {
                let ctx = egui::Context::default();
                ctx.enable_accesskit();
                ctx.style_mut(|style| {
                    style.spacing.button_padding = Vec2::new(10.0, 6.0);
                    style.spacing.interact_size.y = 32.0;
                    for text_style in [egui::TextStyle::Body, egui::TextStyle::Button] {
                        style
                            .text_styles
                            .insert(text_style, egui::FontId::proportional(text_size));
                    }
                });
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 520.0));
                let mut actions = Vec::new();
                let mut frame = |events| {
                    ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            events,
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default().show(ctx, |ui| {
                                card(ui, |ui| {
                                    saved_batch_body(
                                        ui,
                                        &batch,
                                        &[],
                                        &Settings::default(),
                                        true,
                                        &mut actions,
                                    );
                                })
                            });
                        },
                    )
                };
                frame(Vec::new());
                let rendered = frame(Vec::new());
                let tree = rendered.platform_output.accesskit_update.unwrap();
                let button = |label| {
                    tree.nodes.iter().any(|(_, node)| {
                        node.role() == egui::accesskit::Role::Button && node.label() == Some(label)
                    })
                };
                assert!(
                    button("Review Held Videos")
                        && button("Review Queue")
                        && button("Clear Saved Batch")
                );
                assert_eq!(button("Resume Batch"), remaining > 0);
                assert!(!button("Check Saved Results"));
                assert_eq!(
                    ctx.data(
                        |data| data.get_temp::<bool>(egui::Id::new("saved-batch-controls-fit"))
                    ),
                    Some(true)
                );

                let draws = |caption: &str| {
                    rendered.shapes.iter().find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.job.text == caption => Some(text),
                        _ => None,
                    })
                };
                assert!(draws(&format!("{remaining} left to process")).is_some());
                assert!(draws("2 videos need review").is_some());
                assert!(
                    draws("Current: Not set").is_none(),
                    "Preferences should be collapsed initially"
                );
                let title = if remaining == 0 {
                    "Review Held Videos"
                } else {
                    "Resume Batch"
                };
                let target = draws(title).unwrap().visual_bounding_rect().center();
                for pressed in [true, false] {
                    frame(vec![
                        egui::Event::PointerMoved(target),
                        egui::Event::PointerButton {
                            pos: target,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ]);
                }
                if remaining == 0 {
                    assert!(
                        matches!(&actions[..], [Action::ReviewHeldBatch(id)] if id == &batch.id)
                    );
                } else {
                    assert!(matches!(&actions[..], [Action::ResumeBatch(id)] if id == &batch.id));
                }
            }
        }
    }

    #[test]
    fn the_primary_action_preserves_the_checked_scope_instead_of_processing_the_whole_list() {
        let selected = vec![
            PathBuf::from("C:\\generated\\one.mkv"),
            PathBuf::from("C:\\generated\\four.mkv"),
        ];
        match primary_processing_action(true, &selected) {
            Action::StartSelected(actual) => assert_eq!(actual, selected),
            _ => panic!("A checked queue must never use the whole-source action"),
        }
        assert!(matches!(
            primary_processing_action(false, &[]),
            Action::StartBatch
        ));
        assert!(
            matches!(primary_processing_action(true,&[]),Action::StartSelected(paths) if paths.is_empty())
        );
    }
    #[test]
    fn stalled_measurements_hide_finish_estimates_until_a_fresh_progress_event() {
        let now = std::time::Instant::now();
        let mut progress = ProgressDisplay::default();
        let measurement = serde_json::json!({"EtaSeconds":3600});
        assert!(
            progress
                .overall_finish_eta(Some(&measurement), false, false, true, now)
                .is_none()
        );
        progress.last_update = now.checked_sub(Duration::from_secs(16));
        assert!(
            progress
                .overall_finish_eta(Some(&measurement), false, false, true, now)
                .is_none()
        );
        progress.last_update = Some(now);
        assert_eq!(
            progress
                .overall_finish_eta(Some(&measurement), false, false, true, now)
                .unwrap()
                .seconds,
            3600
        );
        assert!(
            progress
                .overall_finish_eta(Some(&measurement), true, false, true, now)
                .is_none()
        );
    }
    #[test]
    fn analysis_tab_is_visible_clickable_and_announces_selection_in_both_header_layouts() {
        use crate::accessibility::{ANALYSIS_TAB, AccessibilityPreferences};
        assert!(TOP_PAGES[ANALYSIS_TAB] == Page::Analysis);
        for (width, zoom, expected_tabs) in [(1400.0, 1.0, 7), (500.0, 2.0, 2)] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            ctx.set_zoom_factor(zoom);
            let prefs = AccessibilityPreferences {
                navigation_hints: true,
                larger_controls: true,
                ..Default::default()
            };
            let mut page = Page::Compression;
            let mut frame = |events| {
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 300.0));
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::TopBottomPanel::top("test-navigation").show(ctx, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if let Some(next) = header_navigation(ui, page, &prefs) {
                                    page = next;
                                }
                            });
                        });
                    },
                )
            };
            frame(Vec::new());
            let output = frame(Vec::new());
            let tree = output.platform_output.accesskit_update.unwrap();
            let tabs: Vec<_> = tree
                .nodes
                .iter()
                .filter(|(_, node)| node.role() == egui::accesskit::Role::Tab)
                .collect();
            assert_eq!(tabs.len(), expected_tabs);
            assert!(
                tabs.iter()
                    .any(|(_, node)| node.label() == Some("Compression")
                        && node.is_selected() == Some(true))
            );
            let rect = |label: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.job.text == label => {
                            Some(text.galley.rect.translate(text.pos.to_vec2()))
                        }
                        _ => None,
                    })
                    .expect("The tab must be painted")
            };
            let compression = rect("Compression 1");
            let analysis = rect("Analysis 7");
            assert!(compression.right() < analysis.left());
            assert!((compression.center().y - analysis.center().y).abs() < 1.0);
            for pressed in [true, false] {
                frame(vec![
                    egui::Event::PointerMoved(analysis.center()),
                    egui::Event::PointerButton {
                        pos: analysis.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]);
            }
            let selected = frame(Vec::new()).platform_output.accesskit_update.unwrap();
            assert!(
                selected
                    .nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some("Analysis")
                        && node.is_selected() == Some(true))
            );
        }
    }

    #[test]
    fn panel_toggles_follow_the_theme_and_point_towards_the_action_without_borders() {
        use crate::themes::{CHOICES, CustomTheme, apply_saved, current};
        let ctx = egui::Context::default();
        let mut custom = CustomTheme::from_builtin("custom-panel", "Panel", "forest-dark");
        custom.colours.accent = [245, 183, 96];
        for theme in CHOICES
            .iter()
            .map(|&(id, _)| id)
            .chain([custom.id.as_str()])
        {
            apply_saved(&ctx, theme, std::slice::from_ref(&custom));
            let palette = current(&ctx);
            for (panel, edge) in [
                (PanelToggle::Sidebar, -Vec2::X),
                (PanelToggle::BottomDock, Vec2::Y),
                (PanelToggle::RightDock, Vec2::X),
            ] {
                for mut collapsed in [false, true] {
                    let mut target = egui::Rect::NOTHING;
                    let output = ctx.run(Default::default(), |ctx| {
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ctx, |ui| {
                                target = panel_visibility_toggle(ui, panel, &mut collapsed).rect;
                            });
                    });
                    assert!(target.width() >= 30.0 && target.width() == target.height());
                    let mut rail = false;
                    let mut arrow = false;
                    for clipped in output.shapes {
                        match clipped.shape {
                            egui::Shape::Rect(r) => assert_eq!(r.stroke.width, 0.0),
                            egui::Shape::LineSegment { points, stroke } => {
                                assert_eq!(stroke.color, palette.accent);
                                assert!((points[0] - target.center()).dot(edge) > 0.0);
                                rail = true;
                            }
                            egui::Shape::Path(path) => {
                                assert_eq!(path.points.len(), 3);
                                let direction = path.points[1] - path.points[0];
                                assert_eq!(direction.dot(edge) < 0.0, collapsed);
                                arrow = true;
                            }
                            _ => {}
                        }
                    }
                    assert!(rail && arrow, "{theme}");
                }
            }
        }
    }

    #[test]
    fn compression_sidebar_can_be_hidden_and_reopened_with_pointer_and_keyboard_at_small_widths() {
        for (width, height, zoom) in [
            (1280.0, 880.0, 1.0),
            (650.0, 480.0, 1.5),
            (480.0, 360.0, 2.0),
        ] {
            let context = egui::Context::default();
            context.enable_accesskit();
            context.set_zoom_factor(zoom);
            context.style_mut(|style| {
                style.spacing.interact_size.y = 32.0;
                style.spacing.item_spacing = Vec2::new(10.0, 8.0);
                style.spacing.button_padding = Vec2::new(10.0, 6.0);
            });

            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
            let mut displays = crate::power::DisplayOffRequest::default();
            let mut frame = |collapsed: &mut bool, events| {
                let mut sidebar_drawn = false;
                let mut available = 0.0;
                let output = context.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::TopBottomPanel::top("test-header").show(ctx, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                header_navigation(ui, Page::Compression, &Default::default());
                                display_off_control(ui, &mut displays);
                            });
                        });
                        *collapsed = show_compression_sidebar(ctx, *collapsed, |ui| {
                            sidebar_drawn = true;
                            ui.label("Source settings");
                        });
                        available = ctx.available_rect().width();
                    },
                );
                let button = context
                    .read_response(egui::Id::new("compression-sidebar-toggle"))
                    .unwrap();
                assert!(
                    context.content_rect().contains_rect(button.rect),
                    "{width} at {zoom}: {:?}",
                    button.rect
                );
                (button, sidebar_drawn, available, output)
            };

            let mut collapsed = false;
            frame(&mut collapsed, Vec::new());
            // Changing zoom can take a second layout pass to settle the wrapped header.
            frame(&mut collapsed, Vec::new());
            let (hide, visible, expanded_width, expanded) = frame(&mut collapsed, Vec::new());
            assert!(visible && hide.enabled());
            assert!(hide.rect.right() <= screen.width() - expanded_width);
            assert!(expanded.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(text) if text.galley.job.text == "Batch settings"
                    && text.pos.x > hide.rect.right()
            )));
            assert!(!expanded.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::LineSegment { points, .. } if
                    points[0].x >= hide.rect.right() && points[1].x - points[0].x > 60.0 &&
                    (points[0].y - hide.rect.center().y).abs() < 1.0 && points[0].y == points[1].y
            )), "Unexpected divider on the sidebar toggle row");
            assert!(!expanded.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(text) if text.galley.job.text == "Hide Sidebar"
            )));
            assert!(
                expanded
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.role() == egui::accesskit::Role::Button
                        && node.label() == Some("Hide Sidebar")
                        && node.is_expanded() == Some(true))
            );

            let centre = hide.rect.center();
            for pressed in [true, false] {
                frame(
                    &mut collapsed,
                    vec![
                        egui::Event::PointerMoved(centre),
                        egui::Event::PointerButton {
                            pos: centre,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert!(collapsed);
            let (show, visible, collapsed_width, hidden) = frame(&mut collapsed, Vec::new());
            assert!(!visible);
            assert!(
                collapsed_width >= expanded_width + 140.0,
                "The rail must return most sidebar space"
            );
            assert!(show.rect.right() <= screen.width() - collapsed_width);
            assert!(
                (show.rect.min - hide.rect.min).length() < 1.0,
                "The icon stays anchored on the left."
            );
            assert_eq!(
                show.id, hide.id,
                "Collapsing must retain the keyboard focus target."
            );
            assert!(
                hidden
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.role() == egui::accesskit::Role::Button
                        && node.label() == Some("Show Sidebar")
                        && node.is_expanded() == Some(false))
            );

            show.request_focus();
            frame(
                &mut collapsed,
                vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            assert!(!collapsed);
            let (_, visible, reopened_width, _) = frame(&mut collapsed, Vec::new());
            assert!(visible && (expanded_width - reopened_width).abs() < 1.0);
            assert!(!displays.is_pending());
        }
    }

    #[test]
    fn dock_panel_icon_collapses_with_a_click_and_reopens_with_the_keyboard() {
        for (panel, width, zoom) in [
            (PanelToggle::BottomDock, 480.0, 2.0),
            (PanelToggle::RightDock, 1024.0, 1.5),
        ] {
            let context = egui::Context::default();
            context.enable_accesskit();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 480.0));
            // Zoom rescales the preceding viewport. Seed the synthetic viewport first.
            let _ = context.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |_| {},
            );
            context.set_zoom_factor(zoom);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, screen.size() / zoom);
            let frame = |collapsed: &mut bool, events| {
                let output = context.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        let starts_collapsed = *collapsed;
                        let panel_id = if starts_collapsed {
                            "test-dock-collapsed"
                        } else {
                            "test-dock-expanded"
                        };
                        let frame = egui::Frame::new().inner_margin(8.0);
                        let contents = |ui: &mut egui::Ui| {
                            ui.horizontal(|ui| {
                                panel_visibility_toggle(ui, panel, collapsed);
                                ui.label("Queue");
                            });
                        };
                        match panel {
                            PanelToggle::BottomDock if starts_collapsed => {
                                show_collapsed_bottom_dock(ctx, frame, contents);
                            }
                            PanelToggle::BottomDock => {
                                egui::TopBottomPanel::bottom(panel_id)
                                    .exact_height(120.0)
                                    .resizable(false)
                                    .frame(frame)
                                    .show(ctx, contents);
                            }
                            PanelToggle::RightDock => {
                                egui::SidePanel::right(panel_id)
                                    .exact_width(120.0)
                                    .resizable(false)
                                    .frame(frame)
                                    .show(ctx, contents);
                            }
                            PanelToggle::Sidebar => unreachable!(),
                        }
                    },
                );
                let response = context
                    .read_response(egui::Id::new("queue-dock-toggle"))
                    .unwrap();
                assert!(
                    context.content_rect().contains_rect(response.rect),
                    "{width} at {zoom}, collapsed={collapsed}: {:?}",
                    response.rect
                );
                assert!(response.rect.width() >= 30.0 && response.rect.height() >= 30.0);
                (response, output)
            };

            let mut collapsed = false;
            frame(&mut collapsed, Vec::new());
            let (hide, output) = frame(&mut collapsed, Vec::new());
            assert!(
                output
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.role() == egui::accesskit::Role::Button
                        && node.label() == Some("Hide Queue Panel")
                        && node.is_expanded() == Some(true))
            );
            assert!(!output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(text) if text.galley.job.text == "Hide Queue Panel"
            )));
            let centre = hide.rect.center();
            for pressed in [true, false] {
                let (button, _) = frame(
                    &mut collapsed,
                    vec![
                        egui::Event::PointerMoved(centre),
                        egui::Event::PointerButton {
                            pos: centre,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
                if pressed {
                    assert!(
                        button.rect.contains(centre),
                        "The dock at width {width} moved from {:?} to {:?} before release.",
                        hide.rect,
                        button.rect
                    );
                }
            }
            assert!(
                collapsed,
                "The queue toggle did not respond to a click at width {width}."
            );
            let (show, output) = frame(&mut collapsed, Vec::new());
            assert_eq!(show.id, hide.id);
            assert!(
                output
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.role() == egui::accesskit::Role::Button
                        && node.label() == Some("Show Queue Panel")
                        && node.is_expanded() == Some(false))
            );
            show.request_focus();
            frame(
                &mut collapsed,
                vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            assert!(!collapsed);
        }
    }

    #[test]
    fn shutdown_switch_is_accessible_and_reflects_its_state() {
        for enabled in [false, true] {
            let context = egui::Context::default();
            context.enable_accesskit();
            let mut selected = enabled;
            let mut shutdown = crate::power::ShutdownCountdown::default();
            let output = context.run(Default::default(), |ctx| {
                egui::TopBottomPanel::bottom("test-queue").show(ctx, |ui| {
                    shutdown_completion_control(
                        ui,
                        &mut selected,
                        &mut shutdown,
                        std::time::Instant::now(),
                    );
                });
            });
            assert!(
                output
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, n)| n.role() == egui::accesskit::Role::Switch
                        && n.label() == Some(SHUTDOWN_LABEL)
                        && n.toggled()
                            == Some(if enabled {
                                egui::accesskit::Toggled::True
                            } else {
                                egui::accesskit::Toggled::False
                            }))
            );
        }
    }

    #[test]
    fn cancelling_display_off_on_press_does_not_rearm_it_on_release() {
        let context = egui::Context::default();
        let mut displays = crate::power::DisplayOffRequest::default();
        displays.arm(std::time::Instant::now()).unwrap();
        let mut bounds = egui::Rect::NOTHING;
        let mut frame = |events: Vec<egui::Event>| {
            let _ = context.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(500.0, 200.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        bounds = display_off_control(ui, &mut displays).0.rect;
                        assert!(ctx.content_rect().contains_rect(bounds));
                    });
                },
            );
            bounds
        };
        let point = frame(vec![]).center();
        frame(vec![
            egui::Event::PointerMoved(point),
            egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ]);
        frame(vec![egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        }]);
        assert!(!displays.is_pending());
    }
    #[test]
    fn location_text_remains_left_aligned_and_vertically_centred() {
        for editable in [true, false] {
            for zoom in [1.0, 2.0] {
                let context = egui::Context::default();
                context.set_zoom_factor(zoom);
                context.style_mut(|style| {
                    style.spacing.interact_size.y = 42.0;
                    style
                        .text_styles
                        .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
                    style
                        .text_styles
                        .insert(egui::TextStyle::Button, egui::FontId::proportional(18.0));
                });
                let mut value = String::from("Source path");
                let mut bounds = egui::Rect::NOTHING;
                let mut output = None;
                for _ in 0..2 {
                    output = Some(context.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(600.0, 240.0),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default().show(ctx, |ui| {
                                bounds = location_picker_layout(
                                    ui,
                                    &mut value,
                                    "Source",
                                    editable,
                                    |_| {},
                                )
                                .1;
                            });
                        },
                    ));
                }
                let output = output.unwrap();
                let text = output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.job.text == "Source path" => {
                            Some(text)
                        }
                        _ => None,
                    })
                    .expect("Location text was painted");
                let centre = text.pos.y + text.galley.rect.center().y;
                assert!(
                    (centre - bounds.center().y).abs() < 1.0,
                    "Text is not vertically centred: {centre} in {bounds:?}"
                );
                assert!(
                    text.pos.x < bounds.left() + 10.0,
                    "Location paths must stay left aligned"
                );
            }
        }
    }

    #[test]
    fn hovering_editable_and_read_only_locations_shows_the_full_path() {
        let expected = format!(r"X:\{}\End of path", "generated-folder".repeat(12));
        for editable in [true, false] {
            let ctx = egui::Context::default();
            ctx.style_mut(|style| {
                style.interaction.tooltip_delay = 0.0;
                style.interaction.show_tooltips_only_when_still = false;
            });
            let mut value = expected.clone();
            let mut pointer = None;
            let mut path_shown = false;
            for frame in 0..5 {
                let mut field = egui::Rect::NOTHING;
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 420.0),
                    )),
                    time: Some(f64::from(frame) * 0.2),
                    events: pointer.map(egui::Event::PointerMoved).into_iter().collect(),
                    ..Default::default()
                };
                let output = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_max_width(200.0);
                        field =
                            location_picker_layout(ui, &mut value, "Location", editable, |_| {}).1;
                    });
                });
                pointer = Some(field.center());
                path_shown |= output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == expected
                        && text.galley.job.sections[0].format.font_id.family == egui::FontFamily::Monospace
                        && text.galley.rows.len() > 1)
                });
            }
            assert!(path_shown, "Missing full path tooltip, editable={editable}");
        }
    }

    #[test]
    fn source_and_destination_fields_and_choose_buttons_share_size_at_large_control_settings() {
        for large in [false, true] {
            for width in [260.0, 340.0] {
                let ctx = egui::Context::default();
                let mut first = String::from("Source");
                let mut second = String::from("Destination");
                let mut rects = Vec::new();
                ctx.style_mut(|style| {
                    style.spacing.button_padding = if large {
                        egui::vec2(16.0, 11.0)
                    } else {
                        egui::vec2(10.0, 6.0)
                    };
                    style.spacing.interact_size.y = if large { 36.0 } else { 32.0 };
                });
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 600.0),
                    )),
                    ..Default::default()
                };
                for _ in 0..2 {
                    rects.clear();
                    let _ = ctx.run(input.clone(), |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let (_, field, button) =
                                location_picker_layout(ui, &mut first, "Source", true, |_| {});
                            rects.push((field, button));
                            let (_, field, button) = location_picker_layout(
                                ui,
                                &mut second,
                                "Destination",
                                true,
                                |_| {},
                            );
                            rects.push((field, button));
                        });
                    });
                }
                assert_eq!(rects.len(), 2);
                for column in 0..2 {
                    let a = if column == 0 { rects[0].0 } else { rects[0].1 };
                    let b = if column == 0 { rects[1].0 } else { rects[1].1 };
                    assert!((a.left() - b.left()).abs() < 1.0);
                    assert!((a.width() - b.width()).abs() < 1.0);
                    assert!((a.height() - b.height()).abs() < 1.0);
                    assert!(a.right() <= width + 0.5);
                }
                assert!(
                    (rects[0].0.height() - rects[0].1.height()).abs() < 1.0,
                    "Location field and button heights differ: {:?}",
                    rects[0]
                );
            }
        }
    }
}

fn sidebar_encoding_summary(settings: &Settings) -> String {
    let codec = match settings.advanced_encoding.video_codec.as_str() {
        "h264" => "H.264",
        "av1" => "AV1",
        _ => "HEVC",
    };
    let format = match settings.container.as_str() {
        "mkv" => " · MKV",
        "mp4" => " · MP4",
        _ => "",
    };
    let resolution = match settings.max_height {
        0 => "Full resolution".to_owned(),
        height => format!("{height}p max"),
    };
    format!("{codec}{format} · {resolution}")
}

fn sidebar_group_icon(ui: &mut egui::Ui, openness: f32, response: &egui::Response, id: &str) {
    let p = ui.painter();
    let palette = crate::themes::current(ui.ctx());
    let centre = response.rect.center();
    let colour = if openness > 0.5 || response.hovered() || response.has_focus() {
        palette.accent
    } else {
        palette.muted
    };
    let stroke = egui::Stroke::new(1.5_f32, colour);
    let pt = |x, y| centre + egui::vec2(x, y);
    match id {
        "compression-locations-settings" => {
            p.add(egui::Shape::line(
                vec![
                    pt(-8.0, 4.5),
                    pt(-8.0, -5.0),
                    pt(-7.0, -6.0),
                    pt(-2.0, -6.0),
                    pt(0.5, -3.5),
                    pt(7.0, -3.5),
                    pt(8.0, -2.5),
                    pt(8.0, 4.5),
                    pt(7.0, 5.5),
                    pt(-7.0, 5.5),
                    pt(-8.0, 4.5),
                ],
                stroke,
            ));
        }
        "compression-video-settings" => {
            for (y, x) in [(-4.0, -3.0), (4.0, 3.0)] {
                p.line_segment([pt(-8.0, y), pt(x - 2.3, y)], stroke);
                p.circle_stroke(pt(x, y), 2.3, stroke);
                p.line_segment([pt(x + 2.3, y), pt(8.0, y)], stroke);
            }
        }
        _ => {
            for i in 0..3 {
                let y = (i - 1) as f32 * 5.0;
                p.circle_filled(pt(-6.5, y), 1.3, colour);
                p.line_segment([pt(-2.0, y), pt(7.0, y)], stroke);
            }
        }
    }
    let arrow = egui::pos2(ui.max_rect().right() - 10.0, centre.y);
    let angle = openness * std::f32::consts::FRAC_PI_2;
    let direction = egui::vec2(angle.cos(), angle.sin());
    let normal = egui::vec2(-direction.y, direction.x);
    p.add(egui::Shape::line(
        vec![
            arrow - direction * 2.0 - normal * 4.0,
            arrow + direction * 2.0,
            arrow - direction * 2.0 + normal * 4.0,
        ],
        egui::Stroke::new(1.6_f32, palette.muted),
    ));
}

fn sidebar_group(
    ui: &mut egui::Ui,
    title: &str,
    summary: &str,
    id: &'static str,
    contents: impl FnOnce(&mut egui::Ui),
) {
    sidebar_group_with_default(ui, title, summary, id, false, contents);
}
fn sidebar_group_with_default(
    ui: &mut egui::Ui,
    title: &str,
    summary: &str,
    id: &'static str,
    default_open: bool,
    contents: impl FnOnce(&mut egui::Ui),
) {
    let open = default_open
        || ui
            .ctx()
            .data(|data| data.get_temp::<bool>(egui::Id::new("sidebar-probe-open-groups")))
            .unwrap_or(false)
        || (std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_some()
            && std::env::var_os("VIDEO_COMPRESSION_EXPAND_GROUPS").is_some());
    let override_open = if id == "compression-locations-settings" {
        ui.ctx()
            .data(|data| data.get_temp::<bool>(egui::Id::new("locations-probe-open")))
    } else {
        None
    };
    let available = ui.available_width();
    let title_size = egui::TextStyle::Button.resolve(ui.style()).size + 1.0;
    let header = ui
        .scope(|ui| {
            let original = ui.spacing().interact_size;
            let indent = ui.spacing().indent;
            ui.spacing_mut().indent = 28.0;
            ui.spacing_mut().interact_size.x = available;
            let label = RichText::new(title).size(title_size).strong();
            let width = button_width(ui, title) + 54.0;
            let mut header = egui::CollapsingHeader::new(label)
                .id_salt(id)
                .default_open(open)
                .open(override_open);
            if width <= available {
                header = header
                    .icon(move |ui, open, response| sidebar_group_icon(ui, open, response, id));
            }
            header.show(ui, |ui| {
                ui.spacing_mut().interact_size = original;
                ui.spacing_mut().indent = indent;
                contents(ui);
            })
        })
        .inner;
    if id == "compression-locations-settings" {
        ui.ctx().data_mut(|data| {
            data.insert_temp(
                egui::Id::new("locations-header-enabled"),
                header.header_response.enabled(),
            );
            data.insert_temp(
                egui::Id::new("locations-expanded"),
                header.body_response.is_some(),
            );
        });
    }
    ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_default::<SidebarProbe>(egui::Id::new("compression-sidebar-probe"))
            .headers_enabled
            .push(header.header_response.enabled());
    });
    if !summary.is_empty() && header.body_response.is_none() {
        egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 28,
                ..Default::default()
            })
            .show(ui, |ui| {
                let text = RichText::new(summary).color(crate::themes::current(ui.ctx()).muted);
                let response = ui
                    .add(egui::Label::new(text).wrap().sense(egui::Sense::click()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Show {title} settings"));
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        response.enabled(),
                        format!("Show {title} settings, {summary}"),
                    )
                });
                if response.clicked()
                    && let Some(mut state) = egui::collapsing_header::CollapsingState::load(
                        ui.ctx(),
                        header.header_response.id,
                    )
                {
                    state.set_open(true);
                    state.store(ui.ctx());
                    ui.ctx().request_repaint();
                }
            });
    }
    ui.add_space(6.0);
}

fn source_drop_feedback(ui: &egui::Ui, actions: &mut Vec<Action>) -> bool {
    // Raw OS drops are not subject to egui's pointer blocking.
    if !ui.is_enabled() || ui.memory(|memory| memory.top_modal_layer().is_some()) {
        return false;
    }
    let hovering = ui.input(|input| {
        input
            .raw
            .hovered_files
            .iter()
            .any(|file| file.path.is_some())
    });
    let dropped = ui.input_mut(|input| std::mem::take(&mut input.raw.dropped_files));
    let paths: Vec<_> = dropped.into_iter().filter_map(|file| file.path).collect();
    if !paths.is_empty() {
        actions.push(Action::DropSource(paths));
    }
    hovering
}

fn source_drop_hint(ui: &mut egui::Ui, actions: &mut Vec<Action>) {
    if source_drop_feedback(ui, actions) {
        ui.label(
            RichText::new("Release to add to the queue")
                .strong()
                .color(crate::themes::current(ui.ctx()).accent),
        );
    } else {
        ui.weak("Drop videos or folders into this window")
            .on_hover_text("Drop items from File Explorer. Folders include subfolders. Select Process after reviewing the scan.");
    }
}

fn source_drop_area(
    ui: &mut egui::Ui,
    viewport_bottom: f32,
    actions: &mut Vec<Action>,
    more_actions: impl FnOnce(&mut egui::Ui, &mut Vec<Action>),
) {
    let dragging = source_drop_feedback(ui, actions);
    let palette = crate::themes::current(ui.ctx());
    let width = ui.available_width();
    let remaining = viewport_bottom - ui.cursor().top() - 1.0;
    let compact = width < 280.0 || remaining < 260.0;
    let inset = if remaining < 230.0 {
        8.0
    } else {
        (width * 0.07).clamp(8.0, 24.0)
    };
    let content_width = (width - 2.0 * inset).max(1.0);
    let roomy = !compact && remaining >= 350.0 && content_width >= 360.0;
    let gap = if compact {
        8.0
    } else if roomy {
        18.0
    } else {
        12.0
    };
    let short = remaining < 230.0;
    let artwork_size = content_width.min(if short {
        0.0
    } else if compact {
        56.0
    } else if roomy {
        100.0
    } else {
        80.0
    });
    let button_height = ui
        .spacing()
        .interact_size
        .y
        .max(if roomy { 40.0 } else { 0.0 })
        .max(ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y);
    let caption = if dragging {
        "Release to add to the queue"
    } else {
        "Drop videos or folders"
    };
    let heading_size = egui::TextStyle::Heading.resolve(ui.style()).size;
    let heading = egui::WidgetText::from(
        RichText::new(caption)
            .heading()
            .size(heading_size + if roomy { 4.0 } else { 0.0 })
            .strong()
            .color(if dragging {
                palette.accent
            } else {
                palette.text
            }),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Wrap),
        content_width,
        egui::TextStyle::Heading,
    );
    let hint = roomy.then(|| {
        egui::WidgetText::from(
            RichText::new("Videos in subfolders are included.").color(palette.muted),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Wrap),
            content_width,
            egui::TextStyle::Body,
        )
    });
    let extra = if roomy { 26.0 } else { 0.0 };
    let video_width = button_width(ui, "Choose Videos…") + extra;
    let folder_width = button_width(ui, "Choose Folders…") + extra;
    let picker_width = video_width + folder_width + ui.spacing().item_spacing.x;
    let direct = picker_width <= content_width;
    let show_heading = remaining > 165.0
        && (remaining >= 260.0
            || remaining
                >= inset * 2.0 + 2.0 * button_height + heading.size().y + artwork_size + 3.0 * gap);
    let content_height = artwork_size
        + if show_heading {
            heading.size().y + gap
        } else {
            0.0
        }
        + button_height
        + if short { 0.0 } else { gap }
        + hint.as_ref().map_or(0.0, |text| text.size().y + 6.0);
    let toolbar_space = inset + button_height + gap;
    let height = remaining.max(toolbar_space + content_height + inset);
    let (panel, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter_at(panel);
    painter.rect_filled(
        panel,
        14,
        if dragging {
            palette.button
        } else {
            palette.card
        },
    );
    if dragging {
        painter.rect_stroke(
            panel,
            14,
            egui::Stroke::new(2.0_f32, palette.accent),
            egui::StrokeKind::Inside,
        );
    }

    let toolbar_inset = inset.min(14.0);
    let picker_first = remaining < toolbar_space + button_height + inset;
    let toolbar_y = if picker_first {
        panel.bottom() - toolbar_inset - button_height
    } else {
        panel.top() + toolbar_inset
    };
    let toolbar_rect = egui::Rect::from_min_size(
        egui::pos2(panel.left() + toolbar_inset, toolbar_y),
        egui::vec2((width - 2.0 * toolbar_inset).max(1.0), button_height),
    );
    let mut toolbar = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("source-drop-actions")
            .max_rect(toolbar_rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    more_actions(&mut toolbar, actions);

    let centre_top = if picker_first {
        panel.top() + inset
    } else {
        (panel.center().y - content_height * 0.5).max(panel.top() + toolbar_space)
    };
    let content_rect = egui::Rect::from_min_size(
        egui::pos2(panel.left() + inset, centre_top),
        egui::vec2(content_width, content_height),
    );
    let mut content = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("source-drop-content")
            .max_rect(content_rect)
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    content.spacing_mut().item_spacing.y = gap;
    if !short {
        let (artwork, _) =
            content.allocate_exact_size(Vec2::splat(artwork_size), egui::Sense::hover());
        paint_source_drop_artwork(&painter, artwork, palette);
    }
    if let Some(hint) = hint {
        content.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(heading);
            ui.label(hint);
        });
    } else if show_heading {
        content.label(heading);
    }
    if direct {
        let (rect, _) = content.allocate_exact_size(
            egui::vec2(picker_width, button_height),
            egui::Sense::hover(),
        );
        let mut pickers = content.new_child(
            egui::UiBuilder::new()
                .id_salt("direct-source-pickers")
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let videos = egui::Button::new(RichText::new("Choose Videos…").color(palette.on_accent))
            .fill(palette.accent);
        if pickers
            .add_sized([video_width, button_height], videos)
            .on_hover_text("Select one or more video files.")
            .clicked()
        {
            actions.push(Action::BrowseSourceFile);
        }
        if pickers
            .add_sized(
                [folder_width, button_height],
                egui::Button::new("Choose Folders…"),
            )
            .on_hover_text("Include videos in these folders and their subfolders.")
            .clicked()
        {
            actions.push(Action::BrowseSourceFolder);
        }
        return;
    }
    let choose = if content_width < 152.0 {
        "Choose…"
    } else {
        "Choose Source…"
    };
    let button =
        egui::Button::new(RichText::new(choose).color(palette.on_accent)).fill(palette.accent);
    egui::containers::menu::MenuButton::from_button(button)
        .ui(&mut content, |ui| source_selection_menu(ui, actions));
}

fn paint_source_drop_artwork(
    painter: &egui::Painter,
    rect: egui::Rect,
    palette: crate::themes::Palette,
) {
    let scale = rect.width() / 100.0;
    let point = |x, y| rect.min + egui::vec2(x, y) * scale;
    let box_at = |x, y, w, h| egui::Rect::from_min_size(point(x, y), egui::vec2(w, h) * scale);
    // A short pixel trail echoes the EncBy reel at large sizes. Small layouts
    // keep just the folder and the film frame.
    if rect.width() >= 96.0 {
        for sign in [-1.0, 1.0] {
            for (x, y, size, tone) in [
                (57.0, 29.0, 4.0, 0.42),
                (67.0, 39.0, 5.0, 0.24),
                (56.0, 49.0, 6.0, 0.72),
                (79.0, 49.0, 3.0, 0.34),
                (67.0, 60.0, 4.0, 0.62),
                (57.0, 71.0, 3.0, 0.28),
                (90.0, 60.0, 3.0, 0.18),
            ] {
                let offset = if sign > 0.0 { y } else { 100.0 - y };
                let pixel = egui::Rect::from_center_size(
                    point(50.0 + x * sign, offset),
                    Vec2::splat(size * scale),
                );
                painter.rect_filled(pixel, 1, palette.card.lerp_to_gamma(palette.accent, tone));
            }
        }
    }
    let folder = vec![
        point(7.0, 63.0),
        point(7.0, 23.0),
        point(13.0, 17.0),
        point(37.0, 17.0),
        point(46.0, 26.0),
        point(74.0, 26.0),
        point(80.0, 32.0),
        point(80.0, 64.0),
        point(74.0, 70.0),
        point(14.0, 70.0),
        point(7.0, 63.0),
    ];
    painter.rect_filled(box_at(8.0, 27.0, 71.0, 42.0), 5, palette.button_hover);
    painter.add(egui::Shape::line(
        folder,
        egui::Stroke::new(2.0 * scale, palette.border),
    ));
    let film = box_at(21.0, 35.0, 73.0, 51.0);
    painter.rect_filled(film.expand(3.0 * scale), 9, palette.card);
    painter.rect(
        film,
        7,
        palette.input,
        egui::Stroke::new(2.6 * scale, palette.accent),
        egui::StrokeKind::Inside,
    );
    for x in [28.0, 83.0] {
        for y in [43.0, 53.0, 63.0, 73.0] {
            painter.rect_filled(box_at(x, y, 4.5, 5.0), 1, palette.accent);
        }
    }
    painter.add(egui::Shape::convex_polygon(
        vec![point(50.0, 48.5), point(70.0, 60.5), point(50.0, 72.5)],
        palette.accent,
        egui::Stroke::NONE,
    ));
}

fn source_selection_menu(ui: &mut egui::Ui, actions: &mut Vec<Action>) {
    if ui.button("Folders…").clicked() {
        actions.push(Action::BrowseSourceFolder);
        ui.close();
    }
    if ui.button("Videos…").clicked() {
        actions.push(Action::BrowseSourceFile);
        ui.close();
    }
}

fn sidebar_section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(title).strong());
    ui.add_space(3.0);
}

fn muted(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .color(crate::themes::current(ui.ctx()).muted)
            .size(12.0),
    );
}

fn error_banner(ui: &mut egui::Ui, message: &str) -> (egui::Response, egui::Response) {
    let action_width = button_width(ui, "Review")
        + button_width(ui, "Dismiss")
        + 2.0 * ui.spacing().item_spacing.x;
    let width = ui.available_width();
    let text_width = if width > action_width + 120.0 {
        width - action_width
    } else {
        width
    };
    ui.horizontal_wrapped(|ui| {
        let summary = message
            .lines()
            .find(|s| !s.trim().is_empty())
            .unwrap_or("Processing issue");
        ui.add_sized(
            [text_width, ui.text_style_height(&egui::TextStyle::Body)],
            egui::Label::new(RichText::new(summary).color(ui.visuals().error_fg_color)).truncate(),
        )
        .on_hover_text(message);
        let review = ui
            .small_button("Review")
            .on_hover_text("Review affected videos and the reported error details.");
        let dismiss = ui.small_button("Dismiss");
        (review, dismiss)
    })
    .inner
}

fn copied_audio_timestamp_failure(reason: &str) -> bool {
    // Require the actual failing copied-audio line, not a video timestamp
    // warning or an unrelated failure containing the generic exit code.
    reason.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.contains("[aost#") && line.contains("/copy") && line.contains("non-monotonic dts")
    })
}

fn failure_reason_content(ui: &mut egui::Ui, reason: &str) {
    if copied_audio_timestamp_failure(reason) {
        ui.label("Copied audio has timestamps that go backwards. Processing stopped because this could produce incorrect playback timing.");
        ui.label("Try Encoding > Audio > AAC, then process only the affected videos. AAC re-encodes audio with some quality loss and may resolve the timing problem; check playback and synchronisation afterwards. The video must still pass validation.");
        egui::CollapsingHeader::new("Technical Details")
            .id_salt("failure-technical-details")
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(truncate(reason, 12_000))
                        .wrap()
                        .selectable(true),
                );
            });
    } else {
        ui.add(
            egui::Label::new(truncate(reason, 12_000))
                .wrap()
                .selectable(true),
        );
    }
    if reason.chars().count() > 12_000 {
        ui.weak("The technical details are shortened here. Check the log or job reports for more details.");
    }
}

fn save_review_later_button(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new("Save & Review Later").wrap())
        .on_hover_text("Close this review and reopen it from Saved Batch > Review Held Videos.")
}

fn retry_compression_buttons(
    ui: &mut egui::Ui,
    batch: &crate::batch_resume::SavedBatch,
    enabled: bool,
) -> Option<Action> {
    use crate::batch_resume::recovery::CompressionRetry;
    // Saved results are immutable within a checkpoint generation. Only
    // allocate the path list for the chosen action, rechecking eligibility.
    let key = egui::Id::new((
        "saved-retry-counts",
        &batch.id,
        batch.generation,
        batch.pending(),
        batch.results.len(),
    ));
    let (standard, ac3) = ui.ctx().data_mut(|data| {
        *data.get_temp_mut_or_insert_with(key, || CompressionRetry::counts(batch))
    });
    let action = |retry| {
        Action::Health(Box::new(crate::health_ui::HealthAction::RetryCompression(
            retry,
        )))
    };
    if standard > 0 && ui.add_enabled(enabled, egui::Button::new(format!("Retry Compression ({standard})")).wrap())
        .on_hover_text("Retry timing and filename checks with the saved settings. Shared names get separate outputs only when the new names are free. If a path is blocked, rename a source or choose a different output folder. Existing files are kept.")
        .clicked() {
        return CompressionRetry::timing_or_naming(batch).map(action);
    }
    if ac3 > 0 && ui.add_enabled(enabled, egui::Button::new(format!("Retry AC-3 Audio ({ac3})")).wrap())
        .on_hover_text("Retry the held videos with their saved compression settings. An original backup is retained if recovery replaces the source.")
        .clicked() {
        return CompressionRetry::damaged_ac3(batch).map(action);
    }
    None
}

fn error_review_content(ui: &mut egui::Ui, error: &str) -> (bool, bool) {
    ui.add(
        egui::Label::new(RichText::new(error).strong())
            .wrap()
            .selectable(true),
    );
    let mut view_log = false;
    let mut view_reports = false;
    ui.horizontal_wrapped(|ui| {
        if ui
            .button("View Log")
            .on_hover_text("Open the operation log without starting a retry.")
            .clicked()
        {
            view_log = true;
        }
        if ui
            .button("Open Job Reports")
            .on_hover_text("Open locally saved reports and recovery details.")
            .clicked()
        {
            view_reports = true;
        }
    });
    (view_log, view_reports)
}

fn failed_video_list(
    ui: &mut egui::Ui,
    failures: &[FailedVideo],
    expected: Option<usize>,
    height: f32,
) {
    ui.separator();
    if failures.is_empty() {
        ui.label("No video-specific details were recorded for this error. The log or job reports may contain more information.");
    } else {
        ui.label(RichText::new(format!("Affected Videos ({})", failures.len())).strong());
        if let Some(expected) = expected.filter(|expected| *expected > failures.len()) {
            ui.weak(format!("Details are available for {} of {expected} failures. Check the log or job reports for the others.",failures.len()));
        }
        if failures.len() > 1 {
            ui.weak("Select a video to view its reported reason.");
        }
        egui::ScrollArea::vertical().id_salt("error-review-videos")
            .max_height((height-210.0).clamp(100.0,460.0)).auto_shrink([false,true]).show(ui,|ui|{
                for (index,failure) in failures.iter().enumerate(){
                    let name=failure.source.as_deref().and_then(|value|Path::new(value).file_name()).map(|value|value.to_string_lossy().into_owned())
                        .filter(|name|!name.is_empty()).unwrap_or_else(||"Video not identified".into());
                    egui::CollapsingHeader::new(name).id_salt(("error-review-video",index)).default_open(index==0).show(ui,|ui|{
                        if let Some(path)=&failure.source {ui.label("Location");ui.add(egui::Label::new(path).wrap().selectable(true));}
                        ui.label("Reported Reason");
                        let reason=failure.reason.as_deref().unwrap_or("No reason was recorded. Check the log or job reports for more details.");
                        failure_reason_content(ui,reason);
                    });
                }
            });
    }
}

fn progress_eta_line(ui: &mut egui::Ui, label: String, eta: String) -> egui::Response {
    ui.horizontal_wrapped(|ui| {
        ui.label(label);
        ui.label("·");
        ui.add(egui::Label::new(RichText::new(eta).monospace()).wrap());
    })
    .response
}

fn resolution_label(height: u32) -> &'static str {
    match height {
        2160 => "2160p / 4K Maximum",
        1440 => "1440p Maximum",
        1080 => "1080p Maximum",
        720 => "720p Maximum",
        480 => "480p Maximum",
        _ => "Keep Original Resolution",
    }
}

fn setting_heading(ui: &mut egui::Ui, title: &str, value: &str, help: &str) {
    ui.horizontal_wrapped(|ui| {
        let response = crate::ui_help::label(ui, format!("setting-{title}"), title, help);
        ui.ctx().data_mut(|data| {
            data.get_temp_mut_or_default::<SidebarProbe>(egui::Id::new(
                "compression-sidebar-probe",
            ))
            .help_enabled
            .push(response.enabled());
        });
        if !value.is_empty() {
            ui.label(
                RichText::new(value)
                    .color(crate::themes::current(ui.ctx()).accent)
                    .strong(),
            )
            .on_hover_text(help);
        }
    });
}

fn metric(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.vertical(|ui| {
        muted(ui, label);
        ui.label(RichText::new(value).size(19.0).strong());
    });
    ui.add_space(14.0);
}

fn frame_panel(ui: &mut egui::Ui, title: &str, texture: Option<&TextureHandle>) {
    ui.label(
        RichText::new(title)
            .size(11.0)
            .strong()
            .color(crate::themes::current(ui.ctx()).muted),
    );
    let width = ui.available_width().max(1.0);
    let height = (width * 9.0 / 16.0).clamp(120.0, 200.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 6.0, Color32::from_rgb(7, 6, 10));
    if let Some(texture) = texture {
        let original = texture.size_vec2();
        let scale = (width / original.x).min(height / original.y);
        let image_rect = egui::Rect::from_center_size(rect.center(), original * scale);
        ui.painter().image(
            texture.id(),
            image_rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Create a sample, then\nload comparison frames",
            egui::FontId::proportional(12.0),
            crate::themes::current(ui.ctx()).muted,
        );
    }
}

fn comparison_panel(
    ui: &mut egui::Ui,
    title: Option<&str>,
    texture: Option<&TextureHandle>,
    horizontal_uv: std::ops::Range<f32>,
    height: f32,
) {
    if let Some(title) = title {
        ui.label(
            RichText::new(title)
                .size(12.0)
                .color(crate::themes::current(ui.ctx()).muted),
        );
    }
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 6.0, Color32::from_rgb(7, 6, 10));
    if let Some(texture) = texture {
        let uv = egui::Rect::from_min_max(
            egui::pos2(horizontal_uv.start, 0.0),
            egui::pos2(horizontal_uv.end, 1.0),
        );
        let size = texture.size_vec2() * uv.size();
        let scale = (width / size.x).min(height / size.y);
        let target = egui::Rect::from_center_size(rect.center(), size * scale);
        ui.painter().image(texture.id(), target, uv, Color32::WHITE);
    }
}

#[cfg(test)]
#[test]
fn video_preview_panes_preserve_aspect_and_sample_the_intended_pixels() {
    for (dimensions, horizontal_uv, expected_aspect) in [
        ([48, 96], 0.0..1.0, 0.5),
        ([96, 48], 0.0..1.0, 2.0),
        ([192, 48], 0.0..0.5, 2.0),
        ([192, 48], 0.5..1.0, 2.0),
    ] {
        let ctx = egui::Context::default();
        let pixels = vec![255; dimensions[0] * dimensions[1] * 4];
        let texture = ctx.load_texture(
            "generated-video",
            egui::ColorImage::from_rgba_unmultiplied(dimensions, &pixels),
            egui::TextureOptions::LINEAR,
        );
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 220.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    comparison_panel(ui, None, Some(&texture), horizontal_uv.clone(), 150.0)
                });
            },
        );
        let mesh = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id == texture.id() => Some(mesh),
                _ => None,
            })
            .expect("generated video pane was drawn");
        let mut painted = egui::Rect::NOTHING;
        let mut sampled = egui::Rect::NOTHING;
        for vertex in &mesh.vertices {
            painted.extend_with(vertex.pos);
            sampled.extend_with(vertex.uv);
        }
        assert_eq!(
            sampled,
            egui::Rect::from_min_max(
                egui::pos2(horizontal_uv.start, 0.0),
                egui::pos2(horizontal_uv.end, 1.0)
            )
        );
        assert!((painted.width() / painted.height() - expected_aspect).abs() < 0.0001);
    }
}

fn settings_signature(settings: &Settings) -> String {
    serde_json::to_string(settings).unwrap_or_else(|_| "invalid-settings".into())
}

fn scope_for_page(page: Page) -> DockScope {
    match page {
        Page::Integrity => DockScope::Integrity,
        Page::MediaTools => DockScope::MediaTools,
        _ => DockScope::Compression,
    }
}

fn speed_expectation(speed: usize) -> &'static str {
    match speed {
        0 => "Quickest available option; usually less efficient compression.",
        1 => "Faster processing with less compression effort than medium.",
        2 => "Default balance between encoding time and compression effort.",
        3 => "More compression effort and longer encoding; compare the benefit on a sample.",
        _ => "Most effort available here; longer waits with potentially diminishing gains.",
    }
}

fn speed_index(preset: &str) -> usize {
    match preset {
        "ultrafast" | "superfast" | "veryfast" | "faster" => 0,
        "fast" => 1,
        "slow" => 3,
        "slower" | "veryslow" => 4,
        _ => 2,
    }
}

fn file_handling_summary(settings: &Settings) -> &'static str {
    if !settings.replace_originals {
        "Keep originals"
    } else if settings.move_originals {
        "Replace originals after verification (staged in job storage)"
    } else {
        "Replace originals after verification"
    }
}

fn source_is_file(
    settings: &Settings,
    items: &[MediaItem],
    sources: Option<&SelectedSources>,
) -> Option<bool> {
    let source = crate::queue_selection::key(Path::new(settings.source.trim()));
    let prefix = format!("{source}\\");
    if sources.is_some_and(|selection| !selection.groups().0.is_empty()) {
        return Some(false);
    }
    let paths = sources
        .into_iter()
        .flat_map(SelectedSources::paths)
        .chain(items.iter().map(|item| &item.path));
    for path in paths {
        let key = crate::queue_selection::key(path);
        if key == source {
            return Some(true);
        }
        if key.starts_with(&prefix) {
            return Some(false);
        }
    }
    None
}

fn destination_summary(settings: &Settings, source_is_file: Option<bool>) -> Option<String> {
    let source = Path::new(settings.source.trim());
    if !source.is_absolute() {
        return None;
    }
    let base = match source_is_file {
        Some(true) => source.parent(),
        Some(false) => Some(source),
        None => None,
    };
    if settings.replace_originals {
        return None;
    }
    let configured = Path::new(settings.output.trim());
    if configured.is_absolute()
        && matches!(
            settings.output_scope.as_str(),
            "selected-folders" | "legacy"
        )
    {
        return Some(configured.display().to_string());
    }
    match base {
        Some(base) => crate::backend::effective_output_root(settings, base)
            .ok()
            .map(|path| path.display().to_string()),
        None if configured.is_absolute() => Some(format!(
            "Under {} · final folder shown after scan",
            configured.display()
        )),
        None => Some("Adjacent compressed folder · exact path shown after scan".into()),
    }
}

fn saved_batch_counts(batch: &crate::batch_resume::SavedBatch) -> (usize, usize) {
    let results = backend::saved_result_index(&batch.results);
    let mut remaining = 0;
    let mut held = 0;
    for item in &batch.items {
        match results.get(&crate::queue_selection::key(&item.path)) {
            Some(row) if row["Status"] == "Failed" => held += 1,
            Some(row) if backend::terminal_batch_result(row) => {}
            _ => remaining += 1,
        }
    }
    (remaining, held)
}

#[derive(Clone)]
struct SavedBatchDisplayCounts {
    id: String,
    generation: u64,
    remaining: usize,
    held: usize,
    auxiliary: usize,
    owners: Vec<(String, u64)>,
    inherited: Vec<String>,
}

fn saved_source_label(ui: &mut egui::Ui, path: &str) {
    ui.add(egui::Label::new(RichText::new(path).weak()).truncate())
        .on_hover_text(path);
}

fn saved_batch_body(
    ui: &mut egui::Ui,
    batch: &crate::batch_resume::SavedBatch,
    owners: &[crate::batch_resume::SavedBatch],
    current: &Settings,
    enabled: bool,
    actions: &mut Vec<Action>,
) {
    let id = egui::Id::new("saved-batch-display-counts");
    let counts = ui
        .ctx()
        .data(|data| data.get_temp::<SavedBatchDisplayCounts>(id))
        .filter(|counts| {
            counts.id == batch.id
                && counts.generation == batch.generation
                && counts
                    .owners
                    .iter()
                    .map(|(id, g)| (id, *g))
                    .eq(owners.iter().map(|b| (&b.id, b.generation)))
        })
        .unwrap_or_else(|| {
            let mut view = batch.clone();
            backend::inherit_saved_failure_holds(&mut view, owners);
            let (remaining, held) = saved_batch_counts(&view);
            let inherited = view
                .results
                .iter()
                .filter_map(|row| row["ReviewOwner"].as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let counts = SavedBatchDisplayCounts {
                id: batch.id.clone(),
                generation: batch.generation,
                remaining,
                held,
                owners: owners
                    .iter()
                    .map(|b| (b.id.clone(), b.generation))
                    .collect(),
                inherited,
                auxiliary: batch
                    .results
                    .iter()
                    .filter(|row| backend::skipped_for_auxiliary_data(row))
                    .count(),
            };
            ui.ctx()
                .data_mut(|data| data.insert_temp(id, counts.clone()));
            counts
        });
    let (mut remaining, held) = (counts.remaining, counts.held);
    let omit_data = current.enables_data_track_omission_for(&batch.settings);
    if omit_data {
        remaining += counts.auxiliary;
    }
    let held_label = || {
        if held == 1 {
            "1 video needs review".to_owned()
        } else {
            format!("{held} videos need review")
        }
    };
    let status = match (remaining, held, batch.state.as_str()) {
        (0, 0, _) => "Saved results available".to_owned(),
        (0, _, _) => held_label(),
        (_, _, "Running") => "Interrupted run".to_owned(),
        (_, _, "Paused") => "Batch paused".to_owned(),
        (_, _, "Stopped") => "Batch stopped".to_owned(),
        _ => "Saved progress needs checking".to_owned(),
    };
    let palette = crate::themes::current(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        let colour = match (remaining, held) {
            (0, 0) => palette.success,
            (0, _) => palette.warning,
            _ => palette.text,
        };
        ui.label(RichText::new(status).strong().color(colour));
        ui.label(
            RichText::new(format!("{remaining} left to process"))
                .strong()
                .color(if remaining > 0 {
                    palette.accent
                } else {
                    palette.muted
                }),
        );
        if remaining > 0 && held > 0 {
            ui.colored_label(palette.warning, held_label());
        }
        ui.weak(format!("{} total", batch.items.len()));
    });

    for owner in &counts.inherited {
        if let Some(other) = owners.iter().find(|b| &b.id == owner)
            && ui
                .add_enabled(
                    enabled,
                    egui::Button::new(format!("Review holds in {}", other.display_name())),
                )
                .on_hover_text(&other.settings.source)
                .clicked()
        {
            actions.push(Action::ReviewHeldBatch(owner.clone()));
        }
    }
    let replacement_change = batch.settings.replace_originals && !current.replace_originals;
    let handling_changes = current.replace_originals != batch.settings.replace_originals
        || (batch.settings.replace_originals
            && current.move_originals != batch.settings.move_originals)
        || (!batch.settings.replace_originals && current.output != batch.settings.output);
    let handling = file_handling_summary(&batch.settings);
    if handling_changes {
        ui.colored_label(
            palette.warning,
            format!("Saved batch differs from sidebar · {handling}"),
        );
    } else {
        ui.label(handling);
    }
    if !batch.settings.replace_originals
        && let Some(destination) = destination_summary(
            &batch.settings,
            source_is_file(&batch.settings, &batch.items, None),
        )
    {
        let label = format!("Saved output · {destination}");
        ui.add(egui::Label::new(&label).truncate())
            .on_hover_text(label);
    }
    let primary = if remaining > 0 && omit_data {
        "Resume With Data Tracks Omitted"
    } else if remaining > 0 && replacement_change {
        "Resume and replace after verification"
    } else if remaining > 0 && handling_changes {
        "Resume with saved settings"
    } else if remaining > 0 {
        "Resume Batch"
    } else if held > 0 {
        "Review Held Videos"
    } else {
        "Check Saved Results"
    };
    let continue_help = if omit_data {
        "Continue the saved queue with data-track omission. Videos skipped solely for data tracks will be tried again."
    } else {
        "Check the saved results and use the saved settings for any work that can continue."
    };
    ui.horizontal_wrapped(|ui| {
        let palette = crate::themes::current(ui.ctx());
        let button = egui::Button::new(RichText::new(primary).color(palette.on_accent)).fill(palette.accent).wrap();
        let primary_button = ui.add_enabled(enabled, button).on_hover_text(if remaining == 0 && held > 0 {
            "See the held videos, their recorded reasons and available recovery actions."
        } else { continue_help });
        if primary_button.clicked() {
            let id = batch.id.clone();
            actions.push(if remaining == 0 && held > 0 { Action::ReviewHeldBatch(id) } else { Action::ResumeBatch(id) });
        }
        let bounds = ui.ctx().content_rect();
        let mut fit = bounds.contains_rect(primary_button.rect);
        if remaining > 0 && held > 0 {
            let review = ui.add_enabled(enabled, egui::Button::new("Review Held Videos").wrap());
            if review.clicked() { actions.push(Action::ReviewHeldBatch(batch.id.clone())); }
            fit &= bounds.contains_rect(review.rect);
        }
        let queue = ui.add_enabled(enabled, egui::Button::new("Review Queue").wrap())
            .on_hover_text("Load the full saved queue and its recorded results for review.");
        if queue.clicked() { actions.push(Action::ReviewBatch(batch.id.clone())); }
        let clear = ui.add_enabled(enabled, egui::Button::new("Clear Saved Batch").wrap())
            .on_hover_text("Ask before removing this batch from the saved list. Media and job storage are retained.");
        if clear.clicked() { actions.push(Action::ClearSavedBatch(batch.id.clone())); }
        fit &= bounds.contains_rect(queue.rect) && bounds.contains_rect(clear.rect);
        ui.ctx().data_mut(|data| data.insert_temp(egui::Id::new("saved-batch-controls-fit"), fit));
    });

    egui::CollapsingHeader::new("Saved Settings & Details")
        .id_salt(("saved-batch-details", &batch.id))
        .show(ui, |ui| {
            ui.weak(format!(
                "Saved elapsed time {}",
                format_run_elapsed(Duration::from_millis(batch.elapsed_millis))
            ));
            for (name, current, saved) in differing_saved_settings(current, &batch.settings) {
                ui.strong(name);
                ui.add(egui::Label::new(format!("Current: {current}")).wrap());
                ui.add(egui::Label::new(format!("Saved: {saved}")).wrap());
            }
            if remaining == 0
                && held > 0
                && ui
                    .add_enabled(enabled, egui::Button::new("Check Saved Results"))
                    .on_hover_text(continue_help)
                    .clicked()
            {
                actions.push(Action::ResumeBatch(batch.id.clone()));
            }
        });
}

fn differing_saved_settings(
    current: &Settings,
    saved: &Settings,
) -> Vec<(&'static str, String, String)> {
    let (Ok(current_values), Ok(saved_values)) =
        (serde_json::to_value(current), serde_json::to_value(saved))
    else {
        return Vec::new();
    };
    let mut changes = Vec::new();
    if file_handling_summary(current) != file_handling_summary(saved) {
        changes.push((
            "File handling",
            file_handling_summary(current).into(),
            file_handling_summary(saved).into(),
        ));
    }
    if current.omit_auxiliary_data_tracks != saved.omit_auxiliary_data_tracks {
        let label = |enabled| if enabled { "On".into() } else { "Off".into() };
        changes.push((
            "Omit auxiliary data tracks",
            label(current.omit_auxiliary_data_tracks),
            label(saved.omit_auxiliary_data_tracks),
        ));
    }
    let plain = |value: &Value| match value {
        Value::String(text) if text.is_empty() => "Not set".to_string(),
        Value::String(text) => text.clone(),
        Value::Bool(true) => "On".to_string(),
        Value::Bool(false) => "Off".to_string(),
        _ => value.to_string(),
    };
    for (key, label) in [
        ("source", "Source"),
        ("work", "Job storage"),
        ("output", "Output folder"),
        ("output_scope", "Output layout"),
        ("container", "Container"),
        ("encoder", "Encoder"),
        ("crf", "Quality (CRF)"),
        ("preset", "Speed preset"),
        ("gpu_quality", "GPU quality"),
        ("gpu_preset", "GPU preset"),
        ("max_height", "Maximum height"),
        ("max_frame_rate", "Maximum frame rate"),
        ("processing_mode", "Processing mode"),
        ("max_concurrent_files", "Active video limit"),
        ("reserve_gib", "Storage reserve (GiB)"),
        ("max_batch_gib", "Batch size cap (GiB)"),
        ("min_saving_percent", "Minimum saving (%)"),
        ("open_when_done", "Open result folder"),
        ("include_efficient_codecs", "Re-encode HEVC / AV1"),
        ("excluded_paths", "Excluded paths"),
    ] {
        if current_values[key] != saved_values[key] {
            let display = |value: &Value| {
                let choice = match (key, value.as_str()) {
                    ("output_scope", Some("source-root")) => {
                        Some("One folder named after the source")
                    }
                    ("output_scope", Some("selected-folders")) => {
                        Some("Keep selected folder names")
                    }
                    ("output_scope", Some("legacy")) => Some("Use output folder directly"),
                    ("container", Some("original")) => Some("Keep original container"),
                    ("max_frame_rate", Some("original")) => Some("Keep original frame rate"),
                    _ => None,
                };
                if key == "max_height" {
                    return resolution_label(value.as_u64().unwrap_or_default() as u32).to_string();
                }
                choice.map_or_else(|| plain(value), str::to_owned)
            };
            changes.push((
                label,
                display(&current_values[key]),
                display(&saved_values[key]),
            ));
        }
    }
    for (key, label) in [
        ("video_codec", "Video codec"),
        ("rate_control", "Rate control"),
        ("video_bitrate_kbps", "Video bitrate (kbit/s)"),
        ("multipass", "Multipass"),
        ("audio_mode", "Audio mode"),
        ("audio_bitrate_kbps", "Audio bitrate (kbit/s)"),
        ("audio_channels", "Audio channels"),
        ("crop_top", "Crop top"),
        ("crop_right", "Crop right"),
        ("crop_bottom", "Crop bottom"),
        ("crop_left", "Crop left"),
        ("denoise", "Noise reduction"),
        ("deinterlace", "Deinterlace"),
    ] {
        let current = &current_values["advanced_encoding"][key];
        let saved = &saved_values["advanced_encoding"][key];
        if current != saved {
            changes.push((label, plain(current), plain(saved)));
        }
    }
    changes
}

fn handling_short(value: usize) -> &'static str {
    match value {
        0 => "Move & Return",
        1 => "Copy & Replace",
        _ => "Copy To Separate Output",
    }
}

fn handling_help(value: usize) -> &'static str {
    match value {
        0 => {
            "Move the original to job storage, then return the verified compressed file to the source folder. If compression fails, restore the original."
        }
        1 => {
            "Keep the original in place while compressing a local copy. Replace the original only after verification."
        }
        _ => "Keep the original and save a separate compressed copy in the destination folder.",
    }
}

fn estimate_matches_file(estimate: &Value, settings: &Settings, path: &Path) -> bool {
    estimate["SourcePath"]
        .as_str()
        .is_some_and(|source| Path::new(source) == path)
        && estimate["SettingsSignature"].as_str() == Some(settings_signature(settings).as_str())
}

fn file_review_button(
    ui: &mut egui::Ui,
    item: &MediaItem,
    idle: bool,
    preview: bool,
) -> Option<Action> {
    let (label, hint) = if preview {
        (
            "Preview File",
            "Open the selected original in EncBy's player.",
        )
    } else {
        (
            "Estimate Saving",
            "Check how this video will be processed. For re-encoding, compare short excerpts and their estimated size.",
        )
    };
    ui.add_enabled(idle, egui::Button::new(label))
        .on_hover_text(hint)
        .clicked()
        .then(|| {
            if preview {
                Action::PreviewFile(item.path.clone())
            } else {
                Action::Estimate(item.path.clone())
            }
        })
}

#[cfg(test)]
mod file_review_tests {
    use super::*;

    #[test]
    fn file_review_buttons_route_the_displayed_file_at_compact_and_wide_widths() {
        let item = MediaItem {
            path: PathBuf::from("selected-video.mp4"),
            duration_seconds: 12.0,
            ..Default::default()
        };
        for width in [150.0, 640.0] {
            for idle in [true, false] {
                for caption in ["Preview File", "Estimate Saving"] {
                    let ctx = egui::Context::default();
                    let screen =
                        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 180.0));
                    let mut action = None;
                    let mut frame = |events| {
                        ctx.run(
                            egui::RawInput {
                                screen_rect: Some(screen),
                                events,
                                ..Default::default()
                            },
                            |ctx| {
                                egui::CentralPanel::default().show(ctx, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        for preview in [true, false] {
                                            if let Some(chosen) =
                                                file_review_button(ui, &item, idle, preview)
                                            {
                                                action = Some(chosen);
                                            }
                                        }
                                    });
                                });
                            },
                        )
                    };
                    let painted = frame(Vec::new());
                    let label = painted
                        .shapes
                        .iter()
                        .find_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) if text.galley.job.text == caption => {
                                Some(text.galley.rect.translate(text.pos.to_vec2()))
                            }
                            _ => None,
                        })
                        .expect("Each button stays visible");
                    assert!(screen.contains_rect(label));
                    for pressed in [true, false] {
                        frame(vec![
                            egui::Event::PointerMoved(label.center()),
                            egui::Event::PointerButton {
                                pos: label.center(),
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: Default::default(),
                            },
                        ]);
                    }
                    match (idle, caption, action) {
                        (true, "Preview File", Some(Action::PreviewFile(path)))
                        | (true, "Estimate Saving", Some(Action::Estimate(path))) => {
                            assert_eq!(path, item.path)
                        }
                        (false, _, None) => {}
                        _ => panic!("Incorrect file review action for {caption} at width {width}"),
                    }
                }
            }
        }
    }

    #[test]
    fn only_the_reviewed_video_and_current_preset_show_cached_estimates() {
        let settings = Settings::default();
        let estimate = serde_json::json!({"SourcePath":"one.mp4","SettingsSignature":settings_signature(&settings)});
        assert!(estimate_matches_file(
            &estimate,
            &settings,
            Path::new("one.mp4")
        ));
        assert!(!estimate_matches_file(
            &estimate,
            &settings,
            Path::new("two.mp4")
        ));
        let mut changed = settings;
        changed.crf += 1;
        assert!(!estimate_matches_file(
            &estimate,
            &changed,
            Path::new("one.mp4")
        ));
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut index = 0;
    while value >= 1024.0 && index + 1 < units.len() {
        value /= 1024.0;
        index += 1;
    }
    format!("{value:.2} {}", units[index])
}

fn format_run_elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    let clock = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3_600 % 24,
        seconds / 60 % 60,
        seconds % 60
    );
    if seconds >= 86_400 {
        format!("{}d {clock}", seconds / 86_400)
    } else {
        clock
    }
}

pub(crate) fn format_duration(seconds: f64) -> String {
    let seconds = if seconds.is_finite() && seconds > 0.0 {
        seconds.round() as u64
    } else {
        0
    };
    if seconds >= 3_600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3_600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn display_overall_percent(percent: f64, terminal: bool) -> Option<f64> {
    if !percent.is_finite() {
        return None;
    }
    let percent = percent.clamp(0.0, 100.0);
    Some(if terminal { percent } else { percent.min(99.9) })
}
fn display_measurement_percent(percent: f64, incomplete: bool) -> Option<f64> {
    let percent = display_overall_percent(percent, !incomplete)?;
    Some((percent * 10.0).floor() / 10.0)
}
fn whole_file_eta_text(
    snapshot: &crate::work_progress::Snapshot,
    paused: bool,
    busy: bool,
    last_update: Option<std::time::Instant>,
    now: std::time::Instant,
) -> String {
    if paused {
        return "Paused".into();
    }
    if snapshot.relearning_eta {
        return "ETA Updating".into();
    }
    if busy && !estimate_is_fresh(last_update, now) {
        return "ETA Calculating".into();
    }
    snapshot.file_eta.map_or_else(
        || "ETA Calculating".into(),
        |eta| format!("ETA {}", work_eta_text(eta)),
    )
}
fn measurement_eta_text(progress: &Value, overall: bool) -> String {
    if overall {
        return progress["EtaSeconds"]
            .as_i64()
            .filter(|seconds| *seconds >= 0)
            .map_or_else(
                || "Measurement ETA Calculating".into(),
                |seconds| format!("Measurement ETA {}", format_duration(seconds as f64)),
            );
    }
    let phase = progress["Phase"].as_str().unwrap_or("Measurement");
    progress["FileSecondsRemaining"]
        .as_i64()
        .filter(|seconds| *seconds >= 0)
        .map_or_else(
            || format!("{phase} ETA Calculating"),
            |seconds| format!("{phase} ETA {}", format_duration(seconds as f64)),
        )
}

fn queue_eta_text(run: &crate::run_progress::RunProgress, stopping: bool) -> String {
    if stopping {
        return "Stopping…".into();
    }
    if let Some(eta) = run.overall_eta() {
        return format!("Overall ETA {}", planned_eta_text(eta));
    }
    let unknown = run.pending_unknown();
    if unknown > 0 {
        let known = run.known_eta().map_or_else(
            || "Estimating".into(),
            |eta| format!("Known work {}", planned_eta_text(eta)),
        );
        return format!("{known} · {unknown} awaiting estimates");
    }
    "Overall ETA Learning".into()
}
fn planned_eta_text(eta: crate::work_progress::Eta) -> String {
    fn rounded(seconds: i64) -> String {
        let minutes = seconds.max(0).saturating_add(59) / 60;
        if minutes == 0 {
            "under 1m".into()
        } else if minutes >= 1440 {
            let hours = minutes.saturating_add(59) / 60;
            format!("{}d {}h", hours / 24, hours % 24)
        } else if minutes >= 60 {
            format!("{}h {}m", minutes / 60, minutes % 60)
        } else {
            format!("{minutes}m")
        }
    }
    match eta.range {
        Some((low, high)) if rounded(low) != rounded(high) => {
            format!("about {} to {}", rounded(low), rounded(high))
        }
        _ => {
            let time = rounded(eta.seconds);
            if time == "under 1m" {
                time
            } else {
                format!("about {time}")
            }
        }
    }
}

fn work_eta_text(eta: crate::work_progress::Eta) -> String {
    eta.range.map_or_else(
        || format_duration(eta.seconds as f64),
        |(lower, upper)| {
            format!(
                "{} to {}",
                format_duration(lower as f64),
                format_duration(upper as f64)
            )
        },
    )
}

fn eta_text(seconds: Option<i64>) -> String {
    match seconds {
        Some(seconds) => format!(
            "estimated {} remaining",
            format_duration(seconds.max(0) as f64)
        ),
        None => "ETA calculating".into(),
    }
}

fn truncate(text: &str, length: usize) -> String {
    if text.chars().count() <= length {
        text.into()
    } else {
        format!(
            "{}…",
            text.chars()
                .take(length.saturating_sub(1))
                .collect::<String>()
        )
    }
}

fn u64_field(value: &Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(|value| {
            value.as_u64().or_else(|| {
                value
                    .as_f64()
                    .filter(|value| value.is_finite() && *value >= 0.0 && *value <= u64::MAX as f64)
                    .map(|value| value as u64)
            })
        })
        .unwrap_or(0)
}

fn number_at(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| {
        let item = if key.starts_with('/') {
            value.pointer(key)
        } else {
            value.get(*key)
        }?;
        item.as_f64()
            .or_else(|| item.as_str().and_then(|value| value.parse::<f64>().ok()))
    })
}

fn metric_value(value: &Value, keys: &[&str]) -> String {
    number_at(value, keys)
        .filter(|value| value.is_finite())
        .map(|value| format!("{value:.4}"))
        .unwrap_or_else(|| "Not available".into())
}

#[cfg(test)]
mod saved_batch_clear_tests {
    use super::*;
    #[test]
    fn native_close_joins_an_existing_stop_without_resetting_its_completion() {
        let (mut waiting, mut seen) = (false, true);
        join_existing_stop(false, &mut waiting, &mut seen);
        assert_eq!((waiting, seen), (false, true));
        join_existing_stop(true, &mut waiting, &mut seen);
        assert_eq!((waiting, seen), (true, false));
        seen = true;
        join_existing_stop(true, &mut waiting, &mut seen);
        assert_eq!((waiting, seen), (true, true));
    }
    fn batch(id: &str) -> crate::batch_resume::SavedBatch {
        crate::batch_resume::SavedBatch {
            explicit_export: false,
            id: id.into(),
            settings: Settings {
                source: r"F:\generated-saved-source".into(),
                work: r"F:\generated-job-storage".into(),
                ..Default::default()
            },
            items: vec![MediaItem {
                path: PathBuf::from(r"F:\generated-saved-source\one.mkv"),
                ..Default::default()
            }],
            source_stamps: vec![None],
            results: Vec::new(),
            state: "Paused".into(),
            elapsed_millis: 1234,
            generation: 2,
        }
    }
    #[test]
    fn clearing_the_final_saved_card_resets_the_selection() {
        let mut batches = vec![batch("last")];
        let mut selected = 0;
        apply_saved_batch_clear(&mut batches, &mut selected, "last");
        assert!(batches.is_empty());
        assert_eq!(selected, 0);
    }
    #[test]
    fn long_source_keeps_clear_and_cancel_in_the_viewport() {
        let path = format!("C:/Archive/{}/shared", "LongFolder/".repeat(100));
        for scale in [1.0, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            ctx.style_mut(|style| {
                style.spacing.interact_size.y = 32.0;
                style.spacing.button_padding = egui::vec2(10.0, 6.0);
            });
            let screen =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 360.0) / scale);
            for pass in 0..4 {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        let dialog = clear_saved_batch_dialog(ctx, &path, 2);
                        if pass == 3 {
                            for button in [dialog.inner.0, dialog.inner.1] {
                                assert!(
                                    ctx.content_rect().contains_rect(button.rect),
                                    "{:?}",
                                    button.rect
                                );
                            }
                        }
                    },
                );
                if pass == 3 {
                    assert!(out.shapes.iter().any(
                        |s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == path)
                    ));
                }
            }
        }
    }
    #[test]
    fn clear_saved_batch_dialog_requires_the_explicit_clear_button() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let frame = |events| {
            let mut result = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    let dialog = clear_saved_batch_dialog(ctx, "Generated batch", 2);
                    result = Some((
                        dialog.inner.0.rect.center(),
                        dialog.inner.0.clicked(),
                        dialog.inner.1.clicked(),
                        dialog.should_close(),
                    ));
                },
            );
            result.unwrap()
        };
        frame(Vec::new());
        let (clear, accepted, cancelled, _) = frame(Vec::new());
        assert!(!accepted && !cancelled);
        let event = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let (_, accepted, cancelled, _) = frame(vec![event(egui::Key::Enter)]);
        assert!(!accepted && cancelled);
        let (_, accepted, _, dismissed) = frame(vec![event(egui::Key::Escape)]);
        assert!(!accepted && dismissed);
        let mut accepted = false;
        for pressed in [true, false] {
            accepted |= frame(vec![
                egui::Event::PointerMoved(clear),
                egui::Event::PointerButton {
                    pos: clear,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ])
            .1;
        }
        assert!(accepted);
    }
    #[test]
    fn clearing_failure_owner_releases_queue_retry_and_undo_restores_hold() {
        let mut owner = batch("owner");
        let path = owner.items[0].path.clone();
        owner.results = vec![serde_json::json!({"SourcePath":path,"Status":"Failed"})];
        let key = crate::queue_selection::key(&path);
        let mut statuses = std::collections::BTreeMap::from([(key.clone(), "Failed".into())]);
        let released = saved_failure_keys(&owner);
        refresh_saved_failure_rows(&mut statuses, &[owner.clone()], &released);
        assert_eq!(statuses[&key], "Failed");
        refresh_saved_failure_rows(&mut statuses, &[], &released);
        assert!(!statuses.contains_key(&key));
        refresh_saved_failure_rows(&mut statuses, &[owner.clone()], &Default::default());
        assert_eq!(statuses[&key], "Failed");
        statuses.insert(key.clone(), "Replaced".into());
        refresh_saved_failure_rows(&mut statuses, &[owner], &released);
        assert_eq!(statuses[&key], "Replaced");
    }
    #[test]
    fn exact_settings_win_over_a_newer_queue_with_the_same_paths() {
        let exact = batch("exact");
        let mut different = batch("other");
        different.settings.crf += 1;
        let current = exact.settings.clone();
        let paths = exact.paths();
        for saved in [[different.clone(), exact.clone()], [exact, different]] {
            assert_eq!(
                selected_saved_continuation(&saved, &current, &paths),
                Some("exact")
            );
        }
    }
    #[test]
    fn legacy_skips_use_the_displayed_explanation_for_search() {
        let mut rows = std::collections::BTreeMap::new();
        remember_skipped(
            &mut rows,
            &serde_json::json!({"SourcePath":"film.mp4","Status":"Skipped","Reason":"Multiple video streams or attached-picture video require individual review."}),
            true,
        );
        let row = rows.values().next().unwrap();
        assert!(row.search.contains("cover art") && row.search.contains("review tracks"));
        assert_eq!(row.display, row.reasons[0]);
    }
    #[test]
    fn selected_queue_continues_matching_saved_work_but_respects_true_subsets_and_new_files() {
        let mut saved = batch("owner");
        let first = saved.items[0].path.clone();
        let second = first.with_file_name("second.mkv");
        let third = first.with_file_name("third.mkv");
        saved.items.push(MediaItem {
            path: second.clone(),
            ..Default::default()
        });
        saved.items.push(MediaItem {
            path: third.clone(),
            ..Default::default()
        });
        saved.results = vec![serde_json::json!({"SourcePath":first,"Status":"Failed"})];
        let settings = saved.settings.clone();
        let batches = [saved];
        assert_eq!(
            selected_saved_continuation(&batches, &settings, &[second.clone(), third.clone()]),
            Some("owner")
        );
        assert!(
            selected_saved_continuation(&batches, &settings, std::slice::from_ref(&second))
                .is_none()
        );
        assert!(
            selected_saved_continuation(
                &batches,
                &settings,
                &[second, third, first.with_file_name("new.mkv")]
            )
            .is_none()
        );
    }
    #[test]
    fn queue_review_preserves_remembered_locations_and_encoding_defaults() {
        let defaults = Settings {
            source: "remembered".into(),
            crf: 21,
            output: "output".into(),
            ..Settings::default()
        };
        let loaded = Settings {
            source: "historical".into(),
            crf: 16,
            output: "archive".into(),
            ..Settings::default()
        };
        assert_eq!(reviewed_preferences(&defaults, &loaded, &loaded), defaults);
        let mut edited = loaded.clone();
        edited.omit_auxiliary_data_tracks = true;
        assert_eq!(
            reviewed_preferences(&defaults, &loaded, &edited),
            Settings {
                omit_auxiliary_data_tracks: true,
                ..defaults
            }
        );
    }

    #[test]
    fn rescanned_completed_path_does_not_replay_stale_history() {
        let mut saved = batch("old");
        let path = saved.items[0].path.clone();
        saved.results =
            vec![serde_json::json!({"SourcePath":path,"Status":"Replaced","QueueComplete":true})];
        assert!(
            selected_saved_continuation(std::slice::from_ref(&saved), &saved.settings, &[path])
                .is_none()
        );
        let mut other = saved.clone();
        other.id = "other".into();
        other.results[0]["Status"] = serde_json::json!("Failed");
        saved.results.clear();
        backend::inherit_saved_failure_holds(&mut saved, &[other]);
        assert_eq!(saved_batch_counts(&saved), (0, 1));
        assert_eq!(saved.results[0]["ReviewOwner"], "other");
    }

    #[test]
    fn rechecking_a_data_track_skip_adds_it_back_in_queue_order() {
        let mut batch = batch("data");
        let path = batch.items[0].path.clone();
        let completed = path.with_file_name("complete.mkv");
        let held = path.with_file_name("held.mkv");
        let mixed = path.with_file_name("multiple-reasons.mkv");
        let next = path.with_file_name("next.mkv");
        for item in [&completed, &held, &mixed, &next] {
            batch.items.push(MediaItem {
                path: item.clone(),
                ..Default::default()
            });
        }
        batch.results = vec![
            serde_json::json!({"SourcePath":path,"Status":"Skipped","QueueComplete":true,
                "Reason":"Not converted: auxiliary tracks were found: stream 2 (data, ). These are not picture, sound or subtitles. Select Review Tracks to inspect them and choose whether to omit them from a separate copy. The original is unchanged."}),
            serde_json::json!({"SourcePath":completed,"Status":"Replaced","QueueComplete":true}),
            serde_json::json!({"SourcePath":held,"Status":"Failed"}),
            serde_json::json!({"SourcePath":mixed,"Status":"Skipped","QueueComplete":true,"Reasons":[
                "Auxiliary data tracks require review (stream 2 (data, tmcd)). Enable Omit Auxiliary Data Tracks under Compression > Encoding, or use Review Tracks for an individual copy.",
                "Rotated video requires individual review."]}),
        ];
        let mut selection = crate::queue_selection::Selection::default();
        let mut statuses = std::collections::BTreeMap::new();
        let mut outputs = std::collections::BTreeMap::new();
        restore_saved_queue_results(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &batch.paths(),
            &batch.results,
        );

        let mut cache = crate::queue_presentation::Cache::default();
        let off = cache.compression(0, &batch.items, &batch.settings, &statuses);
        assert_eq!(off.pending, std::slice::from_ref(&next));
        assert!(!selection.contains(&path));

        let enabled = Settings {
            omit_auxiliary_data_tracks: true,
            ..batch.settings.clone()
        };
        let on = cache.compression(1, &batch.items, &enabled, &statuses);
        assert_eq!(on.pending, [path.clone(), next.clone()]);
        assert_eq!(
            cache.selected(&on, &selection).as_slice(),
            std::slice::from_ref(&next)
        );

        selection.toggle(&path, true);
        let selected = cache.selected(&on, &selection);
        assert_eq!(selected.as_slice(), [path.clone(), next.clone()]);
        let batches = [batch];
        assert_eq!(
            selected_saved_continuation(&batches, &enabled, &selected),
            Some("data")
        );
        assert!(selected_saved_continuation(&batches, &enabled, &[next]).is_none());
    }
    #[test]
    fn saved_batch_clear_preserves_the_identity_of_other_selected_work() {
        let mut batches = vec![batch("first"), batch("second"), batch("third")];
        let mut selected = 1;
        apply_saved_batch_clear(&mut batches, &mut selected, "first");
        assert_eq!(batches[selected].id, "second");
        apply_saved_batch_clear(&mut batches, &mut selected, "unavailable");
        assert_eq!(batches[selected].id, "second");
        apply_saved_batch_clear(&mut batches, &mut selected, "second");
        assert_eq!(batches[selected].id, "third");
    }
    #[test]
    fn completed_contains_only_successful_terminal_results_once_per_source() {
        let queue: Vec<_> = [
            "copy",
            "replacement",
            "skipped",
            "failed",
            "unverified",
            "pending",
        ]
        .into_iter()
        .map(|name| MediaItem {
            path: PathBuf::from(format!("C:/generated/{name}.mkv")),
            ..Default::default()
        })
        .collect();
        let mut selection = crate::queue_selection::Selection::default();
        let mut statuses = std::collections::BTreeMap::new();
        let mut outputs = std::collections::BTreeMap::new();
        for (index, status, complete) in [
            (0, "Kept", true),
            (1, "Replaced", true),
            (2, "Skipped", true),
            (3, "Failed", false),
            (4, "Kept", false),
            (0, "Kept", true),
        ] {
            apply_video_result(
                &mut selection,
                &mut statuses,
                &mut outputs,
                &serde_json::json!({
                    "SourcePath": queue[index].path, "Status": status, "QueueComplete": complete
                }),
            );
        }
        let mut queue = queue;
        queue.push(MediaItem {
            path: PathBuf::from(r"C:\GENERATED\COPY.MKV"),
            ..Default::default()
        });
        let mut completed = crate::queue_presentation::CompletedIndex::new(&queue, &statuses);
        assert_eq!(completed.rows(), [0, 1]);
        completed.record(&crate::queue_selection::key(&queue[2].path), "Kept");
        completed.record(&crate::queue_selection::key(&queue[0].path), "Skipped");
        assert_eq!(completed.rows(), [1, 2]);
    }
    #[test]
    fn saved_batch_actions_require_idle_work_and_no_close_dialog() {
        assert!(saved_batch_controls_enabled(false, false));
        for (busy, closing) in [(true, false), (false, true), (true, true)] {
            assert!(!saved_batch_controls_enabled(busy, closing));
        }
    }
}

#[cfg(test)]
mod source_return_entry_tests {
    use super::*;
    #[test]
    fn return_entry_uses_all_listed_rows_or_scans_when_none_are_available() {
        assert_eq!(return_source_plan(true, 2), ReturnSourcePlan::ReviewListed);
        assert_eq!(return_source_plan(true, 0), ReturnSourcePlan::ScanSource);
        assert_eq!(return_source_plan(false, 2), ReturnSourcePlan::ScanSource);
        let items = vec![
            MediaItem {
                path: PathBuf::from(r"F:\generated-source\one.mp4"),
                ..Default::default()
            },
            MediaItem {
                path: PathBuf::from(r"F:\generated-source\two.mp4"),
                ..Default::default()
            },
        ];
        let statuses = std::collections::BTreeMap::from([(
            crate::queue_selection::key(&items[0].path),
            "Kept".into(),
        )]);
        assert_eq!(
            pending_compression_paths(&items, &statuses),
            vec![items[1].path.clone()]
        );
        assert_eq!(
            source_return_paths(&items),
            vec![items[0].path.clone(), items[1].path.clone()]
        );
    }
    #[test]
    fn return_scan_continuation_never_starts_compression_or_runs_after_cancel() {
        let mut pending = Some(ScanContinuation::ReviewReturns);
        assert_eq!(
            take_scan_continuation(&mut pending, true, false, false, false, false),
            None
        );
        assert_eq!(pending, Some(ScanContinuation::ReviewReturns));
        assert_eq!(
            take_scan_continuation(&mut pending, false, false, false, false, true),
            Some(ScanContinuation::ReviewReturns)
        );
        assert_eq!(pending, None);
        for (closing, error, scanned) in [
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            let mut pending = Some(ScanContinuation::ReviewReturns);
            assert_eq!(
                take_scan_continuation(&mut pending, false, closing, error, true, scanned),
                None
            );
            assert_eq!(pending, None);
        }
        let mut cancelled = None;
        assert_eq!(
            take_scan_continuation(&mut cancelled, false, false, false, true, true),
            None
        );
        let mut processing = Some(ScanContinuation::StartProcessing);
        assert_eq!(
            take_scan_continuation(&mut processing, false, false, false, true, false),
            Some(ScanContinuation::StartProcessing)
        );
    }
    #[test]
    fn automatic_return_scan_preserves_the_compression_queue_and_discards_cancelled_results() {
        let existing = MediaItem {
            path: PathBuf::from(r"F:\generated-source\existing.mp4"),
            ..Default::default()
        };
        let scanned = MediaItem {
            path: PathBuf::from(r"F:\generated-source\new.mp4"),
            ..Default::default()
        };
        let queue = [existing.clone()];
        let mut active = true;
        let mut paths = None;
        assert!(capture_return_scan(
            &mut active,
            Some(ScanContinuation::ReviewReturns),
            &mut paths,
            std::slice::from_ref(&scanned)
        ));
        assert!(!active);
        assert_eq!(queue[0].path, existing.path);
        assert_eq!(paths, Some(vec![scanned.path.clone()]));
        active = true;
        paths = Some(vec![existing.path.clone()]);
        assert!(capture_return_scan(
            &mut active,
            None,
            &mut paths,
            &[scanned]
        ));
        assert!(!active);
        assert!(paths.is_none());
        assert_eq!(queue.len(), 1);
        assert!(!capture_return_scan(&mut active, None, &mut paths, &[]));
    }
    #[test]
    fn return_entry_requires_source_storage_and_idle_state() {
        let mut settings = Settings {
            source: "generated-source".into(),
            work: "generated-storage".into(),
            ..Default::default()
        };
        assert!(return_source_ready(&settings, false, false));
        assert!(!return_source_ready(&settings, true, false));
        assert!(!return_source_ready(&settings, false, true));
        settings.source.clear();
        assert!(!return_source_ready(&settings, false, false));
        settings.source = "generated-source".into();
        settings.work.clear();
        assert!(!return_source_ready(&settings, false, false));
    }
    #[test]
    fn return_entry_is_clickable_at_normal_and_large_text_sizes() {
        let settings = Settings {
            source: "generated-source".into(),
            work: "generated-storage".into(),
            ..Default::default()
        };
        for (width, font_size) in [(320.0, 14.0), (320.0, 28.0), (800.0, 28.0)] {
            let ctx = egui::Context::default();
            ctx.style_mut(|style| {
                style.text_styles.insert(
                    egui::TextStyle::Button,
                    egui::FontId::proportional(font_size),
                );
            });
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 480.0));
            let mut target = None;
            let initial = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let _ = ctx.run(initial, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = return_source_button(ui, &settings, false, false);
                    assert!(response.enabled());
                    assert!(response.rect.right() <= ui.max_rect().right() + 1.0);
                    target = Some(response.rect.center());
                });
            });
            let mut clicked = false;
            let point = target.unwrap();
            for pressed in [true, false] {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(point),
                        egui::Event::PointerButton {
                            pos: point,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        clicked |= return_source_button(ui, &settings, false, false).clicked();
                    });
                });
            }
            assert!(clicked);
        }
    }
    #[test]
    #[ignore = "requires explicit isolated generated return-test roots"]
    fn source_return_generated_scan_preview_preserves_media_and_never_starts_processing() {
        use std::{
            fs,
            io::Write,
            sync::atomic::AtomicBool,
            time::{Duration, SystemTime, UNIX_EPOCH},
        };
        let base = PathBuf::from(
            std::env::var_os("VIDEO_COMPRESSION_RETURN_TEST_ROOT")
                .expect("An isolated generated test root is required"),
        );
        let reports = PathBuf::from(
            std::env::var_os("VIDEO_COMPRESSION_REPORT_ROOT")
                .expect("An isolated report root is required"),
        );
        assert!(base.is_absolute() && base.is_dir());
        assert_eq!(reports, base.join("reports"));
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = base.join(format!("shortcut-generated-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for part in ["source", "output", "work"] {
            fs::create_dir(root.join(part)).unwrap();
        }
        let source = root.join("source").join("generated.mp4");
        let output = root.join("output").join("generated.mkv");
        let input_bytes = b"synthetic input";
        let output_bytes = b"synthetic completed output";
        fs::write(&source, input_bytes).unwrap();
        fs::write(&output, output_bytes).unwrap();
        let settings = Settings {
            source: root.join("source").to_string_lossy().into_owned(),
            work: root.join("work").to_string_lossy().into_owned(),
            output: root.join("output").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let hash = |bytes: &[u8]| {
            crate::backend::hash_reader(&mut &bytes[..], &AtomicBool::new(false), |_| {}).unwrap()
        };
        let record = serde_json::json!({"Language":"en-GB","WorkflowVersion":2,"State":"Complete","Mode":"Keep","SourcePath":source,"OutputPath":output,
            "SourceLength":input_bytes.len(),"SourceHash":hash(input_bytes),"OutputLength":output_bytes.len(),"OutputHash":hash(output_bytes),
            "OriginalDeleted":false,"LocalOriginalOnly":false,"SettingsHash":"generated","UpdatedUtc":"2026-01-01T00:00:00.0000000Z"});
        let bytes = serde_json::to_vec(&record).unwrap();
        let work_key = settings
            .work
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_uppercase();
        let history = reports.join("checkpoints").join(hash(work_key.as_bytes()));
        fs::create_dir_all(&history).unwrap();
        let identity = format!(
            "{}|{}|Keep",
            source.to_string_lossy().to_uppercase(),
            output.to_string_lossy().to_uppercase()
        );
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(history.join(format!(
                "{}-{}.json",
                hash(identity.as_bytes()),
                hash(&bytes)
            )))
            .unwrap();
        file.write_all(&bytes).unwrap();
        file.sync_all().unwrap();
        drop(file);
        fn collect(controller: &mut Controller) -> Vec<Event> {
            let started = std::time::Instant::now();
            let mut events = Vec::new();
            loop {
                events.extend(controller.poll());
                if !controller.is_busy() {
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "Generated preview exceeded its deadline"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !events.iter().any(|event| matches!(event, Event::Failed(_))),
                "Generated worker failed"
            );
            events
        }
        assert_eq!(return_source_plan(false, 0), ReturnSourcePlan::ScanSource);
        let mut controller = Controller::new();
        controller.start_scan(settings.clone()).unwrap();
        let events = collect(&mut controller);
        let scanned = events
            .into_iter()
            .find_map(|event| {
                if let Event::ScanFinished(items) = event {
                    Some(items)
                } else {
                    None
                }
            })
            .unwrap();
        let queue: Vec<MediaItem> = Vec::new();
        let mut active = true;
        let mut paths = None;
        let mut continuation = Some(ScanContinuation::ReviewReturns);
        assert!(capture_return_scan(
            &mut active,
            continuation,
            &mut paths,
            &scanned
        ));
        assert_eq!(
            take_scan_continuation(
                &mut continuation,
                false,
                false,
                false,
                false,
                paths.is_some()
            ),
            Some(ScanContinuation::ReviewReturns)
        );
        assert!(queue.is_empty());
        let paths = paths.unwrap();
        assert_eq!(paths, vec![source.clone()]);
        controller
            .preview_verified_returns(settings, paths)
            .unwrap();
        let events = collect(&mut controller);
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::EngineFinished { .. } | Event::ReturnFinished(_)
        )));
        let discovery = events
            .into_iter()
            .find_map(|event| {
                if let Event::ReturnPreviewReady(value) = event {
                    Some(value)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(discovery.rows.len(), 1);
        assert!(discovery.rows[0].pair.is_some());
        assert_eq!(fs::read(&source).unwrap(), input_bytes);
        assert_eq!(fs::read(&output).unwrap(), output_bytes);
        assert!(!source.with_extension("mkv").exists());
    }
}

#[cfg(test)]
mod saved_batch_notice_tests {
    use super::*;
    fn source() -> &'static Path {
        Path::new(r"F:\generated-historical-source")
    }
    fn unrelated() -> &'static Path {
        Path::new(r"F:\generated-unrelated-source")
    }
    fn notice_state(hint: Option<&Path>) -> SavedBatchNotices {
        let mut notices = SavedBatchNotices::default();
        notices.load(crate::batch_resume::loaded_issue_for_test(hint));
        notices
    }
    #[test]
    fn historical_recovery_issues_stay_quiet_at_startup_even_for_a_remembered_source() {
        let notices = notice_state(Some(source()));
        assert!(notices.loaded.as_ref().unwrap().warning.is_some());
        assert!(notices.warning_for_source(source()).is_none());
        assert!(notices.warning_for_source(unrelated()).is_none());
    }
    #[test]
    fn only_matching_scan_or_processing_attempts_reveal_a_historical_issue() {
        for action in [
            Action::Scan,
            Action::StartBatch,
            Action::StartSelected(vec![source().join("generated.mkv")]),
        ] {
            let mut notices = notice_state(Some(source()));
            notices.observe_attempt(&action, unrelated());
            assert!(notices.warning_for_source(unrelated()).is_none());
            assert!(notices.warning_for_source(source()).is_none());
            notices.observe_attempt(&action, source());
            assert!(notices.warning_for_source(source()).is_some());
            assert!(
                notices.warning_for_source(unrelated()).is_none(),
                "Changing source hides the earlier notice."
            );
        }
    }
    #[test]
    fn viewing_saved_work_or_other_controls_does_not_arm_historical_notices() {
        let mut notices = notice_state(Some(source()));
        for action in [
            Action::ReviewBatch("generated".into()),
            Action::ResumeBatch("generated".into()),
            Action::Sample,
            Action::LoadSample,
            Action::Estimate(PathBuf::new()),
            Action::BrowseSourceFolder,
            Action::BrowseSourceFile,
            Action::Pause,
            Action::Resume,
            Action::Stop,
            Action::OpenReports,
        ] {
            notices.observe_attempt(&action, source());
            assert!(notices.warning_for_source(source()).is_none());
        }
        let mut unattributed = notice_state(None);
        unattributed.observe_attempt(&Action::Scan, source());
        assert!(unattributed.warning_for_source(source()).is_none());
    }
    #[test]
    fn silent_startup_loading_retains_valid_unfinished_batches_for_the_existing_card() {
        let mut loaded = crate::batch_resume::loaded_issue_for_test(Some(source()));
        loaded.batches.push(crate::batch_resume::SavedBatch {
            explicit_export: false,
            id: "00000000000000000000000000000001-00000001".into(),
            settings: Settings {
                source: source().to_string_lossy().into_owned(),
                work: r"F:\generated-job-storage".into(),
                ..Default::default()
            },
            items: vec![MediaItem {
                path: source().join("generated.mkv"),
                ..Default::default()
            }],
            source_stamps: vec![None],
            results: Vec::new(),
            state: "Paused".into(),
            elapsed_millis: 1000,
            generation: 2,
        });
        let mut notices = SavedBatchNotices::default();
        let batches = notices.load(loaded);
        assert_eq!(batches.len(), 1);
        assert!(batches[0].pending());
        assert_eq!(batches[0].state, "Paused");
        assert!(notices.warning_for_source(source()).is_none());
        assert!(
            notices.loaded.as_ref().unwrap().batches.is_empty(),
            "The card retains the queue without duplicating it in notice state."
        );
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;

    #[test]
    fn retried_returns_clear_only_resolved_banner_entries_and_preserve_real_video_failures() {
        use backend::move_recovery::{Review, Row, Status};
        let a = PathBuf::from(r"C:\generated\one.mp4");
        let b = a.with_file_name("two.mp4");
        let c = a.with_file_name("three.mp4");
        let row = |id: &str, path: &Path, status| Row {
            id: id.into(),
            source: path.to_owned(),
            output: path.with_extension("mkv"),
            reason: String::new(),
            status,
        };
        let mut report = Review {
            retried: true,
            rows: vec![
                row("1", &a, Status::Returned),
                row("2", &b, Status::Returned),
                row("3", &b, Status::Pending),
                row("4", &c, Status::NoLongerPending),
            ],
            ..Default::default()
        };
        let mut deferred = vec![a.clone(), b.clone(), c.clone()];
        let mut count = Some(3);
        let mut error = Some("Original returns pending".into());
        let mut failures = vec![
            FailedVideo {
                source: Some(a.display().to_string()),
                reason: Some("Return pending".into()),
            },
            FailedVideo {
                source: Some(c.display().to_string()),
                reason: Some("Decode failed".into()),
            },
        ];
        reconcile_resolved_returns(
            &report,
            &mut deferred,
            &mut failures,
            &mut count,
            &mut error,
            true,
        );
        assert_eq!(deferred, std::slice::from_ref(&b));
        assert_eq!(count, Some(2));
        assert_eq!(failures.len(), 1);
        assert!(
            error
                .as_deref()
                .unwrap()
                .contains("1 pending original return")
        );
        report.rows[2].status = Status::Returned;
        reconcile_resolved_returns(
            &report,
            &mut deferred,
            &mut failures,
            &mut count,
            &mut error,
            true,
        );
        assert!(deferred.is_empty());
        assert_eq!(count, Some(1));
        assert!(error.as_deref().unwrap().contains("1 video"));
        let mut error = Some("Return only".into());
        let mut count = Some(1);
        reconcile_resolved_returns(
            &report,
            &mut vec![a.clone()],
            &mut vec![],
            &mut count,
            &mut error,
            true,
        );
        assert!(error.is_none());
        assert_eq!(count, Some(0));
        let mut error = Some("Workspace failed its integrity check.".into());
        reconcile_resolved_returns(
            &report,
            &mut vec![a],
            &mut vec![],
            &mut Some(1),
            &mut error,
            false,
        );
        assert_eq!(
            error.as_deref(),
            Some("Workspace failed its integrity check.")
        );
    }

    #[test]
    fn typed_and_legacy_deferred_returns_stay_out_of_file_repairs_even_after_a_different_original_failure()
     {
        let a = Path::new(r"C:\generated\first.mp4");
        let b = Path::new(r"C:\generated\legacy.mp4");
        let failures = [
            FailedVideo {
                source: Some(a.display().to_string()),
                reason: Some("Audio stream decode failed".into()),
            },
            FailedVideo {
                source: Some(b.display().to_string()),
                reason: Some("Original return pending: destination unavailable".into()),
            },
            FailedVideo {
                source: Some(r"C:\generated\unrelated.mp4".into()),
                reason: Some("Decode failed".into()),
            },
        ];
        assert_eq!(
            deferred_return_sources([a, a].into_iter(), &failures),
            [a, b]
        );
        assert_eq!(deferred_return_sources(std::iter::empty(), &failures), [b]);
    }
    #[test]
    fn analysis_uses_checked_file_even_when_an_unchecked_row_has_focus() {
        let queue = [generated_queue_item("a.mp4"), generated_queue_item("b.mp4")];
        let checked = [queue[0].path.clone(), queue[1].path.clone()];
        assert_eq!(analysis_target(&queue, &checked[..1], Some(1)), Some(0));
        assert_eq!(analysis_target(&queue, &checked, Some(1)), Some(1));
        assert_eq!(analysis_target(&queue, &[], Some(1)), Some(1));
        assert_eq!(analysis_target(&[], &[], Some(1)), None);
    }

    #[test]
    fn app_labels_avoid_unsupported_right_arrows() {
        for source in [
            include_str!("app.rs"),
            include_str!("media_tools_ui.rs"),
            include_str!("analysis_workspace.rs"),
            include_str!("health.rs"),
            include_str!("subtitle_providers_ui.rs"),
        ] {
            assert!(!source.contains('\u{2192}'));
        }
    }

    fn generated_queue_item(name: &str) -> MediaItem {
        MediaItem {
            path: PathBuf::from(format!("C:\\generated\\{name}.mkv")),
            size_bytes: 1,
            duration_seconds: 1.0,
            width: 16,
            height: 16,
            codec: "h264".into(),
            fps: 25.0,
            audio: "aac".into(),
            colour: "bt709".into(),
            status: "Candidate".into(),
            ..Default::default()
        }
    }
    #[test]
    fn completed_rows_are_deselected_once_and_remaining_count_preserves_review_outputs() {
        let queue = vec![generated_queue_item("one"), generated_queue_item("two")];
        let mut selection = crate::queue_selection::Selection::default();
        selection.all(
            &queue
                .iter()
                .map(|item| item.path.clone())
                .collect::<Vec<_>>(),
        );
        let mut statuses = std::collections::BTreeMap::new();
        let mut outputs = std::collections::BTreeMap::new();
        let first = serde_json::json!({"SourcePath":queue[0].path,"OutputPath":"C:\\generated-output\\one.mkv","Status":"Kept","QueueComplete":true});
        assert!(apply_video_result(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &first
        ));
        assert!(!apply_video_result(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &first
        ));
        let pending = pending_compression_paths(&queue, &statuses);
        assert_eq!(pending, vec![queue[1].path.clone()]);
        assert!(!selection.contains(&queue[0].path));
        selection.all(&pending);
        assert_eq!(selection.selected(&pending).len(), 1);
        assert_eq!(
            outputs.get(&crate::queue_selection::key(&queue[0].path)),
            Some(&PathBuf::from("C:\\generated-output\\one.mkv"))
        );
        apply_video_result(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &serde_json::json!({"SourcePath":queue[1].path,"Status":"Skipped","QueueComplete":true}),
        );
        assert!(pending_compression_paths(&queue, &statuses).is_empty());
        assert_eq!(queue.len(), 2);
    }
    #[test]
    fn unverified_results_remain_pending_and_failed_results_remain_selected_for_review() {
        let queue = vec![generated_queue_item("one")];
        let mut selection = crate::queue_selection::Selection::default();
        selection.toggle(&queue[0].path, true);
        let mut statuses = std::collections::BTreeMap::new();
        let mut outputs = std::collections::BTreeMap::new();
        for value in [
            serde_json::json!({"SourcePath":queue[0].path,"Status":"Kept"}),
            serde_json::json!({"SourcePath":queue[0].path,"Status":"Skipped","QueueComplete":false}),
            serde_json::json!({"SourcePath":queue[0].path,"Status":"Failed","QueueComplete":false}),
        ] {
            apply_video_result(&mut selection, &mut statuses, &mut outputs, &value);
            assert_eq!(
                pending_compression_paths(&queue, &statuses).len(),
                usize::from(value["Status"] != "Failed")
            );
            assert!(selection.contains(&queue[0].path));
        }
    }
    #[test]
    fn duplicate_summary_or_cleanup_failure_cannot_reopen_a_verified_completed_row() {
        let queue = vec![generated_queue_item("one")];
        let mut selection = crate::queue_selection::Selection::default();
        let mut statuses = std::collections::BTreeMap::new();
        let mut outputs = std::collections::BTreeMap::new();
        apply_video_result(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &serde_json::json!({"SourcePath":queue[0].path,"Status":"Replaced","QueueComplete":true}),
        );
        apply_video_result(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &serde_json::json!({"SourcePath":queue[0].path,"Status":"Failed"}),
        );
        apply_video_result(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &serde_json::json!({"SourcePath":"C:\\generated\\outside.mkv","Status":"Kept","QueueComplete":true}),
        );
        assert!(pending_compression_paths(&queue, &statuses).is_empty());
        assert!(compression_row_complete(&queue[0].path, &statuses));
    }
    #[test]
    fn new_scan_selects_all_results_and_discards_stale_selection() {
        let mut queue = vec![generated_queue_item("old")];
        let mut selection = crate::queue_selection::Selection::default();
        selection.toggle(&queue[0].path, true);
        update_scanned_queue(
            &mut queue,
            &mut selection,
            vec![generated_queue_item("one"), generated_queue_item("two")],
            false,
        );
        let paths: Vec<_> = queue.iter().map(|item| item.path.clone()).collect();
        assert_eq!(selection.selected(&paths), paths);
        assert!(!selection.contains(&generated_queue_item("old").path));
    }
    #[test]
    fn adding_a_folder_selects_its_existing_and_new_rows_without_changing_other_rows() {
        let mut queue = vec![
            generated_queue_item("other"),
            generated_queue_item("existing"),
        ];
        let mut selection = crate::queue_selection::Selection::default();
        let refreshed = MediaItem {
            size_bytes: 400,
            duration_seconds: 12.0,
            ..generated_queue_item("existing")
        };
        update_scanned_queue(
            &mut queue,
            &mut selection,
            vec![
                refreshed,
                generated_queue_item("new"),
                generated_queue_item("new"),
            ],
            true,
        );
        assert_eq!(queue.len(), 3);
        assert!(!selection.contains(&generated_queue_item("other").path));
        assert!(selection.contains(&generated_queue_item("existing").path));
        assert!(selection.contains(&generated_queue_item("new").path));
        assert_eq!(
            (queue[0].size_bytes, queue[0].duration_seconds),
            (400, 12.0)
        );
    }
    #[test]
    fn visible_selection_button_toggles_all_rows_and_updates_its_name() {
        let ctx = egui::Context::default();
        let paths = vec![
            generated_queue_item("one").path,
            generated_queue_item("two").path,
        ];
        let mut selection = crate::queue_selection::Selection::default();
        let mut target = None;
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                target = Some(
                    queue_selection_buttons(ui, &mut selection, &paths)
                        .rect
                        .center(),
                );
            });
        });
        for (name, expected) in [("Select All", 2), ("Select None", 0)] {
            let mut labels = Vec::new();
            for pressed in [true, false] {
                let point = target.unwrap();
                let input = egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(point),
                        egui::Event::PointerButton {
                            pos: point,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                };
                let output = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        queue_selection_buttons(ui, &mut selection, &paths);
                    });
                });
                labels.extend(output.platform_output.events.iter().filter_map(
                    |event| match event {
                        egui::output::OutputEvent::Clicked(info) => info.label.clone(),
                        _ => None,
                    },
                ));
            }
            assert!(labels.iter().any(|label| label == name));
            assert_eq!(selection.selected(&paths).len(), expected);
        }
    }
    #[test]
    fn engine_failure_banner_includes_the_saved_reason_and_keeps_a_legacy_fallback() {
        assert_eq!(
            engine_failure_message(
                1,
                &serde_json::json!({"Error":"Output and job storage overlap."})
            ),
            "Processing stopped (code 1): Output and job storage overlap."
        );
        for summary in [
            Value::Null,
            serde_json::json!({"Error":null}),
            serde_json::json!({"Error":"  "}),
        ] {
            assert!(engine_failure_message(1, &summary).contains("Read the log"));
        }
    }
    #[test]
    fn copied_audio_timing_advice_does_not_misdiagnose_other_failures() {
        assert!(copied_audio_timestamp_failure(
            "encode failed (exit -22): codec warning\n[aost#0:1/copy @ 0000] Non-monotonic DTS; previous: 372160, current: 371178; Error submitting a packet to the muxer"
        ));
        for reason in [
            "encode failed (exit -22): Invalid argument",
            "[vost#0:0/copy @ 0000] Non-monotonic DTS; previous: 2, current: 1",
            "[aost#0:1/aac @ 0000] Non-monotonic DTS; previous: 2, current: 1",
            "[aost#0:1/copy @ 0000] Error submitting a packet to the muxer",
            "[aost#0:1/copy @ 0000] codec warning\n[vost#0:0/copy @ 0000] Non-monotonic DTS",
        ] {
            assert!(
                !copied_audio_timestamp_failure(reason),
                "Misdiagnosed: {reason}"
            );
        }
    }
    #[test]
    fn copied_audio_timing_review_shows_actionable_advice_and_retains_technical_details() {
        fn collect(shape: &egui::Shape, text: &mut String, target: &mut Option<egui::Pos2>) {
            match shape {
                egui::Shape::Text(value) => {
                    let label = &value.galley.job.text;
                    text.push_str(label);
                    text.push('\n');
                    if label == "Technical Details" {
                        *target = Some(value.pos + value.galley.size() * 0.5);
                    }
                }
                egui::Shape::Vec(values) => {
                    for value in values {
                        collect(value, text, target);
                    }
                }
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        ctx.style_mut(|style| style.animation_time = 0.0);
        let reason = "encode failed (exit -22): [aost#0:1/copy @ 0000] Non-monotonic DTS; previous: 372160, current: 371178";
        let draw = |ctx: &egui::Context| {
            egui::CentralPanel::default().show(ctx, |ui| {
                failure_reason_content(ui, reason);
            });
        };
        let output = ctx.run(Default::default(), draw);
        let mut text = String::new();
        let mut target = None;
        for shape in &output.shapes {
            collect(&shape.shape, &mut text, &mut target);
        }
        assert!(text.contains("timestamps that go backwards"));
        assert!(text.contains("Encoding > Audio > AAC"));
        assert!(text.contains("Technical Details"));
        assert!(!text.contains("previous: 372160"));
        for pressed in [true, false] {
            let pos = target.expect("Technical details disclosure must be reachable");
            let input = egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = ctx.run(input, draw);
        }
        let output = ctx.run(Default::default(), draw);
        text.clear();
        for shape in &output.shapes {
            collect(&shape.shape, &mut text, &mut target);
        }
        assert!(
            text.contains(reason),
            "Complete technical reason must remain accessible"
        );
        let unrelated = "The source could not be decoded.";
        let output = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                failure_reason_content(ui, unrelated);
            });
        });
        text.clear();
        for shape in &output.shapes {
            collect(&shape.shape, &mut text, &mut target);
        }
        assert!(text.contains(unrelated));
        assert!(!text.contains("Encoding > Audio > AAC"));
    }
    #[test]
    fn failure_review_tracks_each_video_and_its_reported_reason() {
        let mut failures = Vec::new();
        record_failed_video(
            &mut failures,
            &serde_json::json!({"SourcePath":"C:\\generated\\first.mkv","Status":"Failed","Reason":"Decoder rejected a packet."}),
            false,
        );
        record_failed_video(
            &mut failures,
            &serde_json::json!({"SourcePath":"C:\\generated\\second.mkv","Status":"Failed","Reason":"Not enough space."}),
            false,
        );
        record_failed_video(
            &mut failures,
            &serde_json::json!({"SourcePath":"c:/generated/first.mkv","Status":"Failed","Reason":"Original retained; review required."}),
            false,
        );
        assert_eq!(failures.len(), 2);
        assert_eq!(
            failures[0].reason.as_deref(),
            Some("Original retained; review required.")
        );
        assert_eq!(failures[1].reason.as_deref(), Some("Not enough space."));
        let mut progress = ProgressDisplay {
            failed_videos: failures,
            ..Default::default()
        };
        progress.begin_batch(1);
        progress.finish(false);
        assert_eq!(progress.failed_videos.len(), 2);
    }
    #[test]
    fn failure_review_handles_missing_details_and_does_not_revive_completed_items() {
        let mut failures = Vec::new();
        record_failed_video(
            &mut failures,
            &serde_json::json!({"Status":"Failed","Reason":"No input available."}),
            false,
        );
        record_failed_video(
            &mut failures,
            &serde_json::json!({"Status":"Failed","Reason":"No input available."}),
            false,
        );
        record_failed_video(
            &mut failures,
            &serde_json::json!({"SourcePath":"C:\\generated\\one.mkv","Status":"Failed","Reason":"  "}),
            false,
        );
        assert_eq!(failures.len(), 2);
        assert!(failures[0].source.is_none());
        assert!(failures[1].reason.is_none());
        record_failed_video(
            &mut failures,
            &serde_json::json!({"SourcePath":"C:\\generated\\one.mkv","Status":"Kept","QueueComplete":false}),
            false,
        );
        assert_eq!(failures.len(), 2);
        record_failed_video(
            &mut failures,
            &serde_json::json!({"SourcePath":"C:\\generated\\one.mkv","Status":"Kept","QueueComplete":true}),
            false,
        );
        assert_eq!(failures.len(), 1);
        record_failed_video(
            &mut failures,
            &serde_json::json!({"SourcePath":"C:\\generated\\one.mkv","Status":"Failed","Reason":"Late stale result."}),
            true,
        );
        assert_eq!(failures.len(), 1);
    }
    #[test]
    fn failure_review_button_is_clickable_and_wraps_without_dismissing() {
        for (width, font_size) in [(320.0, 14.0), (320.0, 28.0), (900.0, 28.0)] {
            let ctx = egui::Context::default();
            ctx.style_mut(|style| {
                style
                    .text_styles
                    .insert(egui::TextStyle::Body, egui::FontId::proportional(font_size));
            });
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 600.0));
            let mut target = None;
            let mut dismiss = None;
            let mut right = None;
            let mut clicked = (false, false);
            let initial = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let _=ctx.run(initial,|ctx|{egui::CentralPanel::default().show(ctx,|ui|{
                let (review,close)=error_banner(ui,"Processing finished with failed videos. Review the results before retrying.");
                target=Some(review.rect.center());dismiss=Some(close.rect);right=Some(ui.max_rect().right());
                assert!(review.rect.right()<=ui.max_rect().right()+1.0);
            });});
            assert!(dismiss.unwrap().right() <= right.unwrap() + 1.0);
            let point = target.unwrap();
            for pressed in [true, false] {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(point),
                        egui::Event::PointerButton {
                            pos: point,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                };
                let _=ctx.run(input,|ctx|{egui::CentralPanel::default().show(ctx,|ui|{
                    let (review,close)=error_banner(ui,"Processing finished with failed videos. Review the results before retrying.");
                    clicked.0|=review.clicked();clicked.1|=close.clicked();
                });});
            }
            assert_eq!(clicked, (true, false));
        }
    }
    #[test]
    fn failure_review_renders_the_location_reason_and_missing_detail_fallback() {
        fn collect_text(shape: &egui::Shape, output: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => output.push(text.galley.job.text.clone()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect_text(shape, output);
                    }
                }
                _ => {}
            }
        }
        fn render(failures: &[FailedVideo]) -> Vec<String> {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(700.0, 700.0),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    assert_eq!(
                        error_review_content(ui, "Processing finished with errors."),
                        (false, false)
                    );
                    failed_video_list(ui, failures, Some(failures.len() + 2), 700.0);
                });
            });
            let mut texts = Vec::new();
            for shape in &output.shapes {
                collect_text(&shape.shape, &mut texts);
            }
            texts
        }
        let rows = [FailedVideo {
            source: Some("C:\\generated\\first.mkv".into()),
            reason: Some("The source could not be decoded.".into()),
        }];
        let texts = render(&rows);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Affected Videos (1)"))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("C:\\generated\\first.mkv"))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("The source could not be decoded."))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Details are available for 1 of 3 failures"))
        );
        let texts = render(&[FailedVideo {
            source: None,
            reason: None,
        }]);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Video not identified"))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("No reason was recorded"))
        );
        let texts = render(&[]);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("No video-specific details were recorded"))
        );
    }
    #[test]
    fn failure_review_window_fits_with_large_text() {
        for (width, height) in [(320.0, 480.0), (600.0, 420.0)] {
            let ctx = egui::Context::default();
            ctx.style_mut(|style| {
                style
                    .text_styles
                    .insert(egui::TextStyle::Body, egui::FontId::proportional(28.0));
            });
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
            let failures = [FailedVideo {
                source: Some("C:\\generated\\video.mkv".into()),
                reason: Some(
                    "The generated video could not be decoded. The original was retained.".into(),
                ),
            }];
            let mut bounds = None;
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    bounds = egui::Window::new("Review Error")
                        .collapsible(false)
                        .resizable(true)
                        .constrain_to(screen)
                        .default_width((width - 32.0).clamp(160.0, 720.0))
                        .show(ctx, |ui| {
                            error_review_content(ui, "Processing finished with errors.");
                            ui.horizontal_wrapped(|ui| {
                                let _ = ui.button("Review & Fix");
                                let _ = save_review_later_button(ui, true);
                            });
                            failed_video_list(ui, &failures, None, height);
                        })
                        .map(|shown| shown.response.rect);
                });
            }
            assert!(
                screen.expand(1.0).contains_rect(bounds.unwrap()),
                "Review window overflowed at {width} by {height}"
            );
        }
    }
    #[test]
    fn cleared_compression_queue_does_not_block_loading_a_completed_sample() {
        let settings = Settings {
            source: "generated-source".into(),
            work: "generated-storage".into(),
            ..Default::default()
        };
        assert!(!processing_ready(&settings, true, true, false, false));
        assert!(sample_load_ready(&settings, false, false));
        assert!(processing_ready(&settings, false, true, false, false));
        for (busy, closing) in [(true, false), (false, true)] {
            assert!(!sample_load_ready(&settings, busy, closing));
            assert!(!processing_ready(&settings, false, true, busy, closing));
        }
    }
    #[test]
    fn global_shutdown_control_stays_enabled_and_cancels_due_countdown() {
        let ctx = egui::Context::default();
        let mut selected = false;
        let mut countdown = crate::power::ShutdownCountdown::default();
        let now = std::time::Instant::now();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 300.0));
        let mut rect = egui::Rect::NOTHING;
        let mut render = |events: Vec<egui::Event>,
                          selected: &mut bool,
                          countdown: &mut crate::power::ShutdownCountdown,
                          at: std::time::Instant| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::TopBottomPanel::top("test-completion-header").show(ctx, |ui| {
                        let response = shutdown_completion_control(ui, selected, countdown, at);
                        assert!(response.enabled());
                        rect = response.rect;
                    });
                },
            );
            rect
        };
        let position = render(vec![], &mut selected, &mut countdown, now).center();
        render(
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            &mut selected,
            &mut countdown,
            now,
        );
        render(
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            &mut selected,
            &mut countdown,
            now,
        );
        assert!(selected);
        assert!(!countdown.is_armed());
        selected = false;
        countdown.arm(now, Duration::from_secs(1)).unwrap();
        let due = now + Duration::from_secs(1);
        let position = render(vec![], &mut selected, &mut countdown, due).center();
        render(
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
            &mut selected,
            &mut countdown,
            due,
        );
        assert!(
            !countdown.take_due(due),
            "Pointer-down must cancel before a due-time check"
        );
        render(
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            &mut selected,
            &mut countdown,
            due,
        );
        assert!(!selected);
        assert!(!countdown.is_armed());
        assert!(!countdown.take_due(due));
    }
    #[test]
    fn sample_creation_keeps_default_destination_and_obeys_busy_and_invalid_settings() {
        let mut settings = Settings {
            source: "generated-source".into(),
            work: "generated-storage".into(),
            replace_originals: false,
            ..Default::default()
        };
        assert!(settings.output.is_empty());
        assert!(sample_create_ready(&settings, false, false));
        settings.output_scope = "legacy".into();
        assert!(sample_create_ready(&settings, false, false));
        assert!(!sample_create_ready(&settings, true, false));
        assert!(!sample_create_ready(&settings, false, true));
        settings.container = "invalid".into();
        assert!(!sample_create_ready(&settings, false, false));
    }
    #[test]
    fn new_copy_batch_requires_an_explicit_destination_but_source_return_remains_available() {
        let mut settings = Settings {
            source: "generated-source".into(),
            work: "generated-storage".into(),
            replace_originals: false,
            ..Default::default()
        };
        assert!(!processing_ready(&settings, false, true, false, false));
        assert!(return_source_ready(&settings, false, false));
        settings.output = "generated-output".into();
        assert!(processing_ready(&settings, false, true, false, false));
        settings.output_scope = "legacy".into();
        assert!(!processing_ready(&settings, false, true, false, false));
        assert!(return_source_ready(&settings, false, false));
        settings.output_scope = "source-root".into();
        assert!(processing_ready(&settings, false, true, false, false));
        settings.output.clear();
        settings.replace_originals = true;
        assert!(processing_ready(&settings, false, true, false, false));
    }
    #[test]
    fn invalid_encoding_choices_disable_processing_without_blocking_source_review() {
        let mut settings = Settings {
            source: "generated-source".into(),
            work: "generated-storage".into(),
            ..Default::default()
        };
        assert!(processing_ready(&settings, false, true, false, false));
        settings.advanced_encoding.crop_left = 1;
        assert!(!processing_ready(&settings, false, true, false, false));
        assert!(sample_load_ready(&settings, false, false));
        settings.advanced_encoding.crop_left = 0;
        settings.container = "mp4".into();
        settings.advanced_encoding.audio_mode = "opus".into();
        assert!(!processing_ready(&settings, false, true, false, false));
        settings.container = "mkv".into();
        assert!(processing_ready(&settings, false, true, false, false));
    }

    #[test]
    fn pending_stop_describes_the_actual_unit_of_work() {
        let mut work = ActiveWork {
            owner: WorkOwner::MediaTools,
            status: String::new(),
            can_pause: true,
            paused: false,
            pause_pending: true,
            stopping: false,
            interactive: true,
            concurrent_drain: false,
            stop_after_title: true,
        };
        let progress = ProgressDisplay::default();
        assert_eq!(
            active_operation_label(&work, &progress),
            "Finishing current title"
        );
        work.stop_after_title = false;
        work.owner = WorkOwner::Controller;
        assert_eq!(
            active_operation_label(&work, &progress),
            "Finishing current video"
        );
        work.concurrent_drain = true;
        assert_eq!(
            active_operation_label(&work, &progress),
            "Finishing active videos"
        );
    }

    #[test]
    fn shared_work_controls_follow_the_same_active_owner_as_the_tray() {
        assert_eq!(active_work_owner(false, false, false), None);
        assert_eq!(
            active_work_owner(true, false, false),
            Some(WorkOwner::Controller)
        );
        assert_eq!(
            active_work_owner(false, true, false),
            Some(WorkOwner::MediaTools)
        );
        assert_eq!(
            active_work_owner(false, false, true),
            Some(WorkOwner::WatchFolders)
        );
        assert_eq!(
            active_work_owner(true, true, true),
            Some(WorkOwner::WatchFolders)
        );
    }

    #[test]
    fn shared_work_controls_fit_a_narrow_layout_and_disable_stopping_or_read_only_actions() {
        for owner in [
            WorkOwner::Controller,
            WorkOwner::MediaTools,
            WorkOwner::WatchFolders,
        ] {
            let ctx = egui::Context::default();
            let mut work = ActiveWork {
                owner,
                status: "Generated processing".into(),
                can_pause: true,
                paused: false,
                pause_pending: false,
                stopping: false,
                interactive: true,
                concurrent_drain: false,
                stop_after_title: false,
            };
            let mut probe = WorkButtonProbe::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(240.0, 180.0));
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let (action, buttons) = work_buttons(ui, &work);
                            assert_eq!(action, None);
                            probe = buttons;
                        });
                    });
                },
            );
            assert_eq!(probe.pause, Some(true));
            assert!(probe.stop);
            assert!(screen.contains_rect(probe.stop_rect.unwrap()));
            work.stopping = true;
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (action, buttons) = work_buttons(ui, &work);
                    assert_eq!(action, None);
                    assert_eq!(buttons.pause, Some(false));
                    assert!(!buttons.stop);
                });
            });
            work.stopping = false;
            work.interactive = false;
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (action, buttons) = work_buttons(ui, &work);
                    assert_eq!(action, None);
                    assert_eq!(buttons.pause, Some(false));
                    assert!(!buttons.stop);
                });
            });
        }
    }

    #[test]
    fn the_shared_stop_button_emits_the_requested_owner_control() {
        let ctx = egui::Context::default();
        let work = ActiveWork {
            owner: WorkOwner::MediaTools,
            status: "Generated processing".into(),
            can_pause: true,
            paused: false,
            pause_pending: false,
            stopping: false,
            interactive: true,
            concurrent_drain: false,
            stop_after_title: false,
        };
        let mut target = None;
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                target = work_buttons(ui, &work).1.stop_rect;
            });
        });
        let target = target.unwrap().center();
        let mut selected = None;
        for pressed in [true, false] {
            let input = egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(target),
                    egui::Event::PointerButton {
                        pos: target,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    if let Some(control) = work_buttons(ui, &work).0 {
                        selected = Some((work.owner, control));
                    }
                });
            });
        }
        assert_eq!(selected, Some((WorkOwner::MediaTools, WorkControl::Stop)));
    }
    #[test]
    fn cpu_budget_modes_preserve_independent_choices_and_skip_unchanged_native_updates() {
        let mut preferences = crate::preferences::AppPreferences::default();
        let mut calls = Vec::new();
        let mut choice = preferences.clone();
        choice.background_processing = true;
        assert!(
            apply_cpu_choice(&mut preferences, choice, (100, false), |limit, bg| {
                calls.push((limit, bg));
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(calls, vec![(50, true)]);
        assert_eq!(preferences.cpu_limit_percent, 100);
        let mut choice = preferences.clone();
        choice.background_cpu_limit_percent = 35;
        assert!(
            apply_cpu_choice(&mut preferences, choice, (50, true), |limit, bg| {
                calls.push((limit, bg));
                Ok(())
            })
            .unwrap()
        );
        let mut choice = preferences.clone();
        choice.background_processing = false;
        assert!(
            apply_cpu_choice(&mut preferences, choice, (35, true), |limit, bg| {
                calls.push((limit, bg));
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(calls, vec![(50, true), (35, true), (100, false)]);
        assert_eq!(preferences.background_cpu_limit_percent, 35);
        let mut equal = preferences.clone();
        equal.background_cpu_limit_percent = 100;
        equal.background_processing = true;
        assert!(
            apply_cpu_choice(&mut preferences, equal, (100, false), |limit, bg| {
                assert_eq!((limit, bg), (100, true));
                Ok(())
            })
            .unwrap()
        );
        let choice = preferences.clone();
        assert!(
            !apply_cpu_choice(&mut preferences, choice, (100, true), |_, _| panic!(
                "An unchanged policy must not invoke the native API."
            ))
            .unwrap()
        );
    }

    #[test]
    fn failed_cpu_budget_updates_keep_the_applied_choices_and_unrelated_settings() {
        let mut preferences = crate::preferences::AppPreferences {
            theme: "forest-dark".into(),
            ..Default::default()
        };
        let before = preferences.clone();
        let mut choice = preferences.clone();
        choice.cpu_limit_percent = 40;
        assert!(
            apply_cpu_choice(&mut preferences, choice, (100, false), |_, _| Err(
                "Generated rate-control failure".into()
            ))
            .is_err()
        );
        assert_eq!(preferences, before);
        let mut choice = preferences.clone();
        choice.cpu_limit_percent = 9;
        assert!(
            apply_cpu_choice(&mut preferences, choice, (100, false), |_, _| panic!(
                "An invalid cap must not invoke the native API."
            ))
            .is_err()
        );
        assert_eq!(preferences, before);
    }

    #[test]
    fn versioned_progress_rejects_stale_sequences_and_previous_cpu_epochs_before_refreshing_labels()
    {
        let mut progress = ProgressDisplay::default();
        assert!(progress.accepts_versioned(
            &serde_json::json!({"ProgressSequence":10,"CpuBudgetRevision":2}),
            2
        ));
        progress.file = "current-generated-source".into();
        assert!(!progress.accepts_versioned(
            &serde_json::json!({"ProgressSequence":9,"CpuBudgetRevision":2}),
            2
        ));
        assert!(!progress.accepts_versioned(
            &serde_json::json!({"ProgressSequence":11,"CpuBudgetRevision":1}),
            2
        ));
        assert_eq!(progress.producer_sequence, Some(10));
        assert_eq!(progress.file, "current-generated-source");
        assert!(progress.accepts_versioned(
            &serde_json::json!({"ProgressSequence":12,"CpuBudgetRevision":2}),
            2
        ));
    }

    #[test]
    fn run_timer_counts_all_elapsed_time_and_freezes_at_the_first_finish() {
        let start = std::time::Instant::now();
        let mut timer = RunTimer::default();
        assert_eq!(timer.elapsed(start), None);
        timer.finish(start);
        assert!(timer.finished.is_none());
        timer.start(start);
        assert_eq!(
            timer.elapsed(start + Duration::from_secs(60)),
            Some(Duration::from_secs(60))
        );
        // No pause, CPU-budget change or restoration phase subtracts from total run time.
        timer.finish(start + Duration::from_secs(150));
        timer.finish(start + Duration::from_secs(300));
        assert_eq!(
            timer.elapsed(start + Duration::from_secs(3_600)),
            Some(Duration::from_secs(150))
        );
    }

    #[test]
    fn a_new_run_restarts_the_timer_without_retaining_the_previous_duration() {
        let start = std::time::Instant::now();
        let mut timer = RunTimer::default();
        timer.start(start);
        timer.finish(start + Duration::from_secs(90));
        timer.start(start + Duration::from_secs(100));
        assert!(timer.finished.is_none());
        assert_eq!(
            timer.elapsed(start + Duration::from_secs(105)),
            Some(Duration::from_secs(5))
        );
        assert_eq!(timer.elapsed(start), Some(Duration::ZERO));
    }

    #[test]
    fn resumed_run_timer_carries_saved_time_and_excludes_the_closed_interval() {
        let start = std::time::Instant::now();
        let mut timer = RunTimer::default();
        timer.continue_saved(start, Duration::from_secs(600));
        assert_eq!(
            timer.elapsed(start + Duration::from_secs(5)),
            Some(Duration::from_secs(605))
        );
        timer.finish(start + Duration::from_secs(10));
        assert_eq!(
            timer.elapsed(start + Duration::from_secs(300)),
            Some(Duration::from_secs(610))
        );
        timer.start(start + Duration::from_secs(400));
        assert_eq!(
            timer.elapsed(start + Duration::from_secs(405)),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn planned_overall_eta_uses_rounded_units_and_a_visible_estimate_range() {
        assert_eq!(
            planned_eta_text(crate::work_progress::Eta {
                seconds: 121_693,
                range: Some((86_400, 172_800))
            }),
            "about 1d 0h to 2d 0h"
        );
        assert_eq!(
            planned_eta_text(crate::work_progress::Eta {
                seconds: 4_200,
                range: Some((3_600, 5_400))
            }),
            "about 1h 0m to 1h 30m"
        );
        assert_eq!(
            planned_eta_text(crate::work_progress::Eta {
                seconds: 0,
                range: None
            }),
            "under 1m"
        );
    }

    #[test]
    fn finish_time_requires_a_fresh_overall_estimate_and_excludes_pause_and_stop() {
        let now = std::time::Instant::now();
        let stage = crate::work_progress::Eta {
            seconds: 40,
            range: None,
        };
        let overall = crate::work_progress::Eta {
            seconds: 300,
            range: Some((200, 400)),
        };
        let mut progress = ProgressDisplay {
            last_update: Some(now),
            work_snapshot: Some(crate::work_progress::Snapshot {
                stage_eta: Some(stage),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            progress.overall_finish_eta(None, false, false, true, now),
            None
        );
        progress.work_snapshot.as_mut().unwrap().batch_eta = Some(overall);
        assert_eq!(
            progress.overall_finish_eta(None, false, false, true, now),
            Some(overall)
        );
        assert_eq!(
            progress.overall_finish_eta(None, true, false, true, now),
            None
        );
        assert_eq!(
            progress.overall_finish_eta(None, false, true, true, now),
            None
        );
        assert_eq!(
            progress.overall_finish_eta(None, false, false, true, now + Duration::from_secs(16)),
            None
        );
        progress.work_snapshot.as_mut().unwrap().relearning_eta = true;
        assert_eq!(
            progress.overall_finish_eta(None, false, false, true, now),
            None
        );
        progress.finish(false);
        assert_eq!(
            progress.overall_finish_eta(None, false, false, false, now),
            None
        );
    }

    #[test]
    fn progress_eta_row_wraps_with_narrow_space_and_large_text() {
        for (width, size) in [(310.0, 14.0), (310.0, 28.0), (800.0, 28.0)] {
            let ctx = egui::Context::default();
            ctx.style_mut(|style| {
                style
                    .text_styles
                    .insert(egui::TextStyle::Body, egui::FontId::proportional(size));
                style
                    .text_styles
                    .insert(egui::TextStyle::Monospace, egui::FontId::monospace(size));
            });
            let mut bounds = None;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 600.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let right = ui.max_rect().right();
                    let response = progress_eta_line(
                        ui,
                        "Overall  50%".into(),
                        "Overall ETA about 18d 12h to 30d 14h".into(),
                    );
                    bounds = Some((response.rect.right(), right));
                });
            });
            let (actual, right) = bounds.unwrap();
            assert!(
                actual <= right + 1.0,
                "Progress row overflowed at width {width} and font size {size}"
            );
        }
    }

    #[test]
    fn batch_boundaries_and_eta_relearning_preserve_the_whole_run_timer() {
        let now = std::time::Instant::now();
        let mut progress = ProgressDisplay::default();
        progress.run_timer.start(now - Duration::from_secs(10));
        progress.file_percent = 80.0;
        let item = MediaItem {
            path: PathBuf::from(r"C:\generated\one.mkv"),
            ..Default::default()
        };
        let mut results = crate::run_progress::RunProgress::new(
            std::slice::from_ref(&item),
            &Settings::default(),
        );
        results.result(
            &serde_json::json!({"SourcePath":item.path,"Status":"Skipped","QueueComplete":true}),
            0,
        );
        progress.run_results = Some(results);
        progress.begin_batch(4);
        progress.clear_estimates(true);
        assert_eq!(progress.batch_files, 4);
        assert_eq!(progress.file_percent, 0.0);
        assert_eq!(progress.run_results.as_ref().unwrap().counts(0).skipped, 1);
        assert_eq!(
            progress.run_timer.elapsed(now),
            Some(Duration::from_secs(10))
        );
        progress.finish(false);
        let frozen = progress
            .run_timer
            .elapsed(now + Duration::from_secs(60))
            .unwrap();
        assert!(frozen >= Duration::from_secs(10));
        assert!(progress.run_timer.finished.is_some());
        progress.finish(true);
        assert_eq!(
            progress.run_timer.elapsed(now + Duration::from_secs(120)),
            Some(frozen)
        );
        assert!(ProgressDisplay::default().elapsed_text().is_none());
    }

    #[test]
    fn run_elapsed_format_uses_whole_seconds_and_keeps_days_readable() {
        for (seconds, expected) in [
            (0, "00:00:00"),
            (59, "00:00:59"),
            (60, "00:01:00"),
            (3_599, "00:59:59"),
            (3_600, "01:00:00"),
            (86_400, "1d 00:00:00"),
            (93_784, "1d 02:03:04"),
        ] {
            assert_eq!(
                format_run_elapsed(Duration::from_millis(seconds * 1_000 + 999)),
                expected
            );
        }
    }

    #[test]
    fn terminal_progress_clears_estimates_without_approving_incomplete_work() {
        let eta = crate::work_progress::Eta {
            seconds: 90,
            range: Some((80, 110)),
        };
        let mut progress = ProgressDisplay {
            file_percent: 36.0,
            batch_percent: 45.0,
            file_eta: Some(90),
            batch_eta: Some(90),
            work_snapshot: Some(crate::work_progress::Snapshot {
                stage_percent: Some(36.0),
                file_percent: Some(45.0),
                batch_percent: Some(45.0),
                stage_eta: Some(eta),
                file_eta: Some(eta),
                batch_eta: Some(eta),
                remaining_stages_estimating: true,
                relearning_eta: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        progress.finish(false);
        assert!(progress.terminal);
        assert_eq!(progress.file_percent, 36.0);
        assert_eq!(progress.batch_percent, 45.0);
        let snapshot = progress.work_snapshot.as_ref().unwrap();
        assert!(
            snapshot.stage_eta.is_none()
                && snapshot.file_eta.is_none()
                && snapshot.batch_eta.is_none()
        );
        assert!(!snapshot.relearning_eta && !snapshot.remaining_stages_estimating);
        progress.finish(true);
        assert_eq!(progress.work_snapshot.unwrap().batch_percent, Some(100.0));
    }

    #[test]
    fn locked_compression_values_keep_section_navigation_and_help_enabled() {
        let ctx = egui::Context::default();
        crate::themes::apply(&ctx, "neon-purple");
        ctx.data_mut(|data| data.insert_temp(egui::Id::new("sidebar-probe-open-groups"), true));
        let mut value = 16;
        let mut field_disabled = false;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(400.0, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                sidebar_group(ui, "Video Encoding", "", "generated-locked-sidebar", |ui| {
                    setting_heading(
                        ui,
                        "Picture Quality",
                        "CRF 20",
                        "Generated help remains available while processing values are locked.",
                    );
                    field_disabled = !ui
                        .add_enabled(
                            false,
                            egui::Slider::new(&mut value, 18..=28)
                                .clamping(egui::SliderClamping::Edits),
                        )
                        .enabled();
                });
            });
        });
        let probe = ctx
            .data(|data| data.get_temp::<SidebarProbe>(egui::Id::new("compression-sidebar-probe")))
            .unwrap();
        assert!(field_disabled);
        assert_eq!(probe.headers_enabled, vec![true]);
        assert_eq!(probe.help_enabled, vec![true]);
        assert_eq!(value, 16);
    }

    #[test]
    fn provider_close_review_blocks_new_work_but_keeps_safe_stop_and_reports_available() {
        for action in [
            Action::Scan,
            Action::Sample,
            Action::Estimate(PathBuf::new()),
            Action::StartBatch,
            Action::StartSelected(Vec::new()),
            Action::ReturnSourcePreview,
            Action::QueueAddVideos,
            Action::QueueAddFolder,
            Action::Cleanup,
            Action::BrowseSourceFolder,
            Action::BrowseSourceFile,
            Action::BrowseWork,
            Action::BrowseOutput,
            Action::UseAppFolder,
            Action::Health(Box::new(crate::health_ui::HealthAction::Scan)),
        ] {
            assert!(provider_close_blocks_action(&action));
        }
        for action in [
            Action::Stop,
            Action::Pause,
            Action::Resume,
            Action::OpenReports,
            Action::Licences,
            Action::Open(PathBuf::new()),
        ] {
            assert!(!provider_close_blocks_action(&action));
        }
    }
    #[test]
    fn previews_are_visible_only_on_their_own_page_and_pause_when_hidden() {
        for page in TOP_PAGES {
            let visible = preview_visibility(page, false);
            assert_eq!(visible.comparison, page == Page::Analysis);
            assert_eq!(visible.media, page == Page::MediaTools);
            assert_eq!(
                preview_visibility(page, true),
                PreviewVisibility {
                    comparison: false,
                    media: false
                }
            );
        }
    }
    #[test]
    fn shutdown_requires_successful_nonempty_unstopped_library_completion() {
        let completed = serde_json::json!({"Status":"Complete","Counts":{"Examined":2,"Failed":0}});
        assert!(shutdown_eligible(RunKind::Library, 0, &completed, false));
        assert!(!shutdown_eligible(RunKind::Sample, 0, &completed, false));
        assert!(!shutdown_eligible(RunKind::Library, 0, &completed, true));
        assert!(!shutdown_eligible(RunKind::Library, 1, &completed, false));
        for value in [
            serde_json::json!({"Status":"Failed","Counts":{"Examined":2,"Failed":1}}),
            serde_json::json!({"Status":"Stopped","Counts":{"Examined":2,"Failed":0}}),
            serde_json::json!({"Status":"Complete","Counts":{"Examined":0,"Failed":0}}),
            serde_json::json!({"Status":"Complete","Counts":{"Examined":2,"Failed":1}}),
            serde_json::json!({"Status":"Complete"}),
            serde_json::Value::Null,
        ] {
            assert!(!shutdown_eligible(RunKind::Library, 0, &value, false));
        }
    }
}

#[cfg(test)]
mod paused_queue_regressions {
    use super::*;
    #[test]
    fn close_dialogue_exposes_named_focusable_actions_at_supported_zoom_sizes() {
        for (width, height) in [(1240.0, 880.0), (620.0, 440.0), (490.0, 360.0)] {
            let context = egui::Context::default();
            context.enable_accesskit();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
            let mut tree = None;
            for _ in 0..3 {
                let output = context.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| {
                        let _ = close_dialog_ui(
                            ctx,
                            CloseDialogPhase::Processing {
                                library: true,
                                concurrent: false,
                            },
                            None,
                        );
                    },
                );
                tree = output.platform_output.accesskit_update;
            }
            assert_eq!(
                context.data(|data| data.get_temp::<bool>(egui::Id::new("close-dialog-fit"))),
                Some(true)
            );
            let tree = tree.unwrap();
            let buttons: Vec<_> = tree
                .nodes
                .iter()
                .filter(|(_, node)| node.role() == egui::accesskit::Role::Button)
                .collect();
            assert!(
                buttons
                    .iter()
                    .any(|(_, node)| node.label() == Some("Finish Current Video & Close"))
            );
            assert!(
                buttons
                    .iter()
                    .filter(|(_, node)| node.label() == Some("Keep App Open"))
                    .count()
                    >= 2
            );
            assert!(
                buttons
                    .iter()
                    .all(|(_, node)| node.label() != Some("\u{00d7}"))
            );
        }
    }
    #[test]
    fn saved_queue_review_restores_outcomes_and_selects_only_unfinished_items() {
        let paths: Vec<PathBuf> = (0..4)
            .map(|i| PathBuf::from(format!(r"C:\generated\{i}.mp4")))
            .collect();
        let results = vec![
            serde_json::json!({"SourcePath":paths[0],"OutputPath":r"C:\generated\0.mkv","Status":"Replaced","QueueComplete":true}),
            serde_json::json!({"SourcePath":paths[1],"Status":"Skipped","QueueComplete":true}),
            serde_json::json!({"SourcePath":paths[2],"Status":"Failed","QueueComplete":false}),
        ];
        let mut selection = crate::queue_selection::Selection::default();
        let mut statuses = Default::default();
        let mut outputs = Default::default();
        restore_saved_queue_results(
            &mut selection,
            &mut statuses,
            &mut outputs,
            &paths,
            &results,
        );
        let queue: Vec<_> = paths
            .iter()
            .map(|path| MediaItem {
                path: path.clone(),
                ..Default::default()
            })
            .collect();
        assert_eq!(pending_compression_paths(&queue, &statuses), paths[3..]);
        assert_eq!(outputs.len(), 1);
        assert!(!selection.all_selected(&paths));
        assert!(selection.all_selected(&paths[2..]));
    }
    #[test]
    fn deliberate_file_stop_with_prior_failures_is_safe_but_recovery_failure_is_not() {
        let mut summary = serde_json::json!({"Status":"Stopped","SafetyStop":false,"StopAfterCurrentVideo":true,"Error":null});
        assert!(safe_requested_stop(1, &summary));
        summary["SafetyStop"] = Value::Bool(true);
        assert!(!safe_requested_stop(1, &summary));
    }
    #[test]
    fn skipped_terminal_outcomes_survive_partial_or_failed_replay_but_history_is_revalidated() {
        let mut rows = std::collections::BTreeMap::new();
        let complete = serde_json::json!({"SourcePath":"C:\\generated\\terminal.mp4","Status":"Skipped","QueueComplete":true,"Reason":"Already efficient"});
        remember_skipped(&mut rows, &complete, false);
        let partial = serde_json::json!({"SourcePath":complete["SourcePath"],"Status":"Skipped"});
        remember_skipped(&mut rows, &partial, false);
        assert_eq!(
            rows.values().next().unwrap().reasons,
            vec!["Already efficient"]
        );
        let failed = serde_json::json!({"SourcePath":complete["SourcePath"],"Status":"Failed"});
        remember_skipped(&mut rows, &failed, false);
        assert_eq!(rows.len(), 1);
        assert!(rows.values().next().unwrap().complete);
        for status in ["Kept", "Replaced"] {
            remember_skipped(
                &mut rows,
                &serde_json::json!({"SourcePath":complete["SourcePath"],"Status":status}),
                false,
            );
            assert_eq!(rows.len(), 1);
        }
        rows.clear();
        let mut pending = complete.clone();
        pending["QueueComplete"] = Value::Bool(false);
        remember_skipped(&mut rows, &pending, false);
        remember_skipped(
            &mut rows,
            &serde_json::json!({"SourcePath":complete["SourcePath"],"Status":"Skipped","QueueComplete":true}),
            false,
        );
        assert!(rows.values().next().unwrap().complete);
        assert_eq!(
            rows.values().next().unwrap().reasons,
            vec!["Already efficient"]
        );

        rows.clear();
        remember_skipped(&mut rows, &complete, true);
        remember_skipped(&mut rows, &failed, false);
        assert!(rows.is_empty());
    }
    #[test]
    fn legacy_skip_without_a_reason_is_explicit_and_remains_unverified() {
        let mut rows = std::collections::BTreeMap::new();
        remember_skipped(
            &mut rows,
            &serde_json::json!({"SourcePath":"C:\\generated\\legacy.mp4","Status":"Skipped"}),
            true,
        );
        let row = rows.values().next().unwrap();
        assert!(row.historical);
        assert!(!row.complete);
        assert!(row.reasons[0].contains("did not record a reason"));
    }
    #[test]
    fn skipped_reasons_accumulate_without_duplicates_and_survive_historical_review() {
        let mut rows = std::collections::BTreeMap::new();
        let mut result = serde_json::json!({"SourcePath":"C:\\generated\\one.mp4","Status":"Skipped","Reason":"HDR","Reasons":["HDR","Already efficient","HDR"]});
        remember_skipped(&mut rows, &result, true);
        remember_skipped(&mut rows, &result, false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows.values().next().unwrap().reasons.len(), 2);
        assert!(!rows.values().next().unwrap().historical);
        result["Status"] = Value::String("Kept".into());
        result["QueueComplete"] = Value::Bool(true);
        remember_skipped(&mut rows, &result, false);
        assert!(rows.is_empty());
    }
    #[test]
    fn restoration_failure_is_not_masked_by_an_earlier_encode_failure() {
        let report = serde_json::json!({"SafetyCategory":"Restoration","Results":[{"Status":"Failed","Reason":"encode failed"}]});
        assert!(engine_failure_message(1, &report).contains("could not be restored safely"));
    }
    #[test]
    fn external_restore_resumes_drawing_only_after_native_hide_has_settled() {
        assert!(externally_restored(true, false, Some(true)));
        assert!(!externally_restored(true, true, Some(true)));
        assert!(!externally_restored(true, false, Some(false)));
        assert!(!externally_restored(true, false, None));
        assert!(!externally_restored(false, false, Some(true)));
    }
    #[test]
    fn storage_stop_reports_failed_result_when_top_level_error_is_missing() {
        let report = serde_json::json!({"Status":"Failed","SafetyCategory":"Storage","Error":null,"Results":[{"Status":"Failed","Reason":"Exception calling OpenForVerifiedDelete: path not found"}]});
        let message = engine_failure_message(1, &report);
        assert!(message.contains("source could not be opened safely"));
        assert!(message.contains("Select Review"));
        assert!(
            engine_failure_message(1, &serde_json::json!({"SafetyCategory":"Restoration"}))
                .contains("restored safely")
        );
    }
    #[test]
    fn intentional_stop_is_not_a_failure_but_safety_stops_remain_errors() {
        let stopped = serde_json::json!({"Status":"Stopped","SafetyStop":false,"Error":"Stop requested; restoring moved originals before exit."});
        assert!(safe_requested_stop(1, &stopped));
        assert!(safe_requested_stop(2, &stopped));
        let mut unsafe_stop = stopped.clone();
        unsafe_stop["SafetyStop"] = Value::Bool(true);
        assert!(!safe_requested_stop(1, &unsafe_stop));
        unsafe_stop = stopped.clone();
        unsafe_stop["Error"] = Value::String("Restoration failed".into());
        assert!(!safe_requested_stop(1, &unsafe_stop));
        assert!(!safe_requested_stop(-1, &stopped));
    }
    #[test]
    fn paused_indicator_draws_without_an_animation_request() {
        let ctx = egui::Context::default();
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| activity_indicator(ui, true));
        });
        assert!(!output.shapes.is_empty());
    }
    #[test]
    fn disc_stop_after_title_stays_active_and_can_be_cancelled() {
        let ctx = egui::Context::default();
        let work = ActiveWork {
            owner: WorkOwner::MediaTools,
            status: "Importing disc content".into(),
            can_pause: true,
            paused: false,
            pause_pending: true,
            stopping: false,
            interactive: true,
            concurrent_drain: false,
            stop_after_title: true,
        };
        let mut rect = egui::Rect::NOTHING;
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let (_, probe) = work_buttons(ui, &work);
                assert_eq!(probe.pause, Some(true));
                rect = probe.pause_rect.unwrap();
            });
        });
        assert!(output.shapes.iter().any(|shape|matches!(&shape.shape,egui::Shape::Text(text) if text.galley.job.text=="Cancel Stop After Title")));
        let mut action = None;
        let _ = ctx.run(
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(rect.center()),
                    egui::Event::PointerButton {
                        pos: rect.center(),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: rect.center(),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    action = work_buttons(ui, &work).0;
                });
            },
        );
        assert_eq!(action, Some(WorkControl::Resume));
    }
}

// Keep the remaining count prominent without adding another progress row.
fn progress_count_text(ui: &egui::Ui, text: &str) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let palette = crate::themes::current(ui.ctx());
    let append = |job: &mut egui::text::LayoutJob, text: &str, highlight: bool| {
        let rich = if highlight {
            RichText::new(text).strong().color(palette.accent)
        } else {
            RichText::new(text).color(palette.muted)
        };
        rich.append_to(
            job,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::Center,
        );
    };
    for (index, part) in text.split(" · ").enumerate() {
        if index > 0 {
            append(&mut job, " · ", false);
        }
        if let Some((number, label)) = part.split_once(' ').filter(|(number, label)| {
            !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
                && matches!(*label, "remaining" | "total")
        }) {
            append(&mut job, number, true);
            append(&mut job, &format!(" {label}"), false);
        } else {
            append(&mut job, part, false);
        }
    }
    job
}
fn remaining_count_text(ui: &egui::Ui, remaining: usize, total: usize) -> egui::text::LayoutJob {
    progress_count_text(ui, &format!("{remaining} remaining · {total} total"))
}

fn clear_track_warning(reason: &str) -> &str {
    match reason {
        "Data/unknown streams require individual review."
        | "Data or unknown streams require individual review." => {
            "Not converted: extra data or unrecognised tracks were found. Review Tracks shows their type and format. Explicitly omit unsupported auxiliary tracks to create a separate copy, or keep the original without conversion."
        }
        "Multiple video streams or attached-picture video require individual review."
        | "Multiple or attached-picture video streams require individual review." => {
            "Not converted: multiple picture tracks or embedded cover art were found. Select Review Tracks to choose which picture and cover-art tracks to keep in a separate copy. The original is unchanged."
        }
        _ => reason,
    }
}
#[cfg(test)]
mod track_warning_tests {
    #[test]
    fn legacy_warnings_explain_action_and_unrelated_reasons_remain_exact() {
        assert!(
            super::clear_track_warning("Data/unknown streams require individual review.")
                .contains("Review Tracks")
        );
        assert!(
            super::clear_track_warning(
                "Multiple video streams or attached-picture video require individual review."
            )
            .contains("cover art")
        );
        assert_eq!(
            super::clear_track_warning("Already converted"),
            "Already converted"
        );
    }
}

#[cfg(test)]
mod counter_appearance_tests {
    use eframe::egui;
    #[test]
    fn numbers_use_theme_accent_and_wrapped_row_text_is_centred() {
        let ctx = egui::Context::default();
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let job = super::remaining_count_text(ui, 2164, 2300);
                let palette = crate::themes::current(ctx);
                for section in &job.sections {
                    let part = &job.text[section.byte_range.clone()];
                    assert_eq!(
                        section.format.color,
                        if matches!(part, "2164" | "2300") {
                            palette.accent
                        } else {
                            palette.muted
                        }
                    );
                    assert_eq!(section.format.valign, egui::Align::Center);
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add_sized([100.0, 36.0], egui::Button::new("More Actions"));
                    ui.label("Processing");
                    ui.label(job);
                });
            });
        });
        let centre = |text: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(s) if s.galley.job.text == text => {
                        Some(s.pos.y + s.galley.mesh_bounds.center().y)
                    }
                    _ => None,
                })
                .expect("Rendered counter text")
        };
        assert!((centre("Processing") - centre("2164 remaining · 2300 total")).abs() <= 2.0);
    }
}

#[cfg(test)]
mod power_header_appearance_tests {
    use super::*;
    #[test]
    fn display_button_stays_in_place_through_countdown_and_cancel() {
        let ctx = egui::Context::default();
        crate::themes::apply(&ctx, "firefly-inspired");
        let now = std::time::Instant::now();
        for width in [420., 920., 1240., 2560.] {
            let mut displays = crate::power::DisplayOffRequest::default();
            let mut idle = egui::Rect::NOTHING;
            for step in 0..4 {
                if step == 1 {
                    displays.arm(now).unwrap();
                }
                if step == 3 {
                    displays.cancel();
                }
                let mut rect = egui::Rect::NOTHING;
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 600.),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::TopBottomPanel::top("stable-header").show(ctx, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                header_navigation(ui, Page::Compression, &Default::default());
                                rect = display_off_control_at(
                                    ui,
                                    &mut displays,
                                    now + Duration::from_secs(u64::from(step == 2)),
                                )
                                .0
                                .rect;
                            });
                        });
                    },
                );
                if step == 0 {
                    idle = rect;
                }
                assert_eq!(rect, idle, "width {width}, step {step}");
            }
        }
    }

    #[test]
    fn display_countdown_is_right_of_button_and_shutdown_on_is_highlighted() {
        let ctx = egui::Context::default();
        let now = std::time::Instant::now();
        let mut displays = crate::power::DisplayOffRequest::default();
        displays.arm(now).unwrap();
        for (elapsed, expected) in [(0, "2"), (1, "1")] {
            let mut rect = egui::Rect::NOTHING;
            let mut selected = true;
            let mut shutdown = crate::power::ShutdownCountdown::default();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(700.0, 250.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            shutdown_completion_control(ui, &mut selected, &mut shutdown, now);
                            rect = display_off_control_at(
                                ui,
                                &mut displays,
                                now + Duration::from_secs(elapsed),
                            )
                            .0
                            .rect;
                        });
                    });
                },
            );
            let find = |text: &str| {
                output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(s) if s.galley.job.text == text => Some(s),
                        _ => None,
                    })
                    .expect("Rendered power label")
            };
            let counter = find(expected);
            assert!(counter.pos.x >= rect.right());
            assert!(counter.pos.x + counter.galley.size().x <= ctx.content_rect().right());
            assert!(
                find("Shutdown: ON")
                    .galley
                    .job
                    .sections
                    .iter()
                    .all(|s| s.format.color == crate::themes::current(&ctx).on_accent)
            );
            assert!(output.shapes.iter().any(|shape|matches!(&shape.shape,egui::Shape::Rect(r) if r.fill==crate::themes::current(&ctx).accent)));
            assert!(selected && !shutdown.is_armed());
        }
    }
}

#[cfg(test)]
mod progress_scope_review_tests {
    use super::*;
    #[test]
    fn active_batch_counters_use_the_selected_run_and_release_the_count_when_it_ends() {
        let make_item = |name: &str| MediaItem {
            path: PathBuf::from(name),
            ..Default::default()
        };
        let scanned = [
            make_item("first.mkv"),
            make_item("second.mkv"),
            make_item("unchecked.mkv"),
        ];
        let mut progress = ProgressDisplay::default();
        let mut run = crate::run_progress::RunProgress::new(&scanned[..2], &Settings::default());
        run.result(
            &serde_json::json!({"SourcePath":scanned[2].path,"Status":"Failed"}),
            0,
        );
        run.result(
            &serde_json::json!({"SourcePath":scanned[0].path,"Status":"Failed"}),
            0,
        );
        progress.run_results = Some(run);
        assert_eq!(
            progress.active_batch_counts(Some(RunKind::Library)),
            Some((1, 2))
        );
        assert_eq!(progress.active_batch_counts(Some(RunKind::Sample)), None);
        assert_eq!(progress.active_batch_counts(None), None);
    }
    #[test]
    fn single_video_uses_whole_file_progress_while_multi_video_uses_queue_outcomes() {
        let items: Vec<_> = (0..2)
            .map(|i| MediaItem {
                path: format!("C:\\generated\\scope-{i}.mkv").into(),
                duration_seconds: 100.0,
                width: 1280,
                height: 720,
                fps: 30.0,
                ..Default::default()
            })
            .collect();
        let mut progress = ProgressDisplay {
            work_snapshot: Some(crate::work_progress::Snapshot {
                stage_percent: Some(99.0),
                batch_percent: Some(45.0),
                ..Default::default()
            }),
            run_results: Some(crate::run_progress::RunProgress::new(
                &items[..1],
                &Settings::default(),
            )),
            ..Default::default()
        };
        assert!(!progress.queue_count_based());
        assert_eq!(progress.queue_percent(), Some(45.0));
        progress.run_results = Some(crate::run_progress::RunProgress::new(
            &items,
            &Settings::default(),
        ));
        assert!(progress.queue_count_based());
        assert_eq!(progress.queue_percent(), Some(0.0));
        progress.run_results.as_mut().unwrap().result(
            &serde_json::json!({"SourcePath":items[0].path,"Status":"Kept","QueueComplete":true}),
            0,
        );
        assert_eq!(progress.queue_percent(), Some(50.0));
        progress.work_snapshot = None;
        progress.batch_eta = Some(10);
        let now = std::time::Instant::now();
        progress.last_update = Some(now);
        assert!(
            progress
                .overall_finish_eta(None, false, false, true, now)
                .is_none()
        );
    }
}

#[cfg(test)]
mod progress_ui_scope_regressions {
    use super::*;
    use serde_json::json;
    #[test]
    fn overall_percentage_never_rounds_to_completion_while_running() {
        for p in [99.95, 99.999, 100.0] {
            assert_eq!(display_overall_percent(p, false), Some(99.9));
            assert_eq!(display_measurement_percent(p, true), Some(99.9));
        }
        assert_eq!(display_overall_percent(100.0, true), Some(100.0));
        assert_eq!(display_measurement_percent(100.0, false), Some(100.0));
        assert_eq!(display_overall_percent(f64::NAN, false), None);
    }
    #[test]
    fn measurement_overall_eta_never_falls_back_to_one_pass() {
        let value = json!({"Phase":"SSIM","EtaSeconds":null,"FileSecondsRemaining":60});
        assert_eq!(
            measurement_eta_text(&value, true),
            "Measurement ETA Calculating"
        );
        assert_eq!(measurement_eta_text(&value, false), "SSIM ETA 1:00");
    }
    #[test]
    fn whole_file_eta_does_not_continue_when_paused_or_stale() {
        let now = std::time::Instant::now();
        let snapshot = crate::work_progress::Snapshot {
            file_eta: Some(crate::work_progress::Eta {
                seconds: 60,
                range: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            whole_file_eta_text(&snapshot, true, true, Some(now), now),
            "Paused"
        );
        assert_eq!(
            whole_file_eta_text(
                &snapshot,
                false,
                true,
                now.checked_sub(Duration::from_secs(16)),
                now
            ),
            "ETA Calculating"
        );
        assert_eq!(
            whole_file_eta_text(&snapshot, false, true, Some(now), now),
            "ETA 1:00"
        );
    }
}

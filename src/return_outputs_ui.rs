// Language: en-GB
//! Review and explicit approval for returning recorded completed copies.
//! This component displays worker evidence and emits requests; it never opens media.
use crate::return_dispatch::ReturnOutcome;
use crate::return_outputs::{ReturnOptions, ReturnPhase, ReturnProgress, ReturnReport};
use crate::themes::Checkbox;
use eframe::egui::{self, RichText};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PreviewRow {
    pub source: String,
    pub output: String,
    pub destination: String,
    pub reason: String,
    pub ready: bool,
    #[serde(default)]
    pub repaired_audio: bool,
    #[serde(default)]
    pub recorded_options: Option<ReturnOptions>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ResultRow {
    pub source: String,
    pub destination: String,
    pub details: String,
    pub complete: bool,
    pub already_present: bool,
    pub original_removed: bool,
    pub output_removed: bool,
    #[serde(default)]
    pub backup: Option<PathBuf>,
    pub receipt_path: Option<PathBuf>,
}
impl ResultRow {
    pub fn completed(report: &ReturnReport) -> Self {
        let mut details = format!(
            "Original {}; completed copy {}.",
            if report.original_removed {
                "removed"
            } else {
                "retained"
            },
            if report.output_removed {
                "moved"
            } else {
                "retained"
            }
        );
        for warning in &report.warnings {
            details.push(' ');
            details.push_str(warning);
        }
        Self {
            source: report.original_path.to_string_lossy().into_owned(),
            destination: report.target_path.to_string_lossy().into_owned(),
            details,
            complete: report.is_complete(),
            already_present: report.already_present,
            original_removed: report.original_removed,
            output_removed: report.output_removed,
            backup: report.original_backup.clone(),
            receipt_path: Some(report.receipt_path.clone()),
        }
    }
    pub fn needs_review(
        source: String,
        destination: String,
        details: String,
        receipt_path: Option<PathBuf>,
    ) -> Self {
        Self {
            source,
            destination,
            details,
            complete: false,
            already_present: false,
            original_removed: false,
            output_removed: false,
            backup: None,
            receipt_path,
        }
    }
}

pub(crate) enum ReturnUiAction {
    Execute {
        selected_indices: Vec<usize>,
        options: ReturnOptions,
    },
    Stop,
    Close,
    Open(PathBuf),
    RetryCleanup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Loading,
    Preview,
    Running,
    Report,
    Error,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct UiProbe {
    pub dialog_fits: bool,
    pub footer_controls_fit: bool,
    pub selected_ready: usize,
    pub blocked_rows: usize,
    pub execute_enabled: bool,
    pub replacement_confirmed: bool,
    pub primary_rect: Option<[f32; 4]>,
    pub confirmation_rect: Option<[f32; 4]>,
}

pub(crate) struct ReturnOutputsUi {
    open: bool,
    stage: Stage,
    rows: Vec<PreviewRow>,
    selected: BTreeSet<usize>,
    options: ReturnOptions,
    replacement_confirmed: bool,
    focused: Option<usize>,
    focused_result: Option<usize>,
    table: crate::ui_table::TableState,
    result_table: crate::ui_table::TableState,
    progress: Option<ReturnProgress>,
    current_source: String,
    item_number: usize,
    item_total: usize,
    results: Vec<ResultRow>,
    stopped: bool,
    stop_requested: bool,
    error: Option<String>,
    recovery_mode: bool,
    cleanup: Option<crate::output_folder_cleanup::CleanupReport>,
    recovery_warnings: Vec<String>,
    probe: UiProbe,
}
impl Default for ReturnOutputsUi {
    fn default() -> Self {
        Self {
            open: false,
            stage: Stage::Preview,
            rows: vec![],
            selected: BTreeSet::new(),
            options: ReturnOptions::default(),
            replacement_confirmed: false,
            focused: None,
            focused_result: None,
            table: Default::default(),
            result_table: Default::default(),
            progress: None,
            current_source: String::new(),
            item_number: 0,
            item_total: 0,
            results: vec![],
            stopped: false,
            stop_requested: false,
            error: None,
            recovery_mode: false,
            cleanup: None,
            recovery_warnings: Vec::new(),
            probe: Default::default(),
        }
    }
}

impl ReturnOutputsUi {
    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn is_busy(&self) -> bool {
        matches!(self.stage, Stage::Loading | Stage::Running)
    }
    pub fn probe(&self) -> &UiProbe {
        &self.probe
    }
    fn selected_indices_iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.selected.iter().copied().filter(|&index| {
            self.rows
                .get(index)
                .is_some_and(|row| row.ready && compatible_options(row, self.options))
        })
    }
    pub fn selected_indices(&self) -> Vec<usize> {
        self.selected_indices_iter().collect()
    }
    #[cfg(test)]
    pub fn options(&self) -> ReturnOptions {
        self.options
    }
    pub fn can_execute(&self) -> bool {
        self.open
            && self.stage == Stage::Preview
            && self.selected_indices_iter().next().is_some()
            && (self.options.replace_originals
                || !self
                    .selected_indices_iter()
                    .any(|index| same_container_target(&self.rows[index])))
            && (!self.options.replace_originals || self.replacement_confirmed)
    }
    pub fn set_recovery_mode(&mut self, recovery: bool) {
        self.recovery_mode = recovery;
        if recovery {
            if let Some(options) = self
                .rows
                .iter()
                .find(|row| row.ready)
                .and_then(|row| row.recorded_options)
            {
                self.options = options;
            }
            self.select_matching_options();
            self.replacement_confirmed = false;
        }
    }
    fn select_matching_options(&mut self) {
        self.selected = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                (row.ready && compatible_options(row, self.options)).then_some(index)
            })
            .collect();
    }
    pub fn set_cleanup(&mut self, cleanup: Option<crate::output_folder_cleanup::CleanupReport>) {
        self.cleanup = cleanup;
    }
    pub fn set_recovery_warnings(&mut self, warnings: Vec<String>) {
        self.recovery_warnings = warnings;
    }
    pub fn outcome(&self) -> ReturnOutcome {
        let completed = self.results.iter().filter(|row| row.complete).count();
        ReturnOutcome::from_results(
            completed,
            self.results.len(),
            self.item_total,
            self.stopped,
            self.cleanup.as_ref(),
            &self.recovery_warnings,
        )
    }
    pub fn start_preview(&mut self) {
        *self = Self {
            open: true,
            stage: Stage::Loading,
            ..Default::default()
        };
    }
    pub fn set_preview(&mut self, rows: Vec<PreviewRow>) {
        let selected = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| row.ready.then_some(index))
            .collect();
        *self = Self {
            open: true,
            rows,
            selected,
            ..Default::default()
        };
    }
    pub fn select_replacement(&mut self) {
        self.options.replace_originals = true;
        self.replacement_confirmed = false;
    }

    pub fn preview_failed(&mut self, error: String) {
        self.open = true;
        self.stage = Stage::Error;
        self.error = Some(error);
        self.stop_requested = false;
    }
    /// An unsuccessful worker start keeps the reviewed list but revokes removal approval.
    pub fn execution_rejected(&mut self, error: String) {
        self.stage = Stage::Preview;
        self.error = Some(error);
        self.replacement_confirmed = false;
    }
    pub fn start_execution(&mut self, total: usize) {
        self.stage = Stage::Running;
        self.item_total = total;
        self.item_number = 0;
        self.progress = None;
        self.current_source.clear();
        self.results.clear();
        self.error = None;
        self.cleanup = None;
        self.recovery_warnings.clear();
        self.stopped = false;
        self.stop_requested = false;
    }
    pub fn update_progress(
        &mut self,
        item_number: usize,
        total: usize,
        source: String,
        progress: ReturnProgress,
    ) {
        self.stage = Stage::Running;
        self.item_total = total;
        self.item_number = item_number.min(total);
        self.current_source = source;
        self.progress = Some(progress);
    }
    pub fn add_result(&mut self, row: ResultRow) {
        self.results.push(row);
    }
    pub fn finish(&mut self, stopped: bool) {
        self.stage = Stage::Report;
        self.stopped = stopped;
        self.stop_requested = false;
        self.progress = None;
    }
    pub fn set_stopping(&mut self) {
        self.stop_requested = true;
    }
    pub fn close(&mut self) {
        if !self.is_busy() {
            self.open = false;
        }
    }

    /// Presentation-only native fixture support. The host calls this only from
    /// its existing explicit smoke-fixture path. It never emits worker requests.
    pub fn apply_fixture(&mut self, value: &serde_json::Value) {
        let rows = value
            .get("rows")
            .and_then(|rows| serde_json::from_value::<Vec<PreviewRow>>(rows.clone()).ok())
            .unwrap_or_default();
        self.set_preview(rows);
        if let Some(replace) = value["options"]["replace_originals"].as_bool() {
            self.options.replace_originals = replace;
        }
        if let Some(moving) = value["options"]["move_outputs"].as_bool() {
            self.options.move_outputs = moving;
        }
        if value["deselect_all"] == true {
            self.selected.clear();
        }
        self.replacement_confirmed =
            self.options.replace_originals && value["replacement_confirmed"] == true;
        if let Some(running) = value.get("running").filter(|value| value.is_object()) {
            let total = fixture_count(&running["total"], self.selected_indices_iter().count());
            self.start_execution(total);
            if let Ok(progress) =
                serde_json::from_value::<ReturnProgress>(running["progress"].clone())
            {
                self.update_progress(
                    fixture_count(&running["index"], 1),
                    total,
                    running["source"].as_str().unwrap_or("").into(),
                    progress,
                );
            }
        }
        if let Some(report) = value.get("report").filter(|value| value.is_object())
            && let Ok(rows) = serde_json::from_value::<Vec<ResultRow>>(report["rows"].clone())
        {
            self.start_execution(fixture_count(&report["total"], rows.len()));
            self.results = rows;
            self.finish(report["stopped"] == true);
        }
        if let Some(error) = value["error"].as_str() {
            self.preview_failed(error.into());
        }
    }

    /// Reviewing records is nonmodal. Unrelated active work disables Execute;
    /// the controller still serialises media operations.
    pub fn show(&mut self, ctx: &egui::Context, externally_blocked: bool) -> Vec<ReturnUiAction> {
        if !self.open {
            return vec![];
        }
        let mut viewport = ctx.content_rect();
        if let Some(header) =
            ctx.data(|data| data.get_temp::<egui::Rect>(egui::Id::new("global-header-rect")))
        {
            // Reserve the global completion controls even when this window is
            // dragged or the interface scale changes while it is open.
            viewport.min.y = viewport
                .min
                .y
                .max((header.bottom() + 4.0).min(viewport.max.y - 1.0));
        }
        let width = (viewport.width() * 0.8)
            .clamp(120.0, 1000.0)
            .min((viewport.width() - 16.0).max(1.0));
        let height = (viewport.height() * 0.78)
            .clamp(80.0, 720.0)
            .min((viewport.height() - 16.0).max(1.0));
        let palette = crate::themes::current(ctx);
        let mut actions = Vec::new();
        let mut footer_rects = Vec::new();
        self.probe = UiProbe {
            blocked_rows: self.rows.iter().filter(|row| !row.ready).count(),
            ..Default::default()
        };
        let busy = self.is_busy();
        let mut window_open = self.open;
        let window_frame = egui::Frame::window(&ctx.style())
            .fill(palette.popup)
            .inner_margin(12.0);
        // Window max_size bounds its content, not the outer frame. Reserve
        // decorations so resizing never pushes a table beyond the viewport.
        let max_content_width =
            (viewport.width() - window_frame.total_margin().sum().x - 4.0).max(1.0);
        let mut window = egui::Window::new("Return Completed Videos")
            .id(egui::Id::new("return-verified-outputs"))
            .default_size(egui::vec2(width, height))
            .default_pos(viewport.center() - egui::vec2(width, height) * 0.5)
            .min_width(120.0_f32.min(viewport.width()))
            .max_size(egui::vec2(
                max_content_width,
                (viewport.height() - 16.0).max(1.0),
            ))
            .constrain_to(viewport)
            .resizable(true)
            .collapsible(true)
            .frame(window_frame);
        // An active operation can be collapsed or moved aside, but cannot lose
        // its progress/recovery context through a title-bar close.
        if !busy {
            window = window.open(&mut window_open);
        }
        let response=window.show(ctx,|ui|{
                let footer_height=ui.spacing().interact_size.y*2.0+ui.spacing().item_spacing.y*4.0;
                let body_height=(ui.available_height().min(height)-footer_height).max(24.0);
                let body_width=ui.available_width().min(max_content_width);
                egui::ScrollArea::vertical().id_salt("return-dialog-body")
                    .max_width(body_width).max_height(body_height)
                    .min_scrolled_height(0.0).auto_shrink([false,true]).show(ui,|ui|{
                        // The table owns horizontal scrolling. Keep its viewport
                        // and surrounding text finite without a second scrollbar.
                        ui.set_max_width(ui.available_width().min(body_width));
                        match self.stage {
                            Stage::Loading=>{
                                ui.horizontal_wrapped(|ui|{crate::pixel_activity::show(ui);ui.label(if self.stop_requested{"Stopping safely…"}else{"Reading completed-output history…"});});
                            },
                            Stage::Preview=>self.preview_ui(ui,body_height,&mut actions),
                            Stage::Running=>self.progress_ui(ui),
                            Stage::Report=>self.report_ui(ui,body_height,externally_blocked,&mut actions),
                            Stage::Error=>{if let Some(error)=&self.error{ui.colored_label(palette.warning,error);}},
                        }
                    });
                ui.separator();
                match self.stage {
                    Stage::Preview=>{
                        ui.horizontal_wrapped(|ui|{
                            let selected = self.selected_indices_iter().count();
                            let enabled = self.can_execute() && !externally_blocked;
                            let label=if self.options.replace_originals{format!("Return & Replace Originals ({selected})")}
                                else{format!("Return Selected ({selected})")};
                            let button=ui.add_enabled(enabled,egui::Button::new(RichText::new(label).color(palette.on_accent)).fill(palette.accent).wrap())
                                .on_disabled_hover_text(if externally_blocked{"Finish or stop the active operation first."}
                                    else if selected == 0 {"Select at least one ready item."}
                                    else if !self.options.replace_originals && self.selected_indices_iter().any(|index| same_container_target(&self.rows[index])){"Select Replace After Verification to return an output with the same container as its original."}
                                    else{"Confirm removal of the matched originals first."});
                            self.probe.primary_rect=Some(rect_array(button.rect));footer_rects.push(button.rect);
                            if button.clicked(){actions.push(ReturnUiAction::Execute{selected_indices:self.selected_indices(),options:self.options});}
                            let close=ui.button("Cancel");footer_rects.push(close.rect);
                            if close.clicked(){self.open=false;actions.push(ReturnUiAction::Close);}
                        });
                    },
                    Stage::Loading|Stage::Running=>{
                        ui.horizontal_wrapped(|ui|{
                            let stop=ui.add_enabled(!self.stop_requested,egui::Button::new("Stop Safely"));footer_rects.push(stop.rect);
                            if stop.clicked(){self.stop_requested=true;actions.push(ReturnUiAction::Stop);}
                            if self.stop_requested{crate::pixel_activity::show(ui);ui.label("Waiting for a safe stop.");}
                        });
                    },
                    Stage::Report|Stage::Error=>{
                        let close=ui.button("Close");footer_rects.push(close.rect);
                        if close.clicked(){self.open=false;actions.push(ReturnUiAction::Close);}
                    },
                }
            });
        self.probe.dialog_fits = response
            .as_ref()
            .is_some_and(|shown| viewport.expand(1.0).contains_rect(shown.response.rect));
        self.probe.footer_controls_fit = !footer_rects.is_empty()
            && footer_rects
                .iter()
                .all(|rect| viewport.expand(1.0).contains_rect(*rect));
        self.probe.selected_ready = self.selected_indices_iter().count();
        self.probe.replacement_confirmed = self.replacement_confirmed;
        self.probe.execute_enabled = self.can_execute() && !externally_blocked;
        // Main-window clicks and shortcuts remain available. Escape belongs
        // to this review only while one of its own controls has keyboard focus.
        let executing = actions
            .iter()
            .any(|action| matches!(action, ReturnUiAction::Execute { .. }));
        let focused_layer = ctx
            .memory(|memory| memory.focused())
            .and_then(|id| ctx.read_response(id))
            .map(|response| response.layer_id);
        let focused_here = response
            .as_ref()
            .is_some_and(|shown| focused_layer == Some(shown.response.layer_id));
        if !executing
            && !self.is_busy()
            && (!window_open
                || (focused_here
                    && ctx.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                    })))
        {
            self.open = false;
            if !actions
                .iter()
                .any(|action| matches!(action, ReturnUiAction::Close))
            {
                actions.push(ReturnUiAction::Close);
            }
        }
        if executing {
            self.open = true;
            actions.retain(|action| !matches!(action, ReturnUiAction::Close));
        }
        actions
    }

    fn preview_ui(
        &mut self,
        ui: &mut egui::Ui,
        body_height: f32,
        actions: &mut Vec<ReturnUiAction>,
    ) {
        let palette = crate::themes::current(ui.ctx());
        if self.recovery_mode {
            ui.strong("Pending Returns");
            ui.label("Saved returns remain available after an original is replaced. Each return keeps its recorded action; matching items are selected together.");
        }
        ui.label("Ready videos are selected. Untick any that should not be returned. The original and completed copy are verified before any original is removed.");
        ui.horizontal_wrapped(|ui|{
            ui.strong("Completed Videos");
            let previous=self.options;
            ui.radio_value(&mut self.options.move_outputs,true,"Move to Source").on_hover_text("Remove the completed copy from its output folder only after the returned copy verifies.");
            ui.radio_value(&mut self.options.move_outputs,false,"Copy to Source").on_hover_text("Keep the completed copy in its output folder after verified return.");
            if self.options!=previous{self.replacement_confirmed=false;if self.recovery_mode{self.select_matching_options();}}
        });
        ui.horizontal_wrapped(|ui|{
            ui.strong("Original Videos");let previous=self.options;
            ui.radio_value(&mut self.options.replace_originals,false,"Keep Originals");
            ui.radio_value(&mut self.options.replace_originals,true,"Replace After Verification")
                .on_hover_text("Only the recorded, unchanged original is removed, after the returned copy is verified and protected.");
            if self.options!=previous{self.replacement_confirmed=false;if self.recovery_mode{self.select_matching_options();}}
        });
        ui.weak("Returned copies keep their completed format and extension.");
        if self
            .selected_indices_iter()
            .any(|index| same_container_target(&self.rows[index]))
        {
            ui.colored_label(palette.warning,"A selected return uses the original location. Choose Replace After Verification; keeping that original at the same location is not possible.");
        }
        crate::ui_help::info(
            ui,
            "return-folder-cleanup-help",
            "Move to Source removes empty output folders only when the app recorded creating them. The selected destination, existing folders and folders containing other items are kept. Older batches and files moved outside the app do not provide enough ownership evidence for automatic cleanup.",
        );
        if self.options.replace_originals {
            if self
                .selected_indices_iter()
                .any(|i| self.rows[i].repaired_audio)
            {
                ui.colored_label(palette.warning,"Repaired audio may contain gaps. EncBy keeps an original backup for these videos.");
            }
            let available = self.selected_indices_iter().next().is_some();
            let response=ui.add_enabled(available,Checkbox::new(&mut self.replacement_confirmed,
                RichText::new("Confirm permanent removal of the matched, unchanged originals after verification.").color(palette.warning)));
            self.probe.confirmation_rect = Some(rect_array(response.rect));
        }
        if let Some(error) = &self.error {
            ui.colored_label(palette.warning, error);
        }
        for warning in self.recovery_warnings.iter().take(5) {
            ui.colored_label(palette.warning, warning);
        }
        let ready = self
            .rows
            .iter()
            .filter(|row| row.ready && compatible_options(row, self.options))
            .count();
        let selected = self.selected_indices_iter().count();
        ui.horizontal_wrapped(|ui|{
            let all=ready>0&&selected==ready;
            if ui.add_enabled(ready>0,egui::Button::new(if all{"Select None"}else{"Select All Ready"})).clicked(){
                if all{self.selected.clear();}else{self.select_matching_options();}
                self.replacement_confirmed=false;
            }
            crate::ui_table::reset_columns_button(ui,"return-preview-table",&mut self.table);
            ui.label(if self.recovery_mode{format!("{selected} selected · {ready} match the saved action · {} use another action or require review",self.rows.len()-ready)}
                else{format!("{selected} selected · {ready} ready for verification · {} require review",self.rows.len()-ready)});
        });
        if self.rows.is_empty() {
            ui.label("No recorded completed outputs are available for the selected items.");
            return;
        }
        let reserve = ui.spacing().interact_size.y * 5.0 + ui.spacing().item_spacing.y * 8.0;
        let table_height = (body_height - reserve).clamp(90.0, 420.0);
        let mut order: Vec<_> = (0..self.rows.len()).collect();
        if let Some((column, ascending)) = self.table.sort {
            order.sort_by(|a, b| {
                preview_cell(&self.rows[*a], column).cmp(preview_cell(&self.rows[*b], column))
            });
            if !ascending {
                order.reverse();
            }
        }
        let columns = [
            crate::ui_table::Column::selection(ui, "Use"),
            crate::ui_table::Column::new("Original", 240.0, 160.0, 1.0),
            crate::ui_table::Column::new("Completed Copy", 240.0, 160.0, 1.0),
            crate::ui_table::Column::new("Return Location", 240.0, 160.0, 1.0),
            crate::ui_table::Column::new("Status", 200.0, 150.0, 0.5),
        ];
        let rows = &self.rows;
        let selected = &mut self.selected;
        let focused = &mut self.focused;
        let mut changed = false;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), table_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                crate::ui_table::show(
                    ui,
                    "return-preview-table",
                    &columns,
                    &mut self.table,
                    order.len(),
                    |ui, column| {
                        rows.iter()
                            .map(|row| crate::ui_table::text_width(ui, preview_cell(row, column)))
                            .fold(0.0, f32::max)
                    },
                    |ui, row, column| {
                        let index = order[row];
                        let item = &rows[index];
                        if column == 0 {
                            let selectable = item.ready && compatible_options(item, self.options);
                            let mut checked = selected.contains(&index) && selectable;
                            let response = ui
                                .add_enabled(selectable, Checkbox::without_text(&mut checked))
                                .on_hover_text("Include this recorded pair")
                                .on_disabled_hover_text(&item.reason);
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Checkbox,
                                    response.enabled(),
                                    checked,
                                    format!("Return {}", basename(&item.source)),
                                )
                            });
                            if response.changed() {
                                if checked {
                                    selected.insert(index);
                                } else {
                                    selected.remove(&index);
                                }
                                changed = true;
                            }
                        } else {
                            let full = preview_full_cell(item, column);
                            let text = preview_cell(item, column);
                            let colour = if column == 4 {
                                if item.ready {
                                    palette.success
                                } else {
                                    palette.warning
                                }
                            } else {
                                palette.text
                            };
                            if crate::ui_table::selectable_cell(
                                ui,
                                *focused == Some(index),
                                RichText::new(text).color(colour),
                            )
                            .on_hover_text(full)
                            .clicked()
                            {
                                *focused = Some(index);
                            }
                        }
                    },
                );
            },
        );
        if changed {
            self.replacement_confirmed = false;
        }
        if let Some(index) = self.focused.filter(|index| *index < self.rows.len()) {
            let row = &self.rows[index];
            ui.add_space(6.0);
            egui::CollapsingHeader::new("Item Details")
                .id_salt("return-preview-details")
                .default_open(true)
                .show(ui, |ui| {
                    path_details(ui, &row.source, &row.output, &row.destination);
                    ui.label(&row.reason);
                    ui.horizontal_wrapped(|ui| {
                        open_parent_button(ui, "Open Original Location", &row.source, actions);
                        open_parent_button(ui, "Open Output Location", &row.output, actions);
                    });
                });
        }
    }

    fn progress_ui(&self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            crate::pixel_activity::show(ui);
            ui.strong(if self.stop_requested {
                "Stopping safely…"
            } else {
                "Returning Completed Outputs"
            });
        });
        ui.label(if self.item_number > 0 {
            format!("Item {} of {}", self.item_number, self.item_total)
        } else {
            format!("Preparing {} items", self.item_total)
        });
        if !self.current_source.is_empty() {
            ui.label(&self.current_source);
        }
        if let Some(progress) = &self.progress {
            ui.horizontal_wrapped(|ui| {
                ui.label(phase_label(progress.phase));
                if progress.bytes_total > 0 {
                    ui.label(format!(
                        "{:.0}%",
                        100.0 * progress.bytes_done.min(progress.bytes_total) as f64
                            / progress.bytes_total as f64
                    ));
                }
            });
            if progress.bytes_total > 0 {
                let fraction = (progress.bytes_done.min(progress.bytes_total) as f64
                    / progress.bytes_total as f64) as f32;
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_height(12.0)
                        .fill(crate::themes::current(ui.ctx()).progress),
                );
            }
        } else {
            ui.label("Preparing the selected return transactions.");
        }
        if self.options.replace_originals {
            ui.weak("Matched originals are removed only after their returned copies verify.");
        }
    }

    fn report_ui(
        &mut self,
        ui: &mut egui::Ui,
        body_height: f32,
        externally_blocked: bool,
        actions: &mut Vec<ReturnUiAction>,
    ) {
        let palette = crate::themes::current(ui.ctx());
        let outcome = self.outcome();
        ui.strong(outcome.heading());
        if self.item_total > 0 || !self.results.is_empty() {
            ui.label(outcome.file_counts());
        }
        if self.stopped {
            ui.weak("Verified copies and return records are retained. Remaining items were not attempted.");
        }
        if let Some(cleanup) = &self.cleanup {
            ui.label(cleanup.summary());
        }
        if !self.recovery_warnings.is_empty() {
            egui::CollapsingHeader::new(format!(
                "Folder cleanup warnings ({})",
                self.recovery_warnings.len()
            ))
            .default_open(self.recovery_warnings.len() <= 5)
            .show(ui, |ui| {
                for warning in &self.recovery_warnings {
                    ui.colored_label(palette.warning, warning);
                }
            });
        }
        if (self.stopped || outcome.folder_review)
            && ui.add_enabled(!externally_blocked,egui::Button::new("Retry Folder Cleanup")).on_hover_text("Recheck completed return records and their verified returned copies, then retry removal of recorded empty output folders. This action does not move or remove media.").clicked(){actions.push(ReturnUiAction::RetryCleanup);}
        if self.results.is_empty() {
            return;
        }
        crate::ui_table::reset_columns_button(ui, "return-result-table", &mut self.result_table);
        let mut order: Vec<_> = (0..self.results.len()).collect();
        if let Some((column, ascending)) = self.result_table.sort {
            order.sort_by(|a, b| {
                result_cell(&self.results[*a], column).cmp(result_cell(&self.results[*b], column))
            });
            if !ascending {
                order.reverse();
            }
        }
        let columns = [
            crate::ui_table::Column::new("Original", 240.0, 160.0, 1.0),
            crate::ui_table::Column::new("Returned Copy", 240.0, 160.0, 1.0),
            crate::ui_table::Column::new("Result", 180.0, 140.0, 0.4),
            crate::ui_table::Column::new("Details", 340.0, 200.0, 1.0),
        ];
        let rows = &self.results;
        let focused = &mut self.focused_result;
        let table_height = (body_height - ui.spacing().interact_size.y * 4.0).clamp(90.0, 420.0);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), table_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                crate::ui_table::show(
                    ui,
                    "return-result-table",
                    &columns,
                    &mut self.result_table,
                    order.len(),
                    |ui, column| {
                        rows.iter()
                            .map(|row| crate::ui_table::text_width(ui, result_cell(row, column)))
                            .fold(0.0, f32::max)
                    },
                    |ui, row, column| {
                        let index = order[row];
                        let item = &rows[index];
                        let text = result_cell(item, column);
                        let colour = if column == 2 {
                            if item.complete {
                                palette.success
                            } else {
                                palette.warning
                            }
                        } else {
                            palette.text
                        };
                        let full = match column {
                            0 => item.source.as_str(),
                            1 => item.destination.as_str(),
                            _ => text,
                        };
                        if crate::ui_table::selectable_cell(
                            ui,
                            *focused == Some(index),
                            RichText::new(text).color(colour),
                        )
                        .on_hover_text(full)
                        .clicked()
                        {
                            *focused = Some(index);
                        }
                    },
                );
            },
        );
        if let Some(index) = self
            .focused_result
            .filter(|index| *index < self.results.len())
        {
            let row = &self.results[index];
            ui.separator();
            let original = row.backup.as_ref().map(|path| path.to_string_lossy());
            path_details(
                ui,
                original.as_deref().unwrap_or(&row.source),
                "",
                &row.destination,
            );
            ui.label(&row.details);
            ui.horizontal_wrapped(|ui| {
                if let Some(path) = original.as_deref() {
                    open_parent_button(ui, "Open Backup Location", path, actions);
                }
                open_parent_button(ui, "Open Returned Location", &row.destination, actions);
                if let Some(path) = &row.receipt_path
                    && ui.button("Open Return Record").clicked()
                {
                    actions.push(ReturnUiAction::Open(path.clone()));
                }
            });
        }
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['\\', '/'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
}
fn same_container_target(row: &PreviewRow) -> bool {
    crate::backend::sample_path_equal(
        std::path::Path::new(&row.source),
        std::path::Path::new(&row.destination),
    )
    .unwrap_or(false)
}
fn compatible_options(row: &PreviewRow, options: ReturnOptions) -> bool {
    row.recorded_options
        .is_none_or(|recorded| recorded == options)
}
fn fixture_count(value: &serde_json::Value, fallback: usize) -> usize {
    value
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(fallback)
        .min(20_000)
}
fn preview_cell(row: &PreviewRow, column: usize) -> &str {
    match column {
        1 => basename(&row.source),
        2 => basename(&row.output),
        3 => basename(&row.destination),
        4 => {
            if row.ready {
                "Ready For Verification"
            } else {
                "Review Required"
            }
        }
        _ => "",
    }
}
fn preview_full_cell(row: &PreviewRow, column: usize) -> &str {
    match column {
        1 => &row.source,
        2 => &row.output,
        3 => &row.destination,
        4 => &row.reason,
        _ => "",
    }
}
fn result_cell(row: &ResultRow, column: usize) -> &str {
    match column {
        0 => basename(&row.source),
        1 => basename(&row.destination),
        2 => {
            if !row.complete {
                "Review Required"
            } else if row.backup.is_some() {
                "Replaced · backup retained"
            } else if row.already_present {
                "Already Returned"
            } else {
                "Returned"
            }
        }
        _ => &row.details,
    }
}
pub(crate) fn phase_label(phase: ReturnPhase) -> &'static str {
    match phase {
        ReturnPhase::CheckingOriginal => "Checking Original",
        ReturnPhase::CheckingOutput => "Checking Completed Copy",
        ReturnPhase::Copying => "Copying Back",
        ReturnPhase::CheckingReturned => "Verifying Returned Copy",
        ReturnPhase::RemovingOriginal => "Removing Matched Original",
        ReturnPhase::RemovingOutput => "Removing Completed Output Copy",
        ReturnPhase::Complete => "Complete",
    }
}
fn rect_array(rect: egui::Rect) -> [f32; 4] {
    [rect.min.x, rect.min.y, rect.max.x, rect.max.y]
}
fn path_details(ui: &mut egui::Ui, source: &str, output: &str, destination: &str) {
    let path_width = (ui.available_width() - 120.0).max(40.0);
    egui::Grid::new(ui.id().with("return-path-details"))
        .num_columns(2)
        .min_col_width(0.0)
        .max_col_width(path_width)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            for (caption, path) in [
                ("Original", source),
                ("Completed Copy", output),
                ("Return Location", destination),
            ] {
                if !path.is_empty() {
                    ui.strong(caption);
                    ui.add(egui::Label::new(path).wrap());
                    ui.end_row();
                }
            }
        });
}
fn open_parent_button(
    ui: &mut egui::Ui,
    label: &str,
    path: &str,
    actions: &mut Vec<ReturnUiAction>,
) {
    if path.is_empty() {
        return;
    }
    let path = PathBuf::from(path);
    if let Some(parent) = path.parent()
        && ui.button(label).clicked()
    {
        actions.push(ReturnUiAction::Open(parent.to_path_buf()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_review_and_verified_files_share_one_completion_outcome() {
        let mut ui = ReturnOutputsUi::default();
        ui.start_execution(1);
        ui.add_result(ResultRow {
            source: "a".into(),
            destination: "b".into(),
            details: String::new(),
            complete: true,
            already_present: false,
            original_removed: false,
            output_removed: false,
            backup: None,
            receipt_path: None,
        });
        ui.finish(false);
        ui.set_cleanup(Some(crate::output_folder_cleanup::CleanupReport {
            retained_busy: 1,
            ..Default::default()
        }));
        assert_eq!(
            ui.outcome().heading(),
            "Media returned. Folder cleanup needs review"
        );
        assert_eq!((ui.outcome().completed, ui.outcome().file_review), (1, 0));
        assert!(!ui.outcome().clean());
        ui.set_cleanup(Some(crate::output_folder_cleanup::CleanupReport {
            retained_nonempty: 1,
            ..Default::default()
        }));
        assert!(ui.outcome().clean());
        ui.set_recovery_warnings(vec!["A recorded destination is unavailable".into()]);
        assert!(!ui.outcome().clean());
        ui.start_preview();
        ui.set_recovery_warnings(vec!["A receipt needs review".into()]);
        ui.finish(false);
        assert_eq!(ui.outcome().heading(), "Folder cleanup needs review");
    }
    fn row(ready: bool) -> PreviewRow {
        PreviewRow {
            source: "generated-original".into(),
            output: "generated-output".into(),
            destination: "generated-return".into(),
            reason: if ready {
                "Recorded pair"
            } else {
                "No completed record"
            }
            .into(),
            ready,
            repaired_audio: false,
            recorded_options: None,
        }
    }
    #[test]
    fn ready_selection_defaults_to_all_and_blocked_rows_cannot_execute() {
        let mut ui = ReturnOutputsUi::default();
        ui.set_preview(vec![row(true), row(false), row(true)]);
        assert_eq!(ui.selected_indices(), vec![0, 2]);
        assert!(ui.can_execute());
        ui.selected.insert(1);
        assert_eq!(ui.selected_indices(), vec![0, 2]);
        ui.set_preview(vec![row(false)]);
        assert!(!ui.can_execute());
    }
    #[test]
    fn recovery_selects_only_matching_saved_actions_and_revokes_replacement_approval() {
        let mut first = row(true);
        first.recorded_options = Some(ReturnOptions {
            replace_originals: true,
            move_outputs: true,
        });
        let mut second = row(true);
        second.recorded_options = Some(ReturnOptions {
            replace_originals: false,
            move_outputs: false,
        });
        let mut ui = ReturnOutputsUi::default();
        ui.set_preview(vec![first, second]);
        ui.set_recovery_mode(true);
        assert_eq!(ui.selected_indices(), vec![0]);
        assert!(ui.options.replace_originals);
        assert!(!ui.can_execute());
        ui.replacement_confirmed = true;
        assert!(ui.can_execute());
        ui.options = ReturnOptions {
            replace_originals: false,
            move_outputs: false,
        };
        ui.select_matching_options();
        assert_eq!(ui.selected_indices(), vec![1]);
        ui.set_recovery_mode(true);
        assert!(!ui.replacement_confirmed);
    }
    #[test]
    fn returning_to_original_path_requires_explicit_replacement_and_confirmation() {
        let mut item = row(true);
        item.source = r"F:\generated\source\item.mkv".into();
        item.destination = item.source.clone();
        let mut ui = ReturnOutputsUi::default();
        ui.set_preview(vec![item]);
        assert!(!ui.can_execute());
        ui.options.replace_originals = true;
        assert!(!ui.can_execute());
        ui.replacement_confirmed = true;
        assert!(ui.can_execute());
    }
    #[test]
    fn original_removal_needs_explicit_confirmation_and_a_new_preview_revokes_it() {
        let mut ui = ReturnOutputsUi::default();
        ui.set_preview(vec![row(true)]);
        assert!(!ui.options().replace_originals && ui.options().move_outputs);
        ui.options.replace_originals = true;
        assert!(!ui.can_execute());
        ui.replacement_confirmed = true;
        assert!(ui.can_execute());
        ui.execution_rejected("Generated worker start failed".into());
        assert!(!ui.can_execute());
        ui.replacement_confirmed = true;
        ui.set_preview(vec![row(true)]);
        assert!(!ui.options().replace_originals && !ui.replacement_confirmed);
    }
    #[test]
    fn preview_explains_selection_and_move_copy_choices_without_starting_work() {
        fn text(shape: &egui::Shape, output: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(value) => output.push(value.galley.job.text.clone()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        text(shape, output)
                    }
                }
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let mut ui = ReturnOutputsUi::default();
        ui.set_preview(vec![row(true)]);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 900.0));
        let mut labels = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| assert!(ui.show(ctx, false).is_empty()));
            for shape in &output.shapes {
                text(&shape.shape, &mut labels);
            }
        }
        for expected in [
            "Return Completed Videos",
            "Ready videos are selected",
            "Move to Source",
            "Copy to Source",
            "Keep Originals",
            "Replace After Verification",
        ] {
            assert!(
                labels.iter().any(|label| label.contains(expected)),
                "The preview did not show {expected}"
            );
        }
        assert!(!ui.options().replace_originals && ui.options().move_outputs);
    }
    #[test]
    fn review_does_not_block_main_controls_or_allow_parallel_execution() {
        let ctx = egui::Context::default();
        let mut review = ReturnOutputsUi::default();
        review.set_preview(vec![row(true)]);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 1000.0));
        let mut main_rect = egui::Rect::NOTHING;
        let mut clicked = false;
        for frame in 0..4 {
            let mut events = Vec::new();
            if frame == 2 || frame == 3 {
                let pos = main_rect.center();
                events.push(egui::Event::PointerMoved(pos));
                events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: frame == 2,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let button = ui.button("Main app control");
                    main_rect = button.rect;
                    clicked |= button.clicked();
                    assert!(button.enabled());
                });
                assert!(review.show(ctx, true).is_empty());
            });
        }
        assert!(
            clicked,
            "The review window intercepted a main-window control"
        );
        assert!(review.is_open());
        assert!(
            !review.probe().execute_enabled,
            "Another active operation must disable Return"
        );
        assert_eq!(review.selected_indices(), vec![0]);
        assert!(!review.replacement_confirmed);
    }

    #[test]
    fn review_window_keeps_the_global_completion_header_unobscured() {
        for (size, zoom, header_height) in [
            (egui::vec2(1200.0, 900.0), 1.0, 70.0),
            (egui::vec2(800.0, 600.0), 1.5, 110.0),
            (egui::vec2(600.0, 480.0), 1.5, 110.0),
        ] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let rows=(0..4).map(|index|{
                let mut item=row(true);
                item.source=format!(r"F:\generated\source\Series with a longer title\Episode {index:02} with an extended description.mp4");
                item.output=format!(r"F:\generated\output\source\Series with a longer title\Episode {index:02} with an extended description.mkv");
                item.destination=format!(r"F:\generated\source\Series with a longer title\Episode {index:02} with an extended description.mkv");
                item
            }).collect();
            let mut review = ReturnOutputsUi::default();
            review.set_preview(rows);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let header =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(size.x, header_height));
            let mut settled_width: Option<f32> = None;
            for frame in 0..18 {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    ctx.data_mut(|data| {
                        data.insert_temp(egui::Id::new("global-header-rect"), header)
                    });
                    assert!(review.show(ctx, false).is_empty());
                });
                let rect = ctx
                    .memory(|memory| memory.area_rect(egui::Id::new("return-verified-outputs")))
                    .unwrap();
                if frame >= 3 {
                    assert!(
                        rect.top() >= header.bottom() + 3.0,
                        "Review covered completion controls at {zoom} zoom: {rect:?}"
                    );
                    assert!(
                        review.probe().dialog_fits,
                        "Review overflowed its reserved area at {zoom} zoom, frame {frame}, screen {screen:?}, header {header:?}, window {rect:?}"
                    );
                    assert!(
                        review.probe().footer_controls_fit,
                        "Review footer overflowed at {zoom} zoom, frame {frame}"
                    );
                    if let Some(width) = settled_width {
                        assert!(
                            (rect.width() - width).abs() <= 1.0,
                            "Review width changed after settling at {zoom} zoom, frame {frame}: previous {width}, current {}",
                            rect.width()
                        );
                    }
                    settled_width = Some(rect.width());
                }
            }
        }
    }

    #[test]
    fn cleanup_warnings_keep_actual_removal_flags_and_require_review() {
        let report = ReturnReport {
            original_path: "original".into(),
            output_path: "completed".into(),
            target_path: "returned".into(),
            receipt_path: "receipt".into(),
            already_present: false,
            original_removed: true,
            output_removed: false,
            bytes_copied: 10,
            warnings: vec!["Completed-copy cleanup was blocked.".into()],
            original_backup: None,
        };
        let row = ResultRow::completed(&report);
        assert!(!row.complete && row.original_removed && !row.output_removed);
        assert!(
            row.details.contains("Original removed") && row.details.contains("cleanup was blocked")
        );
        assert_eq!(row.receipt_path, Some(PathBuf::from("receipt")));
    }
}

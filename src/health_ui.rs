// Language: en-GB
//! Integrity results and explicit, non-destructive repair controls.
use crate::batch_resume::{SavedBatch, recovery::CompressionRetry};
use crate::comparison::{
    AudioSide, ComparisonEvent, ComparisonPlayer, ComparisonSource, PreviewOptions,
};
use crate::health::{
    AttemptRecord, AttemptState, CoverageKind, HealthReport, HealthRow, RecoveryKind,
};
use crate::model::{MediaItem, Settings};
use crate::queue_selection::key as path_key;
use crate::themes::Checkbox;
use eframe::egui::{self, Color32, RichText};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub enum HealthAction {
    Scan,
    RecoverSelected(Vec<HealthRow>),
    RetryCompression(CompressionRetry),
    CompressOriginals(Vec<MediaItem>),
    CompressRecoveries(Vec<HealthRow>),
    LoadRecoveries,
    DeferReplacement,
    LocateSource(PathBuf),
    RecheckUnavailable(Vec<MediaItem>),
    VerifyRecovery {
        row: HealthRow,
        output: PathBuf,
    },
    ApproveReplacement {
        row: HealthRow,
        output: PathBuf,
        remove_backup: bool,
    },
    RemoveOriginalBackup(HealthRow),
    RepairSelected(Vec<HealthRow>),
    SalvageSelected {
        rows: Vec<HealthRow>,
        conceal_short_gaps: bool,
    },
    FillShortVideoGaps(HealthRow),
    AvoidSelected(Vec<PathBuf>),
    AllowSelected(Vec<PathBuf>),
    Open(PathBuf),
    BrowseSourceFolder,
    BrowseSourceFile,
}

// One session-only view transaction, using compact report indices rather than
// retaining duplicate media paths. Recovery updates preserve row order; a new
// scan or source selection discards the transaction.
const MAX_UNDO_ROWS: usize = 100_000;
struct RemovalUndo {
    rows: Vec<(usize, bool)>,
    focused: Option<usize>,
    show_details: bool,
}

#[derive(Default)]
struct ViewCommands {
    undo: bool,
    reset_columns: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum RecoveryGroup {
    #[default]
    All,
    ReadyToReview,
    NeedsAction,
    Resolved,
}

impl RecoveryGroup {
    fn for_row(row: &HealthRow) -> Self {
        if row.approved_replacement.is_some() {
            Self::Resolved
        } else if row.status == crate::health::RECOVERY_RECORD_PENDING {
            Self::NeedsAction
        } else if validated_output(row).is_some() {
            Self::ReadyToReview
        } else if row.status == crate::health::CLEAN {
            Self::Resolved
        } else {
            Self::NeedsAction
        }
    }

    fn includes(self, row: &HealthRow) -> bool {
        self == Self::All || self == Self::for_row(row)
    }
    fn visible(self, row: &HealthRow, scope: Option<&BTreeSet<PathBuf>>) -> bool {
        self.includes(row)
            && (self != Self::ReadyToReview || scope.is_none_or(|paths| paths.contains(&row.path)))
    }
}

fn unavailable_source_groups<'a>(
    rows: impl IntoIterator<Item = &'a HealthRow>,
) -> Vec<(String, Vec<&'a HealthRow>)> {
    let mut groups = BTreeMap::new();
    for row in rows {
        if row.source_missing() && row.approved_replacement.is_none() {
            use std::path::Component;
            let root: PathBuf = row
                .path
                .components()
                .take_while(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
                .collect();
            let label = if root.as_os_str().is_empty() {
                "other locations".into()
            } else {
                root.display().to_string()
            };
            groups
                .entry(crate::queue_selection::key(&root))
                .or_insert_with(|| (label, Vec::new()))
                .1
                .push(row);
        }
    }
    groups.into_values().collect()
}

// A partial repair can merge several runs into one table. Share each report
// path between the rows it actually covers, independent of display order.
struct RowEntry {
    index: usize,
    report_path: Option<Arc<Path>>,
}

type RowIndex = BTreeMap<String, RowEntry>;

fn report_for_row<'a>(index: &'a RowIndex, row: &HealthRow) -> Option<&'a Path> {
    index.get(&path_key(&row.path))?.report_path.as_deref()
}

fn open_report_button(
    ui: &mut egui::Ui,
    index: &RowIndex,
    review: Option<&HealthRow>,
    actions: &mut Vec<HealthAction>,
) -> bool {
    let path = review.and_then(|row| report_for_row(index, row));
    if ui
        .add_enabled(path.is_some(), egui::Button::new("Open Report"))
        .on_hover_text("Open the most recent report for this video.")
        .on_disabled_hover_text("No report is available for this result.")
        .clicked()
        && let Some(path) = path
    {
        actions.push(HealthAction::Open(path.to_owned()));
        return true;
    }
    false
}

#[derive(Clone, Copy)]
struct QueueCounts {
    revision: u64,
    group: RecoveryGroup,
    scope: Option<usize>,
    hidden: usize,
    total: usize,
    visible: usize,
}

#[derive(Default)]
pub struct HealthUi {
    frame_preview: Option<GapPreview>,
    pub report: Option<HealthReport>,
    row_indices: RowIndex,
    selected: BTreeSet<PathBuf>,
    hidden: BTreeSet<PathBuf>,
    focused: Option<PathBuf>,
    reveal_focus: bool,
    group: RecoveryGroup,
    review_scope: Option<BTreeSet<PathBuf>>,
    review_order: ReviewOrderCache,
    counts: std::cell::Cell<Option<QueueCounts>>,
    table: crate::ui_table::TableState,
    conceal_short_gaps: bool,
    show_details: bool,
    replacement_review: Option<(HealthRow, PathBuf)>,
    replacement_remove_backup: bool,
    backup_removal: Option<HealthRow>,
    active_recovery: Option<RecoveryKind>,
    queued_attempts: BTreeMap<PathBuf, (RecoveryKind, AttemptRecord)>,
    context_target: Option<egui::Pos2>,
    context_opened: bool,
    context_rect: Option<egui::Rect>,
    recovery_buttons_visible: [bool; 2],
    recovery_panel_rects: Option<[egui::Rect; 2]>,
    removal_undo: Option<RemovalUndo>,
    removal_notice: Option<String>,
    presentation_revision: u64,
}

impl HealthUi {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn replacement_pending(&self) -> bool {
        self.replacement_review.is_some() || self.backup_removal.is_some()
    }
    pub fn visible_rows(&self) -> usize {
        self.table.visible_rows
    }
    pub fn gui_context_target(&self) -> Option<egui::Pos2> {
        self.context_target
    }
    pub fn context_menu_opened(&self) -> bool {
        self.context_opened
    }
    pub fn context_menu_rect(&self) -> Option<egui::Rect> {
        self.context_rect
    }
    pub fn recovery_buttons_visible(&self) -> [bool; 2] {
        self.recovery_buttons_visible
    }
    pub fn recovery_panel_rects(&self) -> Option<[egui::Rect; 2]> {
        self.recovery_panel_rects
    }
    pub fn queue_rows(&self) -> impl Iterator<Item = &HealthRow> {
        self.report
            .iter()
            .flat_map(|report| report.rows.iter())
            .filter(move |row| !self.hidden.contains(&row.path))
    }
    fn queue_counts(&self) -> (usize, usize) {
        let scope = self.review_scope.as_ref().map(BTreeSet::len);
        if let Some(cached) = self.counts.get()
            && cached.revision == self.presentation_revision
            && cached.group == self.group
            && cached.scope == scope
            && cached.hidden == self.hidden.len()
        {
            return (cached.total, cached.visible);
        }
        let mut total = 0;
        let mut visible = 0;
        for row in self.queue_rows() {
            total += 1;
            visible += usize::from(self.group.visible(row, self.review_scope.as_ref()));
        }
        self.counts.set(Some(QueueCounts {
            revision: self.presentation_revision,
            group: self.group,
            scope,
            hidden: self.hidden.len(),
            total,
            visible,
        }));
        (total, visible)
    }
    pub fn queue_count(&self) -> usize {
        self.queue_counts().0
    }
    pub fn visible_queue_count(&self) -> usize {
        self.queue_counts().1
    }
    pub fn focus_queue_path(&mut self, path: &Path) {
        let Some(row) = self
            .row_indices
            .get(&path_key(path))
            .and_then(|entry| self.report.as_ref()?.rows.get(entry.index))
            .filter(|row| !self.hidden.contains(&row.path))
        else {
            return;
        };
        if !self.group.visible(row, self.review_scope.as_ref()) {
            self.review_scope = None;
            if !self.group.includes(row) {
                self.group = RecoveryGroup::All;
            }
            self.presentation_revision = self.presentation_revision.wrapping_add(1);
        }
        self.focused = Some(row.path.clone());
        self.reveal_focus = true;
    }
    pub fn presentation_revision(&self) -> u64 {
        self.presentation_revision
    }
    pub fn can_undo_queue_view(&self) -> bool {
        self.removal_undo.is_some()
    }
    /// The worker stage is supplied by the host; an unrelated busy operation
    /// must never be presented as an active repair attempt.
    pub fn set_active_recovery(&mut self, kind: Option<RecoveryKind>) {
        if self.active_recovery != kind || !self.queued_attempts.is_empty() {
            self.presentation_revision = self.presentation_revision.wrapping_add(1);
        }
        self.active_recovery = kind;
        if kind.is_none() {
            if let Some(report) = &mut self.report {
                for (path, (kind, previous)) in std::mem::take(&mut self.queued_attempts) {
                    if let Some(entry) = self.row_indices.get(&path_key(&path)) {
                        let row = &mut report.rows[entry.index];
                        let record = attempt_mut(row, kind);
                        if record.state == AttemptState::Queued {
                            *record = previous;
                        } else if record.state == AttemptState::InProgress {
                            record.state = AttemptState::Stopped;
                            record.details="The operation ended without a final attempt record. Output validation is unconfirmed.".into();
                        }
                    }
                }
            } else {
                self.queued_attempts.clear();
            }
        }
    }
    pub fn mark_requested(&mut self, kind: RecoveryKind, paths: &[PathBuf]) {
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
        self.active_recovery = Some(kind);
        if let Some(report) = &mut self.report {
            let requested: BTreeSet<_> = paths
                .iter()
                .filter_map(|path| self.row_indices.get(&path_key(path)))
                .map(|entry| entry.index)
                .collect();
            for index in requested {
                let row = &mut report.rows[index];
                if !needs_attention(row) {
                    continue;
                }
                self.queued_attempts
                    .insert(row.path.clone(), (kind, attempt(row, kind).clone()));
                let record = attempt_mut(row, kind);
                record.state = AttemptState::Queued;
                record.started_unix_seconds = None;
                record.finished_unix_seconds = None;
                record.details =
                    "Waiting for this result to start. The original is retained.".into();
            }
        }
    }
    /// Accept worker evidence only for an existing, matching result. A finish
    /// record is authoritative, including a cancellation before any attempt.
    pub fn apply_attempt_progress(&mut self, value: &serde_json::Value) -> bool {
        let Some(kind) = parse_recovery_kind(value["RecoveryKind"].as_str()) else {
            return false;
        };
        let Some(path) = value["File"].as_str() else {
            return false;
        };
        let key = path_key(Path::new(path));
        let Some(entry) = self.row_indices.get(&key) else {
            return false;
        };
        let Some(row) = self
            .report
            .as_mut()
            .and_then(|report| report.rows.get_mut(entry.index))
        else {
            return false;
        };
        match value["Event"].as_str() {
            Some("HealthAttemptStarted") => {
                self.presentation_revision = self.presentation_revision.wrapping_add(1);
                let record = attempt_mut(row, kind);
                record.state = AttemptState::InProgress;
                record.started_unix_seconds = value["StartedUnixSeconds"].as_u64();
                record.finished_unix_seconds = None;
                record.unverified_output_path = None;
                record.details = "Processing this result. The original is retained.".into();
                self.active_recovery = Some(kind);
                true
            }
            Some("HealthAttemptFinished") => {
                let Ok(incoming) = serde_json::from_value::<HealthRow>(value["Row"].clone()) else {
                    return false;
                };
                if path_key(&incoming.path) != key {
                    return false;
                }
                self.presentation_revision = self.presentation_revision.wrapping_add(1);
                self.queued_attempts.remove(&row.path);
                if let Some(previous) = merge_recovery_row(row, incoming) {
                    retarget_view_path(
                        &previous,
                        &row.path,
                        &mut self.selected,
                        &mut self.hidden,
                        &mut self.focused,
                        self.review_scope.as_mut(),
                    );
                }
                true
            }
            _ => false,
        }
    }

    /// A new source invalidates the previous source's integrity results.
    pub fn clear(&mut self) {
        self.close_frame_preview();
        self.review_order = ReviewOrderCache::default();
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
        self.removal_undo = None;
        self.removal_notice = None;
        self.report = None;
        self.reveal_focus = false;
        self.row_indices.clear();
        self.replacement_review = None;
        self.backup_removal = None;
        self.selected.clear();
        self.hidden.clear();
        self.focused = None;
        self.group = RecoveryGroup::All;
        self.review_scope = None;
        self.show_details = false;
        self.active_recovery = None;
        self.queued_attempts.clear();
        self.context_target = None;
        self.context_opened = false;
        self.context_rect = None;
        self.recovery_buttons_visible = [false; 2];
        self.recovery_panel_rects = None;
        self.table.visible_rows = 0;
    }

    pub fn accept_report(&mut self, report: HealthReport) {
        let report_path = (!report.report_path.as_os_str().is_empty())
            .then(|| Arc::<Path>::from(report.report_path.as_path()));
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
        self.replacement_review = None;
        self.backup_removal = None;
        let focus_new_recoveries = report.completed
            && matches!(
                report.operation.as_str(),
                crate::health::AUTOMATIC_RECOVERY_OPERATION | crate::health::compression::OPERATION
            );
        if focus_new_recoveries {
            self.review_scope = None;
            let reviewable = |row: &&HealthRow| {
                row.approved_replacement.is_none() && validated_output(row).is_some()
            };
            if let Some(row) = report.rows.iter().find(reviewable) {
                self.group = RecoveryGroup::ReadyToReview;
                if !report
                    .rows
                    .iter()
                    .filter(reviewable)
                    .any(|row| self.focused.as_ref() == Some(&row.path))
                {
                    self.focused = Some(row.path.clone());
                }
            }
        }
        let rechecking_unavailable = report.operation == crate::health::RECHECK_OPERATION;
        let operation = report.operation.to_ascii_lowercase();
        if (operation.contains("repair")
            || operation.contains("salvage")
            || matches!(
                report.operation.as_str(),
                crate::health::AUTOMATIC_RECOVERY_OPERATION
                    | crate::health::compression::OPERATION
                    | "Saved video recoveries"
                    | "Reviewed replacement"
                    | crate::health::LOCATED_SCAN_OPERATION
                    | "Validated recovery copy"
                    | crate::health::RECHECK_OPERATION
            ))
            && let Some(current) = &mut self.report
        {
            if report.operation == "Saved video recoveries"
                || !report.retained_backup_rows.is_empty()
            {
                if report.operation == "Saved video recoveries"
                    && report.completed
                    && report.recovery_warning.is_none()
                {
                    current.retained_backup_rows.clear();
                }
                for older in report.retained_backup_rows {
                    if !current
                        .retained_backup_rows
                        .iter()
                        .any(|row| row.original_backup == older.original_backup)
                    {
                        current.retained_backup_rows.push(older);
                    }
                }
            }
            for row in report.rows {
                if row.original_backup_removed
                    && row.recovery_pair.is_some()
                    && let Some(index) = current
                        .retained_backup_rows
                        .iter()
                        .position(|prior| prior.recovery_pair == row.recovery_pair)
                {
                    current.retained_backup_rows.remove(index);
                    continue;
                }
                // Preserve the most recent completed result when a recheck is interrupted.
                if rechecking_unavailable && row.status == crate::health::STOPPED {
                    continue;
                }
                let key = path_key(&row.path);
                if let Some(entry) = self.row_indices.get_mut(&key) {
                    if report_path.is_some() {
                        entry.report_path.clone_from(&report_path);
                    }
                    let existing = &mut current.rows[entry.index];
                    if let Some(previous) = merge_recovery_row(existing, row) {
                        retarget_view_path(
                            &previous,
                            &existing.path,
                            &mut self.selected,
                            &mut self.hidden,
                            &mut self.focused,
                            self.review_scope.as_mut(),
                        );
                    }
                } else {
                    self.row_indices.insert(
                        key,
                        RowEntry {
                            index: current.rows.len(),
                            report_path: report_path.clone(),
                        },
                    );
                    current.rows.push(row);
                }
            }
            current.language = report.language;
            if report.operation == "Saved video recoveries" || report.recovery_warning.is_some() {
                current.recovery_warning = report.recovery_warning;
            }
            current.operation = report.operation;
            if !report.report_path.as_os_str().is_empty() {
                current.report_path = report.report_path;
            }
            current.stopped = report.stopped;
            current.completed = report.completed;
            return;
        }
        self.selected.clear();
        self.hidden.clear();
        self.removal_undo = None;
        self.review_scope = None;
        self.reveal_focus = false;
        self.removal_notice = None;
        self.active_recovery = None;
        self.queued_attempts.clear();
        self.context_target = None;
        self.context_opened = false;
        self.context_rect = None;
        if !focus_new_recoveries || self.group != RecoveryGroup::ReadyToReview {
            self.group = RecoveryGroup::All;
            self.focused = report
                .rows
                .iter()
                .find(|row| needs_attention(row))
                .or_else(|| report.rows.first())
                .map(|row| row.path.clone());
        }
        self.row_indices.clear();
        for (index, row) in report.rows.iter().enumerate() {
            self.row_indices
                .entry(path_key(&row.path))
                .or_insert_with(|| RowEntry {
                    index,
                    report_path: report_path.clone(),
                });
        }
        self.report = Some(report);
    }

    fn remove_from_view(&mut self, paths: &[PathBuf], busy: bool) {
        if busy {
            return;
        }
        let Some(report) = &self.report else {
            return;
        };
        let requested: BTreeSet<_> = paths.iter().collect();
        let removed: Vec<_> = report
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| !self.hidden.contains(&row.path) && requested.contains(&row.path))
            .collect();
        if removed.is_empty() {
            return;
        }
        self.removal_undo = if removed.len() <= MAX_UNDO_ROWS {
            Some(RemovalUndo {
                rows: removed
                    .iter()
                    .map(|(index, row)| (*index, self.selected.contains(&row.path)))
                    .collect(),
                focused: self.focused.as_ref().and_then(|path| {
                    removed
                        .iter()
                        .find(|(_, row)| &row.path == path)
                        .map(|(index, _)| *index)
                }),
                show_details: self.show_details,
            })
        } else {
            None
        };
        self.removal_notice=(removed.len()>MAX_UNDO_ROWS).then(||"Undo is unavailable for more than 100,000 removed results. A new scan restores the view; reports and media are retained.".into());
        for (_, row) in removed {
            self.hidden.insert(row.path.clone());
        }
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
        self.selected.retain(|path| !self.hidden.contains(path));
        if self
            .focused
            .as_ref()
            .is_some_and(|path| self.hidden.contains(path))
        {
            self.focused = report
                .rows
                .iter()
                .find(|row| !self.hidden.contains(&row.path))
                .map(|row| row.path.clone());
            self.show_details = false;
        }
        if self.queue_count() == 0 {
            self.table.visible_rows = 0;
        }
    }
    #[cfg(test)]
    pub fn clear_queue_view(&mut self, busy: bool) {
        let paths: Vec<_> = self.queue_rows().map(|row| row.path.clone()).collect();
        self.remove_from_view(&paths, busy);
    }
    pub fn undo_queue_view(&mut self, busy: bool) -> bool {
        if busy {
            return false;
        }
        let Some(undo) = self.removal_undo.take() else {
            return false;
        };
        let Some(report) = &self.report else {
            return false;
        };
        let mut restored = false;
        for (index, selected) in undo.rows {
            if let Some(row) = report.rows.get(index) {
                restored |= self.hidden.remove(&row.path);
                if selected {
                    self.selected.insert(row.path.clone());
                }
            }
        }
        if let Some(row) = undo.focused.and_then(|index| report.rows.get(index)) {
            self.focused = Some(row.path.clone());
            self.show_details = undo.show_details;
        }
        self.removal_notice = None;
        if restored {
            self.presentation_revision = self.presentation_revision.wrapping_add(1);
        }
        restored
    }
    fn apply_view_commands(&mut self, ctx: &egui::Context, commands: ViewCommands, busy: bool) {
        if commands.undo {
            self.undo_queue_view(busy);
        }
        if commands.reset_columns {
            crate::ui_table::reset_columns(ctx, "integrity-compact", &mut self.table);
            crate::ui_table::reset_columns(ctx, "integrity-results", &mut self.table);
        }
    }
    /// Reuse the full integrity menu from an optional combined queue view.
    /// Queue removal is applied after the borrowed report has been released.
    pub fn row_context_menu(
        &mut self,
        ui: &mut egui::Ui,
        path: &Path,
        settings: &Settings,
        busy: bool,
        batches: &[SavedBatch],
    ) -> Vec<HealthAction> {
        let mut actions = Vec::new();
        let mut remove = Vec::new();
        let mut commands = ViewCommands::default();
        let Some(report) = &self.report else {
            return actions;
        };
        if self.hidden.contains(path) || !report.rows.iter().any(|row| row.path == path) {
            return actions;
        }
        // All Operations doesn't show the Integrity selection. Never import
        // invisible checks from another tab into a command on this row.
        let mut target = BTreeSet::from([path.to_owned()]);
        self.focused = Some(path.into());
        let context = ResultContext {
            single: Some(path),
            report,
            row_indices: &self.row_indices,
            hidden: &self.hidden,
            group: RecoveryGroup::All,
            review_scope: None,
            settings,
            busy,
            batches,
            can_undo: self.can_undo_queue_view(),
        };
        let selection = MenuSelection {
            selected: &mut target,
            focused: &mut self.focused,
            show_details: &mut self.show_details,
            conceal: &mut self.conceal_short_gaps,
        };
        result_menu(
            ui,
            context,
            selection,
            &mut actions,
            &mut remove,
            &mut commands,
        );
        self.context_opened = true;
        self.context_rect = Some(ui.min_rect());
        self.remove_from_view(&remove, busy);
        self.apply_view_commands(ui.ctx(), commands, busy);
        actions
    }

    /// Display-only fixture support; this never starts a worker or opens a file.
    pub fn apply_fixture(&mut self, value: &serde_json::Value) {
        if let Ok(report) = serde_json::from_value::<HealthReport>(value.clone()) {
            self.accept_report(report);
            if value["show_details"] == true {
                self.focused = self
                    .report
                    .as_ref()
                    .and_then(|report| report.rows.first())
                    .map(|row| row.path.clone());
                self.show_details = self.focused.is_some();
            }
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        settings: &Settings,
        queue: &[MediaItem],
        busy: bool,
        selection: Option<&crate::model::SelectedSources>,
        batches: &[SavedBatch],
    ) -> Vec<HealthAction> {
        let mut actions = Vec::new();
        self.recovery_buttons_visible = [false; 2];
        self.recovery_panel_rects = None;
        ui.visuals_mut().override_text_color = Some(crate::themes::current(ui.ctx()).text);

        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Source")
                        .strong()
                        .color(crate::themes::current(ui.ctx()).accent),
                );
                if ui
                    .add_enabled(!busy, egui::Button::new("Choose Folders…"))
                    .clicked()
                {
                    actions.push(HealthAction::BrowseSourceFolder);
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Choose Video Files..."))
                    .clicked()
                {
                    actions.push(HealthAction::BrowseSourceFile);
                }
            });
            if settings.source.trim().is_empty() {
                muted(ui, "Choose a source folder or video files to begin.");
            }
            if let Some(sources) = selection {
                crate::ui_help::selected_sources(ui, sources);
            } else {
                ui.add(
                    egui::Label::new(RichText::new(&settings.source).small().monospace()).wrap(),
                );
            }
            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!busy && !settings.work.trim().is_empty(), egui::Button::new("Review Saved Recoveries")).clicked() {
                    actions.push(HealthAction::LoadRecoveries);
                }
                if ui.add_enabled(!busy && !settings.source.trim().is_empty(), egui::Button::new(RichText::new("Full Integrity Scan").strong().color(crate::themes::current(ui.ctx()).accent)))
                    .on_hover_text("Read and decode the selected video or the videos beneath the selected folder. A full scan can take hours for a large library. Stop cancels the check. Pause active downloads first. This does not move, repair or replace originals. The normal compression scan reads metadata only; full decoding checks readable streams, but does not verify torrent pieces.")
                    .clicked() { actions.push(HealthAction::Scan); }
                muted(ui, "Decode picture and sound; Stop cancels.");
            });
        });

        if let Some(report) = &self.report {
            if let Some(warning) = &report.recovery_warning {
                ui.add(
                    egui::Label::new(
                        RichText::new(warning).color(crate::themes::current(ui.ctx()).warning),
                    )
                    .wrap(),
                );
            }
            let order = self.review_order.get(
                self.presentation_revision,
                &report.rows,
                &self.hidden,
                settings,
                self.table.sort,
            );
            let all_rows: Vec<_> = order.iter().map(|&i| &report.rows[i]).collect();
            let mut counts = [0; 3];
            let mut scoped_ready = 0;
            for row in &all_rows {
                match RecoveryGroup::for_row(row) {
                    RecoveryGroup::ReadyToReview => {
                        counts[0] += 1;
                        if self
                            .review_scope
                            .as_ref()
                            .is_some_and(|scope| scope.contains(&row.path))
                        {
                            scoped_ready += 1;
                        }
                    }
                    RecoveryGroup::NeedsAction => counts[1] += 1,
                    RecoveryGroup::Resolved => counts[2] += 1,
                    RecoveryGroup::All => unreachable!(),
                }
            }
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let before = self.group;
                    for (group, label, count) in [
                        (RecoveryGroup::All, "All", all_rows.len()),
                        (RecoveryGroup::ReadyToReview, "Ready to Review", counts[0]),
                        (RecoveryGroup::NeedsAction, "Needs Action", counts[1]),
                        (RecoveryGroup::Resolved, "Resolved", counts[2]),
                    ] {
                        let caption = if group == RecoveryGroup::ReadyToReview
                            && self.review_scope.is_some()
                        {
                            format!("{label} ({scoped_ready} of {count})")
                        } else {
                            format!("{label} ({count})")
                        };
                        ui.selectable_value(&mut self.group, group, caption);
                    }
                    if before != self.group {
                        self.presentation_revision = self.presentation_revision.wrapping_add(1);
                        self.focused = all_rows
                            .iter()
                            .copied()
                            .find(|row| self.group.visible(row, self.review_scope.as_ref()))
                            .map(|row| row.path.clone());
                        self.reveal_focus = true;
                    }
                    if self.group == RecoveryGroup::ReadyToReview
                        && self.review_scope.is_some()
                        && ui.button("Show All Recovered Copies").clicked()
                    {
                        self.review_scope = None;
                        self.reveal_focus = true;
                        self.presentation_revision = self.presentation_revision.wrapping_add(1);
                    }
                });
            });
            let mut rows: Vec<_> = all_rows
                .iter()
                .copied()
                .filter(|row| self.group.visible(row, self.review_scope.as_ref()))
                .collect();
            let selected: Vec<_> = rows
                .iter()
                .copied()
                .filter(|row| self.selected.contains(&row.path))
                .collect();
            let review = review_row(&rows, &selected, self.focused.as_deref());
            let review_sources = if selected.is_empty() {
                &rows
            } else {
                &selected
            };
            let recovered: Vec<_> = review_sources
                .iter()
                .copied()
                .filter(|row| RecoveryGroup::ReadyToReview.includes(row))
                .collect();
            let mut review_request = None;
            card(ui, |ui| {
                let recoverable: Vec<_> = selected
                    .iter()
                    .copied()
                    .filter(|row| row.can_auto_recover())
                    .collect();
                ui.horizontal_wrapped(|ui| {
                    let excluded:Vec<_>=selected.iter().filter(|row|is_avoided(settings,&row.path)).map(|row|row.path.clone()).collect();
                    if !excluded.is_empty(){
                        ui.colored_label(crate::themes::current(ui.ctx()).warning,format!("{} of {} excluded from compression",excluded.len(),selected.len()));
                        if ui.add_enabled(!busy,egui::Button::new("Allow Compression Again")).clicked(){
                            actions.push(HealthAction::AllowSelected(excluded.clone()));
                        }
                    }
                    let show_retry = retry_compression_button(ui, &selected, batches, busy, &mut actions).is_some();
                    let show_compress = compress_originals_button(ui, &selected, settings, batches, busy, &mut actions).is_some();
                    if let Some(&first) = recovered.first()
                        && (self.group != RecoveryGroup::ReadyToReview ||
                            (self.review_scope.is_none() && !selected.is_empty() && recovered.len() < rows.len()))
                        && ui.add_enabled(!busy, egui::Button::new(format!("Review Recovered Copies ({})", recovered.len())))
                            .on_hover_text("Compare the recovered copies with their originals and approve replacements individually.")
                            .clicked()
                    {
                        review_request = Some(first);
                    }
                    let palette = crate::themes::current(ui.ctx());
                    let enabled = !busy && !recoverable.is_empty();
                    let button = egui::Button::new(RichText::new(format!("Recover Selected ({})", recoverable.len())).color(if enabled { palette.on_accent } else { palette.muted }))
                        .fill(if enabled { palette.accent } else { palette.button_disabled });
                    if !recoverable.is_empty()
                        && ui.add_enabled(enabled, button)
                            .on_hover_text("Try container repair, then salvage if needed. Apply Compression settings to the validated copies before review.").clicked()
                    {
                        actions.push(HealthAction::RecoverSelected(recoverable.iter().copied().cloned().collect()));
                    }
                    let compression_rows: Vec<_> = if selected.is_empty() {
                        review.into_iter().collect()
                    } else { selected.clone() };
                    compress_recoveries_button(ui, &compression_rows, settings, busy, &mut actions);
                    if !selected.is_empty() {
                        ui.label(format!("{} selected", selected.len()));
                        if excluded.is_empty() && !show_retry && !show_compress && recovered.is_empty()
                            && !busy && let Some(reason) = automatic_recovery_disabled_reason(&selected, false)
                        {
                            muted(ui, reason);
                        }
                    }
                });
                if busy {
                    muted(ui, active_recovery_label(self.active_recovery));
                } else if selected.is_empty() && rows.iter().any(|row| row.can_auto_recover()) {
                    muted(ui, "Select videos in the queue to recover them.");
                }
                if matches!(self.group, RecoveryGroup::All | RecoveryGroup::NeedsAction) {
                    for (drive, members) in unavailable_source_groups(all_rows.iter().copied()) {
                        if ui.add_enabled(!busy && !settings.work.trim().is_empty(), egui::Button::new(format!("Recheck {drive} ({})", members.len())))
                            .on_hover_text("Reconnect this location, then recheck its unavailable originals together.").clicked()
                        {
                            actions.push(HealthAction::RecheckUnavailable(members.into_iter()
                                .map(|row| MediaItem { path: row.path.clone(), size_bytes: row.size_bytes, duration_seconds: row.duration_seconds, ..Default::default() }).collect()));
                        }
                    }
                }
                egui::CollapsingHeader::new("Advanced Recovery")
                    .id_salt("manual-recovery-methods")
                    .show(ui, |ui| {
                        let (visible, rects) = recovery_cards(
                            ui,
                            &selected,
                            review,
                            busy,
                            &mut self.conceal_short_gaps,
                            &mut actions,
                        );
                        self.recovery_buttons_visible = visible;
                        self.recovery_panel_rects = Some(rects);
                    });
            });
            if let Some(row) = review_request {
                self.group = RecoveryGroup::ReadyToReview;
                self.presentation_revision = self.presentation_revision.wrapping_add(1);
                self.focused = Some(row.path.clone());
                self.reveal_focus = true;
                self.review_scope = (!selected.is_empty())
                    .then(|| recovered.iter().map(|row| row.path.clone()).collect());
                rows.retain(|row| self.group.visible(row, self.review_scope.as_ref()));
                ui.ctx().request_repaint();
            }
            let review = review_row(&rows, &selected, self.focused.as_deref());
            card(ui, |ui| {
                let mut review = review.or_else(|| rows.first().copied());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Review Result").strong().color(crate::themes::current(ui.ctx()).accent));
                    if rows.len() > 1 {
                        let index = review.and_then(|row| rows.iter().position(|item| item.path == row.path)).unwrap_or(0);
                        let index = recovery_navigation(
                            ui, index, rows.len(), self.replacement_review.is_some() || self.backup_removal.is_some(),
                        );
                        review = Some(rows[index]);
                    }
                    if let Some(row) = review && self.focused.as_ref() != Some(&row.path) {
                        self.focused = Some(row.path.clone());
                        self.reveal_focus = true;
                    }
                    if ui.add_enabled(review.is_some(),egui::Button::new("Integrity Details")).on_disabled_hover_text("Select or focus a result in the queue to inspect its recovery history and decode coverage.").clicked() {
                        self.focused=review.map(|row|row.path.clone());self.show_details=true;
                    }
                    open_report_button(ui, &self.row_indices, review, &mut actions);
                });
                if let Some(row) = review {
                    ui.label(result_summary(row));
                    if let Some(note) = &row.recovery_compression_note {
                        ui.add(
                            egui::Label::new(
                                RichText::new(note).color(crate::themes::current(ui.ctx()).warning),
                            )
                            .wrap(),
                        );
                        if let Some(earlier) = row.recorded_compressed_recovery() {
                            ui.horizontal_wrapped(|ui| {
                                muted(ui, &format!("Earlier copy · {}", earlier.profile_label()));
                                if ui.button("Open Earlier Copy").clicked() {
                                    actions
                                        .push(HealthAction::Open(earlier.pair.output_path.clone()));
                                }
                            });
                        }
                    }
                } else {
                    muted(
                        ui,
                        "Select or focus a result in the queue to review its original and recovered output.",
                    );
                }
                if selected
                    .iter()
                    .any(|row| review.is_none_or(|focused| row.path != focused.path))
                {
                    muted(
                        ui,
                        "Review shows the highlighted video. Batch actions use the checkboxes.",
                    );
                }
                ui.add_space(8.0);
                review_cards(ui, review, &mut actions);
                if let Some(row) = review {
                    if let Some(repair) = &row.frame_repair {
                        ui.label(format!(
                            "{} AI-generated frame(s) across {} gap(s).",
                            repair.generated_count(),
                            repair.gaps.len()
                        ));
                        let before = if repair.before == row.path {
                            row.original_backup.as_ref().unwrap_or(&repair.before)
                        } else {
                            &repair.before
                        };
                        let pair = recorded_path(Some(before)).zip(
                            validated_recovery_output(row)
                                .and_then(|path| recorded_path(Some(path))),
                        );
                        if ui
                            .add_enabled(
                                !busy && pair.is_some(),
                                egui::Button::new("Preview AI Frame Repair"),
                            )
                            .clicked()
                            && let Some((before, after)) = pair
                        {
                            self.frame_preview = GapPreview::new(
                                before.to_owned(),
                                after.to_owned(),
                                repair.clone(),
                            );
                        }
                    } else if row.approved_replacement.is_none() && !row.recovery_blocked() {
                        if row.short_gap_candidates > 0 {
                            ui.label(format!(
                                "{} short picture gap(s) detected.",
                                row.short_gap_candidates
                            ));
                        }
                        if ui.add_enabled(!busy && !settings.work.trim().is_empty(),egui::Button::new("Fill Short Video Gaps"))
                            .on_hover_text("Check the focused video and create a separate copy with AI frames in eligible one-to-three-frame gaps.").clicked()
                        {
                            actions.push(HealthAction::FillShortVideoGaps(row.clone()));
                        }
                    }
                    if let Some(note) = &row.frame_repair_note {
                        muted(ui, note);
                    }
                    if row.source_missing()
                        && ui
                            .add_enabled(!busy, egui::Button::new("Locate File…"))
                            .clicked()
                    {
                        actions.push(HealthAction::LocateSource(row.path.clone()));
                    }
                    if let Some(target) = &row.approved_replacement {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Open Replacement").clicked() {
                                actions.push(HealthAction::Open(target.clone()));
                            }
                            if let Some(folder) =
                                row.original_backup.as_ref().and_then(|path| path.parent())
                            {
                                if ui.button("Open Original Backup Location").clicked() {
                                    actions.push(HealthAction::Open(folder.to_owned()));
                                }
                                if ui
                                    .add_enabled(
                                        !busy,
                                        egui::Button::new("Remove Original Backup…"),
                                    )
                                    .clicked()
                                {
                                    self.backup_removal = Some(row.clone());
                                }
                            }
                        });
                    } else if let Some(output) = validated_output(row) {
                        if row.reviewed_recovery_pair(output).is_some() {
                            if ui
                                .add_enabled(
                                    !busy,
                                    egui::Button::new("Review & Replace Original…").selected(true),
                                )
                                .clicked()
                            {
                                self.replacement_review = Some((row.clone(), output.to_owned()));
                                self.replacement_remove_backup = false;
                            }
                        } else if ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    if row.status == crate::health::RECOVERY_RECORD_PENDING {
                                        "Retry Saving Recovery Record"
                                    } else {
                                        "Validate Copy for Replacement"
                                    },
                                ),
                            )
                            .clicked()
                        {
                            actions.push(HealthAction::VerifyRecovery {
                                row: row.clone(),
                                output: output.to_owned(),
                            });
                        }
                    }
                    let older: Vec<_> = report
                        .retained_backup_rows
                        .iter()
                        .filter(|older| {
                            path_key(&older.path) == path_key(&row.path)
                                && older.original_backup.is_some()
                        })
                        .collect();
                    if !older.is_empty() {
                        egui::CollapsingHeader::new(format!(
                            "Earlier original backups ({})",
                            older.len()
                        ))
                        .id_salt(("older-backups", &row.path))
                        .show(ui, |ui| {
                            for item in older {
                                if let Some(path) = &item.original_backup {
                                    ui.add(egui::Label::new(path.display().to_string()).wrap());
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.button("Open Backup").clicked() {
                                            actions.push(HealthAction::Open(path.clone()));
                                        }
                                        if let Some(folder) = path.parent()
                                            && ui.button("Open Location").clicked()
                                        {
                                            actions.push(HealthAction::Open(folder.to_owned()));
                                        }
                                        if ui
                                            .add_enabled(!busy, egui::Button::new("Remove Backup…"))
                                            .clicked()
                                        {
                                            self.backup_removal = Some(item.clone());
                                        }
                                    });
                                }
                            }
                        });
                    }
                }
            });
        } else {
            card(ui, |ui| {
                ui.label(
                    RichText::new("No integrity results yet")
                        .strong()
                        .color(crate::themes::current(ui.ctx()).accent),
                );
                if !queue.is_empty() {
                    ui.label(format!(
                        "{} videos are listed. Picture and sound have not been fully checked.",
                        queue.len()
                    ));
                }
                muted(
                    ui,
                    "Run Full Integrity Scan to check readable video and audio. Each completed or stopped operation writes a local report.",
                );
            });
        }
        egui::CollapsingHeader::new("Recovery Limitations").id_salt("integrity-recovery-limitations").default_open(false).show(ui,|ui| {
            ui.label("Container repair copies readable packets. Salvage re-encodes readable picture and sound. Neither recreates missing original bytes.");
            ui.label("For incomplete torrents, use the torrent client's force recheck and finish downloading to recover missing pieces. A matching size or a clean decode does not verify torrent completeness.");
            muted(ui,"Short-gap concealment can repeat frames or insert silence within strictly bounded, measured gaps. It does not reconstruct missing content or pad an unverified tail.");
        });
        if let Some((row, output)) = self.replacement_review.as_ref() {
            let dialog = replacement_dialog(
                ui.ctx(),
                row,
                output,
                &mut self.replacement_remove_backup,
                busy,
                &mut actions,
            );
            let (approve, review_later) = &dialog.inner;
            if approve.clicked() {
                actions.push(HealthAction::ApproveReplacement {
                    row: row.clone(),
                    output: output.clone(),
                    remove_backup: self.replacement_remove_backup,
                });
            }
            if review_later.clicked() {
                actions.push(HealthAction::DeferReplacement);
            }
            if approve.clicked() || review_later.clicked() || dialog.should_close() {
                self.replacement_review = None;
            }
        }
        if let Some(row) = self.backup_removal.as_ref() {
            let dialog = remove_backup_dialog(ui.ctx(), row, busy);
            let (remove, keep) = &dialog.inner;
            if remove.clicked() {
                actions.push(HealthAction::RemoveOriginalBackup(row.clone()));
            }
            if remove.clicked() || keep.clicked() || dialog.should_close() {
                self.backup_removal = None;
            }
        }
        if self
            .frame_preview
            .as_mut()
            .is_some_and(|preview| preview.show(ui.ctx()))
        {
            self.close_frame_preview();
        }
        actions
    }

    pub(crate) fn close_frame_preview(&mut self) {
        self.frame_preview = None;
    }

    pub(crate) fn frame_preview_open(&self) -> bool {
        self.frame_preview.is_some()
    }

    pub fn show_actions(
        &mut self,
        ui: &mut egui::Ui,
        settings: &Settings,
        busy: bool,
        batches: &[SavedBatch],
    ) -> Vec<HealthAction> {
        let mut actions = Vec::new();
        let mut remove = Vec::new();
        let mut commands = ViewCommands::default();
        let Some(report) = &self.report else {
            return actions;
        };
        let rows = report.rows.iter().filter(|row| {
            !self.hidden.contains(&row.path) && self.group.visible(row, self.review_scope.as_ref())
        });
        let count = rows.clone().count();
        let selected_count = rows.filter(|row| self.selected.contains(&row.path)).count();
        let title = if selected_count == 0 {
            "Actions".into()
        } else {
            format!("Selected Actions ({selected_count})")
        };
        ui.horizontal_wrapped(|ui| {
            let controls =
            egui::containers::menu::MenuButton::from_button(egui::Button::new(title).truncate())
                .ui(ui, |ui| {
                    let context = ResultContext {
                        single: None,
                        report,
                        row_indices: &self.row_indices,
                        hidden: &self.hidden,
                        group: self.group,
                        review_scope: self.review_scope.as_ref(),
                        settings,
                        busy,
                        can_undo: self.removal_undo.is_some(),
                        batches,
                    };
                    let selection = MenuSelection {
                        selected: &mut self.selected,
                        focused: &mut self.focused,
                        show_details: &mut self.show_details,
                        conceal: &mut self.conceal_short_gaps,
                    };
                    result_menu(
                        ui,
                        context,
                        selection,
                        &mut actions,
                        &mut remove,
                        &mut commands,
                    );
                });
            controls.0.on_hover_text(format!("{count} results; {selected_count} selected. Selection, review and queue management. Recovery controls are on the Integrity & Repair page."));
            self.table.first_column_button(ui);
        });
        self.remove_from_view(&remove, busy);
        self.apply_view_commands(ui.ctx(), commands, busy);
        if let Some(notice) = &self.removal_notice {
            ui.weak(notice);
        }
        actions
    }

    pub fn show_results(
        &mut self,
        ui: &mut egui::Ui,
        settings: &Settings,
        busy: bool,
        with_actions: bool,
        batches: &[SavedBatch],
    ) -> Vec<HealthAction> {
        self.context_target = None;
        let mut actions = if with_actions {
            self.show_actions(ui, settings, busy, batches)
        } else {
            Vec::new()
        };
        let mut remove = Vec::new();
        let mut commands = ViewCommands::default();

        let Some(report) = &self.report else {
            ui.label(
                RichText::new("No integrity results yet")
                    .color(crate::themes::current(ui.ctx()).muted),
            );
            return actions;
        };

        ui.vertical(|ui| {
            let order: Vec<_> = self.review_order.get(
                self.presentation_revision, &report.rows, &self.hidden, settings, self.table.sort,
            ).iter().copied().filter(|&i| self.group.visible(&report.rows[i], self.review_scope.as_ref())).collect();
            if std::mem::take(&mut self.reveal_focus)
                && let Some(position) = order.iter().position(|&i| self.focused.as_ref() == Some(&report.rows[i].path))
            {
                self.table.reveal_row(position);
            }
            if order.is_empty() {
                self.table.visible_rows = 0;
                ui.weak("No videos in this group.");
                return;
            }
            let checked = order.iter().filter(|&&index| self.selected.contains(&report.rows[index].path)).count();
            let columns=[crate::ui_table::Column::select_all(ui,"Select",checked,order.len()),crate::ui_table::Column::new("Name",260.0,120.0,2.0),crate::ui_table::Column::new("Size",100.0,70.0,0.0),crate::ui_table::Column::new("Status",230.0,120.0,1.0),crate::ui_table::Column::new("Recovery Attempts",320.0,160.0,1.0),crate::ui_table::Column::new("Decode Coverage",200.0,130.0,1.0),crate::ui_table::Column::new("Compression",105.0,80.0,0.0)];
            let compact=ui.available_width()<ui.text_style_height(&egui::TextStyle::Body)*65.0;
            let (key,visible)=if compact {("integrity-compact",&columns[..4])} else {("integrity-results",&columns[..])};
            let selection_change = crate::ui_table::show(ui,key,visible,&mut self.table,order.len(),|ui,column| {
                order.iter().map(|index| {
                    let row=&report.rows[*index];
                    let text=match column {1=>row.path.file_name().unwrap_or(row.path.as_os_str()).to_string_lossy().into_owned(),2=>bytes(row.size_bytes),3=>display_status(row).to_owned(),4=>attempt_summary(row),_=>String::new()};
                    crate::ui_table::text_width(ui,&text)
                }).fold([65.0_f32,120.0,70.0,120.0,160.0,200.0,105.0][column],f32::max)
            },|ui,index,column| {
                        let row=&report.rows[order[index]];
                        let context_response=match column {
                        0=>{
                        let mut checked = self.selected.contains(&row.path);
                        let response=ui.add(Checkbox::new(&mut checked, ""));
                        response.widget_info(||egui::WidgetInfo::selected(egui::WidgetType::Checkbox,response.enabled(),checked,format!("Select {}",row.path.file_name().unwrap_or(row.path.as_os_str()).to_string_lossy())));
                        if response.changed() {
                            if checked {
                                self.selected.insert(row.path.clone());
                                self.focused = Some(row.path.clone());
                            } else { self.selected.remove(&row.path); }
                        }
                        Some(response)
                        },
                        1=>{
                        let label = row.path.file_name().unwrap_or(row.path.as_os_str()).to_string_lossy();
                        let response=crate::ui_table::filename_cell(ui,self.focused.as_ref() == Some(&row.path), label.as_ref(),&row.path);
                        if self.context_target.is_none() && ui.clip_rect().contains(response.rect.center()) {self.context_target=Some(response.rect.center());}
                        if response.clicked() {
                            self.focused = Some(row.path.clone());
                        }
                        if response.double_clicked() {self.show_details=true;}
                        Some(response)
                        },
                        2=>Some(ui.add(egui::Label::new(bytes(row.size_bytes)).sense(egui::Sense::click()))),
                        3=>Some(ui.add(egui::Label::new(RichText::new(display_status(row)).color(status_colour(row,ui))).sense(egui::Sense::click())).on_hover_text(result_summary(row))),
                        4=>Some(ui.add(egui::Label::new(attempt_summary(row)).sense(egui::Sense::click())).on_hover_text("The two recovery methods have independent attempt states. Unknown means that an older report did not record the attempt history. Open Integrity Details for each method's evidence.")),
                        5=>Some(coverage_bar(ui,row)),
                        _=>{
                        let text=if is_avoided(settings, &row.path) {RichText::new("Avoided").strong().color(crate::themes::current(ui.ctx()).accent)}
                        else {RichText::new("Allowed").color(crate::themes::current(ui.ctx()).muted)};
                        Some(ui.add(egui::Label::new(text).sense(egui::Sense::click())))
                        }
                    };
                    if let Some(response)=context_response
                        && let Some(popup)=response.context_menu(|ui| {
                            select_for_context(&mut self.selected,&row.path,order.iter().map(|&i|&report.rows[i].path));
                            self.focused=Some(row.path.clone());
                            let context=ResultContext{single:None,report,row_indices:&self.row_indices,hidden:&self.hidden,group:self.group,review_scope:self.review_scope.as_ref(),settings,busy,batches,can_undo:self.removal_undo.is_some()};
                            let selection=MenuSelection{selected:&mut self.selected,focused:&mut self.focused,show_details:&mut self.show_details,conceal:&mut self.conceal_short_gaps};
                            result_menu(ui,context,selection,&mut actions,&mut remove,&mut commands);
                        }) {self.context_opened=true;self.context_rect=Some(popup.response.rect);}
            });
            if let Some(check_all) = selection_change {
                for index in order {
                    let path = &report.rows[index].path;
                    if check_all {
                        self.selected.insert(path.clone());
                    } else {
                        self.selected.remove(path);
                    }
                }
                ui.ctx().request_repaint();
            }
        });

        self.remove_from_view(&remove, busy);
        self.apply_view_commands(ui.ctx(), commands, busy);
        actions
    }
    /// Render independently of the selected queue view or its collapsed state.
    pub fn show_details_window(&mut self, ctx: &egui::Context) -> Vec<HealthAction> {
        let mut actions = Vec::new();
        let Some(report) = &self.report else {
            return actions;
        };
        if self.show_details
            && let Some(row) = self
                .focused
                .as_ref()
                .and_then(|path| report.rows.iter().find(|row| &row.path == path))
        {
            let viewport = ctx.content_rect();
            let shown = egui::Window::new("Integrity Details")
                .id(egui::Id::new("integrity-details"))
                .open(&mut self.show_details)
                .default_width(620.0)
                .max_width((viewport.width() - 40.0).max(180.0))
                .max_height((viewport.height() - 60.0).max(120.0))
                .resizable(true)
                .vscroll(true)
                .show(ctx, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(row.path.display().to_string()).monospace())
                            .wrap(),
                    );
                    ui.label(
                        RichText::new(display_status(row))
                            .strong()
                            .color(status_colour(row, ui)),
                    );
                    ui.label(result_summary(row));
                    ui.add_space(8.0);
                    attempt_details(ui, "Container Repair", &row.container_repair);
                    attempt_details(ui, "Salvage Playable Content", &row.salvage);
                    ui.add_space(8.0);
                    let _ = coverage_bar(ui, row);
                    ui.horizontal_wrapped(|ui| {
                        if row.duration_seconds > 0.0 {
                            muted(
                                ui,
                                &format!("Original duration: {}", duration(row.duration_seconds)),
                            );
                        }
                        if row.stream_count > 0 {
                            muted(ui, &format!("Original streams: {}", row.stream_count));
                        }
                        let stage = if row.compressed_recovery().is_some() {
                            "Recovery before compression"
                        } else {
                            "Validated output"
                        };
                        if validated_recovery_output(row).is_some()
                            && row.output_duration_seconds > 0.0
                        {
                            muted(
                                ui,
                                &format!(
                                    "{stage} duration: {}",
                                    duration(row.output_duration_seconds)
                                ),
                            );
                        }
                        if validated_recovery_output(row).is_some() && row.output_stream_count > 0 {
                            muted(ui, &format!("{stage} streams: {}", row.output_stream_count));
                        }
                    });
                    ui.add_space(8.0);
                    review_cards(ui, Some(row), &mut actions);
                    egui::CollapsingHeader::new("Technical Details")
                        .id_salt("integrity-result-technical-details")
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(&row.details).wrap());
                            technical_attempt(ui, "Container Repair", &row.container_repair);
                            technical_attempt(ui, "Salvage", &row.salvage);
                        });
                });
            if let Some(shown) = shown {
                ctx.data_mut(|data| {
                    data.insert_temp(
                        egui::Id::new("integrity-details-fits"),
                        viewport.expand(1.0).contains_rect(shown.response.rect),
                    );
                    data.insert_temp(egui::Id::new("integrity-details-rect"), shown.response.rect);
                });
            }
        }
        actions
    }
}

fn attempt(row: &HealthRow, kind: RecoveryKind) -> &AttemptRecord {
    match kind {
        RecoveryKind::ContainerRepair => &row.container_repair,
        RecoveryKind::Salvage => &row.salvage,
    }
}
fn attempt_mut(row: &mut HealthRow, kind: RecoveryKind) -> &mut AttemptRecord {
    match kind {
        RecoveryKind::ContainerRepair => &mut row.container_repair,
        RecoveryKind::Salvage => &mut row.salvage,
    }
}
fn parse_recovery_kind(value: Option<&str>) -> Option<RecoveryKind> {
    match value {
        Some("ContainerRepair") => Some(RecoveryKind::ContainerRepair),
        Some("Salvage") => Some(RecoveryKind::Salvage),
        _ => None,
    }
}
fn active_recovery_label(kind: Option<RecoveryKind>) -> &'static str {
    match kind {
        Some(RecoveryKind::ContainerRepair) => "Container Repair Running",
        Some(RecoveryKind::Salvage) => "Salvage Running",
        None => "Operation In Progress",
    }
}
fn empty_unknown(record: &AttemptRecord) -> bool {
    record.state == AttemptState::Unknown
        && record.started_unix_seconds.is_none()
        && record.finished_unix_seconds.is_none()
        && record.details.is_empty()
        && record.validated_output_path.is_none()
        && record.unverified_output_path.is_none()
}
fn merge_attempt(previous: &AttemptRecord, incoming: &mut AttemptRecord) {
    // Old reports lack attempt metadata. Never turn a temporary queued/running
    // marker into durable history when a cancelled row was never attempted.
    if empty_unknown(incoming)
        && !matches!(
            previous.state,
            AttemptState::Queued | AttemptState::InProgress
        )
    {
        *incoming = previous.clone();
    } else if incoming.validated_output_path.is_none()
        && matches!(
            incoming.state,
            AttemptState::Failed
                | AttemptState::Stopped
                | AttemptState::InProgress
                | AttemptState::Queued
        )
    {
        incoming.validated_output_path = previous.validated_output_path.clone();
    }
}
fn merge_recovery_row(previous: &mut HealthRow, mut incoming: HealthRow) -> Option<PathBuf> {
    // Decide which result this report actually brought before merging attempt
    // history. An older result may live in a different trusted job store.
    let current_output = validated_recovery_output(&incoming).map(Path::to_owned);
    if current_output.is_none() && incoming.recovery_work.is_none() {
        incoming.recovery_work = previous.recovery_work.clone();
    }
    // Retained evidence must keep the original path spelling from its verified pair.
    if incoming.recovery_pair.is_none() {
        incoming.path = previous.path.clone();
    }
    let changed_path =
        (incoming.path.as_os_str() != previous.path.as_os_str()).then(|| previous.path.clone());
    merge_attempt(&previous.container_repair, &mut incoming.container_repair);
    merge_attempt(&previous.salvage, &mut incoming.salvage);
    if incoming.output_path.is_none() {
        incoming.output_path = current_output.clone();
    }
    if let Some(path) = validated_recovery_output(previous)
        && (incoming.output_path.is_none() || current_output.as_deref() == Some(path))
    {
        if incoming.output_path.is_none() || previous.recovery_work.is_some() {
            incoming.recovery_work = previous.recovery_work.clone();
        }
        incoming.output_path = Some(path.into());
        if incoming.recovery_pair.is_none()
            && incoming.approved_replacement.is_none()
            && incoming.status != crate::health::RECOVERY_RECORD_PENDING
            && previous.output_path.as_deref() == Some(path)
        {
            incoming.recovery_pair = previous.recovery_pair.clone();
            incoming.approved_replacement = previous.approved_replacement.clone();
            incoming.original_backup = previous.original_backup.clone();
            incoming.original_backup_removed = previous.original_backup_removed;
            incoming.recovery_batch = previous.recovery_batch.clone();
            incoming.output_duration_seconds = previous.output_duration_seconds;
            incoming.output_stream_count = previous.output_stream_count;
            incoming.concealed_ranges = previous.concealed_ranges.clone();
            incoming.short_gap_candidates = previous.short_gap_candidates;
            incoming.frame_repair = previous.frame_repair.clone();
            incoming.compressed_recovery = previous.compressed_recovery.clone();
            incoming.recovery_compression_note = previous.recovery_compression_note.clone();
        }
    }
    *previous = incoming;
    changed_path
}

fn retarget_view_path(
    previous: &Path,
    current: &Path,
    selected: &mut BTreeSet<PathBuf>,
    hidden: &mut BTreeSet<PathBuf>,
    focused: &mut Option<PathBuf>,
    review_scope: Option<&mut BTreeSet<PathBuf>>,
) {
    for paths in [selected, hidden].into_iter().chain(review_scope) {
        if paths.remove(previous) {
            paths.insert(current.to_owned());
        }
    }
    if focused.as_deref() == Some(previous) {
        *focused = Some(current.to_owned());
    }
}

/// The worker assigns generic output_path only after successful validation,
/// including in old reports. A later failure does not revoke that history.
/// Inconsistent imported data explicitly marking the same path unverified is
/// rejected rather than presenting that leftover as a validated copy.
fn validated_output(row: &HealthRow) -> Option<&Path> {
    if row.recovery_compression_note.is_some() {
        return None;
    }
    row.compressed_recovery()
        .map(|receipt| receipt.pair.output_path.as_path())
        .or_else(|| validated_recovery_output(row))
}

fn validated_recovery_output(row: &HealthRow) -> Option<&Path> {
    let records = [&row.container_repair, &row.salvage];
    let unverified = |path: &Path| {
        records
            .iter()
            .any(|record| record.unverified_output_path.as_deref() == Some(path))
    };
    if let Some(path) = row.output_path.as_deref()
        && !unverified(path)
    {
        return Some(path);
    }
    [
        row.salvage.validated_output_path.as_deref(),
        row.container_repair.validated_output_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|path| !unverified(path))
}
fn replacement_dialog(
    ctx: &egui::Context,
    row: &HealthRow,
    output: &Path,
    remove_backup: &mut bool,
    busy: bool,
    actions: &mut Vec<HealthAction>,
) -> egui::ModalResponse<(egui::Response, egui::Response)> {
    let screen = ctx.content_rect();
    egui::Modal::new(egui::Id::new("approve-recovered-replacement")).show(ctx, |ui| {
        ui.set_width((screen.width() - 48.0).clamp(80.0, 620.0));
        let line = ui.spacing().interact_size.y.max(ui.text_style_height(&egui::TextStyle::Heading));
        let margin = 48.0 + 4.0 * line + 6.0 * ui.spacing().item_spacing.y;
        egui::ScrollArea::vertical().id_salt("recovery-confirm-details").min_scrolled_height(0.0)
            .max_height((screen.height() - margin).max(line)).show(ui, |ui| {
                ui.heading("Replace with the reviewed copy?");
                ui.label("EncBy will verify the recovered video at its destination.");
                ui.label("The recovered video may contain missing or concealed content.");
                ui.add(egui::Label::new(format!("Original · {} · {:.1}s · {} bytes", row.path.display(), row.duration_seconds, row.size_bytes)).wrap());
                if let Some(pair) = row.reviewed_recovery_pair(output) {
                    if let Some(receipt) = row.compressed_recovery() {
                        ui.label(format!("Compression profile · {}", receipt.profile_label()));
                    }
                    ui.add(egui::Label::new(format!("Reviewed copy · {} · {} bytes", output.display(), pair.output_length)).wrap());
                    ui.add(egui::Label::new(format!("Destination · {}", pair.target_path.display())).wrap());
                }
                if !row.concealed_ranges.is_empty() {
                    ui.label(format!("{} measured gaps were eligible for concealment.", row.concealed_ranges.len()));
                }
                if let Some(repair) = &row.frame_repair {
                    ui.label(format!("This copy includes {} AI-generated pictures across {} short gap(s).",repair.generated_count(),repair.gaps.len()));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open Original").clicked() { actions.push(HealthAction::Open(row.path.clone())); }
                    if ui.button("Open Recovered Copy").clicked() { actions.push(HealthAction::Open(output.to_owned())); }
                });
            });
        ui.separator();
        ui.add_enabled(!busy, Checkbox::new(remove_backup, "Remove original backup after verification"))
            .on_hover_text("This permanently deletes the original backup after checking the replacement.");
        ui.horizontal_wrapped(|ui| {
            let label = if *remove_backup { "Replace and Remove Backup" } else { "I Reviewed It. Replace Original" };
            let approve = ui.add_enabled(!busy, egui::Button::new(label).wrap());
            let review_later = ui.add_enabled(!busy, egui::Button::new("Save & Review Later").wrap())
                .on_hover_text("Close this review. Open Review Saved Recoveries when you are ready to compare the copy again.");
            (approve, review_later)
        }).inner
    })
}

fn remove_backup_dialog(
    ctx: &egui::Context,
    row: &HealthRow,
    busy: bool,
) -> egui::ModalResponse<(egui::Response, egui::Response)> {
    let screen = ctx.content_rect();
    egui::Modal::new(egui::Id::new("remove-recovery-original-backup")).show(ctx, |ui| {
        ui.set_width((screen.width() - 48.0).clamp(80.0, 620.0));
        let line = ui.spacing().interact_size.y.max(ui.text_style_height(&egui::TextStyle::Heading));
        let margin = 48.0 + 2.0 * line + 4.0 * ui.spacing().item_spacing.y;
        egui::ScrollArea::vertical().min_scrolled_height(0.0)
            .max_height((screen.height() - margin).max(line)).show(ui, |ui| {
                ui.heading("Remove this original backup?");
                ui.label("EncBy will verify the replacement, then permanently delete the original backup.");
                if let Some(backup) = &row.original_backup {
                    ui.add(egui::Label::new(backup.display().to_string()).wrap());
                }
            });
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            let keep = ui.button("Keep Backup");
            let remove = ui.add_enabled(!busy && row.original_backup.is_some(),
                egui::Button::new("Remove Original Backup").wrap());
            (remove, keep)
        }).inner
    })
}

struct GapPreview {
    source: ComparisonSource,
    repair: crate::health::frames::FrameRepair,
    player: ComparisonPlayer,
    generation: u64,
    selected: usize,
    texture: Option<egui::TextureHandle>,
    working: bool,
    error: Option<String>,
}

impl GapPreview {
    fn new(
        before: PathBuf,
        after: PathBuf,
        repair: crate::health::frames::FrameRepair,
    ) -> Option<Self> {
        let mut this = Self {
            source: ComparisonSource {
                original: before,
                compressed: after,
                source_start: 0.0,
                duration: repair.preview_duration,
                preview_lease: None,
            },
            repair,
            player: ComparisonPlayer::new(),
            generation: 0,
            selected: 0,
            texture: None,
            working: false,
            error: None,
        };
        this.start()?;
        Some(this)
    }

    fn start(&mut self) -> Option<()> {
        let gap = self.repair.gaps.get(self.selected)?;
        let duration = self.repair.preview_duration;
        if !duration.is_finite()
            || duration <= 0.0
            || !gap.start_seconds.is_finite()
            || !gap.end_seconds.is_finite()
            || gap.start_seconds < 0.0
            || gap.end_seconds <= gap.start_seconds
            || gap.end_seconds > duration + 0.002
            || !self.repair.seconds_per_frame.is_finite()
            || self.repair.seconds_per_frame <= 0.0
        {
            return None;
        }
        let start = (gap.start_seconds - 0.55).max(0.0);
        let end = (gap.end_seconds + 0.55).min(duration);
        let mut source = self.source.clone();
        source.duration = end;
        let fps = (1.0 / self.repair.seconds_per_frame)
            .round()
            .clamp(12.0, 60.0) as u32;
        let options = PreviewOptions {
            panel_width: 384,
            panel_height: 216,
            fps,
            audio: AudioSide::Off,
            speed: 0.5,
            ..Default::default()
        };
        self.generation = self.player.request(source, start, true, options);
        self.working = true;
        self.texture = None;
        self.error = None;
        Some(())
    }

    fn show(&mut self, ctx: &egui::Context) -> bool {
        while let Some(event) = self.player.try_recv() {
            match event {
                ComparisonEvent::Frame(frame) if frame.generation == self.generation => {
                    let picture = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    if let Some(texture) = &mut self.texture {
                        texture.set(picture, egui::TextureOptions::LINEAR);
                    } else {
                        self.texture = Some(ctx.load_texture(
                            "recovery-frame-comparison",
                            picture,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
                ComparisonEvent::Finished { generation } if generation == self.generation => {
                    self.working = false
                }
                ComparisonEvent::Failed {
                    generation,
                    message,
                } if generation == self.generation => {
                    self.working = false;
                    self.error = Some(message);
                }
                _ => {}
            }
        }
        if self.working {
            ctx.request_repaint_after(std::time::Duration::from_millis(35));
        }
        let width = (ctx.content_rect().width() - 44.0).clamp(140.0, 780.0);
        let response = egui::Modal::new(egui::Id::new("gap-repair-preview")).show(ctx, |ui| {
            ui.set_width(width);
            ui.heading("AI Frame Repair Preview");
            let old = self.selected;
            let gap = &self.repair.gaps[self.selected];
            let selected = format!(
                "Gap {} · {:.3}s to {:.3}s · {} generated",
                old + 1,
                gap.start_seconds,
                gap.end_seconds,
                gap.frames
            );
            if self.repair.gaps.len() > 1 {
                egui::ComboBox::from_id_salt("generated-picture-gap")
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for (index, gap) in self.repair.gaps.iter().enumerate() {
                            ui.selectable_value(
                                &mut self.selected,
                                index,
                                format!(
                                    "Gap {} · {:.3}s · {} generated",
                                    index + 1,
                                    gap.start_seconds,
                                    gap.frames
                                ),
                            );
                        }
                    });
            } else {
                ui.label(selected);
            }
            if self.selected != old && self.start().is_none() {
                self.selected = old;
            }
            let picture_height =
                (width * 9.0 / 32.0).min((ctx.content_rect().height() - 170.0).max(42.0));
            ui.columns(2, |columns| {
                columns[0].strong("Before");
                columns[1].strong("AI frame repair");
            });
            if let Some(texture) = &self.texture {
                ui.add(
                    egui::Image::new(texture)
                        .max_size(egui::vec2(width, picture_height))
                        .alt_text("Side-by-side video before and after frame repair"),
                );
            } else if let Some(message) = &self.error {
                ui.colored_label(ui.visuals().warn_fg_color, message);
            } else {
                ui.label("Preparing the short preview…");
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Replay at ½ Speed").clicked() {
                    let _ = self.start();
                }
                ui.button("Close").clicked()
            })
            .inner
        });
        response.inner || response.should_close()
    }
}

fn review_row<'a>(
    rows: &[&'a HealthRow],
    selected: &[&'a HealthRow],
    focused: Option<&Path>,
) -> Option<&'a HealthRow> {
    rows.iter()
        .copied()
        .find(|row| focused == Some(row.path.as_path()))
        .or(match selected {
            [row] => Some(*row),
            _ => None,
        })
}
fn recovery_navigation(ui: &mut egui::Ui, index: usize, count: usize, blocked: bool) -> usize {
    let previous = ui
        .add_enabled(!blocked && index > 0, egui::Button::new("Previous"))
        .clicked();
    ui.label(format!("{} of {count}", index + 1));
    let next = ui
        .add_enabled(!blocked && index + 1 < count, egui::Button::new("Next"))
        .clicked();
    index - usize::from(previous) + usize::from(next)
}

fn compress_recoveries_button(
    ui: &mut egui::Ui,
    rows: &[&HealthRow],
    settings: &Settings,
    busy: bool,
    actions: &mut Vec<HealthAction>,
) -> bool {
    let mut ready: Vec<_> = rows
        .iter()
        .copied()
        .filter(|row| row.verified_compression_input().is_some())
        .collect();
    if ready.iter().any(|row| row.compressed_recovery().is_some())
        && let Ok((_, hash)) = crate::backend::sample_expected_settings(settings)
    {
        let total = ready.len();
        ready.retain(|row| {
            !row.compressed_recovery().is_some_and(|receipt| {
                receipt.settings_hash == hash
                    && crate::health::compression::check_requested_container(
                        settings,
                        &receipt.pair,
                    )
                    .is_ok()
            })
        });
        if total > ready.len() {
            ui.label(format!(
                "Already compressed with current settings ({})",
                total - ready.len()
            ));
        }
    }
    if ready.is_empty()
        || !ui
            .add_enabled(
                !busy,
                egui::Button::new(format!("Compress Recovered Copies ({})", ready.len())),
            )
            .on_hover_text(
                "Apply the current Compression settings to the validated recovery copies.",
            )
            .clicked()
    {
        return false;
    }
    actions.push(HealthAction::CompressRecoveries(
        ready.into_iter().cloned().collect(),
    ));
    true
}
fn attempt_summary(row: &HealthRow) -> String {
    format!(
        "Container: {} · Salvage: {}",
        row.container_repair.state.label(),
        row.salvage.state.label()
    )
}
fn attempt_selection_summary(
    rows: &[&HealthRow],
    focused: Option<&HealthRow>,
    kind: RecoveryKind,
) -> String {
    if rows.is_empty() {
        return focused.map_or_else(
            || "No Result Selected".into(),
            |row| format!("Focused Result: {}", attempt(row, kind).state.label()),
        );
    }
    if rows.len() == 1 {
        return format!("Selected Result: {}", attempt(rows[0], kind).state.label());
    }
    [
        AttemptState::NotAttempted,
        AttemptState::Queued,
        AttemptState::InProgress,
        AttemptState::Succeeded,
        AttemptState::Failed,
        AttemptState::Stopped,
        AttemptState::Unknown,
    ]
    .into_iter()
    .filter_map(|state| {
        let count = rows
            .iter()
            .filter(|row| attempt(row, kind).state == state)
            .count();
        (count > 0).then(|| format!("{}: {count}", state.label()))
    })
    .collect::<Vec<_>>()
    .join(" · ")
}
fn attempt_colour(ui: &egui::Ui, state: AttemptState) -> Color32 {
    let palette = crate::themes::current(ui.ctx());
    match state {
        AttemptState::Succeeded => palette.success,
        AttemptState::Failed => palette.error,
        AttemptState::Stopped => palette.warning,
        AttemptState::Queued | AttemptState::InProgress => palette.accent,
        _ => palette.muted,
    }
}
pub(crate) fn display_status(row: &HealthRow) -> &str {
    if row.approved_replacement.is_some() {
        if row.original_backup_removed {
            "Replaced · original backup removed"
        } else if row.original_backup.is_some() {
            "Replaced · original backup retained"
        } else {
            "Replaced"
        }
    } else if row.recovery_compression_note.is_some() {
        "Recovery compression needs attention"
    } else if row.needs_attention() && row.source_missing() {
        "Source missing — locate or reconnect, then rescan"
    } else if row.frame_repair.is_some() {
        "AI frame repair ready for review"
    } else if row.short_gap_candidates > 0 && row.status == crate::health::CLEAN {
        "Short picture gaps detected"
    } else if row.status == crate::health::REMUXED {
        "Recovered copy ready — review before replacing"
    } else if row.status == crate::health::SALVAGED {
        "Recovered copy ready — possible content loss"
    } else {
        &row.status
    }
}
fn result_summary(row: &HealthRow) -> &'static str {
    if row.status == crate::health::RECOVERY_RECORD_PENDING {
        return "The recovered copy passed validation. Choose Retry Saving Recovery Record to verify and save it before replacing the original.";
    }
    if row.approved_replacement.is_some() {
        return if row.original_backup_removed {
            "The replacement was verified and the original backup was removed."
        } else if row.original_backup.is_some() {
            "The approved copy was verified at its destination. The original backup is available in the source folder."
        } else {
            "The approved copy was verified at its destination."
        };
    }
    if row.recovery_compression_note.is_some() {
        return "The recovery copy is retained. Check the compression settings and retry.";
    }
    if row.source_missing() {
        return "Locate the original or reconnect its drive, then use Recheck before recovering it.";
    }
    if row.frame_repair.is_some() {
        return "The repaired copy passed validation. Preview the generated pictures before approving replacement.";
    }
    if row.short_gap_candidates > 0 && row.status == crate::health::CLEAN {
        return "The video decodes. Its timestamps show short gaps that may be suitable for AI frame repair.";
    }
    match row.status.as_str() {
        crate::health::CONTAINER_REPAIR_FAILED => {
            "Container repair failed. Salvage is a separate recovery method and has not been started automatically. The original is retained."
        }
        crate::health::SALVAGE_FAILED => {
            "Salvage failed. The original is retained. Review the independent attempt records and technical details."
        }
        crate::health::REMUXED => {
            "A separate container copy passed output validation. Missing content and torrent completeness remain unverified."
        }
        crate::health::SALVAGED => {
            "A recovered copy passed output validation. Damaged content may have been omitted or concealed. Review the copy before replacing the original."
        }
        crate::health::CLEAN => {
            "No decoding errors were detected in the measured coverage. This does not verify every torrent piece or prove original completeness."
        }
        "Stopped" => {
            "The operation stopped. Untested coverage remains unknown; inspect both recovery attempt states before continuing."
        }
        _ => {
            "Errors or uncertain coverage require attention. Select this result and choose a recovery method, or avoid it during compression."
        }
    }
}
fn responsive_pair(ui: &mut egui::Ui, mut contents: impl FnMut(&mut egui::Ui, usize)) {
    if ui.available_width() >= 680.0 {
        ui.columns(2, |columns| {
            contents(&mut columns[0], 0);
            contents(&mut columns[1], 1);
        });
    } else {
        contents(ui, 0);
        ui.add_space(10.0);
        contents(ui, 1);
    }
}
fn inset_card(ui: &mut egui::Ui, border: Color32, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(crate::themes::current(ui.ctx()).card)
        .stroke(egui::Stroke::new(1.0_f32, border))
        .inner_margin(10.0)
        .corner_radius(6.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 7.0;
            contents(ui);
        });
}
fn full_width_button(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    primary: bool,
    reason: &str,
) -> egui::Response {
    let palette = crate::themes::current(ui.ctx());
    let highlighted = enabled && primary;
    let fill = if highlighted {
        palette.accent
    } else {
        palette.button
    };
    let colour = if highlighted {
        palette.on_accent
    } else if enabled {
        palette.button_text
    } else {
        palette.muted
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).strong().color(colour))
            .wrap()
            .fill(fill)
            .stroke(egui::Stroke::new(
                1.0_f32,
                if enabled {
                    palette.accent
                } else {
                    palette.border
                },
            ))
            .min_size(egui::vec2(
                ui.available_width(),
                ui.spacing().interact_size.y.max(30.0),
            )),
    )
    .on_disabled_hover_text(reason)
}
fn recovery_panel_pair(
    ui: &mut egui::Ui,
    mut contents: impl FnMut(&mut egui::Ui, usize),
) -> [egui::Rect; 2] {
    let palette = crate::themes::current(ui.ctx());
    let frame = egui::Frame::new()
        .fill(palette.card)
        .inner_margin(10.0)
        .corner_radius(6.0);
    let prepare = |ui: &mut egui::Ui| {
        let mut prepared = frame.begin(ui);
        prepared
            .content_ui
            .set_width(prepared.content_ui.available_width());
        prepared.content_ui.spacing_mut().item_spacing.y = 7.0;
        prepared
    };
    let mut rects = [egui::Rect::NOTHING; 2];
    if ui.available_width() >= 680.0 {
        ui.columns(2, |columns| {
            let mut left = prepare(&mut columns[0]);
            let mut right = prepare(&mut columns[1]);
            contents(&mut left.content_ui, 0);
            contents(&mut right.content_ui, 1);
            // Measure both contents once before painting either frame. Only
            // trailing space grows, so controls keep their layout and identity.
            let bottom = left
                .content_ui
                .min_rect()
                .bottom()
                .max(right.content_ui.min_rect().bottom());
            left.content_ui.expand_to_include_y(bottom);
            right.content_ui.expand_to_include_y(bottom);
            rects[0] = left.end(&mut columns[0]).rect;
            rects[1] = right.end(&mut columns[1]).rect;
        });
    } else {
        for (index, rect) in rects.iter_mut().enumerate() {
            if index > 0 {
                ui.add_space(10.0);
            }
            let mut prepared = prepare(ui);
            contents(&mut prepared.content_ui, index);
            *rect = prepared.end(ui).rect;
        }
    }
    rects
}
fn recovery_cards(
    ui: &mut egui::Ui,
    selected: &[&HealthRow],
    focused: Option<&HealthRow>,
    busy: bool,
    conceal: &mut bool,
    actions: &mut Vec<HealthAction>,
) -> ([bool; 2], [egui::Rect; 2]) {
    let mut visible = [false; 2];
    let policy = recovery_policy(selected, busy);
    let reason = recovery_disabled_reason(selected, busy);
    let rects = recovery_panel_pair(ui, |ui, index| {
        let kind = if index == 0 {
            RecoveryKind::ContainerRepair
        } else {
            RecoveryKind::Salvage
        };
        let palette = crate::themes::current(ui.ctx());
        let title = if index == 0 {
            "Container Repair"
        } else {
            "Salvage Playable Content"
        };
        ui.label(RichText::new(title).strong().color(palette.accent));
        let label = if index == 0 {
            "Repair Container"
        } else {
            "Salvage Playable Content"
        };
        let response = full_width_button(
            ui,
            label,
            policy.recover,
            true,
            reason.unwrap_or("Select suspect results before recovery."),
        );
        visible[index] = response.rect.is_positive() && ui.clip_rect().contains_rect(response.rect);
        if response.clicked() {
            let rows = selected_recovery_rows(selected);
            if index == 0 {
                actions.push(HealthAction::RepairSelected(rows));
            } else {
                actions.push(HealthAction::SalvageSelected {
                    rows,
                    conceal_short_gaps: *conceal,
                });
            }
        }
        ui.label(RichText::new(attempt_selection_summary(selected, focused, kind)).strong());
        ui.label(if index==0 {"Copy readable packets to a new container without re-encoding. Usually the quicker first attempt."} else {"Re-encode readable picture and sound, then validate the copy. Slower; damaged content may be omitted."});
        if index == 1 {
            ui.add_enabled(!busy,Checkbox::new(conceal,"Conceal Short Gaps"))
                    .on_hover_text("Optional salvage only: repeat frames or insert silence within measured internal gaps up to 2 seconds each and 10 seconds combined. Requires one constant-rate video and at most one audio track. No missing tail is padded.");
        }
        if let Some(reason) = reason {
            muted(ui, reason);
        }
    });
    (visible, rects)
}
fn review_media_path(row: &HealthRow, output: bool) -> Option<&Path> {
    if output {
        row.approved_replacement
            .as_deref()
            .or_else(|| validated_output(row))
            .or_else(|| validated_recovery_output(row))
    } else if row.approved_replacement.is_some() {
        row.original_backup.as_deref()
    } else {
        Some(&row.path)
    }
}

fn review_cards(ui: &mut egui::Ui, row: Option<&HealthRow>, actions: &mut Vec<HealthAction>) {
    responsive_pair(ui, |ui, index| {
        let palette = crate::themes::current(ui.ctx());
        let output = index == 1;
        let path = row.and_then(|row| review_media_path(row, output));
        let validated = output && path.is_some();
        let compressed = output && row.is_some_and(|row| row.compressed_recovery().is_some());
        let replaced = output && row.is_some_and(|row| row.approved_replacement.is_some());
        let input_only = output && row.is_some_and(|row| row.recovery_compression_note.is_some());
        inset_card(
            ui,
            if validated {
                palette.success
            } else {
                palette.border
            },
            |ui| {
                let title = if replaced {
                    "Verified Replacement"
                } else if compressed {
                    "Compressed Recovery Copy"
                } else if input_only {
                    "Recovery Before Compression"
                } else if output {
                    "Recovered Output"
                } else {
                    "Original"
                };
                ui.label(RichText::new(title).strong().color(if validated {
                    palette.success
                } else {
                    palette.accent
                }));
                if output {
                    ui.label(if validated {
                        "Validation Recorded · Completeness Unverified"
                    } else {
                        "No Validated Output"
                    });
                    muted(
                        ui,
                        if replaced {
                            if row.is_some_and(|row| row.original_backup_removed) {
                                "Original backup removed."
                            } else if row.is_some_and(|row| row.original_backup.is_some()) {
                                "The original is retained as a backup."
                            } else {
                                "The replacement is available to play."
                            }
                        } else if input_only {
                            "This verified recovery is the input for the next compression attempt."
                        } else if validated {
                            "Review this copy for missing or concealed content before replacing the original."
                        } else {
                            "A successful container repair or salvage makes a separate validated copy available here."
                        },
                    );
                    if row.is_some_and(|row| {
                        row.container_repair.unverified_output_path.is_some()
                            || row.salvage.unverified_output_path.is_some()
                    }) {
                        ui.label(RichText::new("An unverified attempt output is recorded separately in Technical Details.").color(palette.warning));
                    }
                } else if row.is_some_and(|row| row.original_backup_removed) {
                    muted(ui, "Original backup removed.");
                } else if row.is_some_and(|row| row.original_backup.is_some()) {
                    muted(
                        ui,
                        "The original is retained as a backup beside the replacement.",
                    );
                } else if row.is_some_and(|row| row.approved_replacement.is_some()) {
                    muted(ui, "Original backup unavailable.");
                } else {
                    muted(
                        ui,
                        "Source media is retained. Open it to compare picture, sound and content with the recovered copy.",
                    );
                }
                if let Some(path) = path {
                    // A justified parent layout stretches whitespace in wrapped paths.
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(path.display().to_string())
                                    .small()
                                    .monospace(),
                            )
                            .wrap(),
                        )
                        .on_hover_text(path.display().to_string());
                    });
                }
                let enabled = recorded_path(path).is_some();
                let reason = if output {
                    "No validated output is recorded. An unverified leftover is never presented as a validated copy."
                } else {
                    "No original is recorded for the selected result."
                };
                if full_width_button(
                    ui,
                    if output {
                        "Open Output"
                    } else {
                        "Open Original"
                    },
                    enabled,
                    true,
                    reason,
                )
                .clicked()
                    && let Some(path) = path
                {
                    actions.push(HealthAction::Open(path.into()));
                }
                let location = recorded_parent(path);
                if full_width_button(
                    ui,
                    if output {
                        "Open Output Location"
                    } else {
                        "Open Original Location"
                    },
                    location.is_some(),
                    false,
                    "No accessible containing folder is available for this result.",
                )
                .clicked()
                    && let Some(path) = location
                {
                    actions.push(HealthAction::Open(path.into()));
                }
            },
        );
    });
}
fn attempt_details(ui: &mut egui::Ui, title: &str, record: &AttemptRecord) {
    let palette = crate::themes::current(ui.ctx());
    inset_card(ui, palette.border, |ui| {
        ui.label(
            RichText::new(format!("{title}: {}", record.state.label()))
                .strong()
                .color(attempt_colour(ui, record.state)),
        );
        muted(
            ui,
            match record.state {
                AttemptState::Unknown => {
                    "This report does not record whether this method was attempted. Unknown does not mean Not Attempted."
                }
                AttemptState::NotAttempted => {
                    "This method has not been attempted for this scan result."
                }
                AttemptState::Queued => {
                    "This result is waiting for the selected recovery method to start."
                }
                AttemptState::InProgress => {
                    "This result is currently being processed. Final output validation is still pending."
                }
                AttemptState::Succeeded => {
                    "This method produced a separate output that passed validation. Original completeness remains unverified."
                }
                AttemptState::Failed => {
                    "This method did not produce a newly validated output. Other recovery methods remain independent."
                }
                AttemptState::Stopped => {
                    "This method stopped before a final successful result. Review technical evidence before retrying."
                }
            },
        );
        if record.validated_output_path.is_some() && record.state != AttemptState::Succeeded {
            ui.label(
                RichText::new("An earlier validated output remains recorded.")
                    .color(palette.success),
            );
        }
        if record.unverified_output_path.is_some() {
            ui.label(RichText::new("A separate unverified attempt output is recorded; it is not a validated result.").color(palette.warning));
        }
    });
    ui.add_space(6.0);
}
fn technical_attempt(ui: &mut egui::Ui, title: &str, record: &AttemptRecord) {
    ui.separator();
    ui.strong(title);
    ui.label(format!("Attempt State: {}", record.state.label()));
    if !record.details.is_empty() {
        ui.add(egui::Label::new(&record.details).wrap());
    }
    if let Some(value) = record.started_unix_seconds {
        ui.label(format!("Started: {value} (Unix seconds)"));
    }
    if let Some(value) = record.finished_unix_seconds {
        ui.label(format!("Finished: {value} (Unix seconds)"));
    }
    if let Some(path) = &record.validated_output_path {
        ui.add(egui::Label::new(format!("Validated Output: {}", path.display())).wrap());
    }
    if let Some(path) = &record.unverified_output_path {
        ui.add(
            egui::Label::new(
                RichText::new(format!("Unverified Attempt Output: {}", path.display()))
                    .color(crate::themes::current(ui.ctx()).warning),
            )
            .wrap(),
        );
    }
}

fn select_for_context<'a>(
    selected: &mut BTreeSet<PathBuf>,
    path: &Path,
    mut visible: impl Iterator<Item = &'a PathBuf>,
) {
    if selected.is_empty() || !visible.any(|p| selected.contains(p)) {
        selected.insert(path.into());
    }
}

struct ResultContext<'a> {
    single: Option<&'a Path>,
    report: &'a HealthReport,
    row_indices: &'a RowIndex,
    hidden: &'a BTreeSet<PathBuf>,
    group: RecoveryGroup,
    review_scope: Option<&'a BTreeSet<PathBuf>>,
    settings: &'a Settings,
    busy: bool,
    can_undo: bool,
    batches: &'a [SavedBatch],
}
struct MenuSelection<'a> {
    selected: &'a mut BTreeSet<PathBuf>,
    focused: &'a mut Option<PathBuf>,
    show_details: &'a mut bool,
    conceal: &'a mut bool,
}

#[derive(Debug, PartialEq, Eq)]
struct RecoveryPolicy {
    recover: bool,
    remove: bool,
}
fn recovery_policy(selected: &[&HealthRow], busy: bool) -> RecoveryPolicy {
    RecoveryPolicy {
        recover: !busy && selected.iter().any(|row| needs_attention(row)),
        remove: !busy && !selected.is_empty(),
    }
}
fn selected_recovery_rows(selected: &[&HealthRow]) -> Vec<HealthRow> {
    selected
        .iter()
        .copied()
        .filter(|row| needs_attention(row))
        .cloned()
        .collect()
}
fn recovery_disabled_reason(selected: &[&HealthRow], busy: bool) -> Option<&'static str> {
    if busy {
        Some("Finish or stop the active operation before recovery or removal.")
    } else if selected.is_empty() {
        Some("Select one or more suspect results using the checkboxes or Select Suspect.")
    } else if selected
        .iter()
        .all(|row| row.status == crate::health::CLEAN)
    {
        Some("These videos passed the integrity check. Use Compression to retry a failed encode.")
    } else if !selected.iter().any(|row| needs_attention(row)) {
        Some("Review the recovered copies already available for the selected videos.")
    } else {
        None
    }
}

fn automatic_recovery_disabled_reason(selected: &[&HealthRow], busy: bool) -> Option<&'static str> {
    if busy || selected.is_empty() {
        return recovery_disabled_reason(selected, busy);
    }
    if selected.iter().any(|row| row.can_auto_recover()) {
        return None;
    }
    if selected
        .iter()
        .any(|row| row.status == crate::health::RECOVERY_RECORD_PENDING)
    {
        return Some(
            "A recovered copy already exists. Choose Retry Saving Recovery Record before replacing the original.",
        );
    }
    if selected.iter().any(|row| row.source_missing()) {
        return Some(
            "Use Locate File to find the original or reconnect the drive and choose Recheck.",
        );
    }
    if selected.iter().any(|row| row.recovery_blocked()) {
        return Some(
            "Open Integrity Details to check what blocked recovery. Resolve the issue and scan again.",
        );
    }
    if selected
        .iter()
        .any(|row| row.status == crate::health::STOPPED)
    {
        return Some(
            "The integrity check stopped. Run Full Integrity Scan again before automatic recovery.",
        );
    }
    if selected
        .iter()
        .any(|row| row.recovery_compression_note.is_some())
    {
        return Some(
            "A recovered copy is available. Check the compression settings and retry compression.",
        );
    }
    if selected
        .iter()
        .any(|row| row.approved_replacement.is_some())
    {
        return Some(
            "The replacement has already been verified. Choose Open Replacement to inspect it.",
        );
    }
    recovery_disabled_reason(selected, false).or(Some(
        "Review the recovered copy before replacing the original.",
    ))
}

fn retry_compression_button(
    ui: &mut egui::Ui,
    selected: &[&HealthRow],
    batches: &[SavedBatch],
    busy: bool,
    actions: &mut Vec<HealthAction>,
) -> Option<bool> {
    let requests = CompressionRetry::grouped_selection(selected, batches);
    let multiple = requests.len() > 1;
    if requests.is_empty() {
        return None;
    }
    let mut clicked = false;
    for retry in requests {
        let (index, batch) = batches
            .iter()
            .enumerate()
            .find(|(_, batch)| batch.id == retry.batch_id())?;
        let label = if multiple {
            format!(
                "Retry {} ({}) · Batch {}",
                batch.display_name(),
                retry.count(),
                index + 1
            )
        } else {
            format!("Retry Compression ({})", retry.count())
        };
        let button = ui
            .add_enabled(!busy, egui::Button::new(label).wrap())
            .on_hover_text(format!(
                "Retry with this batch's saved compression settings and file handling. Source: {}\nBatch ID: {}",
                batch.settings.source, batch.id
            ));
        if button.clicked() {
            actions.push(HealthAction::RetryCompression(retry));
            clicked = true;
        }
    }
    Some(clicked)
}

fn compress_originals_button(
    ui: &mut egui::Ui,
    selected: &[&HealthRow],
    settings: &Settings,
    batches: &[SavedBatch],
    busy: bool,
    actions: &mut Vec<HealthAction>,
) -> Option<egui::Response> {
    let mut originals: Vec<_> = selected
        .iter()
        .copied()
        .filter(|row| {
            row.status == crate::health::CLEAN
                && row.approved_replacement.is_none()
                && validated_output(row).is_none()
                && !row.recovery_blocked()
                && !is_avoided(settings, &row.path)
        })
        .collect();
    if originals.is_empty() {
        return None;
    }
    let saved: BTreeSet<_> = batches
        .iter()
        .filter(|batch| batch.pending())
        .flat_map(|batch| batch.items.iter().map(|item| path_key(&item.path)))
        .collect();
    originals.retain(|row| !saved.contains(&path_key(&row.path)));
    if originals.is_empty() {
        return None;
    }
    let button = ui
        .add_enabled(!busy, egui::Button::new(format!("Compress Originals ({})", originals.len())).wrap())
        .on_hover_text("Process the checked originals using the current Compression settings and file handling.");
    if button.clicked() {
        actions.push(HealthAction::CompressOriginals(
            originals
                .into_iter()
                .map(|row| MediaItem {
                    path: row.path.clone(),
                    size_bytes: row.size_bytes,
                    duration_seconds: row.duration_seconds,
                    ..Default::default()
                })
                .collect(),
        ));
    }
    Some(button)
}

fn result_menu(
    ui: &mut egui::Ui,
    context: ResultContext<'_>,
    selection: MenuSelection<'_>,
    actions: &mut Vec<HealthAction>,
    remove: &mut Vec<PathBuf>,
    commands: &mut ViewCommands,
) {
    ui.set_max_width((ui.ctx().content_rect().width() - 32.0).clamp(180.0, 420.0));
    let rows: Vec<_> = context
        .report
        .rows
        .iter()
        .filter(|row| {
            context.single.is_none_or(|path| row.path == path)
                && !context.hidden.contains(&row.path)
                && context.group.visible(row, context.review_scope)
        })
        .collect();
    let selected: Vec<_> = rows
        .iter()
        .copied()
        .filter(|row| selection.selected.contains(&row.path))
        .collect();
    if let Some(path) = context.single {
        ui.strong("This video only");
        ui.add(egui::Label::new(path.file_name().unwrap_or_default().to_string_lossy()).truncate())
            .on_hover_text(path.display().to_string());
    } else {
        ui.strong(format!("{} selected in this view", selected.len()));
    }
    let review = review_row(&rows, &selected, selection.focused.as_deref());
    let policy = recovery_policy(&selected, context.busy);
    let disabled_reason = recovery_disabled_reason(&selected, context.busy)
        .unwrap_or("Select suspect results before starting recovery.");
    let recoverable: Vec<_> = selected
        .iter()
        .copied()
        .filter(|row| row.can_auto_recover())
        .collect();
    let retry_button =
        retry_compression_button(ui, &selected, context.batches, context.busy, actions);
    if retry_button == Some(true) {
        ui.close();
    }
    let compress = compress_originals_button(
        ui,
        &selected,
        context.settings,
        context.batches,
        context.busy,
        actions,
    );
    if compress.as_ref().is_some_and(egui::Response::clicked) {
        ui.close();
    }
    if ((retry_button.is_none() && compress.is_none()) || !recoverable.is_empty())
        && ui
            .add_enabled(
                !context.busy && !recoverable.is_empty(),
                egui::Button::new("Recover Selected"),
            )
            .on_disabled_hover_text(
                automatic_recovery_disabled_reason(&selected, context.busy).unwrap_or_default(),
            )
            .clicked()
    {
        actions.push(HealthAction::RecoverSelected(
            recoverable.into_iter().cloned().collect(),
        ));
        ui.close();
    }
    if compress_recoveries_button(ui, &selected, context.settings, context.busy, actions) {
        ui.close();
    }
    ui.menu_button("Advanced Recovery", |ui| {
        if ui.add_enabled(policy.recover,egui::Button::new("Repair Container"))
            .on_hover_text("Copy readable packets into a separate container without re-encoding. This cannot recover missing bytes. Recovery applies only to selected suspect results.")
            .on_disabled_hover_text(disabled_reason).clicked() {actions.push(HealthAction::RepairSelected(selected_recovery_rows(&selected)));ui.close();}
        if ui.add_enabled(policy.recover,egui::Button::new("Salvage Playable Content"))
            .on_hover_text("Re-encode readable picture and sound into a separate copy, then validate it. Damaged content may be omitted. This is an independent manual attempt.")
            .on_disabled_hover_text(disabled_reason).clicked() {actions.push(HealthAction::SalvageSelected{rows:selected_recovery_rows(&selected),conceal_short_gaps:*selection.conceal});ui.close();}
        ui.add_enabled(!context.busy, Checkbox::new(selection.conceal, "Conceal Short Gaps"))
            .on_hover_text("Salvage only: repeat frames or insert silence for measured internal gaps. Unknown gaps and unverified tails are never padded.");
    });
    ui.separator();
    if context.single.is_none() {
        ui.menu_button("Selection", |ui| {
            if ui.button("Select All").clicked() {
                selection
                    .selected
                    .extend(rows.iter().map(|row| row.path.clone()));
                ui.close();
            }
            if ui.button("Select Suspect").clicked() {
                *selection.selected = rows
                    .iter()
                    .filter(|row| needs_attention(row))
                    .map(|row| row.path.clone())
                    .collect();
                ui.close();
            }
            if ui.button("Clear Selection").clicked() {
                selection.selected.clear();
                ui.close();
            }
        });
    }
    ui.menu_button("Open", |ui| {
        if ui
            .add_enabled(review.is_some(), egui::Button::new("Integrity Details"))
            .on_disabled_hover_text("Select or focus a result first.")
            .clicked()
        {
            *selection.focused = review.map(|row| row.path.clone());
            *selection.show_details = true;
            ui.close();
        }
        if open_report_button(ui, context.row_indices, review, actions) {
            ui.close();
        }
        ui.separator();
        ui.strong("Original");
        review_menu_actions(
            ui,
            review.and_then(|row| review_media_path(row, false)),
            false,
            actions,
        );
        ui.separator();
        ui.strong(
            if review.is_some_and(|row| row.approved_replacement.is_some()) {
                "Verified Replacement"
            } else {
                "Recovered Output"
            },
        );
        review_menu_actions(
            ui,
            review.and_then(|row| review_media_path(row, true)),
            true,
            actions,
        );
    });
    ui.menu_button("Compression Avoidance", |ui| {
        let avoid: Vec<_> = selected
            .iter()
            .filter(|row| !is_avoided(context.settings, &row.path))
            .map(|row| row.path.clone())
            .collect();
        let allow: Vec<_> = selected
            .iter()
            .filter(|row| is_avoided(context.settings, &row.path))
            .map(|row| row.path.clone())
            .collect();
        if ui
            .add_enabled(
                !context.busy && !avoid.is_empty(),
                egui::Button::new("Avoid During Compression"),
            )
            .clicked()
        {
            actions.push(HealthAction::AvoidSelected(avoid));
            ui.close();
        }
        if ui
            .add_enabled(
                !context.busy && !allow.is_empty(),
                egui::Button::new("Allow Compression Again"),
            )
            .clicked()
        {
            actions.push(HealthAction::AllowSelected(allow));
            ui.close();
        }
    });
    ui.menu_button("Queue Management",|ui| {
        if ui.add_enabled(!context.busy&&context.can_undo,egui::Button::new("Undo Remove / Clear")).on_hover_text("Restore the last results removed from this queue view in the current session. Media and saved reports are unchanged.").clicked(){commands.undo=true;ui.close();}
        if ui.button("Reset Columns").on_hover_text("Restore automatic column widths and default sorting for these results.").clicked(){commands.reset_columns=true;ui.close();}
        if ui.add_enabled(policy.remove,egui::Button::new("Remove Selected From Queue"))
            .on_hover_text("Remove selected results from this view only. Originals, outputs, saved reports and compression avoidance are retained.")
            .on_disabled_hover_text(if context.busy {"Finish or stop the active operation first."} else {"Select results first."}).clicked() {remove.extend(selected.iter().map(|row|row.path.clone()));ui.close();}
        if context.single.is_none() && ui.add_enabled(!context.busy && !rows.is_empty(),egui::Button::new("Clear Queue"))
            .on_hover_text("Clear this integrity queue view only. No media or saved reports are deleted. A fresh scan restores the results.")
            .on_disabled_hover_text("Finish or stop the active operation first.").clicked() {remove.extend(rows.iter().map(|row|row.path.clone()));ui.close();}
        if ui.add_enabled(!context.busy && !context.settings.source.trim().is_empty(),egui::Button::new("Rescan Source")).clicked() {actions.push(HealthAction::Scan);ui.close();}
    });
    ui.menu_button("Source", |ui| {
        if ui
            .add_enabled(!context.busy, egui::Button::new("Choose Folders…"))
            .clicked()
        {
            actions.push(HealthAction::BrowseSourceFolder);
            ui.close();
        }
        if ui
            .add_enabled(!context.busy, egui::Button::new("Choose Video Files..."))
            .clicked()
        {
            actions.push(HealthAction::BrowseSourceFile);
            ui.close();
        }
    });
}

fn review_menu_actions(
    ui: &mut egui::Ui,
    path: Option<&Path>,
    output: bool,
    actions: &mut Vec<HealthAction>,
) {
    let available = recorded_path(path);
    let location = recorded_parent(path);
    let label = if output {
        "Open Output"
    } else {
        "Open Original"
    };
    let reason = if output {
        "No validated output is recorded."
    } else {
        "No original is recorded for the selected result."
    };
    if ui
        .add_enabled(available.is_some(), egui::Button::new(label))
        .on_disabled_hover_text(reason)
        .clicked()
        && let Some(path) = available
    {
        actions.push(HealthAction::Open(path.into()));
        ui.close();
    }
    let label = if output {
        "Open Output Location"
    } else {
        "Open Original Location"
    };
    if ui
        .add_enabled(location.is_some(), egui::Button::new(label))
        .on_disabled_hover_text("No accessible containing folder is available for this result.")
        .clicked()
        && let Some(path) = location
    {
        actions.push(HealthAction::Open(path.into()));
        ui.close();
    }
}

// Resolve recorded names lexically; network storage is never queried while
// drawing controls. The host performs the actual open outside the UI thread.
fn recorded_path(path: Option<&Path>) -> Option<&Path> {
    path.filter(|path| !path.as_os_str().is_empty())
}
fn recorded_parent(path: Option<&Path>) -> Option<&Path> {
    recorded_path(path)
        .and_then(Path::parent)
        .filter(|path| !path.as_os_str().is_empty())
}

/// Both the review pane and the queue consume this order. Group and scope
/// filtering stay live, so no cached index can reintroduce a filtered row.
#[derive(Default)]
struct ReviewOrderCache {
    revision: Option<u64>,
    sort: Option<(usize, bool)>,
    exclusions: Vec<String>,
    indices: Vec<usize>,
}

impl ReviewOrderCache {
    fn get(
        &mut self,
        revision: u64,
        rows: &[HealthRow],
        hidden: &BTreeSet<PathBuf>,
        settings: &Settings,
        sort: Option<(usize, bool)>,
    ) -> &[usize] {
        let exclusions = if matches!(sort, Some((6, _))) {
            settings.excluded_paths.as_slice()
        } else {
            &[]
        };
        if self.revision != Some(revision) || self.sort != sort || self.exclusions != exclusions {
            self.indices = review_order(rows, hidden, settings, sort);
            self.revision = Some(revision);
            self.sort = sort;
            self.exclusions = exclusions.to_vec();
        }
        &self.indices
    }
}

fn review_order(
    rows: &[HealthRow],
    hidden: &BTreeSet<PathBuf>,
    settings: &Settings,
    sort: Option<(usize, bool)>,
) -> Vec<usize> {
    let mut order: Vec<_> = (0..rows.len())
        .filter(|&i| !hidden.contains(&rows[i].path))
        .collect();
    if let Some((column, ascending)) = sort {
        sort_integrity_queue(&mut order, rows, settings, column, ascending);
    }
    order
}

fn sort_integrity_queue(
    order: &mut [usize],
    rows: &[HealthRow],
    settings: &Settings,
    column: usize,
    ascending: bool,
) {
    match column {
        2 => order.sort_by_key(|&i| (rows[i].size_bytes, &rows[i].path)),
        3 => order.sort_by_key(|&i| (status_rank(&rows[i]), &rows[i].status, &rows[i].path)),
        4 => order.sort_by_cached_key(|&i| (attempt_summary(&rows[i]), &rows[i].path)),
        5 => order.sort_by(|&a, &b| {
            coverage_ratio(&rows[a])
                .partial_cmp(&coverage_ratio(&rows[b]))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| rows[a].path.cmp(&rows[b].path))
        }),
        6 => {
            let avoided: BTreeSet<_> = settings
                .excluded_paths
                .iter()
                .map(|path| path_key(Path::new(path)))
                .collect();
            order.sort_by_cached_key(|&i| {
                let key = path_key(&rows[i].path);
                (avoided.contains(&key), key)
            });
        }
        _ => order.sort_by_cached_key(|&i| {
            let path = &rows[i].path;
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy();
            (name.to_lowercase(), path)
        }),
    }
    if !ascending {
        order.reverse();
    }
}
fn status_rank(row: &HealthRow) -> u8 {
    match row.status.as_str() {
        crate::health::DAMAGED => 0,
        crate::health::UNREPAIRABLE
        | crate::health::CONTAINER_REPAIR_FAILED
        | crate::health::SALVAGE_FAILED => 1,
        crate::health::UNCHECKED => 2,
        "Stopped" => 3,
        crate::health::SALVAGED => 4,
        crate::health::REMUXED => 5,
        crate::health::CLEAN => 6,
        _ => 2,
    }
}

fn coverage_ratio(row: &HealthRow) -> Option<f64> {
    (row.duration_seconds.is_finite()
        && row.duration_seconds > 0.0
        && row.decoded_seconds.is_finite())
    .then(|| (row.decoded_seconds / row.duration_seconds).clamp(0., 1.))
}

fn coverage_bar(ui: &mut egui::Ui, row: &HealthRow) -> egui::Response {
    let palette = crate::themes::current(ui.ctx());
    let width = ui.available_width().max(60.0);
    let (area, response) = ui.allocate_exact_size(egui::vec2(width, 26.0), egui::Sense::click());
    let short = coverage_ratio(row).map_or_else(
        || "Unknown".into(),
        |fraction| format!("{}% checked", (fraction * 100.).floor() as u32),
    );
    let full = format!(
        "{short} · {} / {}",
        duration(row.decoded_seconds),
        duration(row.duration_seconds)
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &full));
    let font = egui::TextStyle::Small.resolve(ui.style());
    let fits = crate::ui_table::text_width(ui, &full) <= width;
    ui.painter().text(
        area.left_top(),
        egui::Align2::LEFT_TOP,
        if fits { &full } else { &short },
        font,
        ui.visuals().text_color(),
    );
    let rect = egui::Rect::from_min_max(
        egui::pos2(area.left(), area.bottom() - 6.),
        area.right_bottom(),
    );
    ui.painter().rect_filled(rect, 3.0, palette.rail);
    let end = row.duration_seconds.max(row.decoded_seconds).max(
        row.coverage
            .iter()
            .map(|s| s.end_seconds)
            .fold(0.0, f64::max),
    );
    if end > 0.0 {
        for span in row.coverage.iter().chain(&row.concealed_ranges) {
            if !span.start_seconds.is_finite()
                || !span.end_seconds.is_finite()
                || span.end_seconds <= span.start_seconds
            {
                continue;
            }
            let left =
                rect.left() + rect.width() * (span.start_seconds / end).clamp(0.0, 1.0) as f32;
            let right =
                rect.left() + rect.width() * (span.end_seconds / end).clamp(0.0, 1.0) as f32;
            let colour = match span.kind {
                CoverageKind::NoErrorsDetected => palette.success,
                CoverageKind::Error => palette.error,
                CoverageKind::Untested => palette.rail,
                CoverageKind::Concealed => palette.warning,
            };
            ui.painter().rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(left, rect.top()),
                    egui::pos2(right, rect.bottom()),
                ),
                0.0,
                colour,
            );
        }
    }
    ui.painter().rect_stroke(
        rect,
        3.0,
        egui::Stroke::new(1.0_f32, palette.border),
        egui::StrokeKind::Inside,
    );
    response.on_hover_ui(|ui| {
        ui.strong("Decode Coverage");
        ui.label("Green: decoded without detected errors. Red: errors occurred within this approximate range; individual damaged points are unknown. Grey: untested. Amber: bounded synthetic intervals in the salvage output.");
        ui.label("This is a media timeline, not physical disk sectors. A stopped decode does not prove the remaining content is missing.");
        if end>0.0 {ui.label(format!("Measured coverage: {} of reported {}",duration(row.decoded_seconds),duration(row.duration_seconds)));}
        else {ui.label("Timeline unavailable until readable duration and decode evidence exist.");}
    })
}

fn needs_attention(row: &HealthRow) -> bool {
    row.needs_attention()
}

fn is_avoided(settings: &Settings, path: &Path) -> bool {
    let key = path_key(path);
    settings
        .excluded_paths
        .iter()
        .any(|value| path_key(Path::new(value)) == key)
}

fn status_colour(row: &HealthRow, ui: &egui::Ui) -> Color32 {
    if row.short_gap_candidates > 0 || needs_attention(row) || row.status.contains("possible loss")
    {
        ui.visuals().warn_fg_color
    } else if row.status.contains("Decodes cleanly") || row.status.contains("Remux validated") {
        crate::themes::current(ui.ctx()).success
    } else {
        crate::themes::current(ui.ctx()).muted
    }
}

fn bytes(value: u64) -> String {
    if value >= 1_073_741_824 {
        format!("{:.2} GiB", value as f64 / 1_073_741_824.0)
    } else if value >= 1_048_576 {
        format!("{:.1} MiB", value as f64 / 1_048_576.0)
    } else if value >= 1_024 {
        format!("{:.1} KiB", value as f64 / 1_024.0)
    } else {
        format!("{value} B")
    }
}

fn duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0).round() as u64;
    format!(
        "{}:{:02}:{:02}",
        seconds / 3_600,
        (seconds / 60) % 60,
        seconds % 60
    )
}

fn card(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(crate::themes::current(ui.ctx()).card)
        .inner_margin(14.0)
        .corner_radius(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui);
        });
    ui.add_space(10.0);
}

fn muted(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).color(crate::themes::current(ui.ctx()).muted));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_failed_video_uses_retry_compression_in_selected_actions() {
        let mut row = generated_rows().remove(0);
        row.status = crate::health::CLEAN.into();
        row.output_path = None;
        let path = row.path.clone();
        let report = HealthReport {
            rows: vec![row],
            ..Default::default()
        };
        let batch = SavedBatch {
            explicit_export: false,
            id: "generated".into(),
            generation: 7,
            settings: Settings::default(),
            items: vec![MediaItem {
                path: path.clone(),
                ..Default::default()
            }],
            source_stamps: vec![None],
            results: vec![serde_json::json!({
                "SourcePath": path, "Status": "Failed", "Reason": "Generated colour validation failure",
            })],
            state: "Needs Attention".into(),
            elapsed_millis: 0,
        };
        let mut view = HealthUi::new();
        view.accept_report(report);
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 520.0));
        let mut actions = Vec::new();
        let paint = |view: &mut HealthUi, actions: &mut Vec<HealthAction>, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        actions.extend(view.row_context_menu(
                            ui,
                            &path,
                            &settings,
                            false,
                            std::slice::from_ref(&batch),
                        ));
                    });
                },
            )
        };
        let _ = paint(&mut view, &mut actions, vec![]);
        let rendered = paint(&mut view, &mut actions, vec![]);
        let position = rendered
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "Retry Compression (1)" => {
                    Some(egui::Rect::from_min_size(text.pos, text.galley.size()).center())
                }
                _ => None,
            })
            .expect("The compression retry action is visible");
        assert!(!rendered.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.text() == "Recover Selected")));
        for pressed in [true, false] {
            let _ = paint(
                &mut view,
                &mut actions,
                vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(
            matches!(actions.as_slice(), [HealthAction::RetryCompression(retry)] if retry.count() == 1)
        );
    }

    fn generated_rows() -> Vec<HealthRow> {
        vec![
            HealthRow {
                path: PathBuf::from("C:\\generated\\one.mkv"),
                status: crate::health::DAMAGED.into(),
                ..Default::default()
            },
            HealthRow {
                path: PathBuf::from("C:\\generated\\two.mkv"),
                status: crate::health::CLEAN.into(),
                output_path: Some(PathBuf::from("C:\\generated\\output\\two.mkv")),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn integrity_scope_counts_and_combined_queue_focus_preserve_selection() {
        let mut rows = generated_rows();
        rows.push(HealthRow {
            path: PathBuf::from(r"C:\generated\three.mkv"),
            status: crate::health::CLEAN.into(),
            ..Default::default()
        });
        let mut view = HealthUi::new();
        view.accept_report(HealthReport {
            rows: rows.clone(),
            ..Default::default()
        });
        view.group = RecoveryGroup::ReadyToReview;
        view.selected.insert(rows[0].path.clone());
        assert_eq!(view.queue_count(), 3);
        assert_eq!(view.visible_queue_count(), 1);
        view.review_scope = Some(BTreeSet::new());
        assert_eq!(view.visible_queue_count(), 0);
        view.focus_queue_path(&rows[1].path);
        assert_eq!(view.group, RecoveryGroup::ReadyToReview);
        assert_eq!(view.visible_queue_count(), 1);
        assert_eq!(view.focused.as_ref(), Some(&rows[1].path));
        view.focus_queue_path(&rows[2].path);
        assert!(view.reveal_focus);
        assert_eq!(view.group, RecoveryGroup::All);
        assert_eq!(view.visible_queue_count(), 3);
        assert_eq!(view.focused.as_ref(), Some(&rows[2].path));
        assert_eq!(view.selected, BTreeSet::from([rows[0].path.clone()]));
        view.hidden.insert(rows[0].path.clone());
        view.focus_queue_path(&rows[0].path);
        assert_eq!(view.focused.as_ref(), Some(&rows[2].path));
        assert_eq!(view.visible_queue_count(), 2);
    }

    #[test]
    fn partial_reports_keep_each_videos_own_report_and_clear_on_rescan() {
        let rows = generated_rows();
        let scan = Path::new(r"C:\generated\scan.txt");
        let repair = Path::new(r"C:\generated\repair.txt");
        let mut view = HealthUi::new();
        view.accept_report(HealthReport {
            report_path: scan.to_owned(),
            rows: rows.clone(),
            ..Default::default()
        });
        view.accept_report(HealthReport {
            operation: "Separate repair copies".into(),
            report_path: repair.to_owned(),
            rows: vec![rows[1].clone()],
            ..Default::default()
        });
        assert_eq!(report_for_row(&view.row_indices, &rows[0]), Some(scan));
        assert_eq!(report_for_row(&view.row_indices, &rows[1]), Some(repair));
        view.accept_report(HealthReport {
            operation: "Saved video recoveries".into(),
            rows: vec![rows[0].clone()],
            ..Default::default()
        });
        assert_eq!(report_for_row(&view.row_indices, &rows[0]), Some(scan));
        view.accept_report(HealthReport {
            rows: rows.clone(),
            ..Default::default()
        });
        assert_eq!(report_for_row(&view.row_indices, &rows[0]), None);
        assert_eq!(report_for_row(&view.row_indices, &rows[1]), None);
    }

    #[test]
    fn integrity_header_selects_current_group_and_can_process_clean_originals() {
        let mut rows = generated_rows();
        let originals: Vec<_> = (1..=3)
            .map(|index| HealthRow {
                path: PathBuf::from(format!(r"C:\generated\clean-{index}.mp4")),
                status: crate::health::CLEAN.into(),
                ..Default::default()
            })
            .collect();
        let other_group = rows[0].path.clone();
        rows.extend(originals.iter().cloned());
        let mut view = HealthUi::new();
        view.accept_report(HealthReport {
            rows,
            ..Default::default()
        });
        view.group = RecoveryGroup::Resolved;
        view.selected.insert(other_group.clone());
        view.selected.insert(originals[0].path.clone());
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let mut actions = Vec::new();
        let draw = |view: &mut HealthUi, actions: &mut Vec<HealthAction>, queue, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(520.0, 700.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        actions.extend(if queue {
                            view.show_results(ui, &settings, false, false, &[])
                        } else {
                            view.show(ui, &settings, &[], false, None, &[])
                        });
                    });
                },
            )
        };
        let click = |view: &mut HealthUi, actions: &mut Vec<HealthAction>, queue, caption: &str| {
            let pos = draw(view, actions, queue, vec![])
                .shapes
                .into_iter()
                .find_map(|shape| match shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == caption => {
                        Some(egui::Rect::from_min_size(text.pos, text.galley.size()).center())
                    }
                    _ => None,
                })
                .expect("The requested integrity control is visible");
            for pressed in [true, false] {
                let _ = draw(
                    view,
                    actions,
                    queue,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        click(&mut view, &mut actions, true, "Select");
        assert!(
            originals
                .iter()
                .all(|row| view.selected.contains(&row.path))
        );
        assert!(view.selected.contains(&other_group));
        click(&mut view, &mut actions, false, "Compress Originals (3)");
        let [HealthAction::CompressOriginals(items)] = actions.as_slice() else {
            panic!("The checked clean originals should enter compression directly");
        };
        assert!(
            items
                .iter()
                .map(|item| &item.path)
                .eq(originals.iter().map(|row| &row.path))
        );
        click(&mut view, &mut actions, true, "Select");
        assert_eq!(view.selected, BTreeSet::from([other_group]));
    }

    #[test]
    fn review_actions_use_the_retained_original_and_actual_returned_container() {
        let mut row = generated_rows().remove(0);
        let backup = row.path.with_file_name(".return-original-generated.backup");
        let replacement = row.path.with_extension("mp4");
        assert_eq!(review_media_path(&row, false), Some(row.path.as_path()));
        assert!(review_media_path(&row, true).is_none());
        row.original_backup = Some(backup.clone());
        row.approved_replacement = Some(replacement.clone());
        assert_eq!(review_media_path(&row, false), Some(backup.as_path()));
        assert_eq!(review_media_path(&row, true), Some(replacement.as_path()));
    }

    #[test]
    fn file_review_follows_highlight_while_bulk_recovery_keeps_its_ticks() {
        let rows = generated_rows();
        let visible: Vec<_> = rows.iter().collect();
        let checked = [&rows[0]];
        assert_eq!(
            review_row(&visible, &checked, Some(&rows[1].path))
                .unwrap()
                .path,
            rows[1].path
        );
        assert_eq!(selected_recovery_rows(&checked)[0].path, rows[0].path);
        assert_eq!(
            review_row(&visible, &checked, None).unwrap().path,
            rows[0].path
        );
    }

    #[test]
    fn both_recovered_videos_can_be_reviewed_with_their_checkboxes_retained() {
        let mut rows = generated_rows();
        rows[0].status = crate::health::SALVAGED.into();
        rows[0].output_path = Some(PathBuf::from(r"C:\generated\output\one.mkv"));
        let mut view = HealthUi::new();
        rows[0].size_bytes = 100;
        rows[1].size_bytes = 1;
        let mut all_rows = rows.clone();
        all_rows.extend((2..22).map(|index| HealthRow {
            path: PathBuf::from(format!(r"C:\generated\unchecked{index}.mkv")),
            output_path: Some(PathBuf::from(format!(
                r"C:\generated\output\unchecked{index}.mkv"
            ))),
            size_bytes: index,
            ..rows[0].clone()
        }));
        view.table.sort = Some((2, false));
        view.accept_report(HealthReport {
            rows: all_rows,
            completed: true,
            operation: crate::health::AUTOMATIC_RECOVERY_OPERATION.into(),
            ..Default::default()
        });
        view.selected
            .extend(rows.iter().map(|row| row.path.clone()));
        assert_eq!(view.group, RecoveryGroup::ReadyToReview);
        let ctx = egui::Context::default();
        let settings = Settings::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 720.0));
        let last_actions = std::cell::RefCell::new(Vec::new());
        let draw = |view: &mut HealthUi, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        *last_actions.borrow_mut() =
                            view.show(ui, &settings, &[], false, None, &[]);
                    });
                },
            )
        };
        let click = |view: &mut HealthUi, caption: &str| {
            let pos = draw(view, vec![])
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) if text.galley.text() == caption => {
                        Some(egui::Rect::from_min_size(text.pos, text.galley.size()).center())
                    }
                    _ => None,
                })
                .expect("Review navigation is visible");
            for pressed in [true, false] {
                let _ = draw(
                    view,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
        };
        assert_eq!(view.focused.as_ref(), Some(&rows[0].path));
        click(&mut view, "Review Recovered Copies (2)");
        assert_eq!(view.group, RecoveryGroup::ReadyToReview);
        click(&mut view, "Ready to Review (2 of 22)");
        assert_eq!(view.visible_queue_count(), 2);
        view.reveal_focus = false;
        click(&mut view, "Next");
        assert!(view.reveal_focus);
        assert_eq!(view.focused.as_ref(), Some(&rows[1].path));
        assert_eq!(view.selected.len(), 2);
        view.reveal_focus = false;
        click(&mut view, "Previous");
        assert!(view.reveal_focus);
        assert_eq!(view.focused.as_ref(), Some(&rows[0].path));
        click(&mut view, "Show All Recovered Copies");
        assert_eq!(view.visible_queue_count(), 22);

        // In the short, sorted dock the adjacent result is outside the viewport.
        let dock = egui::Context::default();
        let draw_dock = |view: &mut HealthUi, filename: &str| {
            let output = dock.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000.0, 185.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        view.show_results(ui, &settings, false, false, &[]);
                    });
                },
            );
            output.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Text(text) if text.galley.text() == filename
                    && shape.clip_rect.contains(egui::Rect::from_min_size(text.pos, text.galley.size()).center())
            ))
        };
        assert!(draw_dock(&mut view, "one.mkv"));
        assert!(!draw_dock(&mut view, "two.mkv"));
        view.focused = Some(PathBuf::from(r"C:\generated\unchecked2.mkv"));
        click(&mut view, "Next");
        assert!(draw_dock(&mut view, "two.mkv"));
        assert!(!view.reveal_focus);
        view.focused = Some(PathBuf::from(r"C:\generated\unchecked21.mkv"));
        click(&mut view, "Previous");
        assert!(draw_dock(&mut view, "one.mkv"));
        assert!(!view.reveal_focus);
        click(&mut view, "Review Recovered Copies (2)");
        assert_eq!(view.visible_queue_count(), 2);

        let output = rows[0].output_path.clone().unwrap();
        view.replacement_review = Some((rows[0].clone(), output.clone()));
        let _ = draw(&mut view, vec![]);
        let _ = draw(&mut view, vec![]);
        click(&mut view, "Save & Review Later");
        assert!(!view.replacement_pending());
        assert!(matches!(
            last_actions.borrow().as_slice(),
            [HealthAction::DeferReplacement]
        ));
        let saved_copy = view
            .report
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .find(|row| row.path == rows[0].path)
            .unwrap();
        assert_eq!(saved_copy.output_path.as_ref(), Some(&output));
        assert!(saved_copy.approved_replacement.is_none());

        view.replacement_review = Some((rows[0].clone(), output.clone()));
        let _ = draw(&mut view, vec![]);
        let _ = draw(&mut view, vec![]);
        assert!(!view.replacement_remove_backup);
        click(&mut view, "Remove original backup after verification");
        click(&mut view, "Replace and Remove Backup");
        assert!(matches!(
            last_actions.borrow().as_slice(),
            [HealthAction::ApproveReplacement { row, output: selected, remove_backup: true }]
                if row.path == rows[0].path && selected == &output
        ));

        let backup = rows[0]
            .path
            .with_file_name(".return-original-generated.backup");
        let approved = HealthRow {
            approved_replacement: Some(rows[0].path.clone()),
            original_backup: Some(backup.clone()),
            ..rows[0].clone()
        };
        view.accept_report(HealthReport {
            rows: vec![approved],
            operation: "Reviewed replacement".into(),
            completed: true,
            ..Default::default()
        });
        let _ = draw(&mut view, vec![]);
        let visible: Vec<_> = view
            .report
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .filter(|row| view.group.visible(row, view.review_scope.as_ref()))
            .collect();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].path, rows[1].path);
        assert_eq!(view.focused.as_ref(), Some(&rows[1].path));

        view.group = RecoveryGroup::Resolved;
        click(&mut view, "Remove Original Backup…");
        assert!(view.replacement_pending());
        let _ = draw(&mut view, vec![]);
        click(&mut view, "Remove Original Backup");
        assert!(matches!(
            last_actions.borrow().as_slice(),
            [HealthAction::RemoveOriginalBackup(row)]
                if row.path == rows[0].path && row.original_backup.as_ref() == Some(&backup)
        ));
    }

    #[test]
    fn replacement_decisions_stay_on_screen_with_long_paths_and_large_text() {
        for (width, height, zoom) in [
            (490.0, 360.0, 1.0),
            (620.0, 440.0, 1.0),
            (980.0, 720.0, 2.0),
        ] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let path = PathBuf::from(format!(
                r"C:\generated\{}clip.wmv",
                r"a long directory name\".repeat(22)
            ));
            let output = path.with_extension("mkv");
            let pair = crate::return_outputs::RecordedPair {
                audio_repair_stream: None,
                original_path: path.clone(),
                output_path: output.clone(),
                target_path: output.clone(),
                original_length: 1234,
                output_length: 1200,
                original_sha256: "a".repeat(64),
                output_sha256: "b".repeat(64),
            };
            let row = HealthRow {
                path: path.clone(),
                recovery_pair: Some(pair),
                ..Default::default()
            };
            let mut buttons = None;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..Default::default()
            };
            for _ in 0..4 {
                let _ = ctx.run(input.clone(), |ctx| {
                    let dialog =
                        replacement_dialog(ctx, &row, &output, &mut false, false, &mut vec![]);
                    buttons = Some((ctx.content_rect(), dialog.inner.0.rect, dialog.inner.1.rect));
                });
            }
            let (screen, approve, keep) = buttons.unwrap();
            assert!(
                screen.contains_rect(approve) && screen.contains_rect(keep),
                "{screen:?}: {approve:?}, {keep:?}"
            );
        }
    }

    #[test]
    fn partial_recovery_notice_survives_row_updates_and_clears_after_complete_reload() {
        let mut ui = HealthUi::new();
        let report = || HealthReport {
            operation: "Saved video recoveries".into(),
            ..Default::default()
        };
        ui.accept_report(HealthReport {
            recovery_warning: Some("One saved record could not be read.".into()),
            ..report()
        });
        ui.accept_report(HealthReport {
            operation: "Reviewed replacement".into(),
            ..Default::default()
        });
        assert!(ui.report.as_ref().unwrap().recovery_warning.is_some());
        ui.accept_report(report());
        assert!(ui.report.as_ref().unwrap().recovery_warning.is_none());
    }

    #[test]
    fn recovery_groups_distinguish_review_and_recheck_only_the_unavailable_location() {
        let missing = |path: &str| HealthRow {
            path: path.into(),
            status: crate::health::UNCHECKED.into(),
            details: "Inspect path: generated disconnected share (os error 53)".into(),
            ..Default::default()
        };
        let first = missing(r"Y:\generated\first.mkv");
        let second = missing(r"y:\generated\second.mkv");
        let other = missing(r"\\server\share\generated\other.mkv");
        let recovered = HealthRow {
            path: r"Y:\generated\ready.mkv".into(),
            status: crate::health::SALVAGED.into(),
            output_path: Some(r"D:\generated\ready.mkv".into()),
            ..Default::default()
        };
        let approved = HealthRow {
            approved_replacement: recovered.output_path.clone(),
            ..recovered.clone()
        };
        assert_eq!(RecoveryGroup::for_row(&first), RecoveryGroup::NeedsAction);
        assert_eq!(
            RecoveryGroup::for_row(&recovered),
            RecoveryGroup::ReadyToReview
        );
        assert_eq!(RecoveryGroup::for_row(&approved), RecoveryGroup::Resolved);
        let groups = unavailable_source_groups([&first, &second, &recovered, &other]);
        assert_eq!(groups.len(), 2);
        let drive = groups
            .iter()
            .find(|(name, _)| name.starts_with("Y:"))
            .unwrap();
        assert_eq!(
            drive.1.iter().map(|row| &row.path).collect::<Vec<_>>(),
            vec![&first.path, &second.path]
        );
    }

    #[test]
    fn recovery_merge_preserves_hidden_rows_and_clears_stale_confirmation() {
        let rows = generated_rows();
        let path = rows[0].path.clone();
        let mut view = HealthUi::new();
        view.accept_report(HealthReport {
            rows: rows.clone(),
            ..Default::default()
        });
        view.remove_from_view(std::slice::from_ref(&path), false);
        view.replacement_review = Some((rows[0].clone(), "recovered.mkv".into()));
        let incoming = HealthRow {
            path: path.to_string_lossy().to_ascii_lowercase().into(),
            status: crate::health::SALVAGE_FAILED.into(),
            ..rows[0].clone()
        };
        view.accept_report(HealthReport {
            operation: "Automatic video recovery".into(),
            rows: vec![incoming],
            ..Default::default()
        });
        assert_eq!(view.queue_count(), 1);
        assert!(!view.replacement_pending());
        assert!(view.undo_queue_view(false));
        let row = view.queue_rows().next().unwrap();
        assert_eq!(row.path.as_os_str(), path.as_os_str());
        assert_eq!(row.status, crate::health::SALVAGE_FAILED);
    }

    #[test]
    fn cancelled_location_recheck_keeps_unchecked_originals_available_for_retry() {
        let unavailable = |path: &str| HealthRow {
            path: path.into(),
            status: crate::health::UNCHECKED.into(),
            details: "Source missing: drive unavailable".into(),
            ..Default::default()
        };
        let first = unavailable(r"Y:\generated\first.mkv");
        let second = unavailable(r"Y:\generated\second.mkv");
        let other = unavailable(r"Z:\generated\other.mkv");
        let mut view = HealthUi::new();
        view.accept_report(HealthReport {
            rows: vec![first.clone(), second.clone(), other.clone()],
            ..Default::default()
        });
        view.accept_report(HealthReport {
            operation: "Rechecked unavailable originals".into(),
            stopped: true,
            rows: vec![
                HealthRow {
                    status: crate::health::CLEAN.into(),
                    details: String::new(),
                    ..first
                },
                HealthRow {
                    status: crate::health::STOPPED.into(),
                    details: String::new(),
                    ..second
                },
            ],
            ..Default::default()
        });

        let report = view.report.as_ref().unwrap();
        assert!(report.stopped);
        assert_eq!(report.rows.len(), 3);
        assert_eq!(
            RecoveryGroup::for_row(&report.rows[0]),
            RecoveryGroup::Resolved
        );
        assert!(report.rows[1].source_missing());
        assert_eq!(report.rows[2].path, other.path);
        assert!(report.rows[2].source_missing());
    }

    #[test]
    fn recovery_labels_show_next_step_and_classify_legacy_missing_sources() {
        let mut row = HealthRow {
            status: crate::health::SALVAGE_FAILED.into(),
            details: "Cannot hold the source read-only (os error 3)".into(),
            ..Default::default()
        };
        assert!(display_status(&row).starts_with("Source missing"));
        row.status = crate::health::REMUXED.into();
        assert_eq!(
            display_status(&row),
            "Recovered copy ready — review before replacing"
        );
        row.status = crate::health::SALVAGED.into();
        assert!(display_status(&row).contains("possible content loss"));
    }
    #[test]
    fn populated_integrity_details_remain_within_small_and_large_viewports() {
        for (width, height) in [(1240.0, 880.0), (620.0, 440.0), (490.0, 360.0)] {
            let context = egui::Context::default();
            let mut view = HealthUi::new();
            let mut row = generated_rows().remove(0);
            row.details = "Generated technical detail. ".repeat(100);
            row.duration_seconds = 3600.0;
            row.stream_count = 4;
            row.container_repair.state = AttemptState::Failed;
            row.container_repair.details = "Generated container failure; original retained.".into();
            row.salvage.state = AttemptState::Succeeded;
            let path = row.path.clone();
            view.accept_report(HealthReport {
                language: "en-GB".into(),
                operation: "Full Integrity Scan".into(),
                rows: vec![row],
                ..Default::default()
            });
            view.focused = Some(path);
            view.show_details = true;
            for _ in 0..4 {
                let _ = context.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, height),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        let _ = view.show_details_window(ctx);
                    },
                );
            }
            assert_eq!(
                context.data(|data| data.get_temp::<bool>(egui::Id::new("integrity-details-fits"))),
                Some(true),
                "Details exceeded {width} x {height}: {:?}",
                context.data(
                    |data| data.get_temp::<egui::Rect>(egui::Id::new("integrity-details-rect"))
                )
            );
        }
    }
    #[test]
    fn context_menu_preserves_checked_rows_and_uses_the_clicked_row_when_nothing_is_checked() {
        let rows = generated_rows();
        let mut selected: BTreeSet<_> = rows.iter().map(|row| row.path.clone()).collect();
        select_for_context(
            &mut selected,
            &rows[0].path,
            rows.iter().map(|row| &row.path),
        );
        assert_eq!(selected.len(), 2);
        let other = PathBuf::from("C:\\generated\\three.mkv");
        select_for_context(&mut selected, &other, rows.iter().map(|row| &row.path));
        assert_eq!(selected.len(), 2);
        select_for_context(&mut selected, &other, std::iter::once(&other));
        assert!(selected.contains(&other));
        assert_eq!(selected.len(), 3);
        selected.clear();
        select_for_context(&mut selected, &other, rows.iter().map(|row| &row.path));
        assert_eq!(selected, BTreeSet::from([other]));
    }

    #[test]
    fn removing_results_is_view_only_and_busy_operations_block_removal() {
        let rows = generated_rows();
        let mut state = HealthUi::new();
        let report_path = PathBuf::from("C:\\generated\\report.txt");
        state.accept_report(HealthReport {
            rows: rows.clone(),
            report_path: report_path.clone(),
            ..Default::default()
        });
        state.selected = rows.iter().map(|row| row.path.clone()).collect();
        state.focused = Some(rows[0].path.clone());
        state.remove_from_view(&[rows[0].path.clone()], true);
        assert_eq!(state.queue_count(), 2);
        assert_eq!(state.selected.len(), 2);
        state.remove_from_view(&[rows[0].path.clone()], false);
        assert_eq!(state.queue_count(), 1);
        assert_eq!(state.queue_rows().next().unwrap().path, rows[1].path);
        assert_eq!(state.focused, Some(rows[1].path.clone()));
        assert!(!state.selected.contains(&rows[0].path));
        let full_report = state.report.as_ref().unwrap();
        assert_eq!(full_report.rows.len(), 2);
        assert_eq!(full_report.report_path, report_path);
        assert_eq!(full_report.rows[0].path, rows[0].path);
        assert_eq!(full_report.rows[1].output_path, rows[1].output_path);
        state.accept_report(HealthReport {
            operation: "Separate repair copies".into(),
            rows: vec![rows[0].clone()],
            ..Default::default()
        });
        assert_eq!(
            state.queue_count(),
            1,
            "Recovery updates preserve view removals"
        );
        state.accept_report(HealthReport {
            operation: "Full integrity scan".into(),
            rows,
            ..Default::default()
        });
        assert_eq!(state.queue_count(), 2, "A fresh scan restores results");
    }

    #[test]
    fn undo_removal_restores_selection_but_keeps_new_recovery_evidence() {
        let rows = generated_rows();
        let mut state = HealthUi::new();
        state.accept_report(HealthReport {
            rows: rows.clone(),
            ..Default::default()
        });
        state.selected = rows.iter().map(|row| row.path.clone()).collect();
        state.focused = Some(rows[0].path.clone());
        state.show_details = true;
        let revision = state.presentation_revision();
        state.remove_from_view(&[rows[0].path.clone()], false);
        assert!(state.can_undo_queue_view());
        assert!(state.presentation_revision() > revision);
        assert!(!state.undo_queue_view(true));
        assert_eq!(state.queue_count(), 1);
        let mut recovered = rows[0].clone();
        recovered.container_repair.state = AttemptState::Failed;
        recovered.container_repair.details =
            "Generated recovery evidence recorded after removal".into();
        state.accept_report(HealthReport {
            operation: "Container repair".into(),
            rows: vec![recovered],
            ..Default::default()
        });
        assert!(state.undo_queue_view(false));
        assert_eq!(state.queue_count(), 2);
        assert_eq!(state.selected.len(), 2);
        assert_eq!(state.focused, Some(rows[0].path.clone()));
        assert!(state.show_details);
        assert_eq!(
            state.report.as_ref().unwrap().rows[0]
                .container_repair
                .details,
            "Generated recovery evidence recorded after removal"
        );
        assert!(!state.can_undo_queue_view());
        assert!(!state.undo_queue_view(false));
    }

    #[test]
    fn undo_clear_is_session_only_and_never_changes_the_full_report() {
        let mut state = HealthUi::new();
        let report = HealthReport {
            rows: generated_rows(),
            ..Default::default()
        };
        state.accept_report(report.clone());
        let before = serde_json::to_value(&state.report).unwrap();
        state.clear_queue_view(false);
        assert_eq!(state.queue_count(), 0);
        assert!(state.can_undo_queue_view());
        assert_eq!(serde_json::to_value(&state.report).unwrap(), before);
        assert!(state.undo_queue_view(false));
        assert_eq!(state.queue_count(), 2);
        assert_eq!(serde_json::to_value(&state.report).unwrap(), before);
        state.clear_queue_view(false);
        state.accept_report(report.clone());
        assert!(!state.can_undo_queue_view());
        state.clear_queue_view(false);
        state.clear();
        assert!(!state.can_undo_queue_view());
        assert!(state.report.is_none());
    }

    #[test]
    fn health_open_controls_use_recorded_names_without_storage_queries() {
        let unavailable = Path::new(r"\\unavailable-generated-host\share\video.mkv");
        assert_eq!(recorded_path(Some(unavailable)), Some(unavailable));
        assert_eq!(recorded_parent(Some(unavailable)), unavailable.parent());
        assert!(recorded_path(Some(Path::new(""))).is_none());
        assert!(recorded_parent(None).is_none());
        let ctx = egui::Context::default();
        let mut actions = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                review_menu_actions(ui, Some(unavailable), false, &mut actions);
            });
        });
        assert!(
            actions.is_empty(),
            "Rendering open controls must never start an open operation"
        );
    }

    #[test]
    fn automatic_recovery_guidance_tracks_eligibility_without_blocking_manual_actions() {
        let damaged = &generated_rows()[0];
        for (status, details, guidance) in [
            (
                crate::health::UNCHECKED,
                "Source missing: offline",
                "Locate File",
            ),
            (
                crate::health::UNCHECKED,
                "Source access denied: locked",
                "Integrity Details",
            ),
            (
                crate::health::RECOVERY_RECORD_PENDING,
                "",
                "Retry Saving Recovery Record",
            ),
            (crate::health::STOPPED, "", "Full Integrity Scan"),
        ] {
            let row = HealthRow {
                status: status.into(),
                details: details.into(),
                ..Default::default()
            };
            assert!(!row.can_auto_recover());
            assert!(recovery_policy(&[&row], false).recover);
            assert!(
                automatic_recovery_disabled_reason(&[&row], false)
                    .unwrap()
                    .contains(guidance)
            );
            assert!(automatic_recovery_disabled_reason(&[&row, damaged], false).is_none());
            assert!(
                automatic_recovery_disabled_reason(&[&row], true)
                    .unwrap()
                    .contains("active operation")
            );
        }
        assert!(
            automatic_recovery_disabled_reason(&[], false)
                .unwrap()
                .contains("checkboxes")
        );
    }

    #[test]
    fn recovery_and_remove_actions_use_explicit_selection_and_busy_policy() {
        let rows = generated_rows();
        assert_eq!(
            recovery_policy(&[], false),
            RecoveryPolicy {
                recover: false,
                remove: false
            }
        );
        assert_eq!(
            recovery_policy(&[&rows[1]], false),
            RecoveryPolicy {
                recover: false,
                remove: true
            }
        );
        assert_eq!(
            recovery_policy(&[&rows[0], &rows[1]], false),
            RecoveryPolicy {
                recover: true,
                remove: true
            }
        );
        assert_eq!(
            recovery_policy(&[&rows[0]], true),
            RecoveryPolicy {
                recover: false,
                remove: false
            }
        );
        assert!(
            recovery_disabled_reason(&[], false)
                .unwrap()
                .contains("checkboxes")
        );
        assert!(
            recovery_disabled_reason(&[&rows[1]], false)
                .unwrap()
                .contains("passed the integrity check")
        );
        assert!(
            recovery_disabled_reason(&[&rows[0]], true)
                .unwrap()
                .contains("active operation")
        );
        assert!(recovery_disabled_reason(&[&rows[0]], false).is_none());
    }

    #[test]
    fn review_navigation_and_coverage_follow_visible_table_order() {
        let rows = [("a", 100., 60.), ("b", 20., 18.), ("c", 0., 0.)].map(
            |(file, duration_seconds, decoded_seconds)| HealthRow {
                path: PathBuf::from(file),
                duration_seconds,
                decoded_seconds,
                ..Default::default()
            },
        );
        assert_eq!(coverage_ratio(&rows[2]), None);
        assert_eq!(
            review_order(
                &rows,
                &Default::default(),
                &Settings::default(),
                Some((5, false))
            ),
            [1, 0, 2]
        );
        assert_eq!(
            review_order(
                &rows,
                &BTreeSet::from([PathBuf::from("b")]),
                &Settings::default(),
                Some((1, false))
            ),
            [2, 0]
        );
    }

    #[test]
    fn integrity_sorting_is_stable_for_name_size_and_status() {
        let a = HealthRow {
            path: PathBuf::from("C:\\generated\\Alpha.mkv"),
            size_bytes: 50,
            status: crate::health::CLEAN.into(),
            ..Default::default()
        };
        let b = HealthRow {
            path: PathBuf::from("C:\\generated\\beta.mkv"),
            size_bytes: 20,
            status: crate::health::DAMAGED.into(),
            ..Default::default()
        };
        let rows = [a, b];
        let sorted = |column, ascending| {
            review_order(
                &rows,
                &Default::default(),
                &Settings::default(),
                Some((column, ascending)),
            )
        };
        assert_eq!(sorted(1, true), [0, 1]);
        assert_eq!(sorted(1, false), [1, 0]);
        assert_eq!(sorted(2, true), [1, 0]);
        assert_eq!(sorted(3, true), [1, 0]);
        assert_eq!(sorted(4, true), [0, 1]);
    }

    #[test]
    fn both_integrity_panes_reuse_one_order_for_large_reports() {
        let settings = Settings::default();
        let hidden = BTreeSet::new();
        let sort = Some((1, true));
        let rows: Vec<_> = (0..10_000)
            .map(|index| HealthRow {
                path: PathBuf::from(format!(r"C:\generated\Video-{}.mkv", index * 7919 % 10_000)),
                ..Default::default()
            })
            .collect();
        let mut cache = ReviewOrderCache::default();
        let start = std::time::Instant::now();
        let first = review_order(&rows, &hidden, &settings, sort);
        let second = review_order(&rows, &hidden, &settings, sort);
        let independent = start.elapsed();
        assert_eq!(first, second);
        let start = std::time::Instant::now();
        let first_ptr = cache.get(1, &rows, &hidden, &settings, sort).as_ptr();
        let shared = cache.get(1, &rows, &hidden, &settings, sort);
        let cold = start.elapsed();
        assert_eq!(first_ptr, shared.as_ptr());
        assert_eq!(shared, first);
        let start = std::time::Instant::now();
        for _ in 0..2 {
            assert_eq!(
                cache.get(1, &rows, &hidden, &settings, sort).as_ptr(),
                first_ptr
            );
        }
        let warm = start.elapsed();
        eprintln!(
            "Two integrity pane order requests for 10,000 rows. Independent {independent:?}, shared cold {cold:?}, shared warm {warm:?}"
        );
    }

    #[test]
    fn review_order_cache_reuses_indices_and_tracks_sort_exclusions_and_report_revisions() {
        let mut cache = ReviewOrderCache::default();
        let mut rows = generated_rows();
        let hidden = BTreeSet::new();
        let mut settings = Settings::default();
        let sort = Some((6, true));
        let first = cache.get(1, &rows, &hidden, &settings, sort);
        assert_eq!(first, [0, 1]);
        let first_ptr = first.as_ptr();
        assert_eq!(
            cache.get(1, &rows, &hidden, &settings, sort).as_ptr(),
            first_ptr
        );
        settings
            .excluded_paths
            .push(rows[0].path.display().to_string());
        assert_eq!(cache.get(1, &rows, &hidden, &settings, sort), [1, 0]);
        let names = Some((1, true));
        assert_eq!(cache.get(1, &rows, &hidden, &settings, names), [0, 1]);
        rows.swap(0, 1);
        assert_eq!(cache.get(2, &rows, &hidden, &settings, names), [1, 0]);
        let hidden = BTreeSet::from([rows[0].path.clone()]);
        assert_eq!(cache.get(3, &rows, &hidden, &settings, names), [1]);
    }

    #[test]
    fn compression_column_groups_allowed_and_avoided_in_both_directions() {
        let rows: Vec<_> = ["A", "B", "C"]
            .map(|name| HealthRow {
                path: PathBuf::from(name),
                ..Default::default()
            })
            .into();
        let settings = Settings {
            excluded_paths: vec!["B".into()],
            ..Default::default()
        };
        let mut order = [0, 1, 2];
        sort_integrity_queue(&mut order, &rows, &settings, 6, true);
        assert_eq!(order, [0, 2, 1]);
        sort_integrity_queue(&mut order, &rows, &settings, 6, false);
        assert_eq!(order, [1, 2, 0]);
    }

    #[test]
    fn an_older_backup_removal_keeps_the_current_result_and_retryable_state() {
        let mut latest = generated_rows().remove(0);
        latest.status = crate::health::RECOVERY_RECORD_PENDING.into();
        latest.output_path = Some(PathBuf::from(r"C:\generated\latest.mkv"));
        let earlier_pair = crate::return_outputs::RecordedPair {
            audio_repair_stream: None,
            original_path: latest.path.clone(),
            output_path: PathBuf::from(r"C:\generated\earlier.mkv"),
            original_length: 500,
            original_sha256: "original".into(),
            output_length: 400,
            output_sha256: "output".into(),
            target_path: latest.path.clone(),
        };
        let mut earlier = HealthRow {
            path: latest.path.clone(),
            approved_replacement: Some(latest.path.clone()),
            original_backup: Some(PathBuf::from(r"C:\generated\earlier.backup")),
            recovery_pair: Some(earlier_pair),
            ..Default::default()
        };
        let mut view = HealthUi::new();
        view.accept_report(HealthReport {
            rows: vec![latest.clone()],
            retained_backup_rows: vec![earlier.clone()],
            operation: "Saved video recoveries".into(),
            completed: true,
            ..Default::default()
        });
        view.report.as_mut().unwrap().retained_backup_rows.clear();
        for _ in 0..2 {
            view.accept_report(HealthReport {
                retained_backup_rows: vec![earlier.clone()],
                operation: crate::health::RECHECK_OPERATION.into(),
                completed: true,
                ..Default::default()
            });
            assert_eq!(view.report.as_ref().unwrap().retained_backup_rows.len(), 1);
        }
        earlier.original_backup_removed = true;
        earlier.original_backup = None;
        view.accept_report(HealthReport {
            rows: vec![earlier],
            operation: "Reviewed replacement".into(),
            completed: true,
            ..Default::default()
        });
        let report = view.report.unwrap();
        assert!(report.retained_backup_rows.is_empty());
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].output_path, latest.output_path);
        assert_eq!(
            RecoveryGroup::for_row(&report.rows[0]),
            RecoveryGroup::NeedsAction
        );
        assert!(result_summary(&report.rows[0]).contains("Retry Saving Recovery Record"));
    }

    #[test]
    fn interrupted_repair_replaces_previous_completion_state() {
        let mut ui = HealthUi::new();
        ui.accept_report(HealthReport {
            operation: "Full video integrity scan".into(),
            completed: true,
            ..Default::default()
        });
        ui.accept_report(HealthReport {
            operation: "Create repair copies".into(),
            stopped: true,
            completed: false,
            ..Default::default()
        });
        let report = ui.report.as_ref().unwrap();
        assert!(report.stopped);
        assert!(!report.completed);
    }

    #[test]
    fn legacy_attempts_remain_unknown_and_new_scan_attempts_are_explicit() {
        let row = generated_rows().remove(0);
        let mut value = serde_json::to_value(&row).unwrap();
        value.as_object_mut().unwrap().remove("container_repair");
        value.as_object_mut().unwrap().remove("salvage");
        let legacy: HealthRow = serde_json::from_value(value).unwrap();
        assert_eq!(legacy.container_repair.state, AttemptState::Unknown);
        assert_eq!(legacy.salvage.state, AttemptState::Unknown);
        assert_eq!(
            attempt_summary(&legacy),
            "Container: Unknown · Salvage: Unknown"
        );
        let fresh = HealthRow {
            container_repair: AttemptRecord::not_attempted(),
            salvage: AttemptRecord::not_attempted(),
            ..legacy
        };
        assert_eq!(
            attempt_summary(&fresh),
            "Container: Not Attempted · Salvage: Not Attempted"
        );
    }

    #[test]
    fn recovery_merge_preserves_independent_attempts_and_previous_validated_output() {
        let mut row = generated_rows().remove(0);
        let valid = PathBuf::from("C:\\generated\\validated.mkv");
        row.output_path = Some(valid.clone());
        row.output_duration_seconds = 80.0;
        row.output_stream_count = 2;
        row.container_repair = AttemptRecord {
            state: AttemptState::Succeeded,
            validated_output_path: Some(valid.clone()),
            details: "Previous valid container".into(),
            ..Default::default()
        };
        row.salvage = AttemptRecord::not_attempted();
        let mut ui = HealthUi::new();
        ui.accept_report(HealthReport {
            rows: vec![row.clone()],
            ..Default::default()
        });
        let mut failed = row.clone();
        failed.status = crate::health::SALVAGE_FAILED.into();
        failed.output_path = None;
        failed.container_repair = AttemptRecord::default();
        failed.salvage = AttemptRecord {
            state: AttemptState::Failed,
            unverified_output_path: Some(PathBuf::from("C:\\generated\\leftover.mkv")),
            ..Default::default()
        };
        ui.accept_report(HealthReport {
            operation: "Separate salvage copies".into(),
            rows: vec![failed],
            ..Default::default()
        });
        let result = &ui.report.as_ref().unwrap().rows[0];
        assert_eq!(result.container_repair, row.container_repair);
        assert_eq!(result.salvage.state, AttemptState::Failed);
        assert_eq!(validated_output(result), Some(valid.as_path()));
        assert_eq!(result.output_duration_seconds, 80.0);
        assert_eq!(result.output_stream_count, 2);
        let mut fresh = row;
        fresh.container_repair = AttemptRecord::not_attempted();
        fresh.salvage = AttemptRecord::not_attempted();
        fresh.output_path = None;
        ui.accept_report(HealthReport {
            operation: "Full integrity scan".into(),
            rows: vec![fresh],
            ..Default::default()
        });
        let result = &ui.report.as_ref().unwrap().rows[0];
        assert_eq!(result.container_repair.state, AttemptState::NotAttempted);
        assert!(
            validated_output(result).is_none(),
            "A fresh scan does not reuse a previous report's output"
        );
    }

    #[test]
    fn merged_recovery_uses_the_store_of_the_reviewable_copy() {
        let source = PathBuf::from(r"C:\generated\clip.mov");
        let a = PathBuf::from(r"C:\generated\store-a");
        let b = PathBuf::from(r"C:\generated\store-b");
        let copy_a = a.join("health-runs/run-a/copy.mkv");
        let copy_b = b.join("health-runs/run-b/copy.mkv");
        let mut previous = HealthRow {
            path: source.clone(),
            recovery_work: Some(a.clone()),
            salvage: AttemptRecord {
                state: AttemptState::Succeeded,
                validated_output_path: Some(copy_a.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let scan = HealthRow {
            path: source,
            recovery_work: Some(b.clone()),
            ..Default::default()
        };
        merge_recovery_row(&mut previous, scan.clone());
        assert_eq!(validated_recovery_output(&previous), Some(copy_a.as_path()));
        assert_eq!(previous.recovery_work.as_ref(), Some(&a));
        previous.approved_replacement = Some(copy_a.with_extension("returned.mkv"));
        merge_recovery_row(&mut previous, scan.clone());
        assert!(previous.approved_replacement.is_some());
        assert_eq!(previous.recovery_work.as_ref(), Some(&a));

        let fresh = HealthRow {
            container_repair: AttemptRecord {
                state: AttemptState::Succeeded,
                validated_output_path: Some(copy_b.clone()),
                ..Default::default()
            },
            ..scan
        };
        merge_recovery_row(&mut previous, fresh);
        assert_eq!(validated_recovery_output(&previous), Some(copy_b.as_path()));
        assert_eq!(previous.recovery_work.as_ref(), Some(&b));
        assert!(previous.approved_replacement.is_none());
    }

    #[test]
    fn accepted_recovery_queues_only_requested_suspect_results_and_restores_unstarted_history() {
        let mut rows = generated_rows();
        rows[0].salvage = AttemptRecord::not_attempted();
        let mut ui = HealthUi::new();
        ui.accept_report(HealthReport {
            rows: rows.clone(),
            ..Default::default()
        });
        let paths: Vec<_> = rows.iter().map(|row| row.path.clone()).collect();
        ui.mark_requested(RecoveryKind::Salvage, &paths);
        assert_eq!(
            ui.report.as_ref().unwrap().rows[0].salvage.state,
            AttemptState::Queued
        );
        assert_eq!(
            ui.report.as_ref().unwrap().rows[1].salvage.state,
            AttemptState::Unknown,
            "A clean result is not queued for recovery"
        );
        ui.set_active_recovery(None);
        assert_eq!(
            ui.report.as_ref().unwrap().rows[0].salvage.state,
            AttemptState::NotAttempted
        );
        assert_eq!(
            ui.report.as_ref().unwrap().rows[0].container_repair.state,
            AttemptState::Unknown
        );
        ui.mark_requested(RecoveryKind::ContainerRepair, &paths);
        ui.set_active_recovery(None);
        assert_eq!(
            ui.report.as_ref().unwrap().rows[0].container_repair.state,
            AttemptState::Unknown,
            "Unstarted legacy attempts remain unknown"
        );
    }

    #[test]
    fn started_recovery_without_a_final_record_is_stopped_and_keeps_validated_history() {
        let mut row = generated_rows().remove(0);
        let valid = PathBuf::from("C:\\generated\\validated.mkv");
        row.output_path = Some(valid.clone());
        row.salvage = AttemptRecord {
            state: AttemptState::Succeeded,
            validated_output_path: Some(valid.clone()),
            ..Default::default()
        };
        let mut ui = HealthUi::new();
        ui.accept_report(HealthReport {
            rows: vec![row.clone()],
            ..Default::default()
        });
        ui.mark_requested(RecoveryKind::Salvage, &[row.path.clone()]);
        assert!(ui.apply_attempt_progress(&serde_json::json!({"Event":"HealthAttemptStarted","RecoveryKind":"Salvage","File":row.path,"StartedUnixSeconds":123})));
        assert_eq!(
            ui.report.as_ref().unwrap().rows[0].salvage.state,
            AttemptState::InProgress
        );
        ui.set_active_recovery(None);
        let result = &ui.report.as_ref().unwrap().rows[0];
        assert_eq!(result.salvage.state, AttemptState::Stopped);
        assert!(
            result
                .salvage
                .details
                .contains("without a final attempt record")
        );
        assert_eq!(result.salvage.started_unix_seconds, Some(123));
        assert_eq!(validated_output(result), Some(valid.as_path()));
    }

    #[test]
    fn explicit_worker_finish_replaces_temporary_states_and_does_not_start_salvage() {
        let mut row = generated_rows().remove(0);
        row.container_repair = AttemptRecord::not_attempted();
        row.salvage = AttemptRecord::not_attempted();
        let mut ui = HealthUi::new();
        ui.accept_report(HealthReport {
            rows: vec![row.clone()],
            ..Default::default()
        });
        ui.mark_requested(RecoveryKind::ContainerRepair, &[row.path.clone()]);
        let mut finished = row.clone();
        finished.status = crate::health::CONTAINER_REPAIR_FAILED.into();
        finished.container_repair.state = AttemptState::Failed;
        assert!(ui.apply_attempt_progress(&serde_json::json!({"Event":"HealthAttemptFinished","RecoveryKind":"ContainerRepair","File":row.path,"Row":finished})));
        ui.set_active_recovery(None);
        let result = &ui.report.as_ref().unwrap().rows[0];
        assert_eq!(result.container_repair.state, AttemptState::Failed);
        assert_eq!(result.salvage.state, AttemptState::NotAttempted);
        assert!(needs_attention(result));
        let mut skipped = result.clone();
        skipped.salvage = AttemptRecord::default();
        ui.mark_requested(RecoveryKind::Salvage, &[row.path.clone()]);
        assert!(ui.apply_attempt_progress(&serde_json::json!({"Event":"HealthAttemptFinished","RecoveryKind":"Salvage","File":row.path,"Row":skipped})));
        ui.set_active_recovery(None);
        assert_eq!(
            ui.report.as_ref().unwrap().rows[0].salvage.state,
            AttemptState::Unknown,
            "A cancelled-before-start legacy record is authoritative"
        );
    }

    #[test]
    fn worker_progress_rejects_mismatched_or_unknown_result_paths() {
        let row = generated_rows().remove(0);
        let mut ui = HealthUi::new();
        ui.accept_report(HealthReport {
            rows: vec![row.clone()],
            ..Default::default()
        });
        let other = PathBuf::from("C:\\generated\\other.mkv");
        assert!(!ui.apply_attempt_progress(&serde_json::json!({"Event":"HealthAttemptStarted","RecoveryKind":"Salvage","File":other})));
        let mut mismatch = row.clone();
        mismatch.path = other;
        assert!(!ui.apply_attempt_progress(&serde_json::json!({"Event":"HealthAttemptFinished","RecoveryKind":"Salvage","File":row.path,"Row":mismatch})));
        assert_eq!(
            ui.report.as_ref().unwrap().rows[0].salvage.state,
            AttemptState::Unknown
        );
        assert!(ui.active_recovery.is_none());
    }

    #[test]
    fn validated_output_survives_later_failures_but_unverified_collision_is_not_promoted() {
        let mut row = generated_rows().remove(0);
        let valid = PathBuf::from("C:\\generated\\validated.mkv");
        let invalid = PathBuf::from("C:\\generated\\leftover.mkv");
        row.status = crate::health::SALVAGE_FAILED.into();
        row.output_path = Some(valid.clone());
        row.salvage = AttemptRecord {
            state: AttemptState::Failed,
            unverified_output_path: Some(invalid.clone()),
            ..Default::default()
        };
        assert_eq!(
            validated_output(&row),
            Some(valid.as_path()),
            "Legacy generic output_path records a previously validated output"
        );
        row.output_path = Some(invalid.clone());
        assert!(validated_output(&row).is_none());
        row.container_repair.validated_output_path = Some(valid.clone());
        assert_eq!(validated_output(&row), Some(valid.as_path()));
        row.salvage.validated_output_path = Some(invalid);
        assert_eq!(validated_output(&row), Some(valid.as_path()));
    }

    #[test]
    fn batch_attempt_summary_distinguishes_not_attempted_failed_and_unknown() {
        let mut a = generated_rows().remove(0);
        let mut b = a.clone();
        let c = a.clone();
        a.salvage = AttemptRecord::not_attempted();
        b.salvage.state = AttemptState::Failed;
        assert_eq!(
            attempt_selection_summary(&[&a, &b, &c], None, RecoveryKind::Salvage),
            "Not Attempted: 1 · Failed: 1 · Unknown: 1"
        );
        assert_eq!(
            attempt_selection_summary(&[], Some(&b), RecoveryKind::Salvage),
            "Focused Result: Failed"
        );
        for status in [
            crate::health::CONTAINER_REPAIR_FAILED,
            crate::health::SALVAGE_FAILED,
        ] {
            a.status = status.into();
            assert!(recovery_policy(&[&a], false).recover);
        }
    }

    #[test]
    fn clear_integrity_queue_is_view_only_and_respects_busy_guard() {
        let rows = generated_rows();
        let mut ui = HealthUi::new();
        ui.accept_report(HealthReport {
            rows: rows.clone(),
            ..Default::default()
        });
        ui.selected = rows.iter().map(|row| row.path.clone()).collect();
        ui.clear_queue_view(true);
        assert_eq!(ui.queue_count(), 2);
        ui.clear_queue_view(false);
        assert_eq!(ui.queue_count(), 0);
        assert!(ui.selected.is_empty());
        assert_eq!(
            ui.report.as_ref().unwrap().rows.len(),
            2,
            "No report rows or media are deleted"
        );
    }

    #[test]
    fn integrity_details_open_without_rendering_the_results_table() {
        let row = generated_rows().remove(0);
        let mut state = HealthUi::new();
        state.accept_report(HealthReport {
            rows: vec![row],
            ..Default::default()
        });
        state.show_details = true;
        let context = egui::Context::default();
        for _ in 0..2 {
            let _ = context.run(egui::RawInput::default(), |context| {
                assert!(
                    state.show_details_window(context).is_empty(),
                    "Display-only details cannot start recovery or open media"
                );
            });
        }
        assert!(state.show_details);
        assert_eq!(
            state.visible_rows(),
            0,
            "No queue rendering is required in Activity or the combined view"
        );
        let rect = context
            .memory(|memory| memory.area_rect(egui::Id::new("integrity-details")))
            .expect("Independent details window must be registered");
        assert!(rect.width() > 0.0 && rect.height() > 0.0);
    }
}

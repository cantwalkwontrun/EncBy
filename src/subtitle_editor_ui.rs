// Language: en-GB
//! Native subtitle editing. Drafts are independent from disposable media jobs.
use crate::subtitle::{
    self, DraftStore, DraftSummary, SubtitleColour, SubtitleDocument, SubtitleFormat,
    SubtitleHistory, SubtitleResult, SubtitleWarning,
};
use crate::themes::Checkbox;
use eframe::egui::{self, Color32};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashSet},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static DRAFT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubtitleOutput {
    #[default]
    Embed,
    Alongside,
    Both,
    Plain,
    Burn,
}
impl SubtitleOutput {
    pub fn label(self) -> &'static str {
        match self {
            Self::Embed => "Embedded Track",
            Self::Alongside => "Styled Subtitle Alongside",
            Self::Both => "Embedded And Alongside",
            Self::Plain => "Plain SRT Alongside",
            Self::Burn => "Burn Into Picture",
        }
    }
    pub fn description(self) -> &'static str {
        match self {
            Self::Embed => {
                "A selectable subtitle track travels with the video. Use MKV to retain ASS styling; playback appearance can depend on the player."
            }
            Self::Alongside => {
                "Save an editable ASS subtitle beside the video. It keeps timing, font, colour and effects without encoding the picture."
            }
            Self::Both => {
                "Include a selectable ASS track in MKV and save an editable styled copy alongside it."
            }
            Self::Plain => {
                "Save text and millisecond timing as SRT. Fonts, position, outline, shadow and ASS effects cannot reliably be preserved."
            }
            Self::Burn => {
                "Render subtitles permanently into the picture. This requires video encoding, and the subtitles cannot be switched off afterwards."
            }
        }
    }
}

pub struct SubtitleEditorUi {
    pub document: SubtitleDocument,
    pub output: SubtitleOutput,
    pub revision: u64,
    pub status: Option<String>,
    pub error: Option<String>,
    history: SubtitleHistory,
    selected: BTreeSet<u64>,
    anchor: Option<usize>,
    edit_id: Option<u64>,
    text_buffer: String,
    start_buffer: String,
    end_buffer: String,
    offset_seconds: f64,
    store: Option<DraftStore>,
    allow_persistence: bool,
    draft_id: String,
    saved_draft: Option<SubtitleDocument>,
    dirty: bool,
    last_change: Instant,
    last_checkpoint: Instant,
    edit_group: &'static str,
    drafts: Vec<DraftSummary>,
    show_drafts: bool,
    fonts: Vec<String>,
    warnings: Vec<SubtitleWarning>,
    warning_revision: u64,
    last_validation: Instant,
    preview_request: Option<(u64, u64, bool)>,
}

impl SubtitleEditorUi {
    pub fn new(allow_persistence: bool) -> Self {
        let (store, error) = if allow_persistence {
            match DraftStore::open_default() {
                Ok(store) => (Some(store), None),
                Err(error) => (None, Some(error)),
            }
        } else {
            (None, None)
        };
        Self {
            document: SubtitleDocument::new(),
            output: SubtitleOutput::default(),
            revision: 0,
            status: None,
            error,
            history: SubtitleHistory::default(),
            selected: BTreeSet::new(),
            anchor: None,
            edit_id: None,
            text_buffer: String::new(),
            start_buffer: String::new(),
            end_buffer: String::new(),
            offset_seconds: 0.0,
            store,
            allow_persistence,
            draft_id: new_draft_id(),
            saved_draft: None,
            dirty: false,
            last_change: Instant::now(),
            last_checkpoint: Instant::now() - Duration::from_secs(2),
            edit_group: "",
            drafts: Vec::new(),
            show_drafts: false,
            fonts: installed_fonts(),
            warnings: Vec::new(),
            warning_revision: u64::MAX,
            last_validation: Instant::now() - Duration::from_secs(2),
            preview_request: None,
        }
    }
    pub fn replace_document(&mut self, document: SubtitleDocument) -> bool {
        if let Err(error) = document.validate() {
            self.error = Some(error);
            return false;
        }
        if self.preserve_before_replacing().is_err() {
            return false;
        }
        self.document = document;
        self.draft_id = new_draft_id();
        self.saved_draft = None;
        self.history.clear();
        self.selected.clear();
        self.edit_id = None;
        self.anchor = None;
        self.touch();
        self.dirty = self.document != SubtitleDocument::default();
        if let Some(cue) = self.document.cues.first() {
            self.selected.insert(cue.id);
        }
        self.sync_edit_buffers();
        true
    }
    // Track switches preserve the optimistic-write baseline for conflict detection.
    pub(super) fn checkpoint_track(&mut self) -> SubtitleResult<Option<String>> {
        self.preserve_before_replacing()?;
        Ok(self
            .saved_draft
            .as_ref()
            .filter(|saved| **saved == self.document)
            .map(|_| self.draft_id.clone()))
    }
    pub(super) fn reopen_track(&mut self, document: SubtitleDocument, id: Option<String>) -> bool {
        if !self.replace_document(document) {
            return false;
        }
        if let Some(id) = id {
            self.draft_id = id;
            self.saved_draft = Some(self.document.clone());
            self.dirty = false;
        }
        true
    }
    pub fn has_unsaved_changes(&self) -> bool {
        self.dirty || self.has_pending_timing()
    }
    pub fn has_pending_timing(&self) -> bool {
        self.edit_id
            .and_then(|id| self.document.cues.iter().find(|cue| cue.id == id))
            .is_some_and(|cue| {
                self.start_buffer != subtitle::format_timecode(cue.start_ms)
                    || self.end_buffer != subtitle::format_timecode(cue.end_ms)
            })
    }
    /// Commit valid buffered timings before an action can leave or export this
    /// cue. Invalid input remains visible and the last valid document is intact.
    pub fn commit_pending_timing(&mut self) -> SubtitleResult<()> {
        if !self.has_pending_timing() {
            return Ok(());
        }
        let Some(id) = self.edit_id else {
            return Ok(());
        };
        let result = self.apply_timing_value(id);
        if let Err(error) = &result {
            self.error = Some(format!("Timing not applied: {error}"));
        }
        result
    }
    fn revert_pending_timing(&mut self) {
        if let Some(cue) = self
            .edit_id
            .and_then(|id| self.document.cues.iter().find(|cue| cue.id == id))
        {
            self.start_buffer = subtitle::format_timecode(cue.start_ms);
            self.end_buffer = subtitle::format_timecode(cue.end_ms);
        }
        self.error = None;
    }
    /// Cue review uses the same media preview and audio clock as trim review.
    pub fn take_preview_request(&mut self) -> Option<(u64, u64, bool)> {
        self.preview_request.take()
    }
    // Commit an inactive track against its actual saved revision before updating memory.
    pub(super) fn save_track_style(
        &self,
        id: Option<&str>,
        before: &SubtitleDocument,
        after: &SubtitleDocument,
    ) -> SubtitleResult<Option<String>> {
        if !self.allow_persistence {
            return Ok(None);
        }
        let store = self
            .store
            .as_ref()
            .ok_or("Subtitle draft storage is unavailable.")?;
        let key = id.map(str::to_owned).unwrap_or_else(new_draft_id);
        if !store.save_checked(&key, id.map(|_| before), after)? {
            return Err("An inactive subtitle draft changed elsewhere. Reopen it before applying appearance.".into());
        }
        Ok(Some(key))
    }
    pub fn save_draft(&mut self) -> SubtitleResult<()> {
        self.commit_pending_timing()?;
        if !self.allow_persistence {
            return Ok(());
        }
        let result = (|| -> SubtitleResult<bool> {
            let store = self.store.as_ref().ok_or("Recoverable subtitle storage is unavailable. Export the current work before replacing this draft.")?;
            if store.save_checked(&self.draft_id, self.saved_draft.as_ref(), &self.document)? {
                return Ok(false);
            }
            let separate = new_draft_id();
            if !store.save_checked(&separate, None, &self.document)? {
                return Err(
                    "A new draft ID collided. Your edits remain open for another save.".into(),
                );
            }
            self.draft_id = separate;
            Ok(true)
        })();
        match result {
            Ok(conflict) => {
                self.saved_draft = Some(self.document.clone());
                self.dirty = false;
                self.error = None;
                self.status = Some(if conflict {
                    "The draft changed in another window. Your edits were saved as a separate recoverable draft."
                } else {
                    "Subtitle draft saved for recovery."
                }.into());
                Ok(())
            }
            Err(error) => {
                self.error = Some(error.clone());
                Err(error)
            }
        }
    }
    pub fn poll_autosave(&mut self) {
        if self.allow_persistence
            && self.dirty
            && !self.has_pending_timing()
            && self.last_change.elapsed() >= Duration::from_millis(900)
            && self.save_draft().is_err()
        {
            self.last_change = Instant::now() + Duration::from_secs(4);
        }
    }
    pub fn show_output(&mut self, ui: &mut egui::Ui) {
        let before = self.output;
        egui::ComboBox::from_id_salt("subtitle-output-mode")
            .selected_text(self.output.label())
            .show_ui(ui, |ui| {
                for mode in [
                    SubtitleOutput::Embed,
                    SubtitleOutput::Alongside,
                    SubtitleOutput::Both,
                    SubtitleOutput::Plain,
                    SubtitleOutput::Burn,
                ] {
                    ui.selectable_value(&mut self.output, mode, mode.label())
                        .on_hover_text(mode.description());
                }
            })
            .response
            .on_hover_text(self.output.description());
        if before != self.output {
            self.revision = self.revision.wrapping_add(1);
        }
    }
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        position_ms: u64,
        duration_ms: Option<u64>,
        preview_allowed: bool,
    ) -> Option<u64> {
        self.poll_autosave();
        if self.dirty {
            ui.ctx().request_repaint_after(Duration::from_millis(400));
        }
        let mut seek = None;
        ui.horizontal_wrapped(|ui| {
            if ui.button("New Subtitle").clicked() && self.replace_document(SubtitleDocument::new())
            {
                self.status =
                    Some("New subtitle draft created. Add a cue at the playhead to begin.".into());
            }
            if ui
                .button("Import Text Subtitle")
                .on_hover_text("Import SRT or ASS. The imported original is never overwritten.")
                .clicked()
            {
                self.import_dialog();
            }
            if ui
                .add_enabled(self.allow_persistence, egui::Button::new("Load Draft"))
                .clicked()
            {
                self.refresh_drafts();
                self.show_drafts = !self.show_drafts;
            }
            if ui
                .button("Export Subtitle")
                .on_hover_text("Export to a new destination. Existing documents are protected.")
                .clicked()
            {
                self.export_dialog();
            }
            if ui
                .add_enabled(self.history.can_undo(), egui::Button::new("Undo"))
                .clicked()
                && self.commit_pending_timing().is_ok()
                && self.history.undo(&mut self.document)
            {
                self.edit_group = "";
                self.touch();
                self.reconcile_history_selection();
            }
            if ui
                .add_enabled(self.history.can_redo(), egui::Button::new("Redo"))
                .clicked()
                && self.commit_pending_timing().is_ok()
                && self.history.redo(&mut self.document)
            {
                self.edit_group = "";
                self.touch();
                self.reconcile_history_selection();
            }
        });
        if self.show_drafts {
            self.draft_picker(ui);
        }
        if self.history.memory_limited() {
            ui.weak("Undo history uses an estimated 64 MiB budget. Older steps are discarded; a document larger than that budget cannot be recorded for Undo or Redo. The current document is retained.");
        }
        let mut metadata_title = self.document.title.clone();
        let mut metadata_language = self.document.language.clone();
        ui.horizontal_wrapped(|ui| {
            metadata_fields(ui, &mut metadata_title, &mut metadata_language);
            if self.allow_persistence {
                ui.weak(if self.has_pending_timing() {
                    "Timing not applied"
                } else if self.dirty {
                    "Draft awaiting save"
                } else {
                    "Recoverable draft"
                });
            }
        });
        self.apply_metadata(metadata_title, metadata_language);
        ui.add_space(6.0);
        ui.strong(format!("Cues ({})", self.document.cues.len()))
            .on_hover_text("Select a cue to edit it. Ctrl/Command-click toggles selection; Shift-click selects a range. Double-click seeks to the cue.");
        ui.horizontal_wrapped(|ui| {
            if ui.button("Add At Playhead").clicked() {self.add_at_playhead(position_ms,duration_ms);}
            if ui.add_enabled(!self.selected.is_empty(), egui::Button::new("Delete Selected")).clicked()
                && self.commit_pending_timing().is_ok()
            {
                let ids = self.selected.iter().copied().collect::<Vec<_>>();
                self.checkpoint("delete", true);
                self.document.delete_cues(&ids);
                self.selected.clear();
                self.structure_changed();
                self.touch();
            }
            if ui.add_enabled(self.selected.len() == 1, egui::Button::new("Split At Playhead")).clicked()
                && self.commit_pending_timing().is_ok()
                && let Some(id) = self.selected.iter().next().copied()
            {
                self.checkpoint("split", true);
                match self.document.split_cue(id, position_ms) {
                    Ok(next) => {
                        self.selected.insert(next);
                        self.structure_changed();
                        self.touch();
                        self.status = Some("Cue split. The text is retained in both halves. Edit each half to suit the dialogue.".into());
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            if ui.add_enabled(self.selected.len() > 1, egui::Button::new("Merge Selected")).clicked()
                && self.commit_pending_timing().is_ok()
            {
                let ids = self.selected.iter().copied().collect::<Vec<_>>();
                self.checkpoint("merge", true);
                match self.document.merge_cues(&ids) {
                    Ok(id) => {
                        self.selected.clear();
                        self.selected.insert(id);
                        self.structure_changed();
                        self.touch();
                        self.status = Some("Cues merged using readable text and the first cue's style. Review any previous character effects.".into());
                    }
                    Err(error) => self.error = Some(error),
                }
            }
        });
        let row_height = cue_row_height(ui);
        let mut clicked = None;
        egui::ScrollArea::vertical()
            .id_salt("subtitle-cue-list")
            .max_height(230.0)
            .show_rows(ui, row_height, self.document.cues.len(), |ui, rows| {
                for index in rows {
                    let cue = &self.document.cues[index];
                    let first = cue.text.lines().next().unwrap_or("Empty Cue");
                    let preview = first.chars().take(95).collect::<String>();
                    let label = format!(
                        "{}    {} – {}    {}",
                        index + 1,
                        subtitle::format_timecode(cue.start_ms),
                        subtitle::format_timecode(cue.end_ms),
                        preview
                    );
                    let response = cue_row(ui, label, self.selected.contains(&cue.id), row_height);
                    if response.clicked() {
                        let modifiers = ui.input(|i| i.modifiers);
                        clicked = Some((
                            index,
                            modifiers.command || modifiers.ctrl,
                            modifiers.shift,
                            response.double_clicked(),
                        ));
                    }
                }
            });
        if let Some((index, toggle, range, double)) = clicked {
            self.select_index(index, toggle, range);
            if double {
                seek = self.document.cues.get(index).map(|c| c.start_ms);
            }
        }
        if self.document.cues.is_empty() {
            ui.weak("Add a cue, import a text subtitle, or recover a draft. The preview above shows the result at the playhead.");
        }
        if let Some(id) = self.edit_id {
            ui.add_space(8.0);
            ui.group(|ui| {
                ui.strong("Selected Cue");
                ui.horizontal_wrapped(|ui| {
                    let enter_timing=ui.input(|input|input.key_pressed(egui::Key::Enter));
                    let label=ui.label("Start");
                    let start=ui.add(egui::TextEdit::singleline(&mut self.start_buffer).desired_width(122.0)).labelled_by(label.id);
                    if ui.small_button("Set Start Here").clicked() {
                        self.start_buffer = subtitle::format_timecode(position_ms);
                        self.apply_timing(id);
                    }
                    let label=ui.label("End");
                    let end=ui.add(egui::TextEdit::singleline(&mut self.end_buffer).desired_width(122.0)).labelled_by(label.id);
                    if ui.small_button("Set End Here").clicked() {
                        self.end_buffer = subtitle::format_timecode(position_ms);
                        self.apply_timing(id);
                    }
                    if ui.button("Apply Timing").clicked() {
                        self.apply_timing(id);
                    }
                    if (start.has_focus()||end.has_focus()||start.lost_focus()||end.lost_focus())
                        && enter_timing {
                        ui.input_mut(|input|input.consume_key(egui::Modifiers::NONE,egui::Key::Enter));
                        self.apply_timing(id);
                    }
                    if self.has_pending_timing() {
                        ui.colored_label(ui.visuals().warn_fg_color,"Timing not applied");
                        if ui.small_button("Revert Timing").on_hover_text("Discard only unapplied start and end edits; retain the last valid cue timing.").clicked(){self.revert_pending_timing();}
                    }
                    if ui.add_enabled(preview_allowed,egui::Button::new("Seek To Cue")).clicked() {
                        seek = self
                            .document
                            .cues
                            .iter()
                            .find(|c| c.id == id)
                            .map(|c| c.start_ms);
                    }
                    for (label,repeat) in [("Play Cue",false),("Loop Cue",true)] {
                        if ui.add_enabled(preview_allowed,egui::Button::new(label)).clicked() {self.preview_request=self.document.cues.iter().find(|cue|cue.id==id).filter(|cue|cue.end_ms>cue.start_ms).map(|cue|(cue.start_ms,cue.end_ms,repeat));}
                    }
                });
                let changed = ui
                    .add(
                        egui::TextEdit::multiline(&mut self.text_buffer)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text(
                                "Enter subtitle text. Use a new line for a deliberate line break.",
                            ),
                    )
                    .changed();
                if changed {
                    self.checkpoint("cue-text", false);
                    if let Some(cue) = self.document.cues.iter_mut().find(|c| c.id == id) {
                        cue.text = self.text_buffer.clone();
                    }
                    self.touch();
                }
                if let Some(cue) = self.document.cues.iter().find(|c| c.id == id) {
                    let seconds = (cue.end_ms - cue.start_ms) as f64 / 1000.0;
                    let letters = cue.text.chars().filter(|c| !c.is_whitespace()).count();
                    ui.small(format!(
                        "Duration {:.2} seconds · {:.1} characters per second",
                        seconds,
                        letters as f64 / seconds.max(0.001)
                    ));
                }
            });
        }
        ui.add_space(8.0);
        egui::CollapsingHeader::new("Timing Adjustment")
            .default_open(false)
            .show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::DragValue::new(&mut self.offset_seconds)
                    .speed(0.05)
                    .range(-86_400.0..=86_400.0)
                    .suffix(" seconds"),
            );
            if ui
                .add_enabled(
                    !self.selected.is_empty(),
                    egui::Button::new("Shift Selected"),
                )
                .clicked()
            {
                self.shift(false);
            }
            if ui
                .add_enabled(
                    !self.document.cues.is_empty(),
                    egui::Button::new("Shift Whole Track"),
                )
                .clicked()
            {
                self.shift(true);
            }
        });
        ui.small("Positive values show subtitles later; negative values show them earlier. A shift that would create negative times is refused.");
            });
        self.appearance(ui);
        self.show_advice(ui);
        if let Some(status) = &self.status {
            ui.label(status);
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
            if ui.small_button("Dismiss Editor Message").clicked() {
                self.error = None;
            }
        }
        seek
    }
    fn touch(&mut self) {
        self.dirty = true;
        self.last_change = Instant::now();
        self.revision = self.revision.wrapping_add(1);
    }
    fn apply_metadata(&mut self, title: String, language: String) {
        if self.document.title != title || self.document.language != language {
            self.checkpoint("metadata", false);
            self.document.title = title;
            self.document.language = language;
            self.touch();
        }
    }
    fn checkpoint(&mut self, group: &'static str, force: bool) {
        if force
            || self.history.can_redo()
            || self.edit_group != group
            || self.last_checkpoint.elapsed() > Duration::from_millis(800)
        {
            self.history.checkpoint(&self.document);
            self.last_checkpoint = Instant::now();
            self.edit_group = group;
        }
    }
    fn preserve_before_replacing(&mut self) -> SubtitleResult<()> {
        self.commit_pending_timing()?;
        if self.allow_persistence && self.dirty {
            self.save_draft()?;
        }
        self.error = None;
        Ok(())
    }
    fn select_index(&mut self, index: usize, toggle: bool, range: bool) {
        if self.commit_pending_timing().is_err() {
            return;
        }
        let Some(cue) = self.document.cues.get(index) else {
            return;
        };
        let id = cue.id;
        if range {
            let anchor = self.anchor.unwrap_or(index);
            if !toggle {
                self.selected.clear();
            }
            for position in anchor.min(index)..=anchor.max(index) {
                if let Some(cue) = self.document.cues.get(position) {
                    self.selected.insert(cue.id);
                }
            }
        } else if toggle {
            if !self.selected.remove(&id) {
                self.selected.insert(id);
            }
            self.anchor = Some(index);
        } else {
            self.selected.clear();
            self.selected.insert(id);
            self.anchor = Some(index);
        }
        self.sync_edit_buffers();
    }
    fn reconcile_history_selection(&mut self) {
        // Undo and redo can restore an entirely different set of cue IDs.
        let existing = self
            .document
            .cues
            .iter()
            .map(|cue| cue.id)
            .collect::<HashSet<_>>();
        self.selected.retain(|id| existing.contains(id));
        self.structure_changed();
    }
    fn structure_changed(&mut self) {
        self.anchor = None;
        self.sync_edit_buffers();
    }
    // Called on selection, structure and timing changes, never on idle frames.
    fn sync_edit_buffers(&mut self) {
        let cue = self
            .document
            .cues
            .iter()
            .find(|cue| self.selected.contains(&cue.id));
        self.edit_id = cue.map(|cue| cue.id);
        if let Some(cue) = cue {
            self.text_buffer = cue.text.clone();
            self.start_buffer = subtitle::format_timecode(cue.start_ms);
            self.end_buffer = subtitle::format_timecode(cue.end_ms);
        } else {
            self.text_buffer.clear();
            self.start_buffer.clear();
            self.end_buffer.clear();
        }
    }
    fn apply_timing(&mut self, id: u64) {
        if let Err(error) = self.apply_timing_value(id) {
            self.error = Some(format!("Timing not applied: {error}"));
        }
    }
    fn apply_timing_value(&mut self, id: u64) -> SubtitleResult<()> {
        let timing = (|| {
            let start = subtitle::parse_timecode(&self.start_buffer)?;
            let end = subtitle::parse_timecode(&self.end_buffer)?;
            if end <= start {
                return Err("The cue must end after it starts.".to_string());
            }
            Ok((start, end))
        })();
        match timing {
            Ok((start, end)) => {
                self.document.validate_cue_timing(id, start, end)?;
                self.checkpoint("cue-timing", true);
                self.document.set_cue_timing(id, start, end)?;
                self.touch();
                if let Some(cue) = self.document.cues.iter().find(|cue| cue.id == id) {
                    self.start_buffer = subtitle::format_timecode(cue.start_ms);
                    self.end_buffer = subtitle::format_timecode(cue.end_ms);
                }
                self.error = None;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
    fn add_at_playhead(&mut self, position_ms: u64, duration_ms: Option<u64>) {
        if self.commit_pending_timing().is_err() {
            return;
        }
        if duration_ms.is_some_and(|duration| position_ms >= duration) {
            self.error = Some("Move the playhead before the end of the video to add a cue.".into());
            return;
        }
        let end = position_ms
            .saturating_add(2000)
            .min(duration_ms.unwrap_or(u64::MAX));
        self.checkpoint("add", true);
        match self.document.add_cue(position_ms, end, "") {
            Ok(id) => {
                self.selected.clear();
                self.selected.insert(id);
                self.structure_changed();
                self.touch();
            }
            Err(error) => self.error = Some(error),
        }
    }
    fn shift(&mut self, all: bool) {
        if self.commit_pending_timing().is_err() {
            return;
        }
        if !self.offset_seconds.is_finite() || self.offset_seconds.abs() > 86_400.0 {
            self.error = Some("Choose a finite timing adjustment within one day.".into());
            return;
        }
        let ms = (self.offset_seconds * 1000.0).round() as i64;
        let ids = if all {
            self.document.cues.iter().map(|c| c.id).collect()
        } else {
            self.selected.iter().copied().collect::<Vec<_>>()
        };
        if ms == 0 || ids.is_empty() {
            return;
        }
        let mut proposed = self.document.clone();
        match proposed.offset_cues(&ids, ms) {
            Ok(()) => {
                self.checkpoint("shift", true);
                self.document = proposed;
                self.sync_edit_buffers();
                self.touch();
            }
            Err(error) => self.error = Some(error),
        }
    }
    fn import_dialog(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Import Text Subtitle")
            .add_filter("Text Subtitles", &["srt", "ass", "ssa"])
            .pick_file()
        else {
            return;
        };
        match SubtitleDocument::import_path(&path) {
            Ok(document) => {
                if self.replace_document(document) {
                    self.status=Some("Subtitle imported into a new recoverable draft. The imported original is unchanged.".into());
                }
            }
            Err(error) => self.error = Some(error),
        }
    }
    fn export_dialog(&mut self) {
        if self.commit_pending_timing().is_err() {
            return;
        }
        let plain = self.output == SubtitleOutput::Plain;
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export A New Subtitle")
            .add_filter("Styled ASS", &["ass"])
            .add_filter("Plain SRT", &["srt"])
            .set_file_name(if plain {
                "subtitles.srt"
            } else {
                "subtitles.ass"
            })
            .save_file()
        else {
            return;
        };
        match SubtitleFormat::from_extension(&path).and_then(|format| {
            let warnings = self.document.export_warnings(format)?;
            if !warnings.is_empty() {
                let mut messages = Vec::new();
                for warning in warnings {
                    if !messages.contains(&warning.message) {
                        messages.push(warning.message);
                    }
                }
                let answer = rfd::MessageDialog::new()
                    .set_title("Export subtitles with these changes?")
                    .set_level(rfd::MessageLevel::Warning)
                    .set_description(messages.join("\n\n"))
                    .set_buttons(rfd::MessageButtons::OkCancel)
                    .show();
                if answer != rfd::MessageDialogResult::Ok {
                    return Ok(None);
                }
            }
            self.document
                .export_new(&path, format)
                .map(|_| Some(format))
        }) {
            Ok(None) => {}
            Ok(Some(format)) => {
                self.status=Some(if format==SubtitleFormat::Srt {"New SRT exported. SRT contains text and timing; fonts and other ASS styling are not preserved."}else{"New styled ASS exported. Imported originals and existing destinations are unchanged."}.into());
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }
    fn refresh_drafts(&mut self) {
        if let Some(store) = &self.store {
            match store.list() {
                Ok(drafts) => self.drafts = drafts,
                Err(error) => self.error = Some(error),
            }
        }
    }
    fn draft_picker(&mut self, ui: &mut egui::Ui) {
        let mut selected = None;
        ui.group(|ui| {
            ui.strong("Recover A Subtitle Draft");
            if self.drafts.is_empty() {
                ui.weak("No recoverable drafts are available.");
            }
            egui::ScrollArea::vertical()
                .id_salt("subtitle-drafts")
                .max_height(150.0)
                .show(ui, |ui| {
                    for (index, draft) in self.drafts.iter().enumerate() {
                        let title = if draft.title.is_empty() {
                            "Untitled Subtitle"
                        } else {
                            draft.title.as_str()
                        };
                        if ui
                            .button(format!("{} · {} cues", title, draft.cue_count))
                            .clicked()
                        {
                            selected = Some(index);
                        }
                    }
                });
            if ui.small_button("Close Draft List").clicked() {
                self.show_drafts = false;
            }
        });
        if let Some(index) = selected {
            if self.preserve_before_replacing().is_err() {
                return;
            }
            let id = self.drafts[index].id.clone();
            match self
                .store
                .as_ref()
                .ok_or_else(|| "Subtitle draft storage is unavailable.".to_string())
                .and_then(|store| store.load(&id))
            {
                Ok(document) => self.restore_draft(id, document),
                Err(error) => self.error = Some(error),
            }
        }
    }
    fn restore_draft(&mut self, id: String, document: SubtitleDocument) {
        self.saved_draft = Some(document.clone());
        self.document = document;
        self.draft_id = id;
        self.history.clear();
        self.edit_group = "";
        self.selected.clear();
        self.structure_changed();
        self.dirty = false;
        self.revision = self.revision.wrapping_add(1);
        self.status = Some("Subtitle draft recovered.".into());
        self.show_drafts = false;
    }
    fn appearance(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        egui::CollapsingHeader::new("Subtitle Appearance").default_open(false).show(ui,|ui| {
            let previous_style=self.document.style.clone();let previous_replace=self.document.replace_imported_styles;
            if self.document.imported_ass.is_some() {ui.add(Checkbox::new(&mut self.document.replace_imported_styles,"Replace Imported Styling"));if !self.document.replace_imported_styles {ui.small("The imported ASS styles and character effects are retained. Enable replacement to apply the appearance controls below.");}}
            let enabled=self.document.imported_ass.is_none() || self.document.replace_imported_styles;
            ui.add_enabled_ui(enabled,|ui| {
                let s=&mut self.document.style;
                ui.horizontal_wrapped(|ui| {ui.label("Font");egui::ComboBox::from_id_salt("subtitle-font-list").selected_text(&s.font_family).show_ui(ui,|ui| {for family in &self.fonts {ui.selectable_value(&mut s.font_family,family.clone(),family);}});let custom=ui.button("Custom…").on_hover_text("Enter a font family that is not in the installed font list.");egui::Popup::menu(&custom).show(|ui| {ui.label("Font Family");ui.add(egui::TextEdit::singleline(&mut s.font_family).desired_width(210.0));});ui.add(egui::Slider::new(&mut s.font_size,12.0..=120.0).text("Size").suffix(" at 1080p"));});
                ui.horizontal_wrapped(|ui| {ui.add(Checkbox::new(&mut s.bold,"Bold"));ui.add(Checkbox::new(&mut s.italic,"Italic"));ui.add(Checkbox::new(&mut s.underline,"Underline"));ui.label("Text");colour_picker(ui,&mut s.text_colour);ui.label("Outline");colour_picker(ui,&mut s.outline_colour);ui.label("Shadow");colour_picker(ui,&mut s.shadow_colour);});
                ui.horizontal_wrapped(|ui| {ui.add(egui::Slider::new(&mut s.outline,0.0..=12.0).text("Outline Thickness"));ui.add(egui::Slider::new(&mut s.shadow,0.0..=12.0).text("Drop Shadow"));});
                ui.horizontal_wrapped(|ui| {ui.add(egui::Slider::new(&mut s.letter_spacing,-5.0..=20.0).text("Letter Spacing"));ui.add(egui::Slider::new(&mut s.text_colour.alpha,0..=255).text("Text Opacity"));});
                ui.horizontal_wrapped(|ui| {
                    ui.label("Position");egui::ComboBox::from_id_salt("subtitle-position").selected_text(position_label(s.alignment)).show_ui(ui,|ui| {for n in [7,8,9,4,5,6,1,2,3] {ui.selectable_value(&mut s.alignment,n,position_label(n));}});
                    ui.label("Safe Margins");ui.add(egui::DragValue::new(&mut s.margin_left).range(0..=1920).prefix("Left "));ui.add(egui::DragValue::new(&mut s.margin_right).range(0..=1920).prefix("Right "));ui.add(egui::DragValue::new(&mut s.margin_vertical).range(0..=1080).prefix("Vertical "));
                });
                ui.small("Size, border and margins scale with the picture. Defaults use yellow text, a clear black outline and a subtle shadow, centred near the bottom.");
                ui.horizontal_wrapped(|ui| {ui.label("Fade In");ui.add(egui::DragValue::new(&mut s.fade_in_ms).range(0..=10000).suffix(" ms"));ui.label("Fade Out");ui.add(egui::DragValue::new(&mut s.fade_out_ms).range(0..=10000).suffix(" ms"));if ui.button("Reset Appearance").clicked() {*s=Default::default();}});
                ui.small("ASS keeps these appearance settings. SRT does not. Preview and burn-in both use the same libass renderer; selectable playback may follow the player's preferences.");
            });
            if self.document.style!=previous_style || self.document.replace_imported_styles!=previous_replace {let mut before=self.document.clone();before.style=previous_style;before.replace_imported_styles=previous_replace;self.history.checkpoint(&before);self.touch();}
        });
    }
    fn show_advice(&mut self, ui: &mut egui::Ui) {
        if self.warning_revision != self.revision
            && self.last_validation.elapsed() > Duration::from_millis(250)
        {
            match self.document.validate() {
                Ok(warnings) => self.warnings = warnings,
                Err(error) => self.error = Some(error),
            }
            self.warning_revision = self.revision;
            self.last_validation = Instant::now();
        }
        if !self.warnings.is_empty() {
            let matching = matching_advice(&self.warnings, &self.selected);
            let caption = if self.selected.is_empty() {
                format!("Timing And Readability Advice ({})", matching.len())
            } else {
                format!(
                    "Timing And Readability Advice ({} of {})",
                    matching.len(),
                    self.warnings.len()
                )
            };
            egui::CollapsingHeader::new(caption).show(ui,|ui|{
                if matching.is_empty(){ui.weak("No advice for the selected cues. Clear the selection to see all advice.");}
                let row_height=ui.text_style_height(&egui::TextStyle::Body)+6.0;
                egui::ScrollArea::vertical().id_salt("subtitle-advice-list").max_height(180.0).show_rows(ui,row_height,matching.len(),|ui,rows|{
                    for index in rows{ui.add(egui::Label::new(&matching[index].message).truncate()).on_hover_text(&matching[index].message);}
                });
                ui.weak("Advice is non-blocking. Overlapping cues may be intentional, particularly for signs, multiple speakers or translated text.");
            });
        }
    }
}

fn metadata_fields(ui: &mut egui::Ui, title: &mut String, language: &mut String) {
    let label = ui.label("Title");
    ui.add(egui::TextEdit::singleline(title).desired_width(210.0))
        .labelled_by(label.id);
    let label = ui.label("Language Code");
    ui.add(egui::TextEdit::singleline(language).desired_width(70.0))
        .labelled_by(label.id);
}

fn matching_advice<'a>(
    warnings: &'a [SubtitleWarning],
    selected: &BTreeSet<u64>,
) -> Vec<&'a SubtitleWarning> {
    warnings
        .iter()
        .filter(|warning| {
            selected.is_empty()
                || warning.cue_id.is_none()
                || warning.cue_id.is_some_and(|id| selected.contains(&id))
        })
        .collect()
}

fn new_draft_id() -> String {
    format!(
        "draft-{}-{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        std::process::id(),
        DRAFT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}
fn colour_picker(ui: &mut egui::Ui, value: &mut SubtitleColour) {
    let mut colour =
        Color32::from_rgba_unmultiplied(value.red, value.green, value.blue, value.alpha);
    if ui.color_edit_button_srgba(&mut colour).changed() {
        let [red, green, blue, alpha] = colour.to_srgba_unmultiplied();
        *value = SubtitleColour::rgba(red, green, blue, alpha);
    }
}
fn position_label(alignment: u8) -> &'static str {
    match alignment {
        1 => "Bottom Left",
        2 => "Bottom Centre",
        3 => "Bottom Right",
        4 => "Centre Left",
        5 => "Centre",
        6 => "Centre Right",
        7 => "Top Left",
        8 => "Top Centre",
        9 => "Top Right",
        _ => "Choose Position",
    }
}

pub fn show_info(ui: &mut egui::Ui) {
    for (title, body) in [
        (
            "Start And End",
            "Each cue has a start, an end and one or more lines of text. Place the playhead where the dialogue begins and choose Set Start Here. Place it where the words finish and choose Set End Here. Keep enough reading time, and avoid a cue briefly flashing on screen.",
        ),
        (
            "Delay And Drift",
            "A constant delay affects every cue equally: use Shift Whole Track. If the beginning matches but later dialogue does not, the subtitle may be from a different edit or frame rate. A single offset cannot correct that drift; compare several points and edit the affected timings.",
        ),
        (
            "Readable Text",
            "One or two lines are usually easiest to read. Around 42 characters per line and no more than roughly 20 non-space characters per second are useful starting points, not strict rules. Break lines at natural phrase boundaries.",
        ),
        (
            "ASS Styling",
            "Advanced SubStation Alpha (ASS) stores fonts, colours, position, margins, outlines, shadows and effects alongside the text and timing. Imported ASS styling is retained until Replace Imported Styling is enabled.",
        ),
        (
            "Embedded, Alongside Or Both",
            "An embedded track is selectable and travels with the video; MKV retains ASS styling. A separate subtitle is easy to revise independently. Both produces an embedded track and an editable copy. SRT is widely supported, but its appearance cannot reliably be controlled.",
        ),
        (
            "Burning Subtitles",
            "Burn-in fixes the rendered appearance into the picture and requires video encoding. The subtitles become permanent. Preview the font, colours, size and margins before adding the item to the queue.",
        ),
        (
            "Editing Text And Overlaps",
            "Add or delete cues, split a cue at the playhead or merge selected cues. Ctrl/Command-click selects separate cues; Shift-click selects a range. Imported animated ASS cues retain their effects: move both boundaries together or use Shift Whole Track. Splitting, merging and duration changes require explicit Replace Imported Styling. Overlap warnings are advisory because signs and simultaneous speakers may need overlapping text.",
        ),
        (
            "Bitmap Subtitles",
            "PGS, VobSub and other bitmap tracks contain pictures of words. Keeping, removing or retiming those tracks does not require OCR. Creating editable text from them requires OCR; importing them does not automatically turn them into text.",
        ),
        (
            "Draft Recovery",
            "Subtitle drafts are stored separately from temporary media jobs and can be recovered with Load Draft. Imported originals and existing export destinations are protected. Export important work as a new subtitle for a portable copy.",
        ),
    ] {
        ui.add_space(8.0);
        egui::CollapsingHeader::new(title)
            .default_open(false)
            .show(ui, |ui| {
                ui.label(body);
            });
    }
}

fn installed_fonts() -> Vec<String> {
    let mut fonts = vec![
        "Arial".into(),
        "Calibri".into(),
        "Segoe UI".into(),
        "Tahoma".into(),
        "Verdana".into(),
        "Noto Sans".into(),
        "DejaVu Sans".into(),
    ];
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegOpenKeyExW(
                root: isize,
                path: *const u16,
                options: u32,
                access: u32,
                key: *mut isize,
            ) -> i32;
            fn RegEnumValueW(
                key: isize,
                index: u32,
                name: *mut u16,
                length: *mut u32,
                reserved: *mut u32,
                kind: *mut u32,
                data: *mut u8,
                size: *mut u32,
            ) -> i32;
            fn RegCloseKey(key: isize) -> i32;
        }
        let path = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Fonts"
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        for root in [0x80000002u32 as i32 as isize, 0x80000001u32 as i32 as isize] {
            let mut key = 0;
            if unsafe { RegOpenKeyExW(root, path.as_ptr(), 0, 0x20019, &mut key) } != 0 {
                continue;
            }
            for index in 0..10000 {
                let mut name = [0u16; 1024];
                let mut length = name.len() as u32;
                let result = unsafe {
                    RegEnumValueW(
                        key,
                        index,
                        name.as_mut_ptr(),
                        &mut length,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if result == 259 {
                    break;
                }
                if result != 0 {
                    continue;
                }
                let value = String::from_utf16_lossy(&name[..length as usize]);
                let value = value.replace(" (TrueType)", "").replace(" (OpenType)", "");
                for family in value.split(" & ") {
                    let family = family.trim();
                    if !family.is_empty()
                        && !family
                            .chars()
                            .any(|c| c.is_control() || matches!(c, ',' | '{' | '}'))
                    {
                        fonts.push(family.to_string());
                    }
                }
            }
            unsafe {
                RegCloseKey(key);
            }
        }
    }
    fonts.sort_by_key(|s| s.to_lowercase());
    fonts.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    fonts
}

fn cue_row_height(ui: &egui::Ui) -> f32 {
    (ui.text_style_height(&egui::TextStyle::Button) + ui.spacing().button_padding.y * 2.0)
        .max(ui.spacing().interact_size.y)
}

fn cue_row(ui: &mut egui::Ui, label: String, selected: bool, height: f32) -> egui::Response {
    let size = egui::vec2(ui.available_width(), height);
    ui.add(
        egui::Button::new(label)
            .selected(selected)
            .truncate()
            .min_size(size),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn timing_editor() -> SubtitleEditorUi {
        let mut editor = SubtitleEditorUi::new(false);
        let first = editor
            .document
            .add_cue(1000, 3000, "First generated cue")
            .unwrap();
        editor
            .document
            .add_cue(4000, 6000, "Second generated cue")
            .unwrap();
        editor.selected.insert(first);
        editor.sync_edit_buffers();
        editor
    }
    #[test]
    fn switching_without_edits_and_rejected_shifts_leave_no_history_damage() {
        let mut e = SubtitleEditorUi::new(false);
        for _ in 0..20 {
            assert!(e.replace_document(SubtitleDocument::default()));
            assert!(!e.has_unsaved_changes());
        }
        e.apply_metadata("A title".into(), "eng".into());
        assert!(e.has_unsaved_changes());
        let mut e = timing_editor();
        let old = e.document.clone();
        e.offset_seconds = 0.5;
        e.shift(true);
        assert!(e.history.undo(&mut e.document));
        e.reconcile_history_selection();
        for shift in [0.0, -5.0] {
            e.offset_seconds = shift;
            e.shift(true);
            assert_eq!(e.document, old);
            assert!(e.history.can_redo());
        }
        assert!(e.history.redo(&mut e.document));
        assert_eq!(e.document.cues[0].start_ms, 1500);
        for (start, rounded) in [(1005, true), (1010, false)] {
            e.document.cues[0].start_ms = start;
            assert_eq!(
                e.document
                    .export_warnings(SubtitleFormat::Ass)
                    .unwrap()
                    .iter()
                    .any(|w| matches!(w.kind, subtitle::SubtitleWarningKind::PrecisionLoss)),
                rounded
            );
        }
    }
    #[test]
    fn restored_draft_and_structural_edits_clear_the_previous_range_anchor() {
        let mut editor = SubtitleEditorUi::new(false);
        let mut draft = SubtitleDocument::new();
        draft.cues = (1..=10_000)
            .map(|id| subtitle::Cue::new(id, id * 2000, id * 2000 + 1000, format!("Cue {id}")))
            .collect();
        editor.replace_document(draft.clone());
        editor.select_index(9999, false, false);
        assert_eq!(editor.edit_id, Some(10000));
        editor.restore_draft("different".into(), draft);
        editor.select_index(0, false, true);
        assert_eq!(editor.selected, BTreeSet::from([1]));
        assert_eq!(editor.text_buffer, "Cue 1");
        editor.select_index(9999, false, false);
        editor.add_at_playhead(25_000_000, None);
        editor.select_index(1, false, true);
        assert_eq!(editor.selected, BTreeSet::from([2]));
        editor.select_index(4, false, false);
        editor.select_index(7, false, true);
        assert_eq!(editor.selected, BTreeSet::from([5, 6, 7, 8]));
        editor.document.delete_cues(&[5, 6, 8]);
        editor.reconcile_history_selection();
        assert_eq!(editor.selected, BTreeSet::from([7]));
        assert_eq!(editor.edit_id, Some(7));
        assert_eq!(editor.text_buffer, "Cue 7");
        editor.start_buffer = "invalid pending edit".into();
        let ctx = egui::Context::default();
        for _ in 0..3 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    editor.show(ui, 0, None, false);
                });
            });
        }
        assert_eq!(editor.start_buffer, "invalid pending edit");
        assert_eq!(editor.selected, BTreeSet::from([7]));
    }

    #[test]
    fn metadata_fields_are_keyboard_reachable_and_named_by_their_visible_labels() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut focused = HashSet::new();
        let mut title = String::new();
        let mut language = String::new();
        for frame in 0..6 {
            let events = if frame == 0 {
                vec![]
            } else {
                vec![egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: frame % 2 == 1,
                    repeat: false,
                    modifiers: Default::default(),
                }]
            };
            let output = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.horizontal_wrapped(|ui| metadata_fields(ui, &mut title, &mut language));
                    });
                },
            );
            if let Some(id) = ctx.memory(|memory| memory.focused()) {
                focused.insert(id);
            }
            if frame == 0 {
                let update = output.platform_output.accesskit_update.unwrap();
                let mut captions = BTreeSet::new();
                for (_, field) in &update.nodes {
                    if field.role() != egui::accesskit::Role::TextInput {
                        continue;
                    }
                    assert!(field.supports_action(egui::accesskit::Action::Focus));
                    assert_eq!(field.labelled_by().len(), 1);
                    let (_, label) = update
                        .nodes
                        .iter()
                        .find(|(id, _)| *id == field.labelled_by()[0])
                        .unwrap();
                    captions.insert(label.value().or_else(|| label.label()).unwrap());
                }
                assert_eq!(captions, BTreeSet::from(["Title", "Language Code"]));
            }
        }
        assert_eq!(focused.len(), 2);
    }

    #[test]
    fn advice_without_selection_includes_all_cues_and_selection_keeps_global_advice() {
        let mut warnings: Vec<_> = (1..=15)
            .map(|id| SubtitleWarning {
                cue_id: Some(id),
                kind: subtitle::SubtitleWarningKind::ReadingSpeed,
                message: "Generated advice".into(),
            })
            .collect();
        warnings.push(SubtitleWarning {
            cue_id: None,
            kind: subtitle::SubtitleWarningKind::PrecisionLoss,
            message: "Global advice".into(),
        });
        assert_eq!(matching_advice(&warnings, &BTreeSet::new()).len(), 16);
        let selected = [2].into();
        let matched = matching_advice(&warnings, &selected);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].cue_id, Some(2));
        assert_eq!(matched[1].cue_id, None);
    }
    #[test]
    fn invalid_buffered_timings_block_selection_save_and_replacement_without_losing_input() {
        let mut editor = timing_editor();
        let original = editor.document.clone();
        let selected = editor.selected.clone();
        editor.start_buffer = "00:00:09.000".into();
        assert!(editor.has_unsaved_changes() && editor.has_pending_timing());
        editor.select_index(1, false, false);
        assert_eq!(editor.selected, selected);
        assert_eq!(editor.document, original);
        assert_eq!(editor.start_buffer, "00:00:09.000");
        assert!(editor.save_draft().is_err());
        assert!(!editor.replace_document(SubtitleDocument::new()));
        assert_eq!(editor.document, original);
        assert_eq!(editor.start_buffer, "00:00:09.000");
        assert!(
            editor
                .error
                .as_deref()
                .unwrap()
                .contains("Timing not applied")
        );
        editor.revert_pending_timing();
        assert!(!editor.has_pending_timing());
        assert_eq!(editor.document, original);
        assert!(editor.error.is_none());
    }
    #[test]
    fn valid_buffered_timings_commit_before_switch_and_remain_undoable() {
        let mut editor = timing_editor();
        let original = editor.document.clone();
        editor.start_buffer = "00:00:01.250".into();
        editor.end_buffer = "00:00:03.500".into();
        editor.select_index(1, false, false);
        editor.sync_edit_buffers();
        assert_eq!(
            (
                editor.document.cues[0].start_ms,
                editor.document.cues[0].end_ms
            ),
            (1250, 3500)
        );
        assert_eq!(editor.start_buffer, "00:00:04.000");
        assert!(!editor.has_pending_timing());
        assert!(editor.history.undo(&mut editor.document));
        assert_eq!(editor.document, original);
    }
    #[test]
    fn cue_rows_share_width_and_match_the_virtual_scroll_height() {
        for zoom in [1.0, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                ..Default::default()
            };
            let mut rects = Vec::new();
            let mut row_height = 0.0;
            let mut spacing = 0.0;
            for _ in 0..2 {
                rects.clear();
                let _ = ctx.run(input.clone(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.spacing_mut().button_padding = egui::vec2(13.0, 8.0);
                        row_height = cue_row_height(ui);
                        spacing = ui.spacing().item_spacing.y;
                        egui::ScrollArea::vertical()
                            .id_salt("generated-cues")
                            .max_height(230.0)
                            .show_rows(ui, row_height, 3, |ui, rows| {
                                for row in rows {
                                    rects.push(
                                        cue_row(
                                            ui,
                                            ["Short cue", "A longer generated cue", "Another cue"]
                                                [row]
                                                .into(),
                                            row == 1,
                                            row_height,
                                        )
                                        .rect,
                                    );
                                }
                            });
                    });
                });
            }
            assert_eq!(rects.len(), 3);
            for rect in &rects {
                assert!(
                    (rect.width() - rects[0].width()).abs() < 0.5
                        && (rect.height() - row_height).abs() < 1.0
                );
            }
            for pair in rects.windows(2) {
                assert!((pair[1].top() - pair[0].top() - (row_height + spacing)).abs() < 1.0);
            }
        }
    }
    #[test]
    fn inactive_style_is_saved_before_switching_back() {
        let root = std::env::temp_dir().join(new_draft_id());
        let mut e = SubtitleEditorUi::new(false);
        e.store = Some(DraftStore::open_at(&root).unwrap());
        e.allow_persistence = true;
        let mut b = SubtitleDocument::new();
        b.add_cue(10, 200, "B").unwrap();
        assert!(e.reopen_track(b.clone(), None));
        let id = e.checkpoint_track().unwrap();
        assert!(e.reopen_track(SubtitleDocument::new(), None));
        let mut changed = b.clone();
        changed.replace_imported_styles = !changed.replace_imported_styles;
        assert_eq!(e.save_track_style(id.as_deref(), &b, &changed).unwrap(), id);
        assert!(e.save_track_style(id.as_deref(), &b, &changed).is_err());
        assert!(e.reopen_track(changed, id.clone()));
        e.document.add_cue(500, 700, "new").unwrap();
        e.touch();
        assert_eq!(e.checkpoint_track().unwrap(), id);
        assert_eq!(e.store.as_ref().unwrap().list().unwrap().len(), 1);
        drop(e);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn switching_two_populated_tracks_reuses_their_drafts() {
        let mut e = SubtitleEditorUi::new(false);
        let root = std::env::temp_dir().join(format!(
            "encby-switch-{}-{}",
            std::process::id(),
            new_draft_id()
        ));
        e.store = Some(DraftStore::open_at(&root).unwrap());
        e.allow_persistence = true;
        let mut ids = [None, None];
        for n in 0..10 {
            let i = n % 2;
            let mut doc = SubtitleDocument::new();
            doc.add_cue(1000, 2000, if i == 0 { "First" } else { "Second" })
                .unwrap();
            assert!(e.reopen_track(doc, ids[i].clone()));
            ids[i] = e.checkpoint_track().unwrap();
        }
        assert_eq!(e.store.as_ref().unwrap().list().unwrap().len(), 2);
        drop(e);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn nonpersistent_editor_never_opens_draft_storage() {
        let mut editor = SubtitleEditorUi::new(false);
        assert!(editor.store.is_none());
        assert!(editor.save_draft().is_ok());
        editor
            .document
            .add_cue(1000, 2000, "Generated text")
            .unwrap();
        editor.replace_document(SubtitleDocument::new());
        assert!(editor.document.cues.is_empty());
    }
    #[test]
    fn animated_ass_boundary_rejection_preserves_editor_history_and_pending_buffers() {
        let source = "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,{\\move(0,0,100,100,0,2000)}Animated\n";
        let mut editor = SubtitleEditorUi::new(false);
        assert!(
            editor.replace_document(
                SubtitleDocument::import_text(source, SubtitleFormat::Ass).unwrap()
            )
        );
        editor.select_index(0, false, false);
        editor.sync_edit_buffers();
        let before = editor.document.clone();
        let revision = editor.revision;
        editor.start_buffer = "00:00:02.000".into();
        editor.end_buffer = "00:00:05.000".into();
        assert!(
            editor
                .apply_timing_value(1)
                .unwrap_err()
                .contains("Replace Imported Styling")
        );
        assert_eq!(editor.document, before);
        assert_eq!(editor.revision, revision);
        assert!(!editor.history.can_undo());
        assert!(editor.has_pending_timing());
        assert_eq!(editor.start_buffer, "00:00:02.000");
        editor.end_buffer = "00:00:06.000".into();
        editor.apply_timing_value(1).unwrap();
        assert_eq!(
            (
                editor.document.cues[0].start_ms,
                editor.document.cues[0].end_ms
            ),
            (2000, 6000)
        );
        assert_eq!(editor.document.cues[0].ass, before.cues[0].ass);
        assert!(editor.history.can_undo());
    }
    #[test]
    fn editor_selection_and_invalid_timing_preserve_document() {
        let mut editor = SubtitleEditorUi::new(false);
        for n in 0..5 {
            editor
                .document
                .add_cue(n * 2000, n * 2000 + 1000, "Generated")
                .unwrap();
        }
        editor.select_index(1, false, false);
        editor.select_index(3, false, true);
        assert_eq!(editor.selected.len(), 3);
        editor.sync_edit_buffers();
        let before = editor.document.clone();
        editor.start_buffer = "00:00:10.000".into();
        editor.end_buffer = "00:00:09.000".into();
        editor.apply_timing(2);
        assert_eq!(editor.document, before);
        assert!(editor.error.is_some());
    }
    #[test]
    fn plain_output_explains_styling_loss() {
        assert!(
            SubtitleOutput::Plain
                .description()
                .contains("cannot reliably")
        );
        assert_eq!(SubtitleOutput::default(), SubtitleOutput::Embed);
    }
    #[test]
    fn subtitle_title_and_language_changes_share_undo_and_redo_history() {
        let mut editor = SubtitleEditorUi::new(false);
        editor
            .document
            .add_cue(1000, 2000, "Generated cue")
            .unwrap();
        let original = editor.document.clone();
        editor.apply_metadata("Generated title".into(), "eng".into());
        assert!(editor.has_unsaved_changes());
        assert!(editor.history.undo(&mut editor.document));
        assert_eq!(editor.document, original);
        assert!(editor.history.redo(&mut editor.document));
        assert_eq!(editor.document.title, "Generated title");
        assert_eq!(editor.document.language, "eng");
        let revision = editor.revision;
        editor.apply_metadata("Generated title".into(), "eng".into());
        assert_eq!(editor.revision, revision);
    }
    #[test]
    fn new_edit_after_undo_clears_stale_redo_even_within_the_same_coalescing_group() {
        let mut editor = SubtitleEditorUi::new(false);
        editor.document.add_cue(1000, 2000, "Original").unwrap();
        editor.checkpoint("cue-text", false);
        editor.document.cues[0].text = "First edit".into();
        editor.touch();
        assert!(editor.history.undo(&mut editor.document));
        assert_eq!(editor.document.cues[0].text, "Original");
        assert!(editor.history.can_redo());
        assert_eq!(editor.edit_group, "cue-text");
        editor.checkpoint("cue-text", false);
        editor.document.cues[0].text = "New branch".into();
        editor.touch();
        assert!(!editor.history.can_redo());
        assert!(editor.history.undo(&mut editor.document));
        assert_eq!(editor.document.cues[0].text, "Original");
        assert!(editor.history.redo(&mut editor.document));
        assert_eq!(editor.document.cues[0].text, "New branch");
    }
    #[test]
    fn failed_preservation_refuses_document_and_identity_replacement() {
        let mut editor = SubtitleEditorUi::new(false);
        editor
            .document
            .add_cue(1000, 3000, "Keep this unsaved generated text")
            .unwrap();
        editor.touch();
        editor.allow_persistence = true;
        let original = editor.document.clone();
        let id = editor.draft_id.clone();
        assert!(!editor.replace_document(SubtitleDocument::new()));
        assert_eq!(editor.document, original);
        assert_eq!(editor.draft_id, id);
        assert!(editor.has_unsaved_changes());
        assert!(editor.error.is_some());
    }
}

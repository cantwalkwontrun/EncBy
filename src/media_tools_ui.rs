// Language: en-GB
use crate::themes::Checkbox;
use crate::{
    media_engine as engine,
    model::Settings,
    preferences::AppPreferences,
    subtitle::{SubtitleDocument, SubtitleFormat, format_timecode, parse_timecode},
    subtitle_editor_ui::{SubtitleEditorUi, SubtitleOutput},
    subtitle_providers::{self as providers, ProviderEvent, SubtitleCandidate, SubtitleQuery},
    subtitle_providers_ui::ProviderSettingsUi,
};
use eframe::egui::{self, RichText, TextureHandle, Vec2};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Tracks,
    Audio,
    Merge,
    Trim,
}
#[derive(Clone, Copy, PartialEq)]
enum SubtitleTab {
    Tracks,
    Editor,
    Search,
    Info,
}
#[derive(Clone)]
struct TrackChoice {
    track: engine::TrackInfo,
    keep: bool,
    ordinal: usize,
}
#[derive(Clone)]
struct AddedSubtitle {
    draft: Option<String>,
    document: SubtitleDocument,
    keep: bool,
}
#[derive(Clone, PartialEq)]
struct CutEditor {
    enabled: bool,
    start: String,
    end: String,
}
impl CutEditor {
    fn defaults() -> [Self; 4] {
        std::array::from_fn(|i| Self {
            enabled: i == 0,
            start: "00:00:00.000".into(),
            end: "00:00:00.000".into(),
        })
    }
}
struct Source {
    info: engine::MediaInfo,
    approval: Option<engine::InputStamp>,
    size_bytes: u64,
    selected: bool,
    tracks: Vec<TrackChoice>,
    subtitle_order: Vec<engine::SubtitleTrackRef>,
    audio_choice: Option<u32>,
    added: Vec<AddedSubtitle>,
    active_subtitle: Option<usize>,
    cuts: [CutEditor; 4],
    cuts_reviewed: bool,
    silence_suggestion: Option<SilenceSuggestion>,
    tracks_reviewed: bool,
}
fn media_path_field(ui: &mut egui::Ui, path: &mut String, hint: &str, help: &str) -> bool {
    let height =
        ui.spacing().interact_size.y.max(
            ui.text_style_height(&egui::TextStyle::Body) + 2.0 * ui.spacing().button_padding.y,
        );
    let size = egui::vec2(ui.available_width(), height);
    let response = ui.add_sized(
        size,
        egui::TextEdit::singleline(path)
            .hint_text(hint)
            .desired_width(size.x)
            .min_size(size)
            .vertical_align(egui::Align::Center),
    );
    let changed = response.changed();
    let tooltip = |ui: &mut egui::Ui| {
        if !path.is_empty() {
            ui.add(egui::Label::new(egui::RichText::new(path.as_str()).monospace()).wrap());
        }
        ui.label(help);
    };
    if response.enabled() {
        response.on_hover_ui(tooltip);
    } else {
        response.on_disabled_hover_ui(tooltip);
    }
    changed
}

struct SilenceSuggestion {
    original: [CutEditor; 4],
    proposed: [CutEditor; 4],
    found: usize,
}
#[derive(Clone)]
struct ExplicitMediaSelection {
    root: PathBuf,
    paths: Vec<PathBuf>,
}

fn explicit_media_selection(paths: Vec<PathBuf>) -> Result<ExplicitMediaSelection, String> {
    let mut seen = HashSet::new();
    let paths: Vec<_> = paths
        .into_iter()
        .filter(|path| seen.insert(path.clone()))
        .collect();
    let first = paths.first().ok_or("Choose at least one video.")?;
    let root = first
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or("The selected video has no parent folder.")?
        .to_path_buf();
    if paths
        .iter()
        .any(|path| path.parent() != Some(root.as_path()))
    {
        return Err("Choose videos from the same folder.".into());
    }
    Ok(ExplicitMediaSelection { root, paths })
}

fn available_selected_videos(
    root: &Path,
    paths: Vec<PathBuf>,
    cancel: &AtomicBool,
    mut skipped: impl FnMut(&Path, String),
) -> Result<Vec<PathBuf>, String> {
    let resolved_root = std::fs::canonicalize(root)
        .map_err(|error| format!("Cannot open the selected folder. {error}"))?;
    let mut seen = HashSet::new();
    let mut available = Vec::new();
    for path in paths {
        if cancel.load(Ordering::Acquire) {
            return Err("Scan cancelled.".into());
        }
        if path.parent() != Some(root) {
            return Err("A selected video is outside the selected folder.".into());
        }
        let resolved = match std::fs::canonicalize(&path) {
            Ok(resolved) => resolved,
            Err(error) => {
                skipped(&path, error.to_string());
                continue;
            }
        };
        if resolved.parent() != Some(resolved_root.as_path()) {
            return Err("A selected video resolves outside the selected folder.".into());
        }
        if !seen.insert(resolved) {
            return Err("The selection contains the same video more than once.".into());
        }
        if !crate::backend::has_video_extension(&path) {
            skipped(&path, "Choose a supported, finished video.".into());
            continue;
        }
        available.push(path);
    }
    Ok(available)
}
impl Source {
    fn receive_silence(&mut self, original: [CutEditor; 4], ranges: &[engine::CutRange]) -> String {
        self.silence_suggestion = None;
        if self.cuts != original {
            return "Cut times changed during analysis. Your edits were kept.".into();
        }
        if ranges.is_empty() {
            return "No silence detected. Existing cuts were kept.".into();
        }
        let mut proposed = CutEditor::defaults();
        for (cut, range) in proposed.iter_mut().zip(ranges) {
            cut.enabled = true;
            cut.start = seconds_time(range.start);
            cut.end = seconds_time(range.end);
        }
        let replace = original != CutEditor::defaults();
        self.silence_suggestion = Some(SilenceSuggestion {
            original,
            proposed,
            found: ranges.len(),
        });
        if replace {
            "Silence suggestions are ready. Your existing cuts are unchanged.".into()
        } else {
            self.apply_silence()
        }
    }

    fn apply_silence(&mut self) -> String {
        let Some(suggestion) = self.silence_suggestion.take() else {
            return "No pending silence suggestions.".into();
        };
        if self.cuts != suggestion.original {
            return "Cut times changed. Your edits were kept.".into();
        }
        self.cuts = suggestion.proposed;
        self.cuts_reviewed = false;
        let found = suggestion.found;
        let loaded = found.min(self.cuts.len());
        if found > loaded {
            format!(
                "{found} silence ranges found. Only the first {loaded} were loaded. Review these cuts before queuing."
            )
        } else {
            format!("Loaded {loaded} of {found} silence ranges. Review the cuts before queuing.")
        }
    }

    fn new(info: engine::MediaInfo, size_bytes: u64) -> Self {
        let mut counts = HashMap::new();
        let tracks = info
            .tracks
            .iter()
            .map(|track| {
                let count = counts.entry(track.kind.clone()).or_insert(0);
                *count += 1;
                TrackChoice {
                    track: track.clone(),
                    keep: true,
                    ordinal: *count,
                }
            })
            .collect();
        let subtitle_order = info
            .tracks
            .iter()
            .filter(|t| t.kind == "subtitle")
            .map(|t| engine::SubtitleTrackRef::Existing(t.index))
            .collect();
        Self {
            approval: None,
            info,
            size_bytes,
            selected: true,
            tracks,
            subtitle_order,
            audio_choice: None,
            added: Vec::new(),
            active_subtitle: None,
            cuts: CutEditor::defaults(),
            cuts_reviewed: false,
            silence_suggestion: None,
            tracks_reviewed: true,
        }
    }
}
#[derive(Clone)]
struct QueueRow {
    job: engine::JobSpec,
    status: String,
    bytes: Option<u64>,
    track_return: Option<crate::return_outputs::RecordedPair>,
    returned_path: Option<PathBuf>,
}
impl QueueRow {
    fn output_to_open(&self) -> &PathBuf {
        self.returned_path.as_ref().unwrap_or(&self.job.output)
    }
}
#[derive(Clone, Copy)]
enum QueueCommand {
    StartSelected,
    StartReady,
    RetrySelected,
    RemoveSelected,
    ClearFinished,
    ClearQueue,
    UndoRemoval,
    AddOperations,
    TogglePause,
    Stop,
}
fn retryable_status(status: &str) -> bool {
    status.starts_with("Failed") || status.starts_with("Stopped") || status == "Not Started"
}
fn queue_key(path: &Path) -> String {
    // Output paths are already validated when jobs are built. Do not resolve
    // network paths every paint merely to retain selection through sorting.
    let key = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        key.replace('/', "\\").to_ascii_lowercase()
    } else {
        key
    }
}
fn preview_height(width: f32, viewport_height: f32) -> f32 {
    let maximum = (viewport_height * 0.32).clamp(80.0, 420.0);
    (width * 9.0 / 16.0).clamp(80.0, maximum)
}

fn select_context_row(selected: &mut HashSet<String>, key: &str) {
    if selected.is_empty() {
        selected.insert(key.into());
    }
}

fn operation_checkbox(
    ui: &mut egui::Ui,
    selected: &mut HashSet<String>,
    key: &str,
    name: &str,
) -> egui::Response {
    let mut checked = selected.contains(key);
    let checkbox = ui
        .add(Checkbox::without_text(&mut checked))
        .on_hover_text("Select operation");
    checkbox.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            checkbox.enabled(),
            checked,
            format!("Select Operation {name}"),
        )
    });
    if checkbox.changed() {
        if checked {
            selected.insert(key.to_owned());
        } else {
            selected.remove(key);
        }
    }
    checkbox
}

fn operation_selection(
    ui: &mut egui::Ui,
    selected: &mut HashSet<String>,
    output: &Path,
    key: &str,
) -> (egui::Response, egui::Response) {
    let name = output.file_name().unwrap_or_default().to_string_lossy();
    let checkbox = operation_checkbox(ui, selected, key, &name);
    let filename_bounds = ui.available_rect_before_wrap().intersect(ui.max_rect());
    let mut filename_ui = ui.new_child(egui::UiBuilder::new().max_rect(filename_bounds));
    let filename = crate::ui_table::selectable_cell(&mut filename_ui, selected.contains(key), name)
        .on_hover_text(output.display().to_string());
    if filename.clicked() {
        if ui.input(|input| input.modifiers.ctrl || input.modifiers.command) {
            if !selected.remove(key) {
                selected.insert(key.to_owned());
            }
        } else {
            selected.clear();
            selected.insert(key.to_owned());
        }
    }
    (checkbox, filename)
}
fn selected_start_unavailable(
    blocked: bool,
    busy: bool,
    selected: usize,
    ready: usize,
) -> Option<(&'static str, &'static str)> {
    if busy {
        Some((
            "Processing",
            "The media queue is processing. Pause or stop it before starting another selection.",
        ))
    } else if blocked {
        Some((
            "Waiting",
            "Finish the active operation before starting queued media tools.",
        ))
    } else if selected == 0 {
        Some((
            "Select Rows",
            "Select queue rows using their checkboxes or names.",
        ))
    } else if ready == 0 {
        Some((
            "No Ready Selection",
            "The selection contains no ready operations. Use Retry Selected for failed or stopped operations; completed outputs are retained.",
        ))
    } else {
        None
    }
}
const QUEUE_UNDO_ROW_LIMIT: usize = 256;
const QUEUE_UNDO_BYTE_LIMIT: usize = 2 * 1024 * 1024;
struct QueueRemoval {
    rows: Vec<QueueRow>,
    selection: HashSet<String>,
    after: Vec<(String, String)>,
}
struct UndoBudget(usize);
impl std::io::Write for UndoBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.0 {
            return Err(std::io::Error::other("Undo size limit"));
        }
        self.0 -= bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn queue_undo_fits(rows: &[QueueRow]) -> bool {
    if rows.len() > QUEUE_UNDO_ROW_LIMIT {
        return false;
    }
    let mut budget = UndoBudget(QUEUE_UNDO_BYTE_LIMIT);
    rows.iter()
        .all(|row| serde_json::to_writer(&mut budget, &row.job).is_ok())
}
fn queue_shape(rows: &[QueueRow]) -> Vec<(String, String)> {
    rows.iter()
        .map(|row| (queue_key(&row.job.output), row.status.clone()))
        .collect()
}
fn queue_open_target(path: &Path, file: bool) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("The selected media location is empty.".into());
    }
    if file {
        Ok(path.to_path_buf())
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .ok_or_else(|| "The media has no containing folder.".into())
    }
}
fn media_failure_ui(ui: &mut egui::Ui, message: &str) {
    let (summary, details) = message
        .split_once("\n\nTechnical Details:\n")
        .map_or((message, None), |(summary, details)| {
            (summary, Some(details))
        });
    ui.add(
        egui::Label::new(egui::RichText::new(summary).color(ui.visuals().error_fg_color)).wrap(),
    );
    if let Some(details) = details {
        egui::CollapsingHeader::new("Technical Details").show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    ui.add(egui::Label::new(details).wrap().selectable(true));
                });
        });
    }
}
fn media_failure_summary(message: &str) -> &str {
    message
        .split("\n\nTechnical Details:\n")
        .next()
        .unwrap_or(message)
}
fn queue_additional_originals(
    ui: &mut egui::Ui,
    inputs: &[PathBuf],
    first: usize,
    can_change: bool,
    open: &mut Option<(PathBuf, bool)>,
) {
    // Keep every menu level short even when a merge contains many inputs.
    if inputs.len() > 8 {
        let group_size = inputs.len().div_ceil(8);
        for (group, paths) in inputs.chunks(group_size).enumerate() {
            let start = first + group * group_size;
            ui.menu_button(
                format!("Originals {} to {}", start + 1, start + paths.len()),
                |ui| queue_additional_originals(ui, paths, start, can_change, open),
            );
        }
    } else {
        for (index, path) in inputs.iter().enumerate() {
            ui.menu_button(format!("Original {}", first + index + 1), |ui| {
                let available = can_change;
                if ui
                    .add_enabled(available, egui::Button::new("Open Original"))
                    .on_hover_text(path.display().to_string())
                    .clicked()
                {
                    *open = Some((path.clone(), true));
                    ui.close();
                }
                if ui
                    .add_enabled(available, egui::Button::new("Open Original Folder"))
                    .clicked()
                {
                    *open = Some((path.clone(), false));
                    ui.close();
                }
            });
        }
    }
}
struct QueueMenuState {
    can_change: bool,
    blocked: bool,
    busy: bool,
    paused: bool,
    undo_available: bool,
}
fn queue_context_actions(
    ui: &mut egui::Ui,
    queue: &[QueueRow],
    row: &QueueRow,
    selected: &mut HashSet<String>,
    spec: QueueMenuState,
) -> (Option<QueueCommand>, Option<(PathBuf, bool)>) {
    let QueueMenuState {
        can_change,
        blocked,
        busy,
        paused,
        undo_available,
    } = spec;
    let mut command = None;
    let mut open = None;
    ui.set_max_width(280.0);
    ui.menu_button("Selection", |ui| {
        if ui.button("Select All").clicked() {
            *selected = queue.iter().map(|row| queue_key(&row.job.output)).collect();
            ui.close();
        }
        if ui.button("Clear Selection").clicked() {
            selected.clear();
            ui.close();
        }
    });
    let ready = queue
        .iter()
        .any(|row| row.status == "Ready" && selected.contains(&queue_key(&row.job.output)));
    if ui
        .add_enabled(can_change && ready, egui::Button::new("Start Selected"))
        .on_disabled_hover_text(
            selected_start_unavailable(blocked, busy, selected.len(), usize::from(ready))
                .map(|(_, message)| message)
                .unwrap_or("Select ready operations."),
        )
        .clicked()
    {
        command = Some(QueueCommand::StartSelected);
        ui.close();
    }
    if ui
        .add_enabled(can_change, egui::Button::new("Add Operations"))
        .clicked()
    {
        command = Some(QueueCommand::AddOperations);
        ui.close();
    }
    ui.menu_button("Processing",|ui| {
        let ready=queue.iter().filter(|row|row.status=="Ready").count();
        if ui.add_enabled(can_change && ready>0,egui::Button::new(format!("Start Ready ({ready})"))).clicked(){command=Some(QueueCommand::StartReady);ui.close();}
        if ui.add_enabled(can_change && queue.iter().any(|row| retryable_status(&row.status) && selected.contains(&queue_key(&row.job.output))),egui::Button::new("Retry Selected")).on_hover_text("Return eligible operations to Ready. Source contents and destinations are checked when processing starts. Completed outputs are not started again.").clicked(){command=Some(QueueCommand::RetrySelected);ui.close();}
        if ui.add_enabled(busy,egui::Button::new(if paused {"Resume Queue"}else{"Pause Queue"})).clicked(){command=Some(QueueCommand::TogglePause);ui.close();}
        if ui.add_enabled(busy,egui::Button::new("Stop Queue")).clicked(){command=Some(QueueCommand::Stop);ui.close();}
    });
    ui.menu_button("Open", |ui| {
        let original = row.job.inputs.first();
        if ui
            .add_enabled(
                can_change && original.is_some(),
                egui::Button::new("Open Original"),
            )
            .clicked()
        {
            open = original.cloned().map(|path| (path, true));
            ui.close();
        }
        if ui
            .add_enabled(
                can_change && original.is_some(),
                egui::Button::new("Open Original Folder"),
            )
            .clicked()
        {
            open = original.cloned().map(|path| (path, false));
            ui.close();
        }
        if row.job.inputs.len() > 1 {
            ui.menu_button("Additional Originals", |ui| {
                queue_additional_originals(ui, &row.job.inputs[1..], 1, can_change, &mut open)
            });
        }
        ui.separator();
        let available = can_change && row.status.starts_with("Complete");
        if ui
            .add_enabled(available, egui::Button::new("Open Output"))
            .clicked()
        {
            open = Some((row.output_to_open().clone(), true));
            ui.close();
        }
        if ui
            .add_enabled(available, egui::Button::new("Open Output Folder"))
            .clicked()
        {
            open = Some((row.output_to_open().clone(), false));
            ui.close();
        }
    });
    if row.status.starts_with("Failed") {
        ui.menu_button("Failure Details", |ui| media_failure_ui(ui, &row.status));
    }
    ui.menu_button("Queue Management", |ui| {
        if ui
            .add_enabled(
                can_change && undo_available,
                egui::Button::new("Undo Queue Removal"),
            )
            .clicked()
        {
            command = Some(QueueCommand::UndoRemoval);
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(
                can_change && !selected.is_empty(),
                egui::Button::new("Remove Selected"),
            )
            .on_hover_text(
                "Queue entries only. Original media and completed outputs remain on disk.",
            )
            .clicked()
        {
            command = Some(QueueCommand::RemoveSelected);
            ui.close();
        }
        if ui
            .add_enabled(
                can_change && queue.iter().any(|row| row.status.starts_with("Complete")),
                egui::Button::new("Clear Finished"),
            )
            .clicked()
        {
            command = Some(QueueCommand::ClearFinished);
            ui.close();
        }
        if ui
            .add_enabled(
                can_change && !queue.is_empty(),
                egui::Button::new("Clear Queue"),
            )
            .clicked()
        {
            command = Some(QueueCommand::ClearQueue);
            ui.close();
        }
    });
    (command, open)
}
enum ScanEvent {
    Item(Box<(engine::MediaInfo, u64, engine::InputStamp)>),
    Progress(usize, usize),
    Failed(String),
    Done,
}
enum PreparationEvent {
    Progress(usize, usize, engine::SourceCheckProgress),
    Finished(Result<Vec<engine::JobSpec>, String>),
}
struct QueuePreparation {
    receiver: Receiver<PreparationEvent>,
    cancel: Arc<AtomicBool>,
    assets: HashSet<PathBuf>,
    source_generation: u64,
    source_root: Option<PathBuf>,
}
#[derive(Clone)]
struct SourceTaskContext {
    source_path: PathBuf,
    source_key: String,
    generation: u64,
    editor_revision: u64,
    provider_id: String,
    language: String,
}
struct ProviderTask {
    receiver: Receiver<ProviderEvent>,
    context: SourceTaskContext,
    cancel: Arc<AtomicBool>,
}
struct SilenceTask {
    receiver: Receiver<Result<Vec<engine::CutRange>, String>>,
    source_path: PathBuf,
    source_key: String,
    generation: u64,
    cuts_snapshot: [CutEditor; 4],
    cancel: Arc<AtomicBool>,
}
struct FrameStep {
    receiver: Receiver<Result<f64, String>>,
    cancel: Arc<AtomicBool>,
}
fn source_identity(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let value = canonical.to_string_lossy().into_owned();
    if cfg!(windows) {
        value.to_lowercase()
    } else {
        value
    }
}
fn drain_events<T>(receiver: &Receiver<T>) -> (Vec<T>, bool) {
    let mut events = Vec::new();
    loop {
        match receiver.try_recv() {
            Ok(event) => events.push(event),
            Err(TryRecvError::Empty) => return (events, false),
            Err(TryRecvError::Disconnected) => return (events, true),
        }
    }
}

fn disc_activity_visible(disc_busy: bool, media_busy: bool, discs_open: bool) -> bool {
    disc_busy || (!media_busy && discs_open)
}

pub struct MediaToolsUi {
    discs: crate::disc_tools::DiscUi,
    work_generation: u64,
    discs_open: bool,
    disc_queue_selected: bool,
    tool: Tool,
    subtitle_tab: SubtitleTab,
    sources: Vec<Source>,
    selected: Option<usize>,
    editor: SubtitleEditorUi,
    editor_revision: u64,
    controller: engine::Controller,
    queue: Vec<QueueRow>,
    track_return_request: Option<(PathBuf, crate::return_outputs::RecordedPair)>,
    queue_undo: Option<QueueRemoval>,
    queue_revision: u64,
    open_task: crate::open_actions::OpenTask,
    selected_queue: HashSet<String>,
    reveal_output: Option<String>,
    queue_add_operations_requested: bool,
    expand_locations: bool,
    running_rows: Vec<usize>,
    progress: f32,
    eta: Option<f64>,
    eta_range: Option<(f64, f64)>,
    last_progress: Option<Instant>,
    source_check: Option<engine::SourceCheckProgress>,
    dock_table: crate::ui_table::TableState,
    dock_logs: std::collections::VecDeque<String>,
    stage: String,
    paused: bool,
    completion: Option<bool>,
    queue_fatal_failure: bool,
    preparation: Option<QueuePreparation>,
    preparation_progress: Option<(usize, usize, engine::SourceCheckProgress)>,
    approval_events: usize,
    preparation_cancellations: usize,
    draft_save_suppressed: bool,
    scan: Option<Receiver<ScanEvent>>,
    scan_cancel: Arc<AtomicBool>,
    scan_progress: (usize, usize),
    scan_failures: usize,
    first_scan_issue: Option<String>,
    explicit_selection: Option<ExplicitMediaSelection>,
    explicit_scanned: bool,
    source_selection_changed: bool,
    source_requires_selection: bool,
    staged_scan: Option<(PathBuf, Vec<Source>)>,
    source_generation: u64,
    scanned_root: Option<PathBuf>,
    preview: engine::PreviewController,
    audio: engine::AudioPreview,
    preview_generation: u64,
    preview_pending: bool,
    preview_texture: Option<TextureHandle>,
    preview_styled: bool,
    position: f64,
    playing: bool,
    external_preview_blocked: bool,
    muted: bool,
    preview_volume: u32,
    preview_audio_stream: Option<u32>,
    playback_speed: f64,
    preview_range: Option<(f64, f64)>,
    repeat_preview: bool,
    play_clock: Option<Instant>,
    last_preview: Instant,
    refresh_preview_after: Option<Instant>,
    prune_preview_assets: bool,
    wheel_scrub: bool,
    wheel_accumulator: f32,
    frame_step: i32,
    step_task: Option<FrameStep>,
    output_container: String,
    compress_video: bool,
    audio_format: engine::AudioFormat,
    audio_bitrate: u32,
    audio_stream: Option<u32>,
    merge_encode: bool,
    merge_name: String,
    require_cut_review: bool,
    skip_removed: bool,
    silence_task: Option<SilenceTask>,
    silence_threshold: f64,
    silence_min: f64,
    provider_task: Option<ProviderTask>,
    candidate_context: Option<SourceTaskContext>,
    provider_id: String,
    search_title: String,
    search_language: String,
    search_season: u32,
    search_episode: u32,
    search_hash: bool,
    candidates: Vec<SubtitleCandidate>,
    session_root: Option<PathBuf>,
    owned_assets: Vec<PathBuf>,
    staged_revision: Option<u64>,
    staged_subtitle: Option<PathBuf>,
    status: Option<String>,
    error: Option<String>,
    work_root: PathBuf,
    reserve_bytes: u64,
}

impl MediaToolsUi {
    /// Clear the previous scan whenever a source is explicitly changed.
    pub(crate) fn clear_explicit_source_selection(&mut self) {
        self.explicit_selection = None;
        self.scanned_root = None;
        self.explicit_scanned = false;
    }
    pub(crate) fn invalidate_external_source_selection(&mut self, requires_explicit_choice: bool) {
        self.clear_explicit_source_selection();
        self.source_requires_selection = requires_explicit_choice;
    }
    pub(crate) fn take_source_selection_changed(&mut self) -> bool {
        std::mem::take(&mut self.source_selection_changed)
    }
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        settings: &mut Settings,
        app_preferences: &mut AppPreferences,
        blocked: bool,
        provider_settings: &ProviderSettingsUi,
    ) {
        self.work_root = PathBuf::from(&settings.work);
        self.set_external_preview_blocked(blocked);
        self.reserve_bytes = (settings.reserve_gib.max(0.0) * 1073741824.0) as u64;
        if !self.discs_open {
            ui.weak("1 Add Media  ·  2 Configure & Add To Queue  ·  3 Start checked operations or ready jobs  ·  4 Review Outputs");
        }
        let mut requested_tool = self.tool;
        ui.horizontal_wrapped(|ui| {
            for (index, tool, label) in [
                (0, Tool::Tracks, "Audio & Subtitles"),
                (1, Tool::Audio, "Extract Audio"),
                (2, Tool::Merge, "Merge Videos"),
                (3, Tool::Trim, "Trim Videos"),
            ] {
                let label = crate::accessibility::navigation_label(
                    ui.style(),
                    &app_preferences.accessibility,
                    crate::accessibility::Action::SubTab(index),
                    label,
                );
                if ui
                    .selectable_label(!self.discs_open && requested_tool == tool, label)
                    .clicked()
                {
                    requested_tool = tool;
                    self.discs_open = false;
                }
            }
            let label = crate::accessibility::navigation_label(
                ui.style(),
                &app_preferences.accessibility,
                crate::accessibility::Action::SubTab(8),
                "Discs",
            );
            if ui.selectable_label(self.discs_open, label).clicked() {
                self.show_discs();
            }
        });
        self.set_tool(requested_tool);
        ui.separator();
        if self.discs_open {
            self.discs.show(
                ui,
                blocked
                    || self.controller.is_busy()
                    || self.scan.is_some()
                    || self.preparation.is_some(),
            );
            return;
        }
        let blocked = blocked || self.discs.busy();
        let edit_enabled = !blocked
            && !self.controller.is_busy()
            && self.scan.is_none()
            && self.preparation.is_none();
        egui::CollapsingHeader::new("Source & Output Locations")
            .default_open(self.sources.is_empty())
            .open(self.expand_locations.then_some(true))
            .show(ui, |ui| {
                ui.add_enabled_ui(edit_enabled, |ui| {
                    ui.strong("Source");
                    if media_path_field(ui, &mut settings.source, "Choose a folder or video files", "Subfolders are included. Non-video files are ignored.") {
                        self.clear_explicit_source_selection();
                        self.source_requires_selection=false;
                        self.source_selection_changed=true;
                    }
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Choose Folder").clicked()
                            && let Some(path) = rfd::FileDialog::new().pick_folder() {
                                self.clear_explicit_source_selection();
                                settings.source = path.to_string_lossy().into_owned();
                                self.source_requires_selection=false;
                                self.source_selection_changed=true;
                            }
                        if ui.button("Choose Videos").clicked()
                            && let Some(paths) = rfd::FileDialog::new()
                                .add_filter("Video", crate::backend::VIDEO_INPUT_EXTENSIONS)
                                .pick_files()
                            {
                                match explicit_media_selection(paths) {
                                    Ok(selection)=>{self.clear_explicit_source_selection();settings.source=selection.paths[0].to_string_lossy().into_owned();if selection.paths.len()>1{self.explicit_selection=Some(selection);}self.source_requires_selection=false;self.source_selection_changed=true;self.error=None;},
                                    Err(error)=>self.error=Some(error),
                                }
                            }
                        if ui.button("Scan Source").clicked() {
                            if self.source_requires_selection {
                                self.error=Some("Choose a source in Media Tools before scanning. Multiple videos selected elsewhere are not automatically transferred here.".into());
                            }else if let Some(selection)=self.explicit_selection.clone().filter(|selection|selection.paths[0]==Path::new(settings.source.trim())) {
                                self.start_explicit_scan(selection);
                            }else{self.clear_explicit_source_selection();self.start_scan(PathBuf::from(&settings.source), false);}
                        }
                        ui.add(Checkbox::new(&mut app_preferences.remember_source, "Remember Source"))
                            .on_hover_text("Retain this location after closing the app. Unchecked locations are forgotten.");
                    });
                    if let Some(selection)=&self.explicit_selection {
                        ui.weak(format!("{} selected videos. Only these videos will be scanned. Reselect them after reopening; only the first location can be remembered.",selection.paths.len()));
                    }
                    if self.source_requires_selection {ui.weak("Choose a source in Media Tools before scanning.");}
                    ui.add_space(6.0);
                    ui.strong("Output");
                    media_path_field(ui, &mut settings.output, "Choose an output folder", "New outputs preserve originals. Existing destinations are never overwritten.");
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Choose Output").clicked()
                            && let Some(path) = rfd::FileDialog::new().pick_folder() {
                                settings.output = path.to_string_lossy().into_owned();
                            }
                        ui.add(Checkbox::new(&mut app_preferences.remember_output, "Remember Output"))
                            .on_hover_text("Retain this location after closing the app. Unchecked locations are forgotten.");
                    });
                });
            });
        if self.scan.is_some() {
            ui.horizontal(|ui| {
                crate::pixel_activity::show(ui);
                ui.label(format!(
                    "Analysing {} of {} Videos",
                    self.scan_progress.0, self.scan_progress.1
                ));
                if ui.button("Stop Scan").clicked() {
                    self.scan_cancel.store(true, Ordering::Release);
                }
            });
        }
        if let Some(preparation) = &self.preparation {
            ui.group(|ui| {
                ui.strong("Preparing Selected Operations");
                if let Some((index,total,check))=&self.preparation_progress {
                    ui.label(format!("Reading Complete Source Contents · {index} Of {total}"));
                    source_check_ui(ui,check);
                } else {crate::pixel_activity::show(ui);ui.label("Preparing Source Verification");}
                if ui.button("Cancel Preparation").clicked() {preparation.cancel.store(true,Ordering::Release);}
                ui.weak("The complete source contents are checked in the background. Operations enter the queue only when preparation finishes.");
            });
            ui.ctx().request_repaint_after(Duration::from_millis(80));
        }
        if let Some(error) = self.error.clone() {
            ui.horizontal_wrapped(|ui| {
                media_failure_ui(ui, &error);
                if ui.small_button("Dismiss").clicked() {
                    self.error = None;
                }
            });
        }
        if let Some(status) = &self.status {
            ui.weak(status);
        }
        ui.add_space(8.0);
        self.sources_ui(ui, edit_enabled);
        if self.sources.is_empty() {
            ui.label("Choose a source and scan it to discover video, audio and subtitle tracks.");

            return;
        }
        match self.tool {
            Tool::Tracks => {
                let mut requested_tab = self.subtitle_tab;
                ui.horizontal_wrapped(|ui| {
                    for (index, tab, label) in [
                        (4, SubtitleTab::Tracks, "Discovered Tracks"),
                        (5, SubtitleTab::Editor, "Subtitle Editor"),
                        (6, SubtitleTab::Search, "Find Subtitles"),
                        (7, SubtitleTab::Info, "Info"),
                    ] {
                        ui.selectable_value(
                            &mut requested_tab,
                            tab,
                            crate::accessibility::navigation_label(
                                ui.style(),
                                &app_preferences.accessibility,
                                crate::accessibility::Action::SubTab(index),
                                label,
                            ),
                        );
                    }
                });
                self.set_subtitle_tab(requested_tab);
                ui.separator();
                match self.subtitle_tab {
                    SubtitleTab::Tracks => self.tracks_ui(ui, edit_enabled),
                    SubtitleTab::Editor => {
                        self.preview_ui(ui, true);
                        let preview_allowed = self.preview_allowed();
                        if let Some(position) = self.editor.show(
                            ui,
                            (self.position * 1000.0) as u64,
                            self.selected
                                .map(|i| (self.sources[i].info.duration * 1000.0) as u64),
                            preview_allowed,
                        ) {
                            self.position = position as f64 / 1000.0;
                            self.stop_preview();
                            self.request_preview();
                        }
                        self.sync_document();
                        if let Some((start, end, repeat)) = self
                            .editor
                            .take_preview_request()
                            .filter(|_| preview_allowed)
                        {
                            self.stop_preview();
                            let duration = self
                                .selected
                                .map(|index| self.sources[index].info.duration)
                                .unwrap_or(0.0);
                            let start = (start as f64 / 1000.0).min(duration);
                            let end = (end as f64 / 1000.0).min(duration);
                            if end > start {
                                self.position = start;
                                self.preview_range = Some((start, end));
                                self.repeat_preview = repeat;
                                self.playing = true;
                                self.play_clock = Some(Instant::now());
                                self.request_preview();
                                self.refresh_preview_audio();
                            } else {
                                self.error = Some(
                                    "The selected cue is outside this video's duration.".into(),
                                );
                            }
                        }
                        self.editor.show_output(ui);
                        egui::CollapsingHeader::new("Batch Subtitle Actions").show(ui, |ui| {
                            if ui.button("Apply Appearance To Selected Videos").clicked() {
                                if let Err(error)=self.apply_track_styles(){self.error=Some(error);}
                                else {self.status=Some("Appearance applied to selected text tracks. Imported styles remain unless replacement is enabled.".into());}
                            }
                        });
                    }
                    SubtitleTab::Search => self.search_ui(ui, provider_settings, edit_enabled),
                    SubtitleTab::Info => crate::subtitle_editor_ui::show_info(ui),
                }
            }
            Tool::Audio => self.audio_ui(ui),
            Tool::Merge => self.merge_ui(ui),
            Tool::Trim => {
                ui.add_enabled_ui(edit_enabled, |ui| self.trim_ui(ui));
            }
        }
        if settings.advanced_encoding.audio_mode == "copy"
            && (self.tool == Tool::Trim || (self.tool == Tool::Merge && self.merge_encode))
        {
            ui.weak("Audio is re-encoded to AAC for exact edits.").on_hover_text("Exact edits require decoded audio. The default is AAC at 192 kbit/s with the workflow's channel normalisation. Select explicit audio options under Output Options to choose supported AAC or Opus settings.");
        }
        if !(self.tool == Tool::Tracks && self.subtitle_tab == SubtitleTab::Info) {
            ui.separator();
            if self.tool != Tool::Audio {
                egui::CollapsingHeader::new("Output Options")
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.add_enabled_ui(edit_enabled, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Container");
                                egui::ComboBox::from_id_salt("media-output-container")
                                    .selected_text(self.output_container.to_uppercase())
                                    .show_ui(ui, |ui| {
                                        for extension in ["mkv", "mp4"] {
                                            ui.selectable_value(
                                                &mut self.output_container,
                                                extension.into(),
                                                extension.to_uppercase(),
                                            );
                                        }
                                    });
                                if self.tool == Tool::Tracks {
                                    ui.add(Checkbox::new(
                                        &mut self.compress_video,
                                        "Compress Video",
                                    ));
                                }
                            });
                        });
                        if self.tool == Tool::Trim
                            || (self.tool == Tool::Merge && self.merge_encode)
                            || (self.tool == Tool::Tracks
                                && (self.compress_video
                                    || self.editor.output == SubtitleOutput::Burn))
                        {
                            encoding_controls(ui, settings, edit_enabled);
                        }
                    });
            }
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(
                        edit_enabled && self.sources.iter().any(|s| s.selected),
                        egui::Button::new(format!(
                            "Queue checked videos ({})",
                            self.sources.iter().filter(|s| s.selected).count()
                        )),
                    )
                    .clicked()
                    && let Err(error) = self
                        .build_jobs(settings)
                        .and_then(|jobs| self.prepare_queue(jobs))
                {
                    self.error = Some(error);
                }
                self.track_output_actions(ui, blocked);
            });
        }

        self.expand_locations = false;
    }
    fn track_output_actions(&mut self, ui: &mut egui::Ui, blocked: bool) {
        let jobs = self.ready_queue_indices(true);
        let ready = jobs.len();
        let available = !blocked && !self.is_busy();
        if ready > 0 {
            let palette = crate::themes::current(ui.ctx());
            let output = if let [index] = jobs.as_slice() {
                Some(self.queue[*index].job.output.clone())
            } else {
                None
            };
            let label = format!("Start checked operations ({ready})");
            let button = if available {
                egui::Button::new(RichText::new(label).color(palette.on_accent))
                    .fill(palette.accent)
            } else {
                egui::Button::new(label)
            };
            if ui
                .add_enabled(available, button)
                .on_hover_text("Run the selected ready operations in the Media Tools queue.")
                .clicked()
                && let Err(error) = self.start_queue(true, blocked)
            {
                self.error = Some(error);
            }
            if let Some(path) = output
                && let Some(name) = path.file_name()
            {
                ui.add(egui::Label::new(name.to_string_lossy()).truncate())
                    .on_hover_text(path.display().to_string());
            }
        }

        if self.tool == Tool::Tracks
            && let Some(source) = self.selected.and_then(|index| self.sources.get(index))
            && let Some((row, pair)) = self.queue.iter().rev().filter(|row| row.status.starts_with("Complete"))
                .find_map(|row| row.track_return.as_ref().filter(|pair| pair.original_path == source.info.path)
                    .map(|pair| (row, pair)))
            && ui.add_enabled(available, egui::Button::new("Replace Original…"))
                .on_hover_text("Review where the verified track copy will be placed before confirming replacement.").clicked() {
            self.track_return_request = Some((row.job.work_root.clone(), pair.clone()));
        }
    }

    pub(crate) fn take_track_return(
        &mut self,
    ) -> Option<(PathBuf, crate::return_outputs::RecordedPair)> {
        self.track_return_request.take()
    }

    pub(crate) fn note_returned_track_copy(
        &mut self,
        result: &crate::return_outputs::ReturnReport,
    ) {
        if let Some(row) = self.queue.iter_mut().find(|row| {
            row.track_return.as_ref().is_some_and(|pair| {
                pair.output_path == result.output_path
                    && pair.original_path == result.original_path
                    && pair.target_path == result.target_path
            })
        }) {
            row.returned_path = Some(result.target_path.clone());
            row.track_return = None;
            if result.original_removed {
                row.status = "Complete · Original Replaced".into();
                for source in self
                    .sources
                    .iter_mut()
                    .filter(|source| source.info.path == result.original_path)
                {
                    source.approval = None;
                }
                self.status = Some("Original replaced with the verified track copy. Scan the returned video before editing it again.".into());
            } else {
                row.status = "Complete · Returned".into();
            }
            self.queue_revision = self.queue_revision.wrapping_add(1);
        }
    }

    fn sources_ui(&mut self, ui: &mut egui::Ui, enabled: bool) {
        if self.sources.is_empty() {
            return;
        }
        let bytes = self.sources.iter().map(|s| s.size_bytes).sum::<u64>();
        egui::CollapsingHeader::new(format!(
            "Discovered Videos · {} · {:.2} GiB",
            self.sources.len(),
            bytes as f64 / 1073741824.0
        ))
        .default_open(true)
        .show(ui, |ui| {
            let mut all = self.sources.iter().all(|s| s.selected);
            if ui
                .add_enabled(enabled, Checkbox::new(&mut all, "Select All"))
                .changed()
            {
                for source in &mut self.sources {
                    source.selected = all;
                }
            }
            let mut select = None;
            let mut swap = None;
            let row_height = (ui.text_style_height(&egui::TextStyle::Button)
                + ui.spacing().button_padding.y * 2.0)
                .max(ui.spacing().interact_size.y);
            let info_width = crate::ui_table::text_width(ui, "00:00:00 · 9999×9999");
            let gap = ui.spacing().item_spacing.x;
            let actions_width = if self.tool == Tool::Merge {
                crate::ui_table::text_width(ui, "Up")
                    + crate::ui_table::text_width(ui, "Down")
                    + gap
            } else {
                0.0
            };
            let name_width = (ui.available_width()
                - ui.spacing().scroll.allocated_width()
                - ui.spacing().interact_size.y
                - info_width
                - actions_width
                - 4.0 * gap)
                .max(110.0);
            let name_cell = egui::vec2(name_width, row_height);
            let detail_cell = egui::vec2(info_width, row_height);
            let cell_layout =
                egui::Layout::left_to_right(egui::Align::Center).with_main_align(egui::Align::Min);
            egui::ScrollArea::both()
                .id_salt("media-sources")
                .max_height(190.0)
                .auto_shrink([false, true])
                .show_rows(ui, row_height, self.sources.len(), |ui, range| {
                    for i in range {
                        ui.horizontal(|ui| {
                            ui.set_min_height(row_height);
                            let source = &mut self.sources[i];
                            let selection = ui
                                .add_enabled(enabled, Checkbox::without_text(&mut source.selected));
                            selection.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Checkbox,
                                    selection.enabled(),
                                    source.selected,
                                    format!(
                                        "Select Video {}",
                                        source
                                            .info
                                            .path
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy()
                                    ),
                                )
                            });
                            if ui
                                .allocate_ui_with_layout(name_cell, cell_layout, |ui| {
                                    // The selection paints in a child UI. Reserve its width in
                                    // the row so the next column starts after the highlight.
                                    ui.set_min_size(name_cell);
                                    crate::ui_table::selectable_cell(
                                        ui,
                                        self.selected == Some(i),
                                        source
                                            .info
                                            .path
                                            .file_name()
                                            .unwrap_or_default()
                                            .to_string_lossy(),
                                    )
                                })
                                .inner
                                .on_hover_text(source.info.path.display().to_string())
                                .clicked()
                            {
                                select = Some(i);
                            }
                            let details = format!(
                                "{} · {}×{}",
                                seconds_time(source.info.duration),
                                source.info.width,
                                source.info.height
                            );
                            ui.allocate_ui_with_layout(detail_cell, cell_layout, |ui| {
                                ui.set_min_size(detail_cell);
                                ui.add(egui::Label::new(RichText::new(&details).weak()).truncate())
                                    .on_hover_text(&details);
                            });
                            if self.tool == Tool::Merge
                                && ui
                                    .add_enabled(enabled && i > 0, egui::Button::new("Up"))
                                    .on_hover_text("Move video up in the merge order")
                                    .clicked()
                            {
                                swap = Some((i, i - 1));
                            }
                            if self.tool == Tool::Merge
                                && ui
                                    .add_enabled(
                                        enabled && i + 1 < self.sources.len(),
                                        egui::Button::new("Down"),
                                    )
                                    .on_hover_text("Move video down in the merge order")
                                    .clicked()
                            {
                                swap = Some((i, i + 1));
                            }
                        });
                    }
                });
            if let Some((a, b)) = swap {
                self.sync_document();
                self.sources.swap(a, b);
                self.selected = self.selected.map(|i| {
                    if i == a {
                        b
                    } else if i == b {
                        a
                    } else {
                        i
                    }
                });
            }
            if let Some(index) = select {
                self.select(index);
            }
        });
    }
    fn tracks_ui(&mut self, ui: &mut egui::Ui, enabled: bool) {
        let Some(index) = self.selected else {
            return;
        };
        let audio_before = self.preview_audio_choice(index);
        let mut extract = None;
        ui.add_enabled_ui(enabled, |ui| {
            for kind in ["video", "audio", "subtitle", "attachment", "data", "unknown"] {
                let positions = self.sources[index]
                    .tracks
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| if kind=="unknown"{!matches!(r.track.kind.as_str(),"video"|"audio"|"subtitle"|"attachment"|"data")}else{r.track.kind == kind})
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>();
                if positions.is_empty(){continue;}
                ui.add_space(10.0);
                ui.strong(match kind {"video"=>"Video & Cover Art", "audio"=>"Audio Tracks", "subtitle"=>"Subtitle Tracks", "attachment"=>"Attachments", "data"=>"Data Tracks", _=>"Unrecognised Tracks"});
                if matches!(kind,"data"|"unknown"){ui.label("These auxiliary tracks are not picture, sound or subtitles. This tool cannot preserve them reliably. Leave them checked to block processing, or explicitly uncheck them to omit them from a separate copy. The original is retained.");}
                if kind=="video"{ui.weak("Keep the main picture; cover art is labelled below.").on_hover_text("Picture dimensions help identify the main video. Use a copy without re-encoding to retain multiple video tracks. Original media is retained.");}
                let mut swap = None;
                egui::ScrollArea::horizontal().id_salt(("media-track-scroll",kind)).auto_shrink([false,true]).show(ui,|ui| {
                egui::Grid::new(("media-tracks", kind))
                    .num_columns(6)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.weak("Keep").on_hover_text("Tick to retain a discovered track. Unticked tracks are omitted from the new output.");
                        ui.weak("Source Stream").on_hover_text("Zero-based stream index, matching reported warnings and media analysis.");
                        ui.weak("Language / Title");
                        ui.weak("Format");
                        if matches!(kind,"audio"|"subtitle"){ui.weak("Order").on_hover_text("The first retained audio and subtitle tracks become defaults. Subtitle order is set below the track lists.");}else{ui.label("");}
                        ui.label("");
                        ui.end_row();
                        for (p, &i) in positions.iter().enumerate() {
                            let track=&self.sources[index].tracks[i].track;
                            let stream_caption=track_stream_caption(&self.sources[index].info,track);
                            let format_caption=track_format_caption(&self.sources[index].info,track);
                            let row = &mut self.sources[index].tracks[i];
                            let keep=ui.add(Checkbox::new(&mut row.keep, ""));
                            keep.widget_info(||egui::WidgetInfo::selected(egui::WidgetType::Checkbox,keep.enabled(),row.keep,format!("Keep {} Track {} {} {}",row.track.kind,row.ordinal,row.track.language,row.track.title)));
                            ui.label(stream_caption)
                                .on_hover_text(format!("Track {} within this track type. Source stream indices start at zero.", row.ordinal));
                            ui.label(format!(
                                "{} {}{}",
                                row.track.language,
                                row.track.title,
                                if row.track.forced { " · Forced" } else { "" }
                            ));
                            ui.label(format_caption);
                            if kind=="audio"{
                            if ui.add_enabled(p > 0, egui::Button::new("Up")).clicked() {
                                swap = Some((i, positions[p - 1]));
                            }
                            if ui
                                .add_enabled(p + 1 < positions.len(), egui::Button::new("Down"))
                                .clicked()
                            {
                                swap = Some((i, positions[p + 1]));
                            }
                            }else if kind=="subtitle"{if ui.add_enabled(self.provider_task.is_none(),egui::Button::new("Edit Copy")).on_hover_text("Extract a text subtitle into a separate editable draft. Bitmap subtitles require OCR.").clicked(){extract=Some(row.track.clone());}ui.label("");}else{ui.label("");ui.label("");}
                            ui.end_row();
                        }
                    });
                });
                if let Some((a, b)) = swap {
                    self.sources[index].tracks.swap(a, b);
                }
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Import Subtitle Tracks").clicked()
                    && let Some(paths) = rfd::FileDialog::new()
                        .add_filter("Text Subtitles", &["srt", "ass", "ssa"])
                        .pick_files()
                    {
                        for path in paths {
                            match SubtitleDocument::import_path(&path) {
                                Ok(document) => self.sources[index].added.push(AddedSubtitle { draft:None,
                                    document,
                                    keep: true,
                                }),
                                Err(error) => self.error = Some(error),
                            }
                        }
                        if !self.sources[index].added.is_empty() {
                            self.sync_document();
                            let next = self.sources[index].added.len() - 1;
                            if self.open_track(index,Some(next)) {
                                self.sources[index].active_subtitle = Some(next);
                                self.editor_revision = self.editor.revision;
                            } else {
                                self.error = self.editor.error.clone();
                            }
                        }
                    }
            });
            egui::CollapsingHeader::new("Batch Track Actions").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Match Subtitle Imports In Bulk").clicked() {
                        self.bulk_import();
                    }
                    if ui.button("Apply Matching Track Choices To Selected").clicked() {
                        self.apply_track_choices();
                    }
                });
            });
            let mut edit = None;
            for i in 0..self.sources[index].added.len() {
                ui.horizontal_wrapped(|ui| {
                    let added = &mut self.sources[index].added[i];
                    ui.add(Checkbox::new(&mut added.keep, "Keep"));
                    ui.label(format!(
                        "Added · {} · {} Cues",
                        added.document.language,
                        added.document.cues.len()
                    ));
                    if ui.small_button("Edit").clicked() {
                        edit = Some(i);
                    }
                });
            }
            self.subtitle_order_ui(ui,index);
            if let Some(i) = edit {
                if self.commit_pending_subtitle_timing().is_err(){return;}
                if self.open_track(index,Some(i)) {
                    self.sources[index].active_subtitle = Some(i);
                    self.editor_revision = self.editor.revision;
                    self.set_subtitle_tab(SubtitleTab::Editor);
                } else {
                    self.error = self.editor.error.clone();
                }
            }
            if !self.sources[index].tracks_reviewed {
                ui.add(Checkbox::new(
                    &mut self.sources[index].tracks_reviewed,
                    "Unmatched Or Ambiguous Track Choices Reviewed",
                ));
            }
            self.editor.show_output(ui);
        });
        if let Some(track) = extract {
            self.extract_embedded(index, track);
        }
        let audio_after = self.preview_audio_choice(index);
        if audio_before != audio_after && self.playing {
            self.refresh_preview_audio();
        }
    }
    fn subtitle_order_ui(&mut self, ui: &mut egui::Ui, index: usize) {
        let source = &mut self.sources[index];
        for track in source.tracks.iter().filter(|t| t.track.kind == "subtitle") {
            let key = engine::SubtitleTrackRef::Existing(track.track.index);
            if !source.subtitle_order.contains(&key) {
                source.subtitle_order.push(key);
            }
        }
        for added in 0..source.added.len() {
            let key = engine::SubtitleTrackRef::Added(added);
            if !source.subtitle_order.contains(&key) {
                source.subtitle_order.push(key);
            }
        }
        let kept = source
            .subtitle_order
            .iter()
            .enumerate()
            .filter_map(|(i, key)| match key {
                engine::SubtitleTrackRef::Existing(stream) => source
                    .tracks
                    .iter()
                    .find(|r| r.keep && r.track.index == *stream)
                    .map(|r| {
                        (
                            i,
                            format!(
                                "Source Track {} · {} · {}",
                                r.ordinal, r.track.language, r.track.title
                            ),
                        )
                    }),
                engine::SubtitleTrackRef::Added(n) => {
                    source.added.get(*n).filter(|a| a.keep).map(|a| {
                        (
                            i,
                            format!(
                                "Added Track {} · {} · {}",
                                n + 1,
                                a.document.language,
                                a.document.title
                            ),
                        )
                    })
                }
            })
            .collect::<Vec<_>>();
        if !kept.is_empty() {
            ui.add_space(8.0);
            ui.strong("Subtitle Output Order").on_hover_text("The first embedded track is the default. Added tracks join this order when Embed or Both is selected.");
        }
        let mut swap = None;
        for (position, (i, label)) in kept.iter().enumerate() {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("{} · {}", position + 1, label));
                if ui
                    .add_enabled(position > 0, egui::Button::new("Up"))
                    .clicked()
                {
                    swap = Some((*i, kept[position - 1].0));
                }
                if ui
                    .add_enabled(position + 1 < kept.len(), egui::Button::new("Down"))
                    .clicked()
                {
                    swap = Some((*i, kept[position + 1].0));
                }
            });
        }
        if let Some((a, b)) = swap {
            source.subtitle_order.swap(a, b);
        }
    }
    fn extract_embedded(&mut self, index: usize, track: engine::TrackInfo) {
        if self.provider_task.is_some() {
            return;
        }
        let path = self.sources[index].info.path.clone();
        let context = SourceTaskContext {
            source_key: source_identity(&path),
            source_path: path.clone(),
            generation: self.source_generation,
            editor_revision: self.editor.revision,
            provider_id: String::new(),
            language: track.language,
        };
        let (tx, rx) = mpsc::channel();
        self.work_generation = self.work_generation.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.provider_task = Some(ProviderTask {
            receiver: rx,
            context,
            cancel: cancel.clone(),
        });
        let _ = std::thread::Builder::new()
            .name("subtitle-extract".into())
            .spawn(move || {
                let result =
                    engine::extract_text_subtitle(&path, track.index, &cancel).map(|subtitle| {
                        providers::SubtitleDownload {
                            bytes: subtitle.text.into_bytes(),
                            extension: if subtitle.is_ass { "ass" } else { "srt" }.into(),
                        }
                    });
                let _ = tx.send(ProviderEvent::Download(result));
            });
    }
    fn apply_track_choices(&mut self) {
        let Some(index) = self.selected else {
            return;
        };
        let template = self.sources[index].tracks.clone();
        let template_subtitle_order = self.sources[index].subtitle_order.clone();
        let mut review = 0;
        for (target_index, target) in self
            .sources
            .iter_mut()
            .enumerate()
            .filter(|(_, s)| s.selected)
        {
            if target_index == index {
                continue;
            }
            let old = target.tracks.clone();
            let mut used = HashSet::new();
            let mut mapped = Vec::new();
            let mut stream_mapping = HashMap::new();
            let mut uncertain = false;
            for reference in &template {
                let candidates = old
                    .iter()
                    .enumerate()
                    .filter(|(i, r)| {
                        !used.contains(i)
                            && r.track.kind == reference.track.kind
                            && r.track.title == reference.track.title
                            && r.track.channels == reference.track.channels
                            && r.track.forced == reference.track.forced
                            && r.track
                                .language
                                .eq_ignore_ascii_case(&reference.track.language)
                    })
                    .collect::<Vec<_>>();
                if candidates.len() == 1 {
                    let (i, row) = candidates[0];
                    used.insert(i);
                    let mut row = row.clone();
                    row.keep = reference.keep;
                    stream_mapping.insert(reference.track.index, row.track.index);
                    mapped.push(row);
                } else {
                    uncertain = true;
                }
            }
            for (i, row) in old.into_iter().enumerate() {
                if !used.contains(&i) {
                    mapped.push(row);
                    uncertain = true;
                }
            }
            target.tracks = mapped;
            let (order, order_uncertain) = map_subtitle_order(
                &template_subtitle_order,
                &stream_mapping,
                &target.subtitle_order,
                &target.tracks,
                target.added.len(),
            );
            target.subtitle_order = order;
            uncertain |= order_uncertain;
            target.tracks_reviewed = !uncertain;
            if uncertain {
                review += 1;
            }
        }
        self.status = Some(format!(
            "Matching choices applied; {review} videos need individual track review."
        ));
    }
    fn apply_track_styles(&mut self) -> Result<(), String> {
        self.commit_pending_subtitle_timing()?;
        let style = &self.editor.document.style;
        let replace = self.editor.document.replace_imported_styles;
        self.staged_revision = None;
        for (index, source) in self
            .sources
            .iter_mut()
            .enumerate()
            .filter(|(_, s)| s.selected)
        {
            for (slot, added) in source.added.iter_mut().enumerate() {
                if self.selected == Some(index) && source.active_subtitle == Some(slot) {
                    continue;
                }
                if added.document.imported_ass.is_some() && !replace {
                    continue;
                }
                if &added.document.style == style
                    && added.document.replace_imported_styles == replace
                {
                    continue;
                }
                let mut updated = added.document.clone();
                updated.style = style.clone();
                updated.replace_imported_styles = replace;
                added.draft = self.editor.save_track_style(
                    added.draft.as_deref(),
                    &added.document,
                    &updated,
                )?;
                added.document = updated;
            }
        }
        Ok(())
    }
    fn bulk_import(&mut self) {
        let Some(paths) = rfd::FileDialog::new()
            .add_filter("Text Subtitles", &["srt", "ass", "ssa"])
            .pick_files()
        else {
            return;
        };
        self.match_subtitles(paths);
    }
    fn match_subtitles(&mut self, paths: Vec<PathBuf>) {
        if self.commit_pending_subtitle_timing().is_err() {
            return;
        }
        let mut stems = std::collections::HashMap::<String, Vec<usize>>::new();
        for (index, source) in self.sources.iter().enumerate().filter(|(_, s)| s.selected) {
            let stem = source
                .info
                .path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            stems.entry(stem).or_default().push(index);
        }
        let mut matched = 0;
        let mut unresolved = 0;
        for path in paths {
            let stem = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let mut candidates = stem
                .match_indices(['.', '-'])
                .map(|(n, _)| n)
                .chain(std::iter::once(stem.len()))
                .flat_map(|n| {
                    stems
                        .get(&stem[..n])
                        .into_iter()
                        .flatten()
                        .map(move |i| (*i, n))
                });
            let Some((index, end)) = candidates.next().filter(|_| candidates.next().is_none())
            else {
                unresolved += 1;
                continue;
            };
            match SubtitleDocument::import_path(&path) {
                Ok(mut doc) => {
                    if let Some(language) = stem[end..].split(['.', '-']).find(|s| {
                        (2..=3).contains(&s.len())
                            && s.bytes().all(|b| b.is_ascii_alphabetic())
                            && !matches!(
                                *s,
                                "sdh" | "cc" | "hires" | "sub" | "dub" | "srt" | "ass" | "ssa"
                            )
                    }) {
                        doc.language = language.into();
                    }
                    self.sources[index].added.push(AddedSubtitle {
                        draft: None,
                        document: doc,
                        keep: true,
                    });
                    matched += 1;
                }
                Err(_) => unresolved += 1,
            }
        }
        if let Some(index) = self.selected
            && self
                .sources
                .get(index)
                .is_some_and(|s| s.active_subtitle.is_none() && !s.added.is_empty())
            && self.editor.document.cues.is_empty()
            && !self.editor.has_unsaved_changes()
        {
            if !self.open_track(index, Some(0)) {
                self.error = self.editor.error.clone();
                return;
            }
            self.sources[index].active_subtitle = Some(0);
            self.editor_revision = self.editor.revision;
        }
        if matched > 0 {
            self.staged_revision = None;
        }
        self.status = Some(format!(
            "{matched} subtitle tracks paired by video identity; {unresolved} imports need manual pairing. Positional matching was not used."
        ));
    }
    fn audio_ui(&mut self, ui: &mut egui::Ui) {
        let Some(index) = self.selected else {
            return;
        };
        ui.strong("Audio Track");
        let tracks = self.sources[index]
            .info
            .tracks
            .iter()
            .filter(|t| t.kind == "audio")
            .collect::<Vec<_>>();
        let mut confirmed = false;
        egui::ComboBox::from_id_salt("extract-audio-stream")
            .selected_text(
                self.audio_stream
                    .and_then(|i| tracks.iter().find(|t| t.index == i))
                    .map(|t| format!("#{} · {} · {} · {}", t.index, t.language, t.codec, t.title))
                    .unwrap_or_else(|| "Choose Audio Track".into()),
            )
            .show_ui(ui, |ui| {
                for track in tracks {
                    confirmed |= ui
                        .selectable_value(
                            &mut self.audio_stream,
                            Some(track.index),
                            format!(
                                "#{} · {} · {} · {} ch · {}",
                                track.index,
                                track.language,
                                track.codec,
                                track.channels.unwrap_or_default(),
                                track.title
                            ),
                        )
                        .clicked();
                }
            });
        if confirmed {
            self.sources[index].audio_choice = self.audio_stream;
            self.refresh_preview_audio();
        }
        ui.strong("Audio Format");
        egui::ComboBox::from_id_salt("extract-audio-format")
            .selected_text(audio_label(self.audio_format))
            .show_ui(ui, |ui| {
                for format in [
                    engine::AudioFormat::Flac,
                    engine::AudioFormat::Wav,
                    engine::AudioFormat::Mp3,
                    engine::AudioFormat::Aac,
                    engine::AudioFormat::Opus,
                    engine::AudioFormat::Copy,
                ] {
                    ui.selectable_value(&mut self.audio_format, format, audio_label(format));
                }
            });
        if matches!(
            self.audio_format,
            engine::AudioFormat::Mp3 | engine::AudioFormat::Aac | engine::AudioFormat::Opus
        ) {
            ui.add(
                egui::Slider::new(&mut self.audio_bitrate, 64..=320)
                    .suffix(" kbps")
                    .text("Audio Bitrate"),
            );
        }
        egui::CollapsingHeader::new("Audio Format & Batch Matching Help").show(ui, |ui| {
            ui.label("FLAC and WAV preserve decoded audio quality; they cannot restore detail lost by an earlier lossy encode. Copy retains the existing encoded audio.");
            ui.label("For batches, the reviewed track is matched by language and metadata. Missing or ambiguous matches are held for review.");
        });
    }
    fn merge_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Output Name");
            ui.text_edit_singleline(&mut self.merge_name);
        });
        ui.add(Checkbox::new(&mut self.merge_encode, "Encode To Common Video Settings"))
            .on_hover_text("Fast merging copies compatible streams. Different codecs, dimensions or track layouts need common encoding; incompatible fast merges are rejected. Use Up and Down in Discovered Videos to choose the clip order.");
        if self.merge_encode {
            ui.weak("Encoded merging requires known square pixels.")
                .on_hover_text("Compatible direct merging preserves other pixel aspect ratios. Unsupported aspect ratios are held for review before source approval hashing.");
        }
    }
    fn trim_ui(&mut self, ui: &mut egui::Ui) {
        self.preview_ui(ui, false);
        let Some(index) = self.selected else {
            return;
        };
        ui.strong("Removal Ranges").on_hover_text("Up to eight boundary markers form four removal ranges. The marked ranges are removed; everything outside them is kept. One start/end pair is enabled initially.");
        for i in 0..4 {
            ui.push_id(i, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let cut = &mut self.sources[index].cuts[i];
                    let mut changed = ui
                        .add(Checkbox::new(&mut cut.enabled, format!("Cut {}", i + 1)))
                        .changed();
                    if !cut.enabled {
                        if changed {
                            self.sources[index].cuts_reviewed = false;
                        }
                        return;
                    }
                    ui.label("Start");
                    changed |= ui
                        .add(egui::TextEdit::singleline(&mut cut.start).desired_width(120.0))
                        .changed();
                    if ui.small_button("Set Start").clicked() {
                        cut.start = seconds_time(self.position);
                        self.sources[index].cuts_reviewed = false;
                    }
                    ui.label("End");
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut self.sources[index].cuts[i].end)
                                .desired_width(120.0),
                        )
                        .changed();
                    if changed {
                        self.sources[index].cuts_reviewed = false;
                    }
                    if ui.small_button("Set End").clicked() {
                        self.sources[index].cuts[i].end = seconds_time(self.position);
                        self.sources[index].cuts_reviewed = false;
                    }
                });
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.add(Checkbox::new(
                &mut self.skip_removed,
                "Skip Removed Ranges During Playback",
            ));
            ui.add(Checkbox::new(
                &mut self.require_cut_review,
                "Require Cut Review For Each Video",
            ));
        });
        ui.add(Checkbox::new(
            &mut self.sources[index].cuts_reviewed,
            "Cut Times Reviewed For This Video",
        ));
        if ui.button("Apply Cut Times To Selected Videos").clicked() {
            let cuts = self.sources[index].cuts.clone();
            for (i, source) in self
                .sources
                .iter_mut()
                .enumerate()
                .filter(|(_, s)| s.selected)
            {
                if i != index {
                    source.cuts = cuts.clone();
                    source.cuts_reviewed = false;
                }
            }
            self.status=Some("Cut times applied. Review each selected video unless individual review is disabled.".into());
        }
        egui::CollapsingHeader::new("Suggest Silence Ranges").show(ui,|ui|{
            ui.add(egui::Slider::new(&mut self.silence_threshold,-65.0..=-20.0).suffix(" dB").text("Silence Threshold"));
            ui.add(egui::Slider::new(&mut self.silence_min,0.3..=5.0).suffix(" s").text("Minimum Silence"));
            if ui.add_enabled(self.silence_task.is_none(),egui::Button::new("Analyse Silence")).clicked(){
                self.sources[index].silence_suggestion = None;
                let path=self.sources[index].info.path.clone();let threshold=self.silence_threshold;let minimum=self.silence_min;
                let(tx,rx)=mpsc::channel();let cancel=Arc::new(AtomicBool::new(false));let worker_cancel=cancel.clone();
                self.work_generation = self.work_generation.wrapping_add(1);
                self.silence_task=Some(SilenceTask{receiver:rx,source_key:source_identity(&path),source_path:path.clone(),
                    generation:self.source_generation,cuts_snapshot:self.sources[index].cuts.clone(),cancel});
                let _=std::thread::Builder::new().name("silence-analysis".into()).spawn(move||{
                    let result=engine::detect_silence(&path,threshold,minimum,&worker_cancel);let _=tx.send(result);
                });
            }
            ui.weak("Silence is a suggestion only. Quiet scenes may be intentional; preview every proposed cut.");
        });
        if let Some(suggestion) = &self.sources[index].silence_suggestion {
            let found = suggestion.found;
            let capacity = suggestion.proposed.len();
            if found > capacity {
                ui.label(format!(
                    "{found} silence ranges found. Only the first {capacity} can be loaded."
                ));
            } else {
                ui.label(format!("{found} silence ranges found."));
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Replace Cuts With Suggestions").clicked() {
                    self.status = Some(self.sources[index].apply_silence());
                }
                if ui.button("Keep Existing Cuts").clicked() {
                    self.sources[index].silence_suggestion = None;
                    self.status = Some("Existing cuts kept.".into());
                }
            });
        }
    }
    fn search_ui(&mut self, ui: &mut egui::Ui, settings: &ProviderSettingsUi, enabled: bool) {
        let configs = settings
            .configs()
            .iter()
            .filter(|c| c.enabled)
            .collect::<Vec<_>>();
        if configs.is_empty() {
            ui.label("Add and enable a provider in App Settings > Subtitle Providers.");
            return;
        }
        let old_provider = self.provider_id.clone();
        if !configs.iter().any(|c| c.id == self.provider_id) {
            self.provider_id = configs[0].id.clone();
        }
        egui::ComboBox::from_id_salt("subtitle-provider-search")
            .selected_text(
                configs
                    .iter()
                    .find(|c| c.id == self.provider_id)
                    .map(|c| c.name.as_str())
                    .unwrap_or("Choose Provider"),
            )
            .show_ui(ui, |ui| {
                for config in &configs {
                    ui.selectable_value(&mut self.provider_id, config.id.clone(), &config.name);
                }
            });
        if old_provider != self.provider_id {
            self.candidates.clear();
            self.candidate_context = None;
        }
        ui.label("Search Title");
        ui.text_edit_singleline(&mut self.search_title);
        ui.horizontal_wrapped(|ui| {
            ui.label("Language Code");
            ui.add(egui::TextEdit::singleline(&mut self.search_language).desired_width(65.0));
            ui.label("Season");
            ui.add(egui::DragValue::new(&mut self.search_season).range(0..=999));
            ui.label("Episode");
            ui.add(egui::DragValue::new(&mut self.search_episode).range(0..=9999));
            ui.add(Checkbox::new(
                &mut self.search_hash,
                "Prefer Exact Video Fingerprint",
            ));
        });
        ui.weak("Search shares the title, episode/language and optional fingerprint with the selected provider. Video content is not uploaded. Provider accounts and download allowances apply.");
        if ui
            .add_enabled(
                enabled && self.provider_task.is_none(),
                egui::Button::new("Search Subtitles"),
            )
            .clicked()
            && let (Some(config), Some(context)) = (
                configs.iter().find(|c| c.id == self.provider_id),
                self.provider_context(self.search_language.clone()),
            )
        {
            let config = (*config).clone();
            let mut query = SubtitleQuery {
                title: self.search_title.clone(),
                language: self.search_language.clone(),
                season: (self.search_season > 0).then_some(self.search_season),
                episode: (self.search_episode > 0).then_some(self.search_episode),
                movie_hash: None,
            };
            let path = context.source_path.clone();
            let hash = self.search_hash;
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = cancel.clone();
            self.work_generation = self.work_generation.wrapping_add(1);
            self.provider_task = Some(ProviderTask {
                receiver: rx,
                context,
                cancel,
            });
            self.candidates.clear();
            self.candidate_context = None;
            let _ = std::thread::Builder::new()
                .name("subtitle-search".into())
                .spawn(move || {
                    if worker_cancel.load(Ordering::Acquire) {
                        return;
                    }
                    if hash {
                        match providers::movie_hash(&path) {
                            Ok(value) => query.movie_hash = Some(value),
                            Err(error) => {
                                let _ = tx.send(ProviderEvent::Search(Err(error)));
                                return;
                            }
                        }
                    }
                    if worker_cancel.load(Ordering::Acquire) {
                        return;
                    }
                    let worker = providers::spawn_search(config, query);
                    let event = worker.recv().unwrap_or_else(|_| {
                        ProviderEvent::Search(Err("The provider worker ended unexpectedly.".into()))
                    });
                    let _ = tx.send(event);
                });
        }
        if self.provider_task.is_some() {
            ui.horizontal(|ui| {
                crate::pixel_activity::show(ui);
                ui.label("Contacting Selected Provider");
            });
        }
        let matches_source = self.candidate_context.as_ref().is_some_and(|context| {
            self.context_is_selected(context) && context.provider_id == self.provider_id
        });
        let mut download = None;
        egui::ScrollArea::vertical()
            .id_salt("subtitle-search-results")
            .max_height(360.0)
            .show(ui, |ui| {
                for (i, candidate) in self.candidates.iter().enumerate() {
                    ui.group(|ui| {
                        ui.label(RichText::new(&candidate.title).strong());
                        ui.label(format!(
                            "{} · {}{}{}",
                            candidate.language,
                            candidate.release,
                            if candidate.hash_match {
                                " · Video Fingerprint Match"
                            } else {
                                " · Check Release & Timing"
                            },
                            if candidate.hearing_impaired {
                                " · Hearing Impaired"
                            } else {
                                ""
                            }
                        ));
                        if ui
                            .add_enabled(
                                enabled && matches_source && self.provider_task.is_none(),
                                egui::Button::new("Download And Review"),
                            )
                            .clicked()
                        {
                            download = Some(i);
                        }
                    });
                }
            });
        if !self.candidates.is_empty() && !matches_source {
            ui.weak("These results belong to another video or provider. Select that video again or run a new search.");
        }
        if let Some(index) = download
            && let (Some(config), Some(mut context)) = (
                configs.iter().find(|c| c.id == self.provider_id),
                self.candidate_context.clone(),
            )
        {
            context.editor_revision = self.editor.revision;
            if !self.candidates[index].language.is_empty() {
                context.language = self.candidates[index].language.clone();
            }
            self.work_generation = self.work_generation.wrapping_add(1);
            self.provider_task = Some(ProviderTask {
                receiver: providers::spawn_download(
                    (*config).clone(),
                    self.candidates[index].clone(),
                ),
                context,
                cancel: Arc::new(AtomicBool::new(false)),
            });
        }
    }
    fn provider_context(&self, language: String) -> Option<SourceTaskContext> {
        let source = self.selected.and_then(|index| self.sources.get(index))?;
        Some(SourceTaskContext {
            source_path: source.info.path.clone(),
            source_key: source_identity(&source.info.path),
            generation: self.source_generation,
            editor_revision: self.editor.revision,
            provider_id: self.provider_id.clone(),
            language,
        })
    }
    fn context_is_selected(&self, context: &SourceTaskContext) -> bool {
        context.generation == self.source_generation
            && self
                .selected
                .and_then(|index| self.sources.get(index))
                .is_some_and(|source| source.info.path == context.source_path)
    }
    fn context_source(&self, context: &SourceTaskContext) -> Option<usize> {
        if context.generation != self.source_generation {
            return None;
        }
        self.sources.iter().position(|source| {
            source.info.path == context.source_path
                && source_identity(&source.info.path) == context.source_key
        })
    }
    fn build_jobs(&mut self, settings: &Settings) -> Result<Vec<engine::JobSpec>, String> {
        self.commit_pending_subtitle_timing()?;
        if self.source_requires_selection {
            return Err("Choose a source in Media Tools before adding jobs.".into());
        }
        let selected = self
            .sources
            .iter()
            .enumerate()
            .filter(|(_, s)| s.selected)
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return Err("Select at least one discovered video.".into());
        }
        for index in &selected {
            let stamp = self.sources[*index]
                .approval
                .as_ref()
                .ok_or("The source approval is unavailable. Scan and review the source again.")?;
            let _ = stamp; // Metadata and contents are checked by the preparation worker.
        }
        let output_root = PathBuf::from(settings.output.trim());
        if !output_root.is_absolute() {
            return Err("Choose an absolute Output Folder before adding jobs.".into());
        }
        let source_root = self
            .scanned_root
            .clone()
            .ok_or("Scan the source before adding jobs.")?;
        let explicit_matches = self.explicit_selection.as_ref().is_some_and(|selection| {
            selection.root == source_root && selection.paths[0] == Path::new(settings.source.trim())
        });
        if self.explicit_selection.is_some() && (!self.explicit_scanned || !explicit_matches) {
            return Err("Scan the selected videos before adding new jobs.".into());
        }
        if self.explicit_selection.is_none()
            && source_identity(&source_root) != source_identity(Path::new(settings.source.trim()))
        {
            return Err("The source location has changed. Scan it before adding new jobs.".into());
        }
        let source_is_folder = source_root.is_dir();
        if source_is_folder && output_root.starts_with(&source_root) {
            return Err("Choose an Output Folder outside the scanned source folder so future scans do not reprocess results.".into());
        }
        let encode = encode_config(settings);
        let mut jobs = Vec::new();
        if self.tool == Tool::Merge {
            if selected.len() < 2 {
                return Err("Select at least two videos to merge.".into());
            }
            if self.merge_encode {
                for index in &selected {
                    engine::validate_encoded_merge_source(&self.sources[*index].info)?;
                }
            }
            if self.merge_name.trim().is_empty()
                || Path::new(&self.merge_name).components().count() != 1
                || self.merge_name.contains(['/', '\\', ':'])
                || [".", ".."].contains(&self.merge_name.as_str())
            {
                return Err("Choose a simple output name without folders.".into());
            }
            let output = output_root
                .join(&self.merge_name)
                .with_extension(&self.output_container);
            jobs.push(engine::JobSpec {
                approved_inputs: selected
                    .iter()
                    .filter_map(|i| self.sources[*i].approval.clone())
                    .collect(),
                inputs: selected
                    .iter()
                    .map(|i| self.sources[*i].info.path.clone())
                    .collect(),
                output,
                operation: engine::Operation::Merge {
                    encode: self.merge_encode.then_some(encode),
                },
                work_root: self.work_root.clone(),
                reserve_bytes: self.reserve_bytes,
                sidecars: Vec::new(),
            });
            return self.check_jobs(jobs);
        }
        let reference_audio = self.selected.and_then(|i| {
            self.sources[i]
                .info
                .tracks
                .iter()
                .find(|t| Some(t.index) == self.audio_stream)
                .cloned()
        });
        for index in selected {
            let info = self.sources[index].info.clone();
            let relative = if source_is_folder {
                info.path
                    .strip_prefix(&source_root)
                    .unwrap_or_else(|_| Path::new(info.path.file_name().unwrap_or_default()))
                    .to_path_buf()
            } else {
                PathBuf::from(
                    info.path
                        .file_name()
                        .ok_or("The input has no usable name.")?,
                )
            };
            let mut output = output_root.join(relative);
            let mut sidecars = Vec::new();
            let operation = match self.tool {
                Tool::Audio => {
                    let explicit = self.sources[index].audio_choice.or_else(|| {
                        if self.selected == Some(index) {
                            self.audio_stream
                        } else {
                            None
                        }
                    });
                    let track = if let Some(chosen) = explicit {
                        info.tracks
                            .iter()
                            .find(|t| t.index == chosen && t.kind == "audio")
                            .ok_or("The reviewed audio track no longer exists.")?
                    } else {
                        let reference = reference_audio
                            .as_ref()
                            .ok_or("Choose an audio track to extract.")?;
                        let matching = info
                            .tracks
                            .iter()
                            .filter(|t| {
                                t.kind == "audio"
                                    && t.language.eq_ignore_ascii_case(&reference.language)
                            })
                            .collect::<Vec<_>>();
                        let matching = if matching.len() > 1 {
                            matching
                                .into_iter()
                                .filter(|t| {
                                    t.title == reference.title
                                        && t.channels == reference.channels
                                        && t.forced == reference.forced
                                })
                                .collect::<Vec<_>>()
                        } else {
                            matching
                        };
                        if matching.len() != 1 {
                            return Err("A selected video has missing or ambiguous audio matches. Select and review its audio track before queuing it.".into());
                        }
                        matching[0]
                    };
                    output.set_extension(audio_extension(self.audio_format, &track.codec));
                    engine::Operation::ExtractAudio {
                        stream_index: track.index,
                        format: self.audio_format,
                        bitrate_kbps: self.audio_bitrate,
                    }
                }
                Tool::Trim => {
                    if self.require_cut_review && !self.sources[index].cuts_reviewed {
                        return Err("Review the removal ranges for every selected video, or explicitly disable individual cut review.".into());
                    }
                    let remove = parse_cuts(&self.sources[index].cuts)?;
                    if remove.is_empty() || remove.iter().any(|cut| cut.end > info.duration) {
                        return Err(
                            "Choose at least one removal range inside the video duration.".into(),
                        );
                    }
                    output.set_extension(&self.output_container);
                    engine::Operation::Trim {
                        remove,
                        encode: encode.clone(),
                    }
                }
                Tool::Tracks => {
                    if !self.sources[index].tracks_reviewed {
                        return Err("Some selected videos have unmatched track choices. Review those videos first.".into());
                    }
                    validate_retained_track_types(&self.sources[index].tracks)?;
                    output.set_extension(&self.output_container);
                    let streams = self.sources[index]
                        .tracks
                        .iter()
                        .filter(|r| {
                            r.keep
                                && matches!(
                                    r.track.kind.as_str(),
                                    "video" | "audio" | "subtitle" | "attachment"
                                )
                        })
                        .map(|r| r.track.index)
                        .collect::<Vec<_>>();
                    let added = self.sources[index]
                        .added
                        .iter()
                        .filter(|a| a.keep)
                        .cloned()
                        .collect::<Vec<_>>();
                    let mode = self.editor.output;
                    if mode == SubtitleOutput::Burn && added.len() != 1 {
                        return Err("Burn-in requires exactly one kept added subtitle track. Choose which track to render.".into());
                    }
                    if self.output_container == "mp4"
                        && matches!(mode, SubtitleOutput::Embed | SubtitleOutput::Both)
                        && !added.is_empty()
                    {
                        return Err("Full ASS styling needs MKV. Choose MKV, save the styled subtitles alongside, or explicitly burn them into the picture.".into());
                    }
                    if self.output_container == "mp4"
                        && self.sources[index].tracks.iter().any(|r| {
                            r.keep
                                && r.track.kind == "subtitle"
                                && matches!(r.track.codec.as_str(), "ass" | "ssa")
                        })
                    {
                        return Err("A retained styled subtitle needs MKV. Choose MKV or uncheck that track and add an edited copy for burn-in or alongside output.".into());
                    }
                    let mut subtitles = Vec::new();
                    let mut burn_subtitle = None;
                    let mut tags = HashSet::new();
                    for added in added {
                        let doc = added.document;
                        if doc.cues.is_empty() || has_unfinished_subtitle_cues(&doc) {
                            return Err("An added subtitle draft still contains empty cues. Finish or uncheck it before processing.".into());
                        }
                        doc.validate()?;
                        let format = if mode == SubtitleOutput::Plain {
                            SubtitleFormat::Srt
                        } else {
                            SubtitleFormat::Ass
                        };
                        let path = self.stage_document(&doc, format)?;
                        if matches!(mode, SubtitleOutput::Embed | SubtitleOutput::Both) {
                            subtitles.push(engine::SubtitleInput {
                                path: path.clone(),
                                language: doc.language.clone(),
                                title: doc.title.clone(),
                            });
                        }
                        if mode == SubtitleOutput::Burn {
                            burn_subtitle = Some(path.clone());
                        }
                        if matches!(
                            mode,
                            SubtitleOutput::Alongside
                                | SubtitleOutput::Both
                                | SubtitleOutput::Plain
                        ) {
                            let source = path;
                            let language = doc
                                .language
                                .chars()
                                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                                .take(16)
                                .collect::<String>();
                            let mut tag = if language.is_empty() {
                                "und".into()
                            } else {
                                language
                            };
                            let original = tag.clone();
                            let mut ordinal = 2;
                            while !tags.insert(tag.clone()) {
                                tag = format!("{original}-{ordinal}");
                                ordinal += 1;
                            }
                            let sidecar = output.with_extension(format!(
                                "{tag}.{}",
                                if format == SubtitleFormat::Ass {
                                    "ass"
                                } else {
                                    "srt"
                                }
                            ));
                            sidecars.push(engine::SidecarOutput {
                                source,
                                output: sidecar,
                            });
                        }
                    }
                    let added_indices = self.sources[index]
                        .added
                        .iter()
                        .enumerate()
                        .filter(|(_, a)| a.keep)
                        .map(|(i, _)| i)
                        .collect::<Vec<_>>();
                    let mut subtitle_order = self.sources[index].subtitle_order.clone();
                    for track in self.sources[index]
                        .tracks
                        .iter()
                        .filter(|r| r.keep && r.track.kind == "subtitle")
                    {
                        let key = engine::SubtitleTrackRef::Existing(track.track.index);
                        if !subtitle_order.contains(&key) {
                            subtitle_order.push(key);
                        }
                    }
                    for i in &added_indices {
                        let key = engine::SubtitleTrackRef::Added(*i);
                        if !subtitle_order.contains(&key) {
                            subtitle_order.push(key);
                        }
                    }
                    let subtitle_order = subtitle_order
                        .into_iter()
                        .filter_map(|key| match key {
                            engine::SubtitleTrackRef::Existing(stream) => streams
                                .contains(&stream)
                                .then_some(engine::SubtitleTrackRef::Existing(stream)),
                            engine::SubtitleTrackRef::Added(original) => {
                                if matches!(mode, SubtitleOutput::Embed | SubtitleOutput::Both) {
                                    added_indices
                                        .iter()
                                        .position(|i| *i == original)
                                        .map(engine::SubtitleTrackRef::Added)
                                } else {
                                    None
                                }
                            }
                        })
                        .collect();
                    engine::Operation::Tracks {
                        streams,
                        subtitles,
                        subtitle_order,
                        burn_subtitle,
                        encode: if self.compress_video || mode == SubtitleOutput::Burn {
                            Some(encode.clone())
                        } else {
                            None
                        },
                    }
                }
                Tool::Merge => unreachable!(),
            };
            jobs.push(engine::JobSpec {
                approved_inputs: self.sources[index].approval.clone().into_iter().collect(),
                inputs: vec![info.path],
                output,
                operation,
                work_root: self.work_root.clone(),
                reserve_bytes: self.reserve_bytes,
                sidecars,
            });
        }
        self.check_jobs(jobs)
    }
    fn check_jobs(&self, jobs: Vec<engine::JobSpec>) -> Result<Vec<engine::JobSpec>, String> {
        let mut paths = HashSet::new();
        for row in &self.queue {
            paths.insert(row.job.output.to_string_lossy().to_lowercase());
            for sidecar in &row.job.sidecars {
                paths.insert(sidecar.output.to_string_lossy().to_lowercase());
            }
        }
        for job in &jobs {
            for target in std::iter::once(&job.output).chain(job.sidecars.iter().map(|s| &s.output))
            {
                if !paths.insert(target.to_string_lossy().to_lowercase()) {
                    return Err("Two queued outputs would have the same destination. Choose separate output folders or review the selections.".into());
                }
            }
        }
        Ok(jobs)
    }
    fn ready_queue_indices(&self, selected_only: bool) -> Vec<usize> {
        self.queue
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.status == "Ready"
                    && (!selected_only || self.selected_queue.contains(&queue_key(&row.job.output)))
            })
            .map(|(index, _)| index)
            .collect()
    }
    fn prepare_queue(&mut self, jobs: Vec<engine::JobSpec>) -> Result<(), String> {
        if self.preparation.is_some() || self.controller.is_busy() || self.scan.is_some() {
            return Err(
                "Finish the active operation before preparing another queue selection.".into(),
            );
        }
        self.queue_undo = None;
        let assets = jobs
            .iter()
            .flat_map(|job| {
                let mut paths = job
                    .sidecars
                    .iter()
                    .map(|sidecar| sidecar.source.clone())
                    .collect::<Vec<_>>();
                if let engine::Operation::Tracks {
                    subtitles,
                    burn_subtitle,
                    ..
                } = &job.operation
                {
                    paths.extend(subtitles.iter().map(|subtitle| subtitle.path.clone()));
                    paths.extend(burn_subtitle.iter().cloned());
                }
                paths
            })
            .collect();
        let (tx, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        self.work_generation = self.work_generation.wrapping_add(1);
        self.preparation = Some(QueuePreparation {
            receiver,
            cancel,
            assets,
            source_generation: self.source_generation,
            source_root: self.scanned_root.clone(),
        });
        self.preparation_progress = None;
        self.stage = "Preparing Source Approvals".into();
        self.stop_preview();
        let _ = std::thread::Builder::new()
            .name("media-approval".into())
            .spawn(move || {
                let mut last = Instant::now() - Duration::from_secs(1);
                let result = engine::approve_jobs(jobs, &worker_cancel, |index, total, check| {
                    if check.completed_bytes == 0
                        || check.completed_bytes == check.total_bytes
                        || last.elapsed() >= Duration::from_millis(100)
                    {
                        let _ = tx.send(PreparationEvent::Progress(index, total, check));
                        last = Instant::now();
                    }
                });
                let _ = tx.send(PreparationEvent::Finished(result));
            });
        Ok(())
    }
    fn progress_fraction(&self) -> f32 {
        self.source_check
            .as_ref()
            .map(source_check_fraction)
            .unwrap_or(self.progress)
            .clamp(0.0, 1.0)
    }
    fn complete_running_row(&mut self, index: usize, bytes: u64) {
        self.queue_revision = self.queue_revision.wrapping_add(1);
        if let Some(row) = self
            .running_rows
            .get(index)
            .and_then(|index| self.queue.get_mut(*index))
        {
            row.status = "Complete · Verified".into();
            row.bytes = Some(bytes);
            self.selected_queue.remove(&queue_key(&row.job.output));
        }
    }
    fn finish_queue(&mut self, completed: usize, failed: usize, stopped: bool) {
        self.source_check = None;
        self.finish_running_rows(stopped);
        self.stage = format!(
            "{} · {completed} Complete · {failed} Failed",
            if stopped { "Stopped" } else { "Finished" }
        );
        self.progress = if stopped { self.progress } else { 1.0 };
        self.eta = None;
        self.paused = false;
        self.status = Some(self.stage.clone());
        self.completion =
            Some(!self.queue_fatal_failure && !stopped && (completed > 0 || failed > 0));
        self.staged_subtitle = None;
        self.staged_revision = None;
        self.refresh_preview_after = None;
        self.prune_preview_assets = true;
        self.clean_assets();
    }
    fn finish_running_rows(&mut self, stopped: bool) {
        self.queue_revision = self.queue_revision.wrapping_add(1);
        for index in &self.running_rows {
            if let Some(row) = self.queue.get_mut(*index) {
                row.status = match row.status.as_str() {
                    "Queued" if stopped => "Ready".into(),
                    "Processing" if stopped => "Stopped · Original Retained".into(),
                    "Processing" | "Queued" => "Not Started".into(),
                    _ => continue,
                };
            }
        }
    }
    fn retain_queue_selection(&mut self) {
        let keys = self
            .queue
            .iter()
            .map(|row| queue_key(&row.job.output))
            .collect::<HashSet<_>>();
        self.selected_queue.retain(|key| keys.contains(key));
    }
    fn start_queue(&mut self, selected_only: bool, blocked: bool) -> Result<(), String> {
        if blocked
            || self.discs.busy()
            || self.preview_active()
            || self.controller.is_busy()
            || self.scan.is_some()
            || self.preparation.is_some()
        {
            return Err("Finish the active operation before starting queued media tools.".into());
        }
        let indices = self.ready_queue_indices(selected_only);
        if indices.is_empty() {
            return Err(if selected_only {
                "Select at least one ready operation."
            } else {
                "No ready operations are queued."
            }
            .into());
        }
        self.save_draft()?;
        self.stop_preview();
        let jobs = indices
            .iter()
            .map(|index| self.queue[*index].job.clone())
            .collect::<Vec<_>>();
        if jobs.iter().any(|job| !engine::has_complete_approval(job)) {
            return Err(
                "Prepare and review source contents before starting queued media tools.".into(),
            );
        }
        self.work_generation = self.work_generation.wrapping_add(1);
        self.controller.start(jobs)?;
        self.queue_undo = None;
        self.queue_revision = self.queue_revision.wrapping_add(1);
        self.running_rows = indices;
        for index in &self.running_rows {
            self.queue[*index].status = "Queued".into();
        }
        self.progress = 0.0;
        self.paused = false;
        self.error = None;
        self.completion = None;
        self.queue_fatal_failure = false;
        Ok(())
    }
    fn retry_selected(&mut self, blocked: bool) -> Result<(), String> {
        if blocked || self.controller.is_busy() || self.scan.is_some() || self.preparation.is_some()
        {
            return Err("Finish the active operation before retrying queued media tools.".into());
        }
        self.queue_undo = None;
        let mut accepted = 0;
        let mut rejected = 0;
        for row in &mut self.queue {
            if !self.selected_queue.contains(&queue_key(&row.job.output))
                || !retryable_status(&row.status)
            {
                continue;
            }
            match engine::validate_job_shape(&row.job) {
                Ok(()) => {
                    row.status = "Ready".into();
                    row.bytes = None;
                    accepted += 1;
                }
                Err(error) => {
                    row.status = format!("Failed · {error}");
                    rejected += 1;
                }
            }
        }
        if accepted == 0 && rejected == 0 {
            return Err(
                "Select a failed or stopped operation to retry. Completed outputs are retained."
                    .into(),
            );
        }
        self.queue_revision = self.queue_revision.wrapping_add(1);
        self.status = Some(format!(
            "{accepted} operations returned to Ready. Source contents and destinations are checked when processing starts."
        ));
        if rejected > 0 {
            return Err(format!(
                "{rejected} operations still require attention. Review their queue messages; unchanged eligible operations returned to Ready."
            ));
        }
        Ok(())
    }
    fn remove_queue_rows(&mut self, command: QueueCommand, blocked: bool) -> Result<(), String> {
        if blocked || self.controller.is_busy() || self.scan.is_some() || self.preparation.is_some()
        {
            return Err("Finish the active operation before changing the queue.".into());
        }
        // Save unsaved subtitle edits before releasing any owned temporary
        // assets. Queue removal never deletes an input or a published output.
        self.save_draft()?;
        if matches!(command, QueueCommand::UndoRemoval) {
            let undo = self
                .queue_undo
                .take()
                .ok_or("No queue removal is available to undo.")?;
            if queue_shape(&self.queue) != undo.after {
                return Err("The queue changed after removal. Undo is no longer available.".into());
            }
            self.queue = undo.rows;
            self.selected_queue = undo.selection;
            self.status = Some("Queue entries restored. No media processing was started.".into());
        } else {
            let backup = queue_undo_fits(&self.queue).then(|| QueueRemoval {
                rows: self.queue.clone(),
                selection: self.selected_queue.clone(),
                after: Vec::new(),
            });
            let before = self.queue.len();
            match command {
                QueueCommand::RemoveSelected => self
                    .queue
                    .retain(|row| !self.selected_queue.contains(&queue_key(&row.job.output))),
                QueueCommand::ClearFinished => {
                    self.queue.retain(|row| !row.status.starts_with("Complete"))
                }
                QueueCommand::ClearQueue => self.queue.clear(),
                _ => return Err("Choose a queue removal action.".into()),
            }
            self.queue_undo = if self.queue.len() != before {
                backup.map(|mut saved| {
                    saved.after = queue_shape(&self.queue);
                    saved
                })
            } else {
                self.queue_undo.take()
            };
            self.status=Some(if self.queue_undo.is_some(){"Queue entries removed. Undo is available until new work starts."}else{"Queue entries removed. Undo is unavailable because the saved queue would exceed its size limit."}.into());
        }
        self.queue_revision = self.queue_revision.wrapping_add(1);
        self.running_rows.clear();
        self.retain_queue_selection();
        self.clean_assets();
        Ok(())
    }
    fn request_add_operations(&mut self) {
        self.queue_add_operations_requested = true;
        self.expand_locations = true;
    }
    pub fn take_add_operations_requested(&mut self) -> bool {
        std::mem::take(&mut self.queue_add_operations_requested)
    }
    fn apply_queue_command(&mut self, command: QueueCommand, blocked: bool) -> Result<(), String> {
        let busy = self.controller.is_busy();
        let can_change = !blocked && !busy && self.scan.is_none() && self.preparation.is_none();
        match command {
            QueueCommand::StartSelected => self.start_queue(true, blocked),
            QueueCommand::StartReady => self.start_queue(false, blocked),
            QueueCommand::RetrySelected => self.retry_selected(blocked),
            QueueCommand::AddOperations if can_change => {
                self.request_add_operations();
                Ok(())
            }
            QueueCommand::AddOperations => {
                Err("Finish the active operation before adding queued operations.".into())
            }
            QueueCommand::TogglePause if busy => {
                self.paused = !self.paused;
                if self.paused {
                    self.controller.pause();
                } else {
                    self.controller.resume();
                }
                Ok(())
            }
            QueueCommand::Stop if busy => {
                self.controller.stop();
                Ok(())
            }
            QueueCommand::TogglePause | QueueCommand::Stop => {
                Err("The media queue is no longer processing.".into())
            }
            command => self.remove_queue_rows(command, blocked),
        }
    }
    pub(crate) fn checked_operations(&self) -> &HashSet<String> {
        &self.selected_queue
    }

    pub(crate) fn shared_checkbox(&mut self, ui: &mut egui::Ui, output: &Path) -> egui::Response {
        if self.discs.owns(output) {
            return ui.label("");
        }
        operation_checkbox(
            ui,
            &mut self.selected_queue,
            &queue_key(output),
            &output.file_name().unwrap_or_default().to_string_lossy(),
        )
    }

    pub fn row_context_menu(&mut self, ui: &mut egui::Ui, output: &Path, blocked: bool) {
        let blocked = blocked || self.preview_active();
        if self.discs.owns(output) {
            self.discs.context(
                ui,
                output,
                blocked
                    || self.controller.is_busy()
                    || self.scan.is_some()
                    || self.preparation.is_some(),
            );
            return;
        }
        let blocked = blocked || self.discs.busy();
        self.retain_queue_selection();
        let key = queue_key(output);
        let Some(row) = self
            .queue
            .iter()
            .find(|row| queue_key(&row.job.output) == key)
        else {
            ui.weak("The queued operation is no longer available.");
            return;
        };
        select_context_row(&mut self.selected_queue, &key);
        let busy = self.controller.is_busy();
        let can_change = !blocked && !busy && self.scan.is_none() && self.preparation.is_none();
        let (command, open) = queue_context_actions(
            ui,
            &self.queue,
            row,
            &mut self.selected_queue,
            QueueMenuState {
                can_change,
                blocked: blocked || self.scan.is_some() || self.preparation.is_some(),
                busy,
                paused: self.paused,
                undo_available: self.queue_undo.is_some(),
            },
        );
        if let Some((path, file)) = open {
            self.error = queue_open_target(&path, file)
                .and_then(|target| self.open_task.start(target))
                .err();
        }
        if let Some(command) = command
            && let Err(error) = self.apply_queue_command(command, blocked)
        {
            self.error = Some(error);
        }
    }
    /// All Operations uses the output path, which identifies one queued job
    /// even when several operations share the same input video.
    pub fn focus_queue_path(&mut self, path: &Path) -> bool {
        let key = queue_key(path);
        if self.discs.reveal_job(path) {
            self.disc_queue_selected = true;
            self.reveal_output = None;
            return true;
        }
        if !self
            .queue
            .iter()
            .any(|row| queue_key(&row.job.output) == key)
        {
            return false;
        }
        self.disc_queue_selected = false;
        self.selected_queue.clear();
        self.selected_queue.insert(key.clone());
        self.reveal_output = Some(key);
        true
    }

    pub fn queue_ui(&mut self, ui: &mut egui::Ui, blocked: bool) {
        if self.discs.count(false) > 0 || self.discs.processing() {
            if !self.queue.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .selectable_label(!self.disc_queue_selected, "Media Jobs")
                        .clicked()
                    {
                        self.disc_queue_selected = false;
                    }
                    if ui
                        .selectable_label(self.disc_queue_selected, "Disc Jobs")
                        .clicked()
                    {
                        self.disc_queue_selected = true;
                    }
                });
            }
            if self.disc_queue_selected || self.queue.is_empty() {
                self.discs.queue_ui(
                    ui,
                    blocked
                        || self.controller.is_busy()
                        || self.preview_active()
                        || self.scan.is_some()
                        || self.preparation.is_some(),
                );
                return;
            }
        }
        let blocked = blocked || self.discs.busy() || self.preview_active();
        self.retain_queue_selection();
        let busy = self.controller.is_busy();
        let can_change = !blocked && !busy && self.scan.is_none() && self.preparation.is_none();
        let selected_ready = self.ready_queue_indices(true).len();
        let ready = self.ready_queue_indices(false).len();
        let retry_available = can_change
            && self.queue.iter().any(|row| {
                retryable_status(&row.status)
                    && self.selected_queue.contains(&queue_key(&row.job.output))
            });
        let unavailable = selected_start_unavailable(
            blocked || self.scan.is_some() || self.preparation.is_some(),
            busy,
            self.selected_queue.len(),
            selected_ready,
        );
        let compact = ui.available_height() < 280.0 || ui.available_width() < 600.0;
        let mut command = None;
        if compact {
            let toolbar = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
            ui.allocate_ui_with_layout(toolbar,egui::Layout::left_to_right(egui::Align::Min).with_main_wrap(true),|ui| {
                if ui.add_enabled(unavailable.is_none(),egui::Button::new(format!("Start checked operations ({selected_ready})")))
                    .on_hover_text("Process only selected ready operations; other queue entries remain unchanged.")
                    .on_disabled_hover_text(unavailable.map(|(_,message)|message).unwrap_or("Select ready operations.")).clicked(){command=Some(QueueCommand::StartSelected);}
                ui.menu_button("Actions",|ui| {
                    ui.set_max_width(360.0);
                    if ui.add_enabled(can_change,egui::Button::new("Add Operations")).clicked(){command=Some(QueueCommand::AddOperations);ui.close();}
                    ui.menu_button("Processing",|ui| {
                        if ui.add_enabled(can_change && ready>0,egui::Button::new(format!("Start Ready ({ready})"))).on_hover_text("Process all ready media operations.").clicked(){command=Some(QueueCommand::StartReady);ui.close();}
                        if ui.add_enabled(retry_available,egui::Button::new("Retry Selected")).clicked(){command=Some(QueueCommand::RetrySelected);ui.close();}
                    });
                    crate::ui_table::reset_columns_button(ui,"media-shared-table",&mut self.dock_table);
                    ui.menu_button("Selection",|ui| {
                        if ui.button("Select All").clicked(){self.selected_queue=self.queue.iter().map(|row|queue_key(&row.job.output)).collect();ui.close();}
                        if ui.button("Clear Selection").clicked(){self.selected_queue.clear();ui.close();}
                    });
                    ui.menu_button("Queue Management",|ui| {
                        if ui.add_enabled(can_change && self.queue_undo.is_some(),egui::Button::new("Undo Queue Removal")).clicked(){command=Some(QueueCommand::UndoRemoval);ui.close();}
                        if ui.add_enabled(can_change && !self.selected_queue.is_empty(),egui::Button::new("Remove Selected")).on_hover_text("Queue entries only. Original media and completed outputs remain on disk.").clicked(){command=Some(QueueCommand::RemoveSelected);ui.close();}
                        if ui.add_enabled(can_change && self.queue.iter().any(|row|row.status.starts_with("Complete")),egui::Button::new("Clear Finished")).clicked(){command=Some(QueueCommand::ClearFinished);ui.close();}
                        if ui.add_enabled(can_change && !self.queue.is_empty(),egui::Button::new("Clear Queue")).clicked(){command=Some(QueueCommand::ClearQueue);ui.close();}
                    });
                });
                if busy {
                    let shown=crate::progress_ui::show(ui,self.progress_fraction(),55.0,8.0);
                    shown.response.on_hover_text(format!("{} · {}",self.stage,self.eta.map(|seconds|format!("{} remaining",seconds_time(seconds))).unwrap_or_else(||"ETA Calculating".into())));
                    if ui.available_width()>75.0 {ui.weak(if self.source_check.is_some(){"Source Check"}else{"Processing"});}
                } else if let Some((short,message))=unavailable {ui.weak(short).on_hover_text(message);}
                else if ui.available_width()>70.0 {ui.weak(format!("{ready} Ready"));}
                self.dock_table.first_column_button(ui);
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(can_change,egui::Button::new("Add Operations")).on_hover_text("Open Media Tools, add media and configure an operation, then add it to this queue.").clicked(){command=Some(QueueCommand::AddOperations);}
                if ui.add_enabled(unavailable.is_none(),egui::Button::new(format!("Start checked operations ({selected_ready})"))).on_hover_text("Process only selected ready operations. Other queued operations remain unchanged.")
                    .on_disabled_hover_text(unavailable.map(|(_,message)|message).unwrap_or("Select ready operations.")).clicked(){command=Some(QueueCommand::StartSelected);}
                if ui.add_enabled(can_change && ready>0,egui::Button::new(format!("Start Ready ({ready})"))).on_hover_text("Process every ready operation in this media-tools queue.").clicked(){command=Some(QueueCommand::StartReady);}
                if ui.add_enabled(retry_available,egui::Button::new("Retry Selected")).on_hover_text("Return eligible failed or stopped operations to Ready. Source contents and destinations are checked when processing starts.").clicked(){command=Some(QueueCommand::RetrySelected);}
                self.dock_table.first_column_button(ui);
            });
            if let Some((_, message)) = unavailable {
                ui.weak(message);
            }
            egui::CollapsingHeader::new("Queue Management").show(ui,|ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(can_change && self.queue_undo.is_some(),egui::Button::new("Undo Queue Removal")).clicked(){command=Some(QueueCommand::UndoRemoval);}
                    if ui.button("Select All").clicked(){self.selected_queue=self.queue.iter().map(|row|queue_key(&row.job.output)).collect();}
                    if ui.button("Clear Selection").clicked(){self.selected_queue.clear();}
                    if ui.add_enabled(can_change && !self.selected_queue.is_empty(),egui::Button::new("Remove Selected")).on_hover_text("Remove queue entries only. Original media and completed outputs remain on disk.").clicked(){command=Some(QueueCommand::RemoveSelected);}
                    if ui.add_enabled(can_change && self.queue.iter().any(|row|row.status.starts_with("Complete")),egui::Button::new("Clear Finished")).clicked(){command=Some(QueueCommand::ClearFinished);}
                    if ui.add_enabled(can_change && !self.queue.is_empty(),egui::Button::new("Clear Queue")).clicked(){command=Some(QueueCommand::ClearQueue);}
                });
            });
            if busy {
                ui.label(&self.stage);
                crate::progress_ui::show(ui, self.progress_fraction(), 110.0, 12.0);
                ui.label(
                    self.eta
                        .map(|seconds| format!("Current Step ETA · {}", seconds_time(seconds)))
                        .unwrap_or_else(|| "ETA Calculating".into()),
                );
            }
        }
        if busy {
            ui.ctx().request_repaint_after(Duration::from_millis(80));
        }
        if self.queue.is_empty() {
            ui.weak("No media-tool jobs queued. Add media, configure an operation and choose Queue checked videos.");
        } else {
            use crate::ui_table::{self, Column};
            let mut order: Vec<_> = (0..self.queue.len()).collect();
            if let Some((column, ascending)) = self.dock_table.sort {
                order.sort_by(|a, b| {
                    let a = &self.queue[*a];
                    let b = &self.queue[*b];
                    let comparison = match column {
                        1 => {
                            operation_label(&a.job.operation).cmp(operation_label(&b.job.operation))
                        }
                        2 => a.bytes.cmp(&b.bytes),
                        3 => a.status.cmp(&b.status),
                        _ => a.job.output.file_name().cmp(&b.job.output.file_name()),
                    };
                    if ascending {
                        comparison
                    } else {
                        comparison.reverse()
                    }
                });
            }
            if let Some(key) = self.reveal_output.take()
                && let Some(position) = order
                    .iter()
                    .position(|&i| queue_key(&self.queue[i].job.output) == key)
            {
                self.dock_table.reveal_row(position);
            }
            let columns = [
                Column::new("Video", 280.0, 100.0, 2.0),
                Column::new("Operation", 140.0, 90.0, 0.0),
                Column::new("Output Size", 110.0, 85.0, 0.0),
                Column::new("Status", 200.0, 100.0, 1.0),
                Column::new("Open", 110.0, 90.0, 0.0),
            ];
            let queue = &self.queue;
            let selected = &mut self.selected_queue;
            let mut open_location = None;
            ui_table::show(
                ui,
                "media-shared-table",
                &columns,
                &mut self.dock_table,
                order.len(),
                |ui, column| {
                    queue
                        .iter()
                        .map(|row| {
                            let text = match column {
                                0 => row
                                    .job
                                    .output
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned(),
                                1 => operation_label(&row.job.operation).into(),
                                2 => row
                                    .bytes
                                    .map(|bytes| format!("{:.2} MiB", bytes as f64 / 1048576.0))
                                    .unwrap_or_default(),
                                3 => media_failure_summary(&row.status).into(),
                                _ => "Open Output".into(),
                            };
                            ui_table::text_width(ui, &text) + if column == 0 { 28.0 } else { 0.0 }
                        })
                        .fold(0.0_f32, f32::max)
                },
                |ui, index, column| {
                    let row = &queue[order[index]];
                    let key = queue_key(&row.job.output);
                    match column {
                    0=>{
                        let (_, response) = operation_selection(ui, selected, &row.job.output, &key);
                        if response.secondary_clicked(){select_context_row(selected,&key);}
                        response.context_menu(|ui| {
                            select_context_row(selected,&key);
                            let (action,open)=queue_context_actions(ui, queue, row, selected, QueueMenuState{can_change,blocked: blocked || self.scan.is_some() || self.preparation.is_some(),busy,paused: self.paused,undo_available: self.queue_undo.is_some()});
                            if action.is_some(){command=action;}
                            if open.is_some(){open_location=open;}
                        });
                    },
                    1=>{ui.label(operation_label(&row.job.operation));},
                    2=>{ui.label(row.bytes.map(|bytes|format!("{:.2} MiB",bytes as f64/1048576.0)).unwrap_or_else(||"Pending".into()));},
                    3=>{ui.label(media_failure_summary(&row.status));},
                    _=>{if ui.add_enabled(can_change && row.status.starts_with("Complete"),egui::Button::new("Open Output")).on_hover_text("Open the completed output in its default application if it still exists.").clicked(){open_location=Some((row.output_to_open().clone(),true));}},
                }
                },
            );
            if let Some((path, file)) = open_location {
                self.error = queue_open_target(&path, file)
                    .and_then(|target| self.open_task.start(target))
                    .err();
            }
        }
        if let Some(command) = command {
            let result = self.apply_queue_command(command, blocked);
            if let Err(error) = result {
                self.error = Some(error);
            }
        }
    }
    pub fn drain_logs(&mut self) -> Vec<String> {
        self.dock_logs.drain(..).collect()
    }
    pub fn visible_rows(&self) -> usize {
        self.dock_table.visible_rows
    }
    pub fn presentation_revision(&self) -> u64 {
        self.queue_revision.wrapping_add(self.discs.revision)
    }
    /// Retained rows include completed outputs that remain available for review.
    pub fn queue_row_count(&self) -> usize {
        self.queue.len() + self.discs.count(false)
    }
    pub fn queue_count(&self) -> usize {
        self.queue
            .iter()
            .filter(|row| !row.status.starts_with("Complete"))
            .count()
            + self.discs.count(true)
    }
    pub fn queue_snapshot(&self) -> Vec<(PathBuf, u64, String, String)> {
        let mut rows: Vec<_> = self
            .queue
            .iter()
            .map(|row| {
                (
                    row.job.output.clone(),
                    row.bytes.unwrap_or(0),
                    operation_label(&row.job.operation).into(),
                    media_failure_summary(&row.status).into(),
                )
            })
            .collect();
        rows.extend(self.discs.snapshot());
        rows
    }
    #[cfg(test)]
    pub fn queue_locations(&self, output: &Path) -> Option<(PathBuf, PathBuf)> {
        if self.discs.owns(output) {
            return self.discs.locations(output);
        }
        let key = queue_key(output);
        let row = self
            .queue
            .iter()
            .find(|row| queue_key(&row.job.output) == key)?;
        Some((row.job.inputs.first()?.clone(), row.job.output.clone()))
    }
    pub fn dock_activity(&self, ui: &mut egui::Ui) {
        if disc_activity_visible(
            self.discs.busy(),
            self.controller.is_busy(),
            self.discs_open,
        ) {
            self.discs.activity(ui);
            return;
        }
        ui.label(&self.stage);
        if self.controller.is_busy() {
            if let Some(check) = &self.source_check {
                source_check_ui(ui, check);
            } else {
                ui.add(
                    egui::ProgressBar::new(self.progress.clamp(0.0, 1.0))
                        .fill(crate::themes::current(ui.ctx()).progress),
                );
            }
            let fresh = self
                .last_progress
                .is_some_and(|at| at.elapsed() < Duration::from_secs(15));
            ui.label(if fresh {
                self.eta_range
                    .map(|(low, high)| {
                        format!(
                            "Current Step ETA · {} to {}",
                            seconds_time(low),
                            seconds_time(high)
                        )
                    })
                    .or_else(|| {
                        self.eta
                            .map(|seconds| format!("Current Step ETA · {}", seconds_time(seconds)))
                    })
                    .unwrap_or_else(|| "ETA Calculating".into())
            } else {
                "ETA Calculating".into()
            });
        } else {
            ui.weak("No media-tool operation is running.");
        }
        if let Some(error) = &self.error {
            media_failure_ui(ui, error);
        }
    }
    fn clean_assets(&mut self) {
        if !self.preview.is_idle() {
            return;
        }
        let mut keep = HashSet::new();
        if let Some(preparation) = &self.preparation {
            keep.extend(preparation.assets.iter().cloned());
        }
        if let Some(path) = &self.staged_subtitle {
            keep.insert(path.clone());
        }
        for row in self
            .queue
            .iter()
            .chain(self.queue_undo.iter().flat_map(|undo| undo.rows.iter()))
        {
            if row.status.starts_with("Complete") {
                continue;
            }
            for sidecar in &row.job.sidecars {
                keep.insert(sidecar.source.clone());
            }
            if let engine::Operation::Tracks {
                subtitles,
                burn_subtitle,
                ..
            } = &row.job.operation
            {
                for subtitle in subtitles {
                    keep.insert(subtitle.path.clone());
                }
                if let Some(path) = burn_subtitle {
                    keep.insert(path.clone());
                }
            }
        }
        self.owned_assets.retain(|path| {
            if keep.contains(path) {
                true
            } else {
                match std::fs::remove_file(path) {
                    Ok(()) => false,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                    Err(_) => true,
                }
            }
        });
        if self.owned_assets.is_empty()
            && let Some(root) = self.session_root.clone()
            && std::fs::remove_dir(&root).is_ok()
        {
            if let Some(parent) = root.parent() {
                let _ = std::fs::remove_dir(parent);
            }
            self.session_root = None;
        }
    }
}
impl Drop for MediaToolsUi {
    fn drop(&mut self) {
        self.stop();
        if !self.draft_save_suppressed {
            let _ = self.save_draft();
        }
        for path in &self.owned_assets {
            let _ = std::fs::remove_file(path);
        }
        if let Some(root) = &self.session_root {
            let _ = std::fs::remove_dir(root);
            if let Some(parent) = root.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}
fn encode_config(settings: &Settings) -> engine::EncodeConfig {
    engine::EncodeConfig {
        encoder: settings.encoder_name().into(),
        quality: if settings.encoder != "cpu" {
            settings.gpu_quality
        } else {
            settings.crf
        },
        preset: if settings.encoder == "nvidia" {
            settings.gpu_preset.clone()
        } else {
            settings.preset.clone()
        },
        max_height: (settings.max_height > 0).then_some(settings.max_height),
        max_frame_rate: (settings.max_frame_rate != "original")
            .then(|| settings.max_frame_rate.clone()),
        advanced: settings.advanced_encoding.clone(),
    }
}
fn audio_extension(format: engine::AudioFormat, codec: &str) -> &'static str {
    match format {
        engine::AudioFormat::Flac => "flac",
        engine::AudioFormat::Wav => "wav",
        engine::AudioFormat::Mp3 => "mp3",
        engine::AudioFormat::Aac => "m4a",
        engine::AudioFormat::Opus => "opus",
        engine::AudioFormat::Copy => match codec {
            "aac" => "m4a",
            "mp3" => "mp3",
            "flac" => "flac",
            "opus" => "opus",
            "vorbis" => "ogg",
            "ac3" => "ac3",
            "eac3" => "eac3",
            "dts" => "dts",
            codec if codec.starts_with("pcm_") => "wav",
            _ => "mka",
        },
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn track_review_only_renders_populated_sections_and_identifies_source_streams() {
        let ctx = egui::Context::default();
        let mut app = MediaToolsUi::new();
        app.set_draft_save_suppressed(true);
        let mut source = generated_source(vec![
            generated_track(4, "video", "und"),
            generated_track(7, "data", "und"),
        ]);
        source.info.video_streams = vec![serde_json::json!({"index":4,"width":1920,"height":1080})];
        app.sources.push(source);
        app.selected = Some(0);
        let mut painted = Vec::new();
        for _ in 0..2 {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 1600.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.tracks_ui(ui, true));
                },
            );
            painted = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
        }
        assert!(painted.iter().any(|text| text == "Video & Cover Art"));
        assert!(painted.iter().any(|text| text == "Data Tracks"));
        for absent in [
            "Audio Tracks",
            "Subtitle Tracks",
            "Attachments",
            "Unrecognised Tracks",
        ] {
            assert!(
                !painted.iter().any(|text| text == absent),
                "Empty category consumed layout space: {absent}"
            );
        }
        assert!(painted.iter().any(|text| text == "4"));
        assert!(painted.iter().any(|text| text == "7"));
        assert!(painted.iter().any(|text| text.contains("1920×1080")));
    }
    #[test]
    fn video_review_distinguishes_cover_art_and_preserves_audio_format_details() {
        let mut source = generated_source(vec![
            generated_track(4, "video", "und"),
            generated_track(8, "video", "und"),
            generated_track(11, "audio", "eng"),
        ]);
        source.info.video_streams = vec![serde_json::json!({"index":4,"width":1920,"height":1080})];
        assert_eq!(
            track_stream_caption(&source.info, &source.tracks[0].track),
            "4"
        );
        assert_eq!(
            track_stream_caption(&source.info, &source.tracks[1].track),
            "8 · Cover Art"
        );
        assert!(track_format_caption(&source.info, &source.tracks[0].track).contains("1920×1080"));
        source.tracks[2].track.channels = Some(6);
        assert!(track_format_caption(&source.info, &source.tracks[2].track).ends_with(" · 6 ch"));
    }
    #[test]
    fn track_review_can_drain_preview_without_treating_it_as_active_media_work() {
        let mut app = MediaToolsUi::new();
        app.set_draft_save_suppressed(true);
        app.preview_pending = true;
        assert!(app.is_busy());
        assert!(!app.work_active_except_preview());
        app.stop_preview();
        assert!(!app.preview_active());
        assert!(!app.is_busy());
        app.playing = true;
        assert!(app.is_busy());
        assert!(!app.work_active_except_preview());
        app.stop_preview();
        assert!(!app.is_busy());
    }
    #[test]
    fn competing_work_stops_both_previews_and_discards_a_cancelled_frame_step() {
        let mut app = MediaToolsUi::new();
        app.set_draft_save_suppressed(true);
        app.sources.push(generated_source(vec![]));
        app.select(0);
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        app.step_task = Some(FrameStep {
            receiver: rx,
            cancel: cancel.clone(),
        });
        app.playing = true;
        app.preview_pending = true;
        app.position = 3.0;
        app.refresh_preview_after = Some(Instant::now());
        app.set_external_preview_blocked(true);
        assert!(!app.playing && !app.preview_pending && app.refresh_preview_after.is_none());
        assert!(cancel.load(Ordering::Acquire) && app.preview_active());
        tx.send(Ok(4.0)).unwrap();
        app.poll(&egui::Context::default());
        assert!(!app.preview_active() && app.error.is_none());
        assert_eq!(app.position, 3.0);
        for styled in [true, false] {
            let ctx = egui::Context::default();
            let frame = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.preview_ui(ui, styled));
            });
            assert!(frame.shapes.iter().any(|shape|matches!(&shape.shape,egui::Shape::Text(text) if text.galley.job.text=="Preview is available when the active operation finishes.")));
            app.request_preview();
            app.step(1);
            assert!(!app.preview_active());
        }
        app.set_external_preview_blocked(false);
        assert!(app.preview_allowed() && !app.playing);
    }

    #[test]
    fn multi_video_preview_identifies_source_scope_and_omitted_first_stream() {
        let mut app = MediaToolsUi::new();
        app.set_draft_save_suppressed(true);
        let mut source = generated_source(vec![generated_track(2, "video", "und")]);
        assert_eq!(preview_scope_notice(&source), None);
        source.info.tracks.push(generated_track(8, "video", "und"));
        source.tracks.push(TrackChoice {
            track: source.info.tracks[1].clone(),
            keep: true,
            ordinal: 2,
        });
        assert_eq!(preview_scope_notice(&source), Some(false));
        source.tracks[0].keep = false;
        // Reordered Keep choices must not change which stream the source preview uses.
        source.tracks.swap(0, 1);
        assert_eq!(preview_scope_notice(&source), Some(true));
        app.sources.push(source);
        app.selected = Some(0);
        app.tool = Tool::Tracks;
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 1000.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.preview_ui(ui, false));
                },
            );
            texts = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
        }
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Keep choices do not change this preview"))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Review the generated output separately"))
        );
        assert!(texts.iter().any(|text| text
            == "The first source video stream shown in preview is not kept in the output."));
    }
    #[test]
    fn activity_follows_the_active_worker_before_the_selected_workspace() {
        assert!(
            !super::disc_activity_visible(false, true, true),
            "Opening Discs must not hide an active native media operation"
        );
        assert!(
            super::disc_activity_visible(true, false, false),
            "An active disc worker remains visible from another workspace"
        );
        assert!(super::disc_activity_visible(false, false, true));
        assert!(!super::disc_activity_visible(false, false, false));
    }
    #[test]
    fn imported_disc_review_binds_the_output_and_returns_to_track_selection() {
        let root = std::env::temp_dir().join(format!(
            "encby-disc-handoff-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let mut tools = super::MediaToolsUi::new();
        tools.scanned_root = Some(root.join("old-source"));
        tools.discs_open = true;
        tools.source_requires_selection = true;
        tools.discs.request_review(root.clone());
        let selected = tools.take_disc_review_source().unwrap();
        assert_eq!(selected, root);
        assert!(tools.take_disc_review_source().is_none());
        tools.defer_disc_review(selected);
        let selected = tools
            .take_disc_review_source()
            .expect("Preview cancellation must retain the requested output");
        assert_eq!(selected, root);
        tools.review_disc_output(selected).unwrap();
        assert!(!tools.discs_open);
        assert!(tools.tool == super::Tool::Tracks);
        assert!(tools.subtitle_tab == super::SubtitleTab::Tracks);
        assert_eq!(tools.scanned_root.as_ref(), Some(&root));
        assert!(!tools.source_requires_selection);
        tools.stop();
        let ctx = eframe::egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(3);
        while tools.is_busy() && Instant::now() < deadline {
            tools.poll(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!tools.is_busy());
        std::fs::remove_dir(&root).unwrap();
    }

    use super::*;
    #[test]
    fn loaded_preview_reserves_viewport_space_for_playback_and_trim_controls() {
        assert_eq!(preview_height(1600.0, 360.0), 115.2);
        assert!(preview_height(1200.0, 440.0) < 150.0);
        assert!(preview_height(1200.0, 1000.0) <= 320.0);
        assert!(preview_height(3200.0, 2000.0) <= 420.0);
        assert!(preview_height(60.0, 360.0) >= 80.0);
    }
    #[test]
    fn locked_output_settings_keep_help_and_headers_enabled_without_mutation() {
        for encoder in ["cpu", "nvidia", "intel", "amd"] {
            let ctx = egui::Context::default();
            crate::themes::apply(&ctx, "neon-purple");
            ctx.data_mut(|data| data.insert_temp(egui::Id::new("media-encoding-probe-open"), true));
            let mut settings = Settings {
                encoder: encoder.into(),
                crf: 15,
                gpu_quality: 40,
                ..Default::default()
            };
            let before = serde_json::to_value(&settings).unwrap();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(720.0, 1000.0));
            let render = |input, settings: &mut Settings| {
                let mut result = None;
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let output = egui::CollapsingHeader::new("Output Options")
                            .default_open(true)
                            .show(ui, |ui| encoding_controls(ui, settings, false));
                        result = Some((
                            output.header_response.enabled(),
                            output.body_returned.unwrap(),
                        ));
                    });
                });
                result.unwrap()
            };
            let (output_enabled, probe) = render(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                &mut settings,
            );
            assert!(output_enabled && probe.header_enabled);
            assert!(
                !probe.help_enabled.is_empty() && probe.help_enabled.iter().all(|enabled| *enabled)
            );
            assert!(
                !probe.values_enabled.is_empty()
                    && probe.values_enabled.iter().all(|enabled| !*enabled)
            );
            assert_eq!(
                serde_json::to_value(&settings).unwrap(),
                before,
                "Locked sliders must not normalise an out-of-range value."
            );
            let (id, rect) = probe.quality_target.unwrap();
            ctx.memory_mut(|memory| memory.request_focus(id));
            let position = egui::pos2(rect.right() - 2.0, rect.center().y);
            for pressed in [true, false] {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![
                        egui::Event::PointerMoved(position),
                        egui::Event::PointerButton {
                            pos: position,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                        egui::Event::Key {
                            key: egui::Key::ArrowRight,
                            physical_key: None,
                            pressed,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                };
                let (output_enabled, probe) = render(input, &mut settings);
                assert!(output_enabled && probe.header_enabled);
                assert!(probe.help_enabled.iter().all(|enabled| *enabled));
                assert!(probe.values_enabled.iter().all(|enabled| !*enabled));
                assert_eq!(serde_json::to_value(&settings).unwrap(), before);
            }
        }
    }

    struct GeneratedQueueRoot(PathBuf);
    impl GeneratedQueueRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "generated-media-approval-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn row(&self, name: &str, status: &str) -> QueueRow {
            let mut row = generated_queue_row(name, status);
            let input = self.0.join(format!("{name}.mkv"));
            std::fs::write(&input, b"generated source metadata only").unwrap();
            row.job.inputs = vec![input.clone()];
            row.job.approved_inputs =
                vec![engine::approve_input(&input, &AtomicBool::new(false), |_, _| {}).unwrap()];
            row.job.output = self.0.join(format!("{name}.flac"));
            row.job.work_root = self.0.join("work");
            row
        }
    }
    impl Drop for GeneratedQueueRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn cancelled_close_reenables_draft_saving_and_explicit_discard_never_saves_on_drop() {
        let root = GeneratedQueueRoot::new();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "media_tools_ui::tests::isolated_draft_suppression_fixture",
                "--nocapture",
            ])
            .env("VIDEO_COMPRESSION_DRAFTS_ROOT", root.0.join("drafts"))
            .env(
                "VIDEO_COMPRESSION_PREFERENCES_ROOT",
                root.0.join("preferences"),
            )
            .env("LOCALAPPDATA", root.0.join("app-data"))
            .env("VIDEO_COMPRESSION_DRAFT_SUPPRESSION_FIXTURE", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn().unwrap();
        let started = Instant::now();
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if started.elapsed() > Duration::from_secs(15) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("The isolated draft lifecycle verification timed out.");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    #[ignore = "Runs only in a child process with isolated generated subtitle storage."]
    fn isolated_draft_suppression_fixture() {
        assert_eq!(
            std::env::var("VIDEO_COMPRESSION_DRAFT_SUPPRESSION_FIXTURE").as_deref(),
            Ok("1")
        );
        let root = PathBuf::from(std::env::var_os("VIDEO_COMPRESSION_DRAFTS_ROOT").unwrap());
        assert!(root.is_absolute());
        let mut app = MediaToolsUi::new();
        app.editor = SubtitleEditorUi::new(true);
        assert!(app.editor.error.is_none());
        let document = |text: &str| {
            let mut document = SubtitleDocument::new();
            document.add_cue(1000, 2000, text).unwrap();
            document
        };
        assert!(app.editor.replace_document(document("Saved baseline")));
        app.save_draft().unwrap();
        app.set_draft_save_suppressed(true);
        app.set_draft_save_suppressed(false);
        assert!(
            app.editor
                .replace_document(document("Fresh edit after keeping the app open"))
        );
        app.save_draft().unwrap();
        let store = crate::subtitle::DraftStore::open_at(&root).unwrap();
        let saved = store.list().unwrap();
        assert_eq!(saved.len(), 2);
        assert!(
            saved
                .iter()
                .any(|draft| store.load(&draft.id).unwrap().cues[0].text
                    == "Fresh edit after keeping the app open")
        );
        assert!(
            app.editor
                .replace_document(document("Discarded unsaved edit"))
        );
        // Replacing a nonempty document legitimately refreshes its recovery
        // checkpoint. Only writes after the explicit discard decision count.
        let before = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (path.clone(), std::fs::read(path).unwrap())
            })
            .collect::<Vec<_>>();
        app.set_draft_save_suppressed(true);
        app.save_draft().unwrap();
        std::thread::sleep(Duration::from_millis(950));
        app.poll(&egui::Context::default());
        assert!(app.editor.has_unsaved_changes());
        drop(app);
        assert_eq!(store.list().unwrap().len(), 2);
        for (path, bytes) in before {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
    }
    fn generated_queue_row(name: &str, status: &str) -> QueueRow {
        QueueRow {
            job: engine::JobSpec {
                approved_inputs: Vec::new(),
                inputs: vec![PathBuf::from(format!("generated-input-{name}.mkv"))],
                output: PathBuf::from(format!("generated-output-{name}.flac")),
                work_root: PathBuf::from("generated-work"),
                reserve_bytes: 0,
                sidecars: Vec::new(),
                operation: engine::Operation::ExtractAudio {
                    stream_index: 1,
                    format: engine::AudioFormat::Flac,
                    bitrate_kbps: 192,
                },
            },
            status: status.into(),
            bytes: None,
            track_return: None,
            returned_path: None,
        }
    }
    #[test]
    fn focus_queue_uses_the_output_path_and_never_starts_or_selects_a_missing_job() {
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            generated_queue_row("one", "Ready"),
            generated_queue_row("two", "Ready"),
        ];
        app.queue[1].job.inputs = app.queue[0].job.inputs.clone();
        app.disc_queue_selected = true;
        let output = app.queue[1].job.output.clone();
        assert!(app.focus_queue_path(&output));
        assert!(!app.disc_queue_selected);
        assert_eq!(app.ready_queue_indices(true), vec![1]);
        assert_eq!(app.reveal_output, Some(queue_key(&output)));
        assert!(!app.focus_queue_path(Path::new("missing.mkv")));
        assert_eq!(app.ready_queue_indices(true), vec![1]);
        assert!(!app.controller.is_busy());
    }
    #[test]
    fn queue_selection_survives_reordering_and_selected_start_excludes_other_ready_jobs() {
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            generated_queue_row("one", "Ready"),
            generated_queue_row("two", "Ready"),
            generated_queue_row("three", "Complete"),
            generated_queue_row("four", "Failed"),
        ];
        let key = queue_key(&app.queue[1].job.output);
        app.selected_queue.insert(key.clone());
        app.selected_queue
            .insert(queue_key(&app.queue[2].job.output));
        assert_eq!(app.ready_queue_indices(true), vec![1]);
        assert_eq!(app.ready_queue_indices(false), vec![0, 1]);
        app.queue.reverse();
        app.retain_queue_selection();
        assert!(app.selected_queue.contains(&key));
        assert_eq!(app.ready_queue_indices(true), vec![2]);
        let before = app
            .queue
            .iter()
            .map(|row| row.status.clone())
            .collect::<Vec<_>>();
        assert!(app.start_queue(true, true).is_err());
        assert_eq!(
            app.queue
                .iter()
                .map(|row| row.status.clone())
                .collect::<Vec<_>>(),
            before
        );
        assert!(!app.controller.is_busy());
    }
    #[test]
    fn context_selection_preserves_checked_operations_and_selects_a_row_for_an_empty_group() {
        let mut selected = HashSet::from(["first".to_owned(), "second".to_owned()]);
        select_context_row(&mut selected, "first");
        assert_eq!(selected.len(), 2);
        select_context_row(&mut selected, "third");
        assert_eq!(
            selected,
            HashSet::from(["first".to_owned(), "second".to_owned()])
        );
        selected.clear();
        select_context_row(&mut selected, "third");
        assert_eq!(selected, HashSet::from(["third".to_owned()]));
    }

    #[test]
    fn clicking_another_operation_checkbox_keeps_both_checked() {
        let ctx = egui::Context::default();
        let mut table = crate::ui_table::TableState::default();
        let mut selected = HashSet::from(["first".to_string()]);
        let mut draw = |events| {
            let mut target = egui::Pos2::ZERO;
            let raw = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(480.0, 220.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let columns = [crate::ui_table::Column::new("Video", 280.0, 100.0, 1.0)];
                    crate::ui_table::show(
                        ui,
                        "operation-click-test",
                        &columns,
                        &mut table,
                        2,
                        |_, _| 280.0,
                        |ui, row, _| {
                            let key = ["first", "second"][row];
                            let (check, name) =
                                operation_selection(ui, &mut selected, Path::new(key), key);
                            assert!(check.rect.right() <= name.rect.left());
                            if row == 1 {
                                target = check.rect.center();
                            }
                        },
                    );
                });
            });
            target
        };
        let pos = draw(Vec::new());
        assert_ne!(pos, egui::Pos2::ZERO);
        for pressed in [true, false] {
            draw(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        assert_eq!(selected, HashSet::from(["first".into(), "second".into()]));
    }
    #[test]
    fn shared_queue_checkbox_adds_to_the_same_start_selected_group() {
        let mut app = MediaToolsUi::new();
        app.queue = ["first", "second", "third"]
            .into_iter()
            .map(|name| generated_queue_row(name, "Ready"))
            .collect();
        let paths: Vec<_> = app.queue.iter().map(|row| row.job.output.clone()).collect();
        app.selected_queue.insert(queue_key(&paths[0]));
        let ctx = egui::Context::default();
        let mut draw = |events| {
            let mut point = egui::Pos2::ZERO;
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        point = app.shared_checkbox(ui, &paths[1]).rect.center();
                    });
                },
            );
            point
        };
        let pos = draw(Vec::new());
        for pressed in [true, false] {
            draw(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ]);
        }
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default()
                .show(ctx, |ui| app.row_context_menu(ui, &paths[2], false));
        });
        assert_eq!(app.ready_queue_indices(true), vec![0, 1]);
        assert_eq!(
            app.checked_operations(),
            &HashSet::from([queue_key(&paths[0]), queue_key(&paths[1])])
        );
    }
    #[test]
    fn grouped_queue_context_fits_small_viewports_at_100_and_200_percent() {
        for scale in [1.0_f32, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(scale);
            let mut row = generated_queue_row("menu", "Ready");
            row.job.inputs = (0..65)
                .map(|index| PathBuf::from(format!("generated-input-{index}.mkv")))
                .collect();
            let queue = vec![row];
            let mut selected = HashSet::from([queue_key(&queue[0].job.output)]);
            let original_selection = selected.clone();
            let mut rect = egui::Rect::NOTHING;
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0 / scale, 600.0 / scale),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    rect = egui::Area::new(egui::Id::new("generated-media-context"))
                        .fixed_pos(egui::pos2(8.0, 8.0))
                        .show(ctx, |ui| {
                            egui::Frame::menu(ui.style()).show(ui, |ui| {
                                let (command, open) = queue_context_actions(
                                    ui,
                                    &queue,
                                    &queue[0],
                                    &mut selected,
                                    QueueMenuState {
                                        can_change: true,
                                        blocked: false,
                                        busy: false,
                                        paused: false,
                                        undo_available: false,
                                    },
                                );
                                assert!(command.is_none() && open.is_none());
                            });
                        })
                        .response
                        .rect;
                });
            }
            assert!(
                rect.height() > 80.0 && rect.height() * scale < 580.0,
                "Context height at scale {scale}: {rect:?}"
            );
            assert!(
                rect.width() * scale < 780.0,
                "Context width at scale {scale}: {rect:?}"
            );
            assert_eq!(selected, original_selection);
        }
    }
    #[test]
    fn shared_row_context_keeps_checked_media_operations_without_starting_them() {
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            generated_queue_row("first", "Ready"),
            generated_queue_row("second", "Ready"),
        ];
        let checked = queue_key(&app.queue[0].job.output);
        app.selected_queue.insert(checked.clone());
        let output = app.queue[1].job.output.clone();
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| app.row_context_menu(ui, &output, false));
        });
        assert_eq!(app.selected_queue, HashSet::from([checked.clone()]));
        assert_eq!(app.ready_queue_indices(true), vec![0]);
        assert!(!app.controller.is_busy());
        assert_eq!(app.queue.len(), 2);
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.row_context_menu(ui, Path::new("not-queued.flac"), false)
            });
        });
        assert_eq!(app.selected_queue, HashSet::from([checked]));
    }
    #[test]
    fn removing_selected_queue_entries_preserves_original_and_published_bytes() {
        let root = std::env::temp_dir().join(format!(
            "generated-media-queue-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let input = root.join("original.mkv");
        let output = root.join("complete.flac");
        std::fs::write(&input, b"original retained").unwrap();
        std::fs::write(&output, b"published retained").unwrap();
        let mut app = MediaToolsUi::new();
        let mut row = generated_queue_row("one", "Complete");
        row.job.inputs = vec![input.clone()];
        row.job.output = output.clone();
        app.queue = vec![row, generated_queue_row("two", "Ready")];
        app.selected_queue.insert(queue_key(&output));
        app.running_rows = vec![0];
        assert!(
            app.remove_queue_rows(QueueCommand::RemoveSelected, true)
                .is_err()
        );
        assert_eq!(app.queue.len(), 2);
        assert_eq!(app.running_rows, vec![0]);
        app.remove_queue_rows(QueueCommand::RemoveSelected, false)
            .unwrap();
        assert_eq!(app.queue.len(), 1);
        assert!(app.selected_queue.is_empty());
        assert!(app.running_rows.is_empty());
        assert_eq!(std::fs::read(&input).unwrap(), b"original retained");
        assert_eq!(std::fs::read(&output).unwrap(), b"published retained");
        drop(app);
        std::fs::remove_file(input).unwrap();
        std::fs::remove_file(output).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn removing_unselected_rows_and_clearing_finished_do_not_change_ready_operations() {
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            generated_queue_row("one", "Ready"),
            generated_queue_row("two", "Complete"),
            generated_queue_row("three", "Ready"),
        ];
        app.remove_queue_rows(QueueCommand::RemoveSelected, false)
            .unwrap();
        assert_eq!(app.queue.len(), 3);
        app.remove_queue_rows(QueueCommand::ClearFinished, false)
            .unwrap();
        assert_eq!(app.queue.len(), 2);
        assert_eq!(app.ready_queue_indices(false), vec![0, 1]);
        app.selected_queue
            .insert(queue_key(&app.queue[0].job.output));
        app.remove_queue_rows(QueueCommand::ClearQueue, false)
            .unwrap();
        assert!(app.queue.is_empty());
        assert!(app.selected_queue.is_empty());
    }
    #[test]
    fn queue_undo_restores_order_status_and_selection_without_starting_completed_outputs() {
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            generated_queue_row("one", "Ready"),
            generated_queue_row("two", "Complete"),
            generated_queue_row("three", "Ready"),
        ];
        let selected = queue_key(&app.queue[1].job.output);
        app.selected_queue.insert(selected.clone());
        let before = queue_shape(&app.queue);
        let revision = app.presentation_revision();
        app.remove_queue_rows(QueueCommand::RemoveSelected, false)
            .unwrap();
        assert_eq!(app.queue.len(), 2);
        assert!(app.presentation_revision() != revision);
        app.remove_queue_rows(QueueCommand::UndoRemoval, false)
            .unwrap();
        assert_eq!(queue_shape(&app.queue), before);
        assert!(app.selected_queue.contains(&selected));
        assert_eq!(app.queue[1].status, "Complete");
        assert!(!app.controller.is_busy());
        assert!(app.queue_undo.is_none());
        assert!(
            app.remove_queue_rows(QueueCommand::UndoRemoval, false)
                .is_err()
        );
    }
    #[test]
    fn queue_undo_is_bounded_and_rejects_changed_queues() {
        let mut app = MediaToolsUi::new();
        app.queue = vec![generated_queue_row("one", "Ready")];
        app.remove_queue_rows(QueueCommand::ClearQueue, false)
            .unwrap();
        app.queue.push(generated_queue_row("new", "Ready"));
        assert!(
            app.remove_queue_rows(QueueCommand::UndoRemoval, false)
                .is_err()
        );
        assert_eq!(app.queue.len(), 1);
        assert!(app.queue[0].job.output.to_string_lossy().contains("new"));
        let rows = (0..=QUEUE_UNDO_ROW_LIMIT)
            .map(|i| generated_queue_row(&i.to_string(), "Ready"))
            .collect::<Vec<_>>();
        assert!(!queue_undo_fits(&rows));
        let mut row = generated_queue_row("large", "Ready");
        row.job
            .inputs
            .push(PathBuf::from("x".repeat(QUEUE_UNDO_BYTE_LIMIT + 1)));
        assert!(!queue_undo_fits(&[row]));
    }
    #[test]
    fn queue_undo_retains_owned_subtitle_assets_until_restoration_or_new_work() {
        let root = std::env::temp_dir().join(format!(
            "generated-undo-assets-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let asset = root.join("generated.ass");
        std::fs::write(&asset, b"generated subtitle").unwrap();
        let mut app = MediaToolsUi::new();
        let mut row = generated_queue_row("one", "Ready");
        row.job.sidecars.push(engine::SidecarOutput {
            source: asset.clone(),
            output: root.join("published.ass"),
        });
        app.owned_assets.push(asset.clone());
        app.queue.push(row);
        app.remove_queue_rows(QueueCommand::ClearQueue, false)
            .unwrap();
        assert!(asset.is_file());
        app.remove_queue_rows(QueueCommand::UndoRemoval, false)
            .unwrap();
        assert!(asset.is_file());
        app.remove_queue_rows(QueueCommand::ClearQueue, false)
            .unwrap();
        app.queue_undo = None;
        app.clean_assets();
        assert!(!asset.exists());
        drop(app);
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn add_operations_navigation_is_consumed_once_without_losing_location_focus() {
        let mut app = MediaToolsUi::new();
        assert!(!app.take_add_operations_requested());
        app.request_add_operations();
        assert!(app.take_add_operations_requested());
        assert!(!app.take_add_operations_requested());
        assert!(app.expand_locations);
        assert!(!app.controller.is_busy());
        assert!(app.queue.is_empty());
    }
    #[test]
    fn windows_queue_keys_are_lexical_case_insensitive_and_do_not_require_a_file() {
        if cfg!(windows) {
            assert_eq!(
                queue_key(Path::new("Q:/Unavailable/Output.FLAC")),
                queue_key(Path::new(r"q:\unavailable\output.flac"))
            );
        }
    }
    #[test]
    fn shared_queue_locations_use_the_original_input_instead_of_the_output() {
        let mut app = MediaToolsUi::new();
        let row = generated_queue_row("one", "Ready");
        let original = row.job.inputs[0].clone();
        let output = row.job.output.clone();
        app.queue.push(row);
        assert_eq!(app.queue_locations(&output), Some((original, output)));
        assert!(
            app.queue_locations(Path::new("not-a-queued-output"))
                .is_none()
        );
    }
    #[test]
    fn selected_start_explains_empty_nonready_and_active_selections() {
        assert_eq!(
            selected_start_unavailable(false, false, 0, 0).unwrap().0,
            "Select Rows"
        );
        assert_eq!(
            selected_start_unavailable(false, false, 3, 0).unwrap().0,
            "No Ready Selection"
        );
        assert_eq!(
            selected_start_unavailable(true, false, 2, 2).unwrap().0,
            "Waiting"
        );
        assert_eq!(
            selected_start_unavailable(false, true, 2, 2).unwrap().0,
            "Processing"
        );
        assert_eq!(selected_start_unavailable(false, false, 3, 1), None);
    }
    #[test]
    fn verified_media_outputs_leave_the_pending_count_and_selection_but_remain_for_review() {
        let root = GeneratedQueueRoot::new();
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            root.row("first", "Processing"),
            root.row("second", "Queued"),
        ];
        app.running_rows = vec![0, 1];
        app.selected_queue = app
            .queue
            .iter()
            .map(|row| queue_key(&row.job.output))
            .collect();
        assert_eq!(app.queue_count(), 2);
        assert_eq!(app.queue_row_count(), 2);
        app.complete_running_row(0, 123);
        assert_eq!(app.queue_count(), 1);
        assert_eq!(app.queue_row_count(), 2);
        assert!(
            !app.selected_queue
                .contains(&queue_key(&app.queue[0].job.output))
        );
        assert!(
            app.selected_queue
                .contains(&queue_key(&app.queue[1].job.output))
        );
        assert_eq!(app.queue[0].bytes, Some(123));
        app.complete_running_row(1, 456);
        assert_eq!(app.queue_count(), 0);
        assert!(app.selected_queue.is_empty());
        assert_eq!(app.queue_row_count(), 2);
        assert_eq!(app.queue_snapshot().len(), 2);
    }
    #[test]
    fn natural_media_completion_retains_failed_rows_and_reports_a_finished_finite_queue() {
        let root = GeneratedQueueRoot::new();
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            root.row("good", "Complete · Verified"),
            root.row("bad", "Failed · Generated codec error"),
        ];
        app.running_rows = vec![0, 1];
        app.finish_queue(1, 1, false);
        assert_eq!(app.take_completion(), Some(true));
        assert_eq!(app.take_completion(), None);
        assert!(app.queue[1].status.contains("Generated codec error"));
        assert!(app.queue[0].status.starts_with("Complete"));
        assert_eq!(app.progress, 1.0);
        assert!(!app.paused);
    }
    #[test]
    fn media_preview_work_is_separate_from_the_queue_completion_tail() {
        let mut app = MediaToolsUi::new();
        assert!(!app.queue_active());
        assert!(!app.auxiliary_work_active());
        app.preview_pending = true;
        assert!(!app.queue_active());
        assert!(app.auxiliary_work_active());
        assert!(app.is_busy());
    }
    #[test]
    fn media_shutdown_completion_excludes_empty_stopped_and_fatal_queues() {
        for (completed, failed, stopped, fatal, expected) in [
            (0, 2, false, false, true),
            (0, 0, false, false, false),
            (1, 0, true, false, false),
            (0, 2, true, false, false),
            (1, 0, false, true, false),
            (1, 2, false, true, false),
        ] {
            let mut app = MediaToolsUi::new();
            app.queue_fatal_failure = fatal;
            app.finish_queue(completed, failed, stopped);
            assert_eq!(app.take_completion(), Some(expected));
        }
    }
    #[test]
    fn stopped_queue_keeps_unstarted_operations_ready_and_retries_only_selected_failures() {
        let root = GeneratedQueueRoot::new();
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            root.row("active", "Processing"),
            root.row("waiting", "Queued"),
            root.row("done", "Complete · Verified"),
        ];
        app.running_rows = vec![0, 1, 2];
        app.finish_running_rows(true);
        assert!(app.queue[0].status.starts_with("Stopped"));
        assert_eq!(app.ready_queue_indices(false), vec![1]);
        assert!(app.queue[2].status.starts_with("Complete"));
        app.selected_queue = app
            .queue
            .iter()
            .map(|row| queue_key(&row.job.output))
            .collect();
        assert!(app.retry_selected(true).is_err());
        assert!(app.queue[0].status.starts_with("Stopped"));
        app.retry_selected(false).unwrap();
        assert_eq!(app.ready_queue_indices(false), vec![0, 1]);
        assert!(app.queue[2].status.starts_with("Complete"));
        assert!(!app.controller.is_busy());
        assert_eq!(
            std::fs::read(&app.queue[0].job.inputs[0]).unwrap(),
            b"generated source metadata only"
        );
    }
    #[test]
    fn retry_defers_source_and_destination_io_without_claiming_validation() {
        let root = GeneratedQueueRoot::new();
        let mut app = MediaToolsUi::new();
        app.queue = vec![
            root.row("changed", "Failed"),
            root.row("occupied", "Stopped · Original Retained"),
            root.row("eligible", "Failed"),
        ];
        std::fs::write(&app.queue[0].job.inputs[0], b"changed generated source").unwrap();
        std::fs::write(&app.queue[1].job.output, b"external destination retained").unwrap();
        app.selected_queue = app
            .queue
            .iter()
            .map(|row| queue_key(&row.job.output))
            .collect();
        app.retry_selected(false).unwrap();
        assert!(app.queue.iter().all(|row| row.status == "Ready"));
        assert!(
            app.status
                .as_deref()
                .is_some_and(|status| status.contains("checked when processing starts"))
        );
        assert_eq!(
            std::fs::read(&app.queue[1].job.output).unwrap(),
            b"external destination retained"
        );
        assert!(!app.controller.is_busy());
    }
    #[test]
    fn changed_approved_queue_source_fails_on_worker_before_media_processing_starts() {
        let root = GeneratedQueueRoot::new();
        let mut app = MediaToolsUi::new();
        app.queue = vec![root.row("approved", "Ready")];
        let input = app.queue[0].job.inputs[0].clone();
        std::fs::write(&input, b"replacement generated video metadata").unwrap();
        app.start_queue(false, false).unwrap();
        let ctx = egui::Context::default();
        let started = Instant::now();
        while app.controller.is_busy() && started.elapsed() < Duration::from_secs(5) {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        app.poll(&ctx);
        assert!(!app.controller.is_busy());
        assert!(app.queue[0].status.contains("source changed"));
        assert!(!app.queue[0].job.output.exists());
        assert_eq!(
            std::fs::read(input).unwrap(),
            b"replacement generated video metadata"
        );
    }
    #[test]
    fn explicit_audio_choice_survives_focus_on_unselected_silent_video() {
        let root = GeneratedQueueRoot::new();
        let input = root.row("audio", "Ready").job.inputs[0].clone();
        let mut chosen = generated_source(vec![
            generated_track(1, "audio", "eng"),
            generated_track(2, "audio", "eng"),
        ]);
        chosen.info.path = input.clone();
        chosen.approval = Some(engine::input_stamp(&input).unwrap());
        chosen.audio_choice = Some(1);
        let mut silent = generated_source(vec![]);
        silent.selected = false;
        let mut app = MediaToolsUi::new();
        app.sources = vec![chosen, silent];
        app.selected = Some(1);
        app.tool = Tool::Audio;
        app.scanned_root = Some(input.clone());
        let settings = Settings {
            source: input.display().to_string(),
            output: root.0.join("output").display().to_string(),
            ..Default::default()
        };
        assert!(matches!(
            app.build_jobs(&settings).unwrap()[0].operation,
            engine::Operation::ExtractAudio {
                stream_index: 1,
                ..
            }
        ));
        app.sources[0].audio_choice = None;
        assert!(app.build_jobs(&settings).is_err());
    }
    #[test]
    fn changed_scanned_source_is_rejected_by_preparation_before_queue_admission() {
        let root = GeneratedQueueRoot::new();
        let row = root.row("scanned", "Ready");
        let input = row.job.inputs[0].clone();
        let mut source = generated_source(vec![
            generated_track(0, "video", "und"),
            generated_track(1, "audio", "eng"),
        ]);
        source.info.path = input.clone();
        source.approval = Some(engine::input_stamp(&input).unwrap());
        let mut app = MediaToolsUi::new();
        app.sources.push(source);
        app.selected = Some(0);
        app.scanned_root = Some(input.clone());
        let settings = Settings {
            source: input.to_string_lossy().into_owned(),
            output: root.0.join("output").to_string_lossy().into_owned(),
            ..Default::default()
        };
        std::fs::write(&input, b"modified after the scan").unwrap();
        let jobs = app.build_jobs(&settings).unwrap();
        assert!(engine::approve_jobs(jobs, &AtomicBool::new(false), |_, _, _| {}).is_err());
        assert!(app.queue.is_empty());
        assert!(!root.0.join("output").exists());
    }
    #[test]
    fn asynchronous_queue_preparation_cancels_without_publishing_rows_and_keeps_pending_assets() {
        let root = GeneratedQueueRoot::new();
        let mut row = root.row("preparing", "Ready");
        let asset = root.0.join("staged-caption.ass");
        std::fs::write(&asset, b"generated staged subtitle").unwrap();
        row.job.sidecars.push(engine::SidecarOutput {
            source: asset.clone(),
            output: root.0.join("output-caption.ass"),
        });
        let source = row.job.inputs[0].clone();
        let mut app = MediaToolsUi::new();
        app.owned_assets.push(asset.clone());
        app.prepare_queue(vec![row.job]).unwrap();
        assert!(app.is_busy() && app.keep_awake());
        app.clean_assets();
        assert!(asset.is_file());
        assert!(app.queue.is_empty());
        app.stop();
        let ctx = egui::Context::default();
        let started = Instant::now();
        while app.preparation.is_some() && started.elapsed() < Duration::from_secs(5) {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.preparation.is_none());
        assert!(app.queue.is_empty());
        assert_eq!(app.preparation_cancellations, 1);
        assert!(!asset.exists());
        assert!(!app.keep_awake());
        assert_eq!(
            std::fs::read(source).unwrap(),
            b"generated source metadata only"
        );
    }
    #[test]
    fn asynchronous_queue_preparation_queues_only_full_approvals_and_discards_stale_source_contexts()
     {
        let root = GeneratedQueueRoot::new();
        let row = root.row("approved-async", "Ready");
        let mut app = MediaToolsUi::new();
        let job = row.job.clone();
        app.prepare_queue(vec![row.job]).unwrap();
        let ctx = egui::Context::default();
        let started = Instant::now();
        while app.preparation.is_some() && started.elapsed() < Duration::from_secs(5) {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.queue.len(), 1);
        assert!(engine::has_complete_approval(&app.queue[0].job));
        assert!(app.approval_events >= 2);
        assert!(!app.controller.is_busy());
        app.queue.clear();
        app.prepare_queue(vec![job]).unwrap();
        app.source_generation += 1;
        let started = Instant::now();
        while app.preparation.is_some() && started.elapsed() < Duration::from_secs(5) {
            app.poll(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.preparation.is_none());
        assert!(app.queue.is_empty());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("source changed during preparation"))
        );
    }
    #[test]
    fn tool_and_subtitle_navigation_sync_edits_and_stop_hidden_preview() {
        let mut app = MediaToolsUi::new();
        app.sources
            .push(generated_source(vec![generated_track(0, "audio", "eng")]));
        app.selected = Some(0);
        let mut document = SubtitleDocument::new();
        document.add_cue(1000, 2000, "Retained edit").unwrap();
        assert!(app.editor.replace_document(document));
        app.playing = true;
        app.preview_pending = true;
        app.refresh_preview_after = Some(Instant::now());
        app.set_tool(Tool::Trim);
        assert!(!app.preview_active());
        assert_eq!(
            app.sources[0].added[0].document.cues[0].text,
            "Retained edit"
        );
        app.playing = true;
        app.set_subtitle_tab(SubtitleTab::Editor);
        assert!(!app.preview_active());
        assert!(app.tool == Tool::Tracks && app.subtitle_tab == SubtitleTab::Editor);
        app.playing = true;
        app.select_subtab(7);
        assert!(!app.preview_active());
        assert!(app.subtitle_tab == SubtitleTab::Info);
    }
    #[test]
    fn preview_audio_target_tracks_mute_playback_position_and_selected_kept_audio() {
        let mut app = MediaToolsUi::new();
        app.sources.push(generated_source(vec![
            generated_track(1, "audio", "rus"),
            generated_track(3, "audio", "eng"),
        ]));
        app.selected = Some(0);
        app.position = 3.75;
        app.playing = true;
        assert_eq!(
            app.preview_audio_target()
                .map(|(_, position, stream)| (position, stream)),
            Some((3.75, 1))
        );
        app.muted = true;
        assert!(app.preview_audio_target().is_none());
        app.muted = false;
        app.sources[0].tracks[0].keep = false;
        assert_eq!(
            app.preview_audio_target()
                .map(|(_, position, stream)| (position, stream)),
            Some((3.75, 3))
        );
        app.playing = false;
        assert!(app.preview_audio_target().is_none());
    }
    #[test]
    fn opening_output_targets_the_file_while_location_targets_its_parent() {
        let root = std::env::temp_dir().join(format!(
            "generated-queue-open-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let output = root.join("generated.flac");
        std::fs::write(&output, b"generated media fixture").unwrap();
        assert_eq!(queue_open_target(&output, true).unwrap(), output);
        assert_eq!(queue_open_target(&output, false).unwrap(), root);
        std::fs::remove_file(&output).unwrap();
        assert_eq!(queue_open_target(&output, true).unwrap(), output);
        assert_eq!(queue_open_target(&output, false).unwrap(), root);
        std::fs::remove_dir(root).unwrap();
    }
    #[test]
    fn trim_defaults_enable_exactly_one_pair() {
        let cuts = CutEditor::defaults();
        assert_eq!(cuts.iter().filter(|c| c.enabled).count(), 1);
        assert!(parse_cuts(&cuts).is_err());
    }
    #[test]
    fn modifiers_do_not_multiply_unexpectedly() {
        assert_eq!(frame_amount(egui::Modifiers::CTRL, 1), 5);
        assert_eq!(frame_amount(egui::Modifiers::SHIFT, 1), 10);
        assert_eq!(frame_amount(egui::Modifiers::ALT, 1), 100);
    }
    fn generated_track(index: u32, kind: &str, language: &str) -> engine::TrackInfo {
        engine::TrackInfo {
            index,
            kind: kind.into(),
            codec: if kind == "audio" { "aac" } else { "ass" }.into(),
            language: language.into(),
            title: "Main".into(),
            default: false,
            forced: false,
            channels: if kind == "audio" { Some(2) } else { None },
        }
    }
    fn generated_source(tracks: Vec<engine::TrackInfo>) -> Source {
        Source::new(
            engine::MediaInfo {
                path: PathBuf::from("generated-fixture"),
                duration: 20.0,
                width: 1920,
                height: 1080,
                fps: 25.0,
                tracks,
                video_streams: Vec::new(),
            },
            0,
        )
    }
    #[test]
    fn silence_analysis_preserves_reviewed_cuts_until_replacement_is_confirmed() {
        let mut source = generated_source(Vec::new());
        source.cuts[0].end = "00:00:07.000".into();
        source.cuts_reviewed = true;
        let original = source.cuts.clone();
        let ranges = [engine::CutRange {
            start: 2.0,
            end: 4.0,
        }];
        source.receive_silence(original.clone(), &[]);
        assert!(source.cuts == original && source.cuts_reviewed);
        assert!(source.silence_suggestion.is_none());
        source.receive_silence(original.clone(), &ranges);
        assert!(source.cuts == original && source.cuts_reviewed);
        assert!(source.silence_suggestion.is_some());
        source.apply_silence();
        assert_eq!(source.cuts[0].start, seconds_time(2.0));
        assert!(!source.cuts_reviewed);
        assert!(source.silence_suggestion.is_none());
    }
    #[test]
    fn silence_analysis_never_overwrites_later_edits_and_reports_the_editor_limit() {
        let ranges: Vec<_> = (0..5)
            .map(|i| engine::CutRange {
                start: i as f64 * 2.0,
                end: i as f64 * 2.0 + 1.0,
            })
            .collect();
        let mut source = generated_source(Vec::new());
        assert!(
            source
                .receive_silence(CutEditor::defaults(), &ranges[..4])
                .contains("4 of 4")
        );
        assert!(source.cuts.iter().all(|cut| cut.enabled));
        let edited = source.cuts.clone();
        source.receive_silence(CutEditor::defaults(), &ranges);
        assert!(source.cuts == edited && source.silence_suggestion.is_none());
        source.receive_silence(edited, &ranges);
        source.cuts[1].enabled = false;
        source.apply_silence();
        assert!(!source.cuts[1].enabled);
        let mut source = generated_source(Vec::new());
        let status = source.receive_silence(CutEditor::defaults(), &ranges);
        assert!(status.contains("5 silence ranges") && status.contains("first 4"));
        assert_eq!(source.cuts[3].end, seconds_time(7.0));
    }
    fn pending_subtitle_completion_fixture(provider: &str) -> (MediaToolsUi, SourceTaskContext) {
        let mut app = MediaToolsUi::new();
        app.sources.push(generated_source(Vec::new()));
        app.selected = Some(0);
        app.provider_id = provider.into();
        let mut committed = SubtitleDocument::new();
        committed.add_cue(1000, 3000, "Existing subtitle").unwrap();
        app.sources[0].added.push(AddedSubtitle {
            draft: None,
            document: committed.clone(),
            keep: true,
        });
        // Seed the editor buffers through its normal loading API, then restore
        // the committed document. This represents typed but unapplied timing
        // without exposing private editor fields or adding a production hook.
        app.sources[0].active_subtitle = Some(0);
        let mut buffered = committed.clone();
        buffered.cues[0].start_ms = 2500;
        buffered.cues[0].end_ms = 4500;
        assert!(app.editor.replace_document(buffered));
        app.editor.document = committed;
        app.editor_revision = app.editor.revision;
        assert!(app.editor.has_pending_timing());
        let context = app.provider_context("eng".into()).unwrap();
        (app, context)
    }
    fn generated_subtitle_completion() -> ProviderEvent {
        ProviderEvent::Download(Ok(providers::SubtitleDownload {
            bytes: b"1\n00:00:05,000 --> 00:00:07,000\nNew subtitle\n".to_vec(),
            extension: "srt".into(),
        }))
    }
    #[test]
    fn async_subtitle_completion_preserves_pending_timing_and_updates_its_original_track_on_apply()
    {
        // Provider downloads and embedded extraction share this completion path.
        for provider in ["generated-provider", ""] {
            let (mut app, context) = pending_subtitle_completion_fixture(provider);
            let revision = app.editor.revision;
            app.finish_provider(context, generated_subtitle_completion());
            assert!(app.editor.has_pending_timing());
            assert_eq!(app.editor.revision, revision);
            assert_eq!(app.sources[0].active_subtitle, Some(0));
            assert_eq!(app.editor.document.cues[0].text, "Existing subtitle");
            assert_eq!(app.sources[0].added.len(), 2);
            assert_eq!(app.sources[0].added[0].document.cues[0].start_ms, 1000);
            assert_eq!(app.sources[0].added[1].document.cues[0].start_ms, 5000);
            app.commit_pending_subtitle_timing().unwrap();
            assert!(!app.editor.has_pending_timing());
            assert_eq!(app.editor.document.cues[0].start_ms, 2500);
            assert_eq!(app.sources[0].added[0].document.cues[0].start_ms, 2500);
            assert_eq!(app.sources[0].added[0].document.cues[0].end_ms, 4500);
            assert_eq!(
                app.sources[0].added[1].document.cues[0].text,
                "New subtitle"
            );
            assert!(app.queue.is_empty() && !app.controller.is_busy());
        }
    }
    #[test]
    fn async_subtitle_replacement_error_keeps_the_editor_and_excludes_the_new_track() {
        let (mut app, mut context) = pending_subtitle_completion_fixture("generated-provider");
        app.commit_pending_subtitle_timing().unwrap();
        context.editor_revision = app.editor.revision;
        context.language = "x".repeat(65);
        app.finish_provider(context, generated_subtitle_completion());
        assert_eq!(app.sources[0].active_subtitle, Some(0));
        assert_eq!(app.editor.document.cues[0].text, "Existing subtitle");
        assert!(!app.sources[0].added[1].keep);
        assert!(app.error.as_deref().unwrap().contains("unchecked"));
        assert!(app.status.is_none());
    }
    #[test]
    fn async_subtitle_completion_still_opens_results_when_no_edit_has_followed_the_request() {
        for provider in ["generated-provider", ""] {
            let (mut app, mut context) = pending_subtitle_completion_fixture(provider);
            app.commit_pending_subtitle_timing().unwrap();
            context.editor_revision = app.editor.revision;
            app.finish_provider(context, generated_subtitle_completion());
            assert_eq!(app.sources[0].active_subtitle, Some(1));
            assert_eq!(app.editor.document.cues[0].text, "New subtitle");
            assert_eq!(app.sources[0].added[0].document.cues[0].start_ms, 2500);
            assert!(!app.editor.has_pending_timing());
        }
    }
    #[test]
    fn async_subtitle_completion_preserves_timing_committed_after_the_request() {
        for provider in ["generated-provider", ""] {
            let (mut app, context) = pending_subtitle_completion_fixture(provider);
            app.commit_pending_subtitle_timing().unwrap();
            app.finish_provider(context, generated_subtitle_completion());
            assert_eq!(app.sources[0].active_subtitle, Some(0));
            assert_eq!(app.editor.document.cues[0].text, "Existing subtitle");
            assert_eq!(app.sources[0].added[0].document.cues[0].start_ms, 2500);
            assert_eq!(app.sources[0].added[1].document.cues[0].start_ms, 5000);
            assert!(!app.editor.has_pending_timing());
        }
    }
    #[test]
    fn explicit_media_selection_preserves_order_and_excludes_unselected_items() {
        let root = GeneratedQueueRoot::new();
        let a = root.0.join("first.mkv");
        let b = root.0.join("second.mkv");
        let selection = explicit_media_selection(vec![b.clone(), a.clone(), b.clone()]).unwrap();
        assert_eq!(selection.root, root.0);
        assert_eq!(selection.paths, vec![b, a]);
        assert!(explicit_media_selection(Vec::new()).is_err());
        assert!(
            explicit_media_selection(vec![
                root.0.join("first.mkv"),
                root.0.join("other").join("second.mkv")
            ])
            .is_err()
        );
    }
    #[test]
    fn unsuccessful_explicit_scan_keeps_previously_discovered_items() {
        for cancelled in [false, true] {
            let mut app = MediaToolsUi::new();
            app.sources.push(generated_source(vec![]));
            let original = app.sources[0].info.path.clone();
            let (tx, rx) = mpsc::channel();
            app.scan = Some(rx);
            app.staged_scan = Some((PathBuf::from("generated-root"), Vec::new()));
            app.scan_cancel.store(cancelled, Ordering::Release);
            if !cancelled {
                tx.send(ScanEvent::Failed("Generated failure".into()))
                    .unwrap();
            }
            tx.send(ScanEvent::Done).unwrap();
            drop(tx);
            app.poll(&egui::Context::default());
            assert_eq!(app.sources.len(), 1);
            assert_eq!(app.sources[0].info.path, original);
            assert!(!app.explicit_scanned);
            assert!(app.error.is_some());
        }
    }
    #[test]
    fn missing_selected_video_leaves_its_available_sibling_ready_for_track_review() {
        let root = GeneratedQueueRoot::new();
        let good = root.0.join("remaining.ASF");
        let missing = root.0.join("removed.mp4");
        std::fs::write(&good, b"generated selection fixture").unwrap();
        let cancelled = AtomicBool::new(false);
        let mut issues = Vec::new();
        let files = available_selected_videos(
            &root.0,
            vec![missing.clone(), good.clone()],
            &cancelled,
            |path, reason| issues.push(format!("{} · {reason}", path.display())),
        )
        .unwrap();
        assert_eq!(files, std::slice::from_ref(&good));
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("removed.mp4"));
        assert!(
            available_selected_videos(
                &root.0,
                vec![root.0.parent().unwrap().join("outside.mp4")],
                &cancelled,
                |_, _| {}
            )
            .is_err()
        );
        let mut app = MediaToolsUi::new();
        app.sources.push(generated_source(vec![]));
        let (tx, rx) = mpsc::channel();
        app.scan = Some(rx);
        app.staged_scan = Some((root.0.clone(), Vec::new()));
        tx.send(ScanEvent::Failed(issues.pop().unwrap())).unwrap();
        let mut info = generated_source(vec![]).info;
        info.path = good.clone();
        tx.send(ScanEvent::Item(Box::new((
            info,
            1,
            engine::input_stamp(&good).unwrap(),
        ))))
        .unwrap();
        tx.send(ScanEvent::Done).unwrap();
        app.poll(&egui::Context::default());
        assert!(app.explicit_scanned);
        assert_eq!(app.sources.len(), 1);
        assert_eq!(app.sources[0].info.path, good);
        assert!(app.status.as_deref().unwrap().contains("removed.mp4"));
    }
    #[test]
    fn successful_explicit_scan_commits_only_the_chosen_videos() {
        let root = GeneratedQueueRoot::new();
        let a = root.0.join("first.mkv");
        let b = root.0.join("second.mkv");
        std::fs::write(&a, b"generated first").unwrap();
        std::fs::write(&b, b"generated second").unwrap();
        let selection = explicit_media_selection(vec![b.clone(), a.clone()]).unwrap();
        let mut app = MediaToolsUi::new();
        app.sources.push(generated_source(vec![]));
        app.explicit_selection = Some(selection.clone());
        let (tx, rx) = mpsc::channel();
        app.scan = Some(rx);
        app.staged_scan = Some((selection.root.clone(), Vec::new()));
        for path in [&b, &a] {
            let mut info = generated_source(vec![]).info;
            info.path = path.clone();
            tx.send(ScanEvent::Item(Box::new((
                info,
                1,
                engine::input_stamp(path).unwrap(),
            ))))
            .unwrap();
        }
        tx.send(ScanEvent::Done).unwrap();
        drop(tx);
        app.poll(&egui::Context::default());
        assert_eq!(
            app.sources
                .iter()
                .map(|source| source.info.path.clone())
                .collect::<Vec<_>>(),
            vec![b, a]
        );
        assert_eq!(app.scanned_root, Some(selection.root));
        assert!(app.explicit_scanned);
        app.clear_explicit_source_selection();
        assert!(
            !app.explicit_scanned && app.explicit_selection.is_none() && app.scanned_root.is_none()
        );
    }
    #[test]
    fn external_selection_invalidates_prior_folder_scan_even_when_path_is_unchanged() {
        let root = GeneratedQueueRoot::new();
        let mut app = MediaToolsUi::new();
        app.scanned_root = Some(root.0.clone());
        app.sources.push(generated_source(vec![]));
        app.invalidate_external_source_selection(true);
        assert!(app.scanned_root.is_none());
        assert!(app.source_requires_selection);
        assert_eq!(app.sources.len(), 1);
    }
    #[test]
    fn discovered_video_rows_align_names_details_and_merge_controls() {
        let names = [
            "Short generated.mp4",
            "A much longer generated filename with many words.mp4",
            "Medium generated.mp4",
        ];
        for (tool, width, text_size) in [
            (Tool::Merge, 900.0, 14.0),
            (Tool::Merge, 900.0, 22.0),
            (Tool::Tracks, 370.0, 19.0),
        ] {
            let ctx = egui::Context::default();
            ctx.style_mut(|style| {
                style.spacing.button_padding = egui::vec2(13.0, 8.0);
                for text_style in [egui::TextStyle::Body, egui::TextStyle::Button] {
                    style
                        .text_styles
                        .insert(text_style, egui::FontId::proportional(text_size));
                }
            });
            let mut app = MediaToolsUi::new();
            app.tool = tool;
            let resolutions = [(1920, 1080), (3840, 2160), (640, 480)];
            for (name, (width, height)) in names.into_iter().zip(resolutions) {
                let mut source = generated_source(vec![]);
                source.info.path = PathBuf::from(name);
                source.info.width = width;
                source.info.height = height;
                app.sources.push(source);
            }
            app.selected = Some(0);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 600.0),
                )),
                ..Default::default()
            };
            let mut frame = || {
                ctx.run(input.clone(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.sources_ui(ui, true));
                })
            };
            frame();
            let output = frame();
            let texts: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text),
                    _ => None,
                })
                .collect();
            let labels: Vec<_> = names
                .iter()
                .map(|name| {
                    texts
                        .iter()
                        .find(|text| text.galley.job.text == *name)
                        .expect("The filename must be rendered")
                })
                .collect();
            let metadata: Vec<_> = texts
                .iter()
                .filter(|text| {
                    resolutions.iter().any(|(width, height)| {
                        text.galley.job.text.ends_with(&format!("{width}×{height}"))
                    })
                })
                .collect();
            assert_eq!(metadata.len(), names.len());
            assert!(
                labels
                    .iter()
                    .all(|text| (text.pos.x - labels[0].pos.x).abs() < 1.0)
            );
            assert!(
                metadata
                    .iter()
                    .all(|text| (text.pos.x - metadata[0].pos.x).abs() < 1.0)
            );
            for (label, details) in labels.iter().zip(&metadata) {
                assert!((label.pos.y - details.pos.y).abs() < 1.0);
                assert!(
                    label.visual_bounding_rect().right() < details.pos.x,
                    "Filename and details overlap: {:?} at {}",
                    label.visual_bounding_rect(),
                    details.pos.x
                );
            }
            if tool == Tool::Merge {
                for caption in ["Up", "Down"] {
                    let arrows: Vec<_> = texts
                        .iter()
                        .filter(|text| text.galley.job.text == caption)
                        .collect();
                    assert_eq!(arrows.len(), names.len());
                    assert!(
                        arrows
                            .iter()
                            .all(|text| (text.pos.x - arrows[0].pos.x).abs() < 1.0)
                    );
                }
            }
        }
    }
    #[test]
    fn track_output_actions_expose_start_and_open_the_verified_replacement_preview() {
        let mut app = MediaToolsUi::new();
        app.sources.push(generated_source(Vec::new()));
        app.selected = Some(0);
        let mut row = generated_queue_row("data-track-edit", "Ready");
        row.job.inputs = vec![app.sources[0].info.path.clone()];
        let original = row.job.inputs[0].clone();
        let output = row.job.output.clone();
        app.selected_queue.insert(queue_key(&output));
        app.queue.push(row);
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(480.0, 300.0));
        let render = |app: &mut MediaToolsUi, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .show(ctx, |ui| app.track_output_actions(ui, false));
                },
            )
        };
        let ready = render(&mut app, Vec::new());
        assert!(ready.shapes.iter().any(|shape| matches!(&shape.shape,
            egui::Shape::Text(text) if text.galley.job.text == "Start checked operations (1)")));
        assert!(app.take_track_return().is_none());

        let pair = crate::return_outputs::RecordedPair {
            audio_repair_stream: None,
            original_path: original.clone(),
            original_length: 400,
            original_sha256: "a".repeat(64),
            output_path: output.clone(),
            output_length: 200,
            output_sha256: "b".repeat(64),
            target_path: original.with_extension("mkv"),
        };
        app.queue[0].status = "Complete · Verified".into();
        app.queue[0].track_return = Some(pair.clone());
        let result = render(&mut app, Vec::new());
        let position = result
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "Replace Original…" => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("Replacement is discoverable beside the main controls");
        for pressed in [true, false] {
            render(
                &mut app,
                vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(
            app.take_track_return(),
            Some((app.queue[0].job.work_root.clone(), pair))
        );
        assert_eq!(app.queue[0].output_to_open(), &output);
    }

    #[test]
    fn bulk_track_choices_map_subtitle_order_and_preserve_target_added_slots() {
        use engine::SubtitleTrackRef as Ref;
        let mut app = MediaToolsUi::new();
        let mut reviewed = generated_source(vec![
            generated_track(1, "subtitle", "rus"),
            generated_track(2, "subtitle", "ita"),
            generated_track(3, "subtitle", "eng"),
        ]);
        reviewed.tracks[0].keep = false;
        reviewed.tracks[1].keep = false;
        reviewed.subtitle_order = vec![
            Ref::Existing(3),
            Ref::Added(0),
            Ref::Existing(1),
            Ref::Existing(2),
        ];
        reviewed.added.push(AddedSubtitle {
            draft: None,
            document: SubtitleDocument::new(),
            keep: true,
        });
        let mut target = generated_source(vec![
            generated_track(11, "subtitle", "rus"),
            generated_track(12, "subtitle", "ita"),
            generated_track(13, "subtitle", "eng"),
        ]);
        target.added = vec![
            AddedSubtitle {
                draft: None,
                document: SubtitleDocument::new(),
                keep: true
            };
            2
        ];
        target.subtitle_order = vec![
            Ref::Existing(11),
            Ref::Added(1),
            Ref::Existing(12),
            Ref::Added(0),
            Ref::Existing(13),
        ];
        app.sources = vec![reviewed, target];
        app.selected = Some(0);
        app.apply_track_choices();
        assert_eq!(
            app.sources[1].subtitle_order,
            vec![
                Ref::Existing(13),
                Ref::Added(1),
                Ref::Existing(11),
                Ref::Added(0),
                Ref::Existing(12)
            ]
        );
        assert!(app.sources[1].tracks_reviewed);
        assert!(
            app.sources[1]
                .tracks
                .iter()
                .filter(|r| r.keep)
                .all(|r| r.track.index == 13)
        );
        assert_eq!(app.sources[1].added.len(), 2);
    }
    #[test]
    fn bulk_import_binds_editor_to_first_match_and_preserves_cues() {
        let mut app = MediaToolsUi::new();
        app.sources = vec![generated_source(vec![generated_track(0, "video", "eng")])];
        app.selected = Some(0);
        let path =
            std::env::temp_dir().join(format!("generated-fixture-{}.en.srt", std::process::id()));
        std::fs::write(
            &path,
            "1\n00:00:01,000 --> 00:00:02,000\nFirst\n\n2\n00:00:03,000 --> 00:00:04,000\nSecond\n",
        )
        .unwrap();
        app.match_subtitles(vec![path.clone()]);
        std::fs::remove_file(path).unwrap();
        app.set_subtitle_tab(SubtitleTab::Editor);
        app.editor.document.add_cue(5000, 6000, "New").unwrap();
        app.editor.revision += 1;
        app.sync_document();
        assert_eq!(app.sources[0].added[0].document.cues.len(), 3);
    }
    #[test]
    fn subtitle_suffix_and_plain_staging_preserve_precision() {
        let mut app = MediaToolsUi::new();
        let root = std::env::temp_dir().join(format!("sub-precision-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        app.work_root = root.clone();
        for (video, text, expected) in [
            ("Up.mkv", "Up.srt", "und"),
            ("Film.mkv", "Film.en.sdh.srt", "en"),
            ("Film.mkv", "Film-en.srt", "en"),
        ] {
            app.sources = vec![generated_source(vec![generated_track(0, "video", "eng")])];
            app.sources[0].info.path = video.into();
            let path = root.join(text);
            std::fs::write(&path, "1\n00:00:01,000 --> 00:00:01,004\nFirst\n").unwrap();
            app.match_subtitles(vec![path]);
            assert_eq!(app.sources[0].added[0].document.language, expected);
        }
        let doc = app.sources[0].added[0].document.clone();
        let file = app.stage_document(&doc, SubtitleFormat::Srt).unwrap();
        assert!(std::fs::read_to_string(file).unwrap().contains("01,004"));
        assert_eq!(app.owned_assets.len(), 1);
        assert!(app.stage_document(&doc, SubtitleFormat::Ass).is_err());
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn ambiguous_bulk_subtitle_matches_require_individual_review() {
        let mut app = MediaToolsUi::new();
        app.sources = vec![
            generated_source(vec![generated_track(1, "subtitle", "eng")]),
            generated_source(vec![
                generated_track(11, "subtitle", "eng"),
                generated_track(12, "subtitle", "eng"),
            ]),
        ];
        app.selected = Some(0);
        app.apply_track_choices();
        assert!(!app.sources[1].tracks_reviewed);
        assert_eq!(app.sources[1].tracks.len(), 2);
    }
    #[test]
    fn preserved_ass_drawings_are_not_unfinished_blank_editor_cues() {
        let text = "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\p1}m 0 0 l 100 0 100 100 0 100{\\p0}\n";
        let mut document = SubtitleDocument::import_text(text, SubtitleFormat::Ass).unwrap();
        assert!(document.cues[0].text.is_empty());
        assert!(!has_unfinished_subtitle_cues(&document));
        assert!(
            document
                .export_text(SubtitleFormat::Ass)
                .unwrap()
                .contains("{\\p1}m 0 0")
        );
        document.replace_imported_styles = true;
        assert!(has_unfinished_subtitle_cues(&document));
        let mut new = SubtitleDocument::new();
        new.add_cue(1000, 3000, "").unwrap();
        assert!(has_unfinished_subtitle_cues(&new));
    }
    #[test]
    fn track_preview_uses_first_kept_audio_without_changing_extraction_choice() {
        let mut app = MediaToolsUi::new();
        let mut source = generated_source(vec![
            generated_track(1, "audio", "rus"),
            generated_track(2, "audio", "ita"),
            generated_track(3, "audio", "eng"),
        ]);
        source.tracks[0].keep = false;
        source.tracks[1].keep = false;
        source.audio_choice = Some(2);
        app.sources.push(source);
        app.audio_stream = Some(2);
        assert_eq!(app.preview_audio_choice(0), Some(3));
        assert_eq!(app.sources[0].audio_choice, Some(2));
        app.sources[0].tracks[2].keep = false;
        assert_eq!(app.preview_audio_choice(0), None);
    }
}
fn audio_label(format: engine::AudioFormat) -> &'static str {
    match format {
        engine::AudioFormat::Flac => "FLAC · Lossless",
        engine::AudioFormat::Wav => "WAV · Uncompressed",
        engine::AudioFormat::Mp3 => "MP3 · Broad Compatibility",
        engine::AudioFormat::Aac => "AAC · Compact",
        engine::AudioFormat::Opus => "Opus · Efficient",
        engine::AudioFormat::Copy => "Copy Original Audio",
    }
}
impl MediaToolsUi {
    pub fn new() -> Self {
        let persistent = !cfg!(test)
            && std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_none()
            && !std::env::args().any(|arg| arg.contains("self-test"));
        Self {
            discs: crate::disc_tools::DiscUi::new(persistent),
            work_generation: 0,
            discs_open: false,
            disc_queue_selected: false,
            tool: Tool::Tracks,
            subtitle_tab: SubtitleTab::Tracks,
            sources: Vec::new(),
            selected: None,
            editor: SubtitleEditorUi::new(persistent),
            editor_revision: 0,
            controller: engine::Controller::default(),
            queue: Vec::new(),
            track_return_request: None,
            queue_undo: None,
            queue_revision: 0,
            open_task: crate::open_actions::OpenTask::default(),
            selected_queue: HashSet::new(),
            reveal_output: None,
            queue_add_operations_requested: false,
            expand_locations: false,
            running_rows: Vec::new(),
            progress: 0.0,
            eta: None,
            eta_range: None,
            last_progress: None,
            source_check: None,
            dock_table: Default::default(),
            dock_logs: Default::default(),
            stage: "Ready".into(),
            paused: false,
            completion: None,
            queue_fatal_failure: false,
            preparation: None,
            preparation_progress: None,
            approval_events: 0,
            preparation_cancellations: 0,
            draft_save_suppressed: false,
            scan: None,
            scan_cancel: Arc::new(AtomicBool::new(false)),
            scan_progress: (0, 0),
            scan_failures: 0,
            first_scan_issue: None,
            explicit_selection: None,
            explicit_scanned: false,
            source_selection_changed: false,
            source_requires_selection: false,
            staged_scan: None,
            source_generation: 0,
            scanned_root: None,
            preview: engine::PreviewController::default(),
            audio: engine::AudioPreview::default(),
            preview_generation: 0,
            preview_pending: false,
            preview_texture: None,
            preview_styled: false,
            position: 0.0,
            playing: false,
            external_preview_blocked: false,
            muted: false,
            preview_volume: 80,
            preview_audio_stream: None,
            playback_speed: 1.0,
            preview_range: None,
            repeat_preview: false,
            play_clock: None,
            last_preview: Instant::now(),
            refresh_preview_after: None,
            prune_preview_assets: false,
            wheel_scrub: false,
            wheel_accumulator: 0.0,
            frame_step: 1,
            step_task: None,
            output_container: "mkv".into(),
            compress_video: false,
            audio_format: engine::AudioFormat::Flac,
            audio_bitrate: 192,
            audio_stream: None,
            merge_encode: false,
            merge_name: "Merged Video".into(),
            require_cut_review: true,
            skip_removed: true,
            silence_task: None,
            silence_threshold: -40.0,
            silence_min: 1.0,
            provider_task: None,
            candidate_context: None,
            provider_id: String::new(),
            search_title: String::new(),
            search_language: "en".into(),
            search_season: 0,
            search_episode: 0,
            search_hash: true,
            candidates: Vec::new(),
            session_root: None,
            owned_assets: Vec::new(),
            staged_revision: None,
            staged_subtitle: None,
            status: None,
            error: None,
            work_root: PathBuf::new(),
            reserve_bytes: 0,
        }
    }
    pub fn is_busy(&self) -> bool {
        self.work_active_except_preview() || self.preview_active()
    }
    pub(crate) fn set_external_preview_blocked(&mut self, blocked: bool) {
        if blocked && !self.external_preview_blocked && self.preview_active() {
            self.stop_preview();
        }
        self.external_preview_blocked = blocked;
    }
    fn preview_allowed(&self) -> bool {
        !self.external_preview_blocked
            && !self.controller.is_busy()
            && !self.discs.busy()
            && self.scan.is_none()
            && self.preparation.is_none()
    }
    pub(crate) fn work_generation(&self) -> (u64, u64) {
        (self.work_generation, self.discs.work_generation)
    }
    pub fn work_active_except_preview(&self) -> bool {
        self.controller.is_busy()
            || self.discs.busy()
            || self.preparation.is_some()
            || self.scan.is_some()
            || self.silence_task.is_some()
            || self.provider_task.is_some()
    }
    pub fn auxiliary_work_active(&self) -> bool {
        self.discs.busy()
            || self.preparation.is_some()
            || self.scan.is_some()
            || self.step_task.is_some()
            || self.silence_task.is_some()
            || self.provider_task.is_some()
            || self.preview_active()
    }
    pub fn keep_awake(&self) -> bool {
        self.discs.processing()
            || (self.controller.is_busy() && !self.paused)
            || self.preparation.is_some()
            || self.scan.is_some()
            || self.playing
    }
    pub fn stop_preview(&mut self) {
        self.playing = false;
        self.play_clock = None;
        self.preview.stop();
        self.audio.stop();
        if let Some(step) = &self.step_task {
            step.cancel.store(true, Ordering::Release);
        }
        self.preview_pending = false;
        self.preview_generation = 0;
        self.refresh_preview_after = None;
        self.prune_preview_assets = true;
    }
    pub fn preview_active(&self) -> bool {
        self.playing
            || self.preview_pending
            || self.step_task.is_some()
            || self.refresh_preview_after.is_some()
            || !self.preview.is_idle()
            || self.audio.is_playing()
    }
    fn set_tool(&mut self, tool: Tool) {
        if self.tool != tool {
            if self.commit_pending_subtitle_timing().is_err() {
                return;
            }
            self.stop_preview();
            self.preview_range = None;
            self.repeat_preview = false;
            self.tool = tool;
            self.preview_texture = None;
        }
    }
    fn set_subtitle_tab(&mut self, tab: SubtitleTab) {
        if self.tool != Tool::Tracks || self.subtitle_tab != tab {
            if self.commit_pending_subtitle_timing().is_err() {
                return;
            }
            self.stop_preview();
            self.preview_range = None;
            self.repeat_preview = false;
            self.tool = Tool::Tracks;
            self.subtitle_tab = tab;
            self.preview_texture = None;
        }
    }
    fn preview_audio_target(&self) -> Option<(PathBuf, f64, u32)> {
        if !self.playing || self.muted {
            return None;
        }
        let index = self.selected?;
        Some((
            self.sources.get(index)?.info.path.clone(),
            self.position,
            self.preview_audio_choice(index)?,
        ))
    }
    fn refresh_preview_audio(&mut self) {
        self.audio.stop();
        self.audio
            .set_volume(if self.muted { 0 } else { self.preview_volume });
        if !self.preview_allowed() {
            return;
        }
        if let Some((path, position, stream)) = self.preview_audio_target() {
            let end = self.preview_range.map(|(_, end)| end).unwrap_or_else(|| {
                self.selected
                    .map(|i| self.sources[i].info.duration)
                    .unwrap_or(position)
            });
            if let Err(error) = self.audio.start_with(
                &path,
                crate::playback::AudioSettings {
                    position,
                    duration: (end - position).max(0.001),
                    speed: self.playback_speed,
                    stream: Some(stream),
                },
            ) {
                self.status = Some(error);
            }
        }
    }
    pub fn stop(&mut self) {
        self.discs.stop();
        self.controller.stop();
        self.scan_cancel.store(true, Ordering::Release);
        if let Some(preparation) = &self.preparation {
            preparation.cancel.store(true, Ordering::Release);
        }
        if let Some(task) = &self.provider_task {
            task.cancel.store(true, Ordering::Release);
        }
        if let Some(task) = &self.silence_task {
            task.cancel.store(true, Ordering::Release);
        }
        self.stop_preview();
        self.paused = false;
    }
    pub fn commit_pending_subtitle_timing(&mut self) -> Result<(), String> {
        if let Err(error) = self.editor.commit_pending_timing() {
            self.error = self.editor.error.clone();
            return Err(error);
        }
        self.sync_document();
        Ok(())
    }
    pub fn save_draft(&mut self) -> Result<(), String> {
        if self.draft_save_suppressed {
            return Ok(());
        }
        self.commit_pending_subtitle_timing()?;
        if !self.editor.has_unsaved_changes() {
            return Ok(());
        }
        self.editor.save_draft()
    }
    pub(crate) fn set_draft_save_suppressed(&mut self, suppressed: bool) {
        self.draft_save_suppressed = suppressed;
    }
    pub fn queue_active(&self) -> bool {
        self.discs.processing() || self.controller.is_busy()
    }
    pub fn queue_paused(&self) -> bool {
        !self.discs.processing() && self.paused
    }
    pub fn disc_processing(&self) -> bool {
        self.discs.processing()
    }
    pub fn queue_stop_pending(&self) -> bool {
        self.discs.stop_pending()
    }
    pub fn queue_status(&self) -> String {
        if self.discs.busy() {
            return self.discs.status();
        }
        self.stage.clone()
    }
    pub fn pause_queue(&mut self) {
        if self.discs.processing() {
            self.discs.pause();
            return;
        }
        self.controller.pause();
        self.paused = true;
    }
    pub fn resume_queue(&mut self) {
        if self.discs.processing() {
            self.discs.resume();
            return;
        }
        self.controller.resume();
        self.paused = false;
    }
    pub fn take_completion(&mut self) -> Option<bool> {
        self.completion
            .take()
            .or_else(|| self.discs.take_completion())
    }
    fn show_discs(&mut self) {
        if self.commit_pending_subtitle_timing().is_ok() {
            self.stop_preview();
            self.discs_open = true;
            self.disc_queue_selected = true;
        }
    }
    pub fn show_editor(&mut self) {
        self.discs_open = false;
        self.set_subtitle_tab(SubtitleTab::Editor);
    }
    pub fn select_subtab(&mut self, index: usize) {
        if index == 8 {
            self.show_discs();
            return;
        }
        self.discs_open = false;
        if let Some(tool) = [Tool::Tracks, Tool::Audio, Tool::Merge, Tool::Trim].get(index) {
            self.set_tool(*tool);
        } else if let Some(tab) = [
            SubtitleTab::Tracks,
            SubtitleTab::Editor,
            SubtitleTab::Search,
            SubtitleTab::Info,
        ]
        .get(index.saturating_sub(4))
        {
            self.set_subtitle_tab(*tab);
        }
    }
    fn preview_audio_choice(&self, index: usize) -> Option<u32> {
        let source = self.sources.get(index)?;
        if let Some(index) = self.preview_audio_stream.filter(|index| {
            source.tracks.iter().any(|row| {
                row.track.index == *index
                    && row.track.kind == "audio"
                    && (self.tool != Tool::Tracks || row.keep)
            })
        }) {
            return Some(index);
        }
        if self.tool == Tool::Tracks {
            source
                .tracks
                .iter()
                .find(|row| row.keep && row.track.kind == "audio")
                .map(|row| row.track.index)
        } else {
            self.audio_stream
        }
    }
    fn sync_document(&mut self) {
        if self.editor.revision == self.editor_revision {
            return;
        }
        if let Some(index) = self.selected
            && let Some(source) = self.sources.get_mut(index)
        {
            let active = source.active_subtitle;
            if let Some(added) = active.and_then(|i| source.added.get_mut(i)) {
                added.draft = None;
                added.document = self.editor.document.clone();
            } else if !self.editor.document.cues.is_empty() {
                source.added.push(AddedSubtitle {
                    draft: None,
                    document: self.editor.document.clone(),
                    keep: true,
                });
                source.active_subtitle = Some(source.added.len() - 1);
            }
        }
        self.editor_revision = self.editor.revision;
        self.staged_revision = None;
        if self.tool == Tool::Tracks
            && self.subtitle_tab == SubtitleTab::Editor
            && self.preview_styled
            && !self.playing
            && self.preview_allowed()
        {
            self.refresh_preview_after = Some(Instant::now() + Duration::from_millis(300));
        }
    }
    fn open_track(&mut self, index: usize, slot: Option<usize>) -> bool {
        if let Some(current) = self.selected.and_then(|i| self.sources.get_mut(i))
            && let Some(track) = current
                .active_subtitle
                .and_then(|i| current.added.get_mut(i))
        {
            match self.editor.checkpoint_track() {
                Ok(id) => track.draft = id,
                Err(err) => {
                    self.editor.error = Some(err);
                    return false;
                }
            }
        }
        let track = slot.and_then(|i| self.sources[index].added.get(i));
        let document = track.map(|a| a.document.clone()).unwrap_or_default();
        self.editor
            .reopen_track(document, track.and_then(|a| a.draft.clone()))
    }
    fn select(&mut self, index: usize) {
        if index >= self.sources.len() || self.selected == Some(index) {
            return;
        }
        if self.commit_pending_subtitle_timing().is_err() {
            return;
        }
        let slot = self.sources[index]
            .active_subtitle
            .or_else(|| (!self.sources[index].added.is_empty()).then_some(0));
        if !self.open_track(index, slot) {
            self.error = self.editor.error.clone();
            return;
        }
        self.stop_preview();
        self.selected = Some(index);
        self.sources[index].active_subtitle = slot;
        self.preview_range = None;
        self.repeat_preview = false;
        self.preview_audio_stream = None;
        self.position = 0.0;
        self.preview_texture = None;
        self.staged_revision = None;
        self.staged_subtitle = None;
        self.wheel_accumulator = 0.0;
        let source = &self.sources[index];
        self.search_title = source
            .info
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.audio_stream = source.audio_choice.or_else(|| {
            source
                .info
                .tracks
                .iter()
                .find(|t| t.kind == "audio")
                .map(|t| t.index)
        });
        self.editor_revision = self.editor.revision;
    }
    fn start_scan(&mut self, path: PathBuf, append: bool) {
        self.start_scan_impl(path, append, None);
    }
    fn start_explicit_scan(&mut self, selection: ExplicitMediaSelection) {
        self.explicit_scanned = false;
        self.start_scan_impl(selection.root, false, Some(selection.paths));
    }
    fn start_scan_impl(&mut self, path: PathBuf, append: bool, explicit: Option<Vec<PathBuf>>) {
        if self.scan.is_some() {
            return;
        }
        if let Err(error) = self.save_draft() {
            self.error = Some(error);
            return;
        }
        self.stop_preview();
        self.staged_scan = explicit.as_ref().map(|_| (path.clone(), Vec::new()));
        if explicit.is_none() {
            self.scanned_root = Some(path.clone());
        }
        if !append && explicit.is_none() {
            self.source_generation = self.source_generation.wrapping_add(1);
            self.candidates.clear();
            self.candidate_context = None;
            if let Some(task) = &self.provider_task {
                task.cancel.store(true, Ordering::Release);
            }
            if let Some(task) = &self.silence_task {
                task.cancel.store(true, Ordering::Release);
            }
            self.sources.clear();
            self.selected = None;
        }
        let (tx, rx) = mpsc::channel();
        self.scan_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.scan_cancel.clone();
        self.work_generation = self.work_generation.wrapping_add(1);
        self.scan = Some(rx);
        self.scan_failures = 0;
        self.first_scan_issue = None;
        self.scan_progress = (0, 0);
        let worker = std::thread::Builder::new()
            .name("media-discovery".into())
            .spawn(move || {
                let skipped = |path: &Path, reason: String| {
                    let _ = tx.send(ScanEvent::Failed(format!("{} · {reason}", path.display())));
                };
                let discovery = match explicit {
                    Some(paths) => available_selected_videos(&path, paths, &cancel, skipped),
                    None => engine::discover_with_warnings(&path, &cancel, skipped),
                };
                match discovery {
                    Ok(paths) => {
                        let total = paths.len();
                        for (i, path) in paths.into_iter().enumerate() {
                            if cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = tx.send(ScanEvent::Progress(i + 1, total));
                            let approval = match engine::input_stamp(&path) {
                                Ok(stamp) => stamp,
                                Err(error) => {
                                    skipped(&path, error);
                                    continue;
                                }
                            };
                            match engine::probe_cancellable(&path, &cancel).and_then(|info| {
                                engine::recheck_input_stamps(std::slice::from_ref(&approval))?;
                                Ok(info)
                            }) {
                                Ok(info) => {
                                    let _ = tx.send(ScanEvent::Item(Box::new((
                                        info,
                                        std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                                        approval,
                                    ))));
                                }
                                Err(error) if !cancel.load(Ordering::Acquire) => {
                                    skipped(&path, error);
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    Err(error) if !cancel.load(Ordering::Acquire) => {
                        let _ = tx.send(ScanEvent::Failed(error));
                    }
                    Err(_) => {}
                }
                let _ = tx.send(ScanEvent::Done);
            });
        if worker.is_err() {
            let retained = self.staged_scan.is_some();
            self.scan = None;
            self.staged_scan = None;
            self.error = Some(
                if retained {
                    "Could not start the source scan. Previously discovered videos are retained."
                } else {
                    "Could not start the source scan. Scan again."
                }
                .into(),
            );
        }
    }
    pub(crate) fn take_disc_review_source(&mut self) -> Option<PathBuf> {
        self.discs.take_review()
    }
    pub(crate) fn defer_disc_review(&mut self, path: PathBuf) {
        self.discs.request_review(path);
    }
    pub(crate) fn review_disc_output(&mut self, path: PathBuf) -> Result<(), String> {
        self.stop_preview();
        if self.controller.is_busy() || self.auxiliary_work_active() {
            return Err(
                "Finish or stop the active media operation before reviewing imported tracks."
                    .into(),
            );
        }
        self.save_draft()?;
        self.invalidate_external_source_selection(false);
        self.discs_open = false;
        self.tool = Tool::Tracks;
        self.subtitle_tab = SubtitleTab::Tracks;
        self.start_scan(path, false);
        if self.scan.is_none() {
            return Err(self
                .error
                .clone()
                .unwrap_or_else(|| "The imported output could not be loaded for review.".into()));
        }
        Ok(())
    }
    pub fn disc_settings_ui(&mut self, ui: &mut egui::Ui) {
        self.discs.settings_ui(ui);
    }
    pub fn poll(&mut self, ctx: &egui::Context) {
        self.discs.poll(ctx);
        if let Some(result) = self.open_task.poll()
            && let Err(error) = result
        {
            self.error = Some(error);
        }
        if self.open_task.is_pending() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        let (preparation_events, preparation_disconnected) = self
            .preparation
            .as_ref()
            .map(|preparation| drain_events(&preparation.receiver))
            .unwrap_or_default();
        for event in preparation_events {
            match event {
                PreparationEvent::Progress(index, total, check) => {
                    self.approval_events = self.approval_events.saturating_add(1);
                    self.stage = format!("Preparing Source {index} Of {total}");
                    self.preparation_progress = Some((index, total, check));
                }
                PreparationEvent::Finished(result) => {
                    let Some(preparation) = self.preparation.take() else {
                        continue;
                    };
                    self.preparation_progress = None;
                    self.stage = "Ready".into();
                    if preparation.cancel.load(Ordering::Acquire) {
                        self.preparation_cancellations =
                            self.preparation_cancellations.saturating_add(1);
                        self.status = Some(
                            "Queue preparation cancelled. No new operations were queued.".into(),
                        );
                    } else if preparation.source_generation != self.source_generation
                        || preparation.source_root != self.scanned_root
                    {
                        self.error=Some("The selected source changed during preparation. The pending operations were discarded.".into());
                    } else {
                        match result.and_then(|jobs| self.check_jobs(jobs)) {
                            Ok(jobs) => {
                                self.queue_undo = None;
                                self.queue_revision = self.queue_revision.wrapping_add(1);
                                self.selected_queue.clear();
                                for job in jobs {
                                    self.selected_queue.insert(queue_key(&job.output));
                                    self.queue.push(QueueRow {
                                        job,
                                        status: "Ready".into(),
                                        bytes: None,
                                        track_return: None,
                                        returned_path: None,
                                    });
                                }
                                self.status=Some("Source contents approved. Selected operations added to the shared queue.".into());
                            }
                            Err(error) => self.error = Some(error),
                        }
                    }
                    self.clean_assets();
                }
            }
        }
        if preparation_disconnected && self.preparation.is_some() {
            self.preparation = None;
            self.preparation_progress = None;
            self.error = Some(
                "Queue preparation ended unexpectedly. No pending operations were queued.".into(),
            );
            self.clean_assets();
        }
        if self.preparation.is_some() {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
        let (scan_events, scan_disconnected) =
            self.scan.as_ref().map(drain_events).unwrap_or_default();
        for event in scan_events {
            match event {
                ScanEvent::Item(entry) => {
                    let (info, size, approval) = *entry;
                    let explicit = self.staged_scan.is_some();
                    let sources = if let Some((_, sources)) = &mut self.staged_scan {
                        sources
                    } else {
                        &mut self.sources
                    };
                    if !sources.iter().any(|s| {
                        if explicit {
                            s.info.path == info.path
                        } else {
                            s.info
                                .path
                                .to_string_lossy()
                                .eq_ignore_ascii_case(&info.path.to_string_lossy())
                        }
                    }) {
                        let mut source = Source::new(info, size);
                        source.approval = Some(approval);
                        sources.push(source);
                    }
                }
                ScanEvent::Progress(done, total) => self.scan_progress = (done, total),
                ScanEvent::Failed(reason) => {
                    self.scan_failures += 1;
                    self.first_scan_issue.get_or_insert(reason);
                }
                ScanEvent::Done => {
                    self.scan = None;
                    if let Some((root, sources)) = self.staged_scan.take() {
                        if self.scan_cancel.load(Ordering::Acquire) || sources.is_empty() {
                            let reason = if self.scan_cancel.load(Ordering::Acquire) {
                                "Scan cancelled."
                            } else {
                                self.first_scan_issue
                                    .as_deref()
                                    .unwrap_or("No selected videos could be opened.")
                            };
                            self.error = Some(format!(
                                "Previously discovered videos have been kept. {reason}"
                            ));
                            continue;
                        }
                        self.source_generation = self.source_generation.wrapping_add(1);
                        self.candidates.clear();
                        self.candidate_context = None;
                        if let Some(task) = &self.provider_task {
                            task.cancel.store(true, Ordering::Release);
                        }
                        if let Some(task) = &self.silence_task {
                            task.cancel.store(true, Ordering::Release);
                        }
                        self.scanned_root = Some(root);
                        self.sources = sources;
                        self.selected = None;
                        self.explicit_scanned = true;
                    }
                    self.status = Some(match &self.first_scan_issue {
                        Some(reason) => format!(
                            "Videos available: {} · Skipped: {}. First issue: {reason}",
                            self.sources.len(),
                            self.scan_failures
                        ),
                        None => format!("Videos available: {}", self.sources.len()),
                    });
                    if self.selected.is_none() && !self.sources.is_empty() {
                        self.select(0);
                    }
                }
            }
        }
        if scan_disconnected && self.scan.is_some() {
            self.scan = None;
            self.staged_scan = None;
            self.error=Some("The source scan ended unexpectedly. Discovered items are retained; scan again to finish discovery.".into());
        }
        for event in self.controller.poll() {
            let message = match &event {
                engine::MediaEvent::JobStarted { index, total } => {
                    self.queue_revision = self.queue_revision.wrapping_add(1);
                    Some(format!("Media Tools: processing {} of {total}.", index + 1))
                }
                engine::MediaEvent::Progress { stage, .. } if *stage != self.stage => {
                    Some(format!("Media Tools: {stage}"))
                }
                engine::MediaEvent::JobComplete { index, bytes, .. } => Some(format!(
                    "Media Tools: item {} verified, {bytes} output bytes.",
                    index + 1
                )),
                engine::MediaEvent::JobFailed { index, message } => {
                    self.queue_revision = self.queue_revision.wrapping_add(1);
                    Some(format!("Media Tools: item {} failed: {message}", index + 1))
                }
                engine::MediaEvent::QueueFailed { message } => {
                    Some(format!("Media Tools: {message}"))
                }
                engine::MediaEvent::Finished {
                    completed,
                    failed,
                    stopped,
                } => Some(format!(
                    "Media Tools: {completed} complete, {failed} failed, stopped: {stopped}."
                )),
                _ => None,
            };
            if let Some(message) = message {
                if self.dock_logs.len() >= 1000 {
                    self.dock_logs.pop_front();
                }
                self.dock_logs.push_back(message);
            }
            match event {
                engine::MediaEvent::JobStarted { index, total } => {
                    self.source_check = None;
                    self.stage = format!("Processing {} of {total}", index + 1);
                    if let Some(row) = self
                        .running_rows
                        .get(index)
                        .and_then(|i| self.queue.get_mut(*i))
                    {
                        row.status = "Processing".into();
                    }
                }
                engine::MediaEvent::Progress {
                    index,
                    total,
                    fraction,
                    eta_seconds,
                    eta_lower_seconds,
                    eta_upper_seconds,
                    eta_confidence,
                    stage,
                    source_check,
                    ..
                } => {
                    self.progress = (index as f32 + fraction) / total.max(1) as f32;
                    self.eta = eta_seconds;
                    self.eta_range = eta_lower_seconds.zip(eta_upper_seconds);
                    self.last_progress = Some(Instant::now());
                    self.stage = if eta_confidence == Some("Low") && self.eta.is_some() {
                        format!("{stage} · Rough estimate")
                    } else {
                        stage
                    };
                    self.source_check = source_check;
                }
                engine::MediaEvent::JobComplete {
                    index,
                    output,
                    bytes,
                } => {
                    if self
                        .running_rows
                        .get(index)
                        .and_then(|i| self.queue.get(*i))
                        .is_some_and(|r| r.job.output == output)
                    {
                        self.complete_running_row(index, bytes);
                    } else {
                        self.queue_fatal_failure = true;
                        self.error=Some("The completed output does not match the queued operation. Check the job report.".into());
                    }
                }
                engine::MediaEvent::TrackCopyVerified { index, pair } => {
                    if let Some(row) = self
                        .running_rows
                        .get(index)
                        .and_then(|index| self.queue.get_mut(*index))
                    {
                        row.track_return = Some(pair);
                    }
                }
                engine::MediaEvent::JobFailed { index, message } => {
                    if let Some(row) = self
                        .running_rows
                        .get(index)
                        .and_then(|i| self.queue.get_mut(*i))
                    {
                        row.status = format!("Failed · {message}");
                    }
                }
                engine::MediaEvent::QueueFailed { message } => {
                    self.queue_fatal_failure = true;
                    self.controller.stop();
                    self.error = Some(message);
                    self.completion = Some(false);
                    self.paused = false;
                    self.eta = None;
                    self.eta_range = None;
                    self.source_check = None;
                }
                engine::MediaEvent::Finished {
                    completed,
                    failed,
                    stopped,
                } => self.finish_queue(completed, failed, stopped),
            }
        }
        for event in self.preview.poll() {
            if event.generation != self.preview_generation {
                continue;
            }
            self.preview_pending = false;
            self.prune_preview_assets = true;
            match event.result {
                Ok(frame) => match image::load_from_memory(&frame.png) {
                    Ok(image) => {
                        let rgba = image.into_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        self.preview_texture = Some(ctx.load_texture(
                            "media-tool-preview",
                            egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
                            egui::TextureOptions::LINEAR,
                        ));
                        if !self.playing {
                            self.position = frame.seconds;
                        }
                    }
                    Err(_) => self.error = Some("The preview image could not be decoded.".into()),
                },
                Err(error) => {
                    self.error = Some(error);
                    self.playing = false;
                    self.audio.stop();
                }
            }
        }
        match self.step_task.as_ref().map(|step| {
            (
                step.receiver.try_recv(),
                step.cancel.load(Ordering::Acquire),
            )
        }) {
            Some((Ok(result), cancelled)) => {
                self.step_task = None;
                if !cancelled && self.preview_allowed() {
                    match result {
                        Ok(position) => {
                            self.position = position;
                            self.request_preview();
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            Some((Err(TryRecvError::Disconnected), cancelled)) => {
                self.step_task = None;
                if !cancelled {
                    self.error = Some("Frame stepping ended unexpectedly. Try again.".into());
                }
            }
            _ => {}
        }
        match self
            .silence_task
            .as_ref()
            .map(|task| task.receiver.try_recv())
        {
            Some(Ok(result)) => {
                let task = self.silence_task.take().expect("polled silence task");
                if task.cancel.load(Ordering::Acquire) {
                    self.status = Some(
                        "Silence analysis stopped; existing removal ranges were retained.".into(),
                    );
                } else {
                    match result {
                        Ok(ranges) => {
                            let target = if task.generation == self.source_generation {
                                self.sources.iter().position(|source| {
                                    source.info.path == task.source_path
                                        && source_identity(&source.info.path) == task.source_key
                                })
                            } else {
                                None
                            };
                            if let Some(index) = target {
                                self.status = Some(
                                    self.sources[index]
                                        .receive_silence(task.cuts_snapshot, &ranges),
                                );
                            } else {
                                self.status=Some("Silence suggestions were discarded because their source changed.".into());
                            }
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                let task = self.silence_task.take().expect("disconnected silence task");
                if !task.cancel.load(Ordering::Acquire) {
                    self.error=Some("Silence analysis ended unexpectedly. Existing removal ranges were retained.".into());
                }
            }
            _ => {}
        }
        match self
            .provider_task
            .as_ref()
            .map(|task| task.receiver.try_recv())
        {
            Some(Ok(event)) => {
                let task = self.provider_task.take().expect("polled provider task");
                if task.cancel.load(Ordering::Acquire) {
                    self.status =
                        Some("Provider request stopped; its results were discarded.".into());
                } else {
                    self.finish_provider(task.context, event);
                }
            }
            Some(Err(TryRecvError::Disconnected)) => {
                let task = self
                    .provider_task
                    .take()
                    .expect("disconnected provider task");
                if !task.cancel.load(Ordering::Acquire) {
                    self.error=Some("The provider task ended unexpectedly. Existing subtitle drafts were retained.".into());
                }
            }
            _ => {}
        }
        if !self.draft_save_suppressed {
            self.editor.poll_autosave();
        }
        self.sync_document();
        if let Some(due) = self.refresh_preview_after {
            if self.tool != Tool::Tracks
                || self.subtitle_tab != SubtitleTab::Editor
                || !self.preview_styled
            {
                self.refresh_preview_after = None;
            } else if Instant::now() >= due
                && !self.preview_pending
                && self.preview.is_idle()
                && !self.playing
            {
                self.request_preview();
            } else {
                ctx.request_repaint_after(
                    due.saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(30)),
                );
            }
        }
        if self.prune_preview_assets && self.preview.is_idle() {
            self.clean_assets();
            self.prune_preview_assets = false;
        }
        if self.playing {
            let now = Instant::now();
            if let Some(clock) = self.play_clock.replace(now) {
                if let Some(position) = self.audio.position() {
                    self.position = position;
                } else if !self.audio.is_playing() {
                    self.position += now.duration_since(clock).as_secs_f64() * self.playback_speed;
                }
            }
            if let Some(error) = self.audio.take_error() {
                self.stop_preview();
                self.error = Some(error);
                return;
            }
            if let Some(index) = self.selected {
                let duration = self.sources[index].info.duration;
                if self.tool == Tool::Trim
                    && self.skip_removed
                    && let Ok(cuts) = parse_cuts(&self.sources[index].cuts)
                {
                    for cut in cuts {
                        if self.position >= cut.start && self.position < cut.end {
                            self.position = cut.end;
                            self.refresh_preview_audio();
                        }
                    }
                }
                let end = self
                    .preview_range
                    .map(|(_, end)| end.min(duration))
                    .unwrap_or(duration);
                match self.audio.end_state(end, self.muted) {
                    crate::playback::AudioEndState::Complete => self.position = end,
                    crate::playback::AudioEndState::Short => {
                        self.stop_preview();
                        self.request_preview();
                        self.error=Some("Audio ended before this preview range. Playback stopped to keep sound and pictures synchronised.".into());
                        return;
                    }
                    crate::playback::AudioEndState::Unchanged => {}
                }
                if self.position >= end - 0.025 {
                    if self.repeat_preview {
                        if let Some((start, _)) = self.preview_range {
                            self.position = start;
                            self.refresh_preview_audio();
                            self.request_preview();
                        }
                    } else {
                        self.position = end;
                        self.stop_preview();
                        self.request_preview();
                    }
                }
            }
            if !self.preview_pending && self.last_preview.elapsed() > Duration::from_millis(90) {
                self.request_preview();
            }
            ctx.request_repaint_after(Duration::from_millis(25));
        }
    }
    fn finish_provider(&mut self, context: SourceTaskContext, event: ProviderEvent) {
        let Some(index) = self.context_source(&context) else {
            self.status =
                Some("Provider results were discarded because their source changed.".into());
            return;
        };
        match event {
            ProviderEvent::Search(result) => match result {
                Ok(candidates) => {
                    if self.context_is_selected(&context) && context.provider_id == self.provider_id
                    {
                        self.status = Some(format!(
                            "{} subtitle matches found. Review the release and timing.",
                            candidates.len()
                        ));
                        self.candidates = candidates;
                        self.candidate_context = Some(context);
                    } else {
                        self.status=Some("Search results were discarded because the selected video or provider changed.".into());
                    }
                }
                Err(error) => self.error = Some(error),
            },
            ProviderEvent::Download(result) => match result {
                Ok(download) => {
                    let format = if download.extension.eq_ignore_ascii_case("ass") {
                        SubtitleFormat::Ass
                    } else {
                        SubtitleFormat::Srt
                    };
                    match std::str::from_utf8(&download.bytes)
                        .map_err(|_| "The subtitle is not supported UTF-8 text.".to_string())
                        .and_then(|text| SubtitleDocument::import_text(text, format))
                    {
                        Ok(mut doc) => {
                            doc.language = context.language.clone();
                            let review_now = self.context_is_selected(&context)
                                && self.editor.revision == context.editor_revision
                                // Typed timing buffers are edits even before they
                                // become a committed document revision.
                                && !self.editor.has_pending_timing();
                            self.sync_document();
                            let added_index = self.sources[index].added.len();
                            self.sources[index].added.push(AddedSubtitle {
                                draft: None,
                                document: doc.clone(),
                                keep: true,
                            });
                            if review_now && !self.open_track(index, Some(added_index)) {
                                self.sources[index].added[added_index].keep = false;
                                self.status = None;
                                self.error = Some(format!(
                                    "Could not open the new subtitle. {} Your current draft is still open. The new track is unchecked. Use Edit under Discovered Tracks to review it.",
                                    self.editor
                                        .error
                                        .as_deref()
                                        .unwrap_or("Check the current draft.")
                                ));
                                return;
                            }
                            if review_now {
                                self.sources[index].active_subtitle = Some(added_index);
                                self.editor_revision = self.editor.revision;
                                self.staged_revision = None;
                                self.subtitle_tab = SubtitleTab::Editor;
                            }
                            self.status=Some(if review_now{"Subtitle added as a separate track. Check its timing in the preview."}else{"Subtitle added to the original selected video. The current draft was retained; use its Edit control to review the new track."}.into());
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Err(error) => self.error = Some(error),
            },
            ProviderEvent::Connection(result) => match result {
                Ok(message) => self.status = Some(message),
                Err(error) => self.error = Some(error),
            },
        }
    }
    fn temp_root(&mut self) -> Result<PathBuf, String> {
        if let Some(root) = &self.session_root {
            return Ok(root.clone());
        }
        if !self.work_root.is_absolute() {
            return Err("Choose an absolute Job Storage Location first.".into());
        }
        let root = self.work_root.join("media-tool-jobs").join(format!(
            "ui-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        self.session_root = Some(root.clone());
        Ok(root)
    }
    fn stage_document(
        &mut self,
        doc: &SubtitleDocument,
        format: SubtitleFormat,
    ) -> Result<PathBuf, String> {
        let root = self.temp_root()?;
        let path = doc.stage_track(&root, format)?;
        self.owned_assets.push(path.clone());
        Ok(path)
    }
    fn request_preview(&mut self) {
        self.refresh_preview_after = None;
        if !self.preview_allowed() {
            return;
        }
        let Some(index) = self.selected else {
            return;
        };
        let input = self.sources[index].info.path.clone();
        let subtitle = if self.preview_styled && !self.editor.document.cues.is_empty() {
            if self.staged_revision != Some(self.editor.revision) {
                let doc = self.editor.document.clone();
                match self.stage_document(&doc, SubtitleFormat::Ass) {
                    Ok(path) => {
                        self.staged_subtitle = Some(path);
                        self.staged_revision = Some(self.editor.revision);
                    }
                    Err(error) => {
                        self.error = Some(error);
                        return;
                    }
                }
            }
            self.staged_subtitle.clone()
        } else {
            None
        };
        match self
            .preview
            .request(input, self.position, subtitle, 960, 540)
        {
            Ok(generation) => {
                self.preview_generation = generation;
                self.preview_pending = true;
                self.last_preview = Instant::now();
            }
            Err(error) => self.error = Some(error),
        }
    }
    fn step(&mut self, frames: i32) {
        if self.step_task.is_some() || !self.preview_allowed() {
            return;
        }
        let Some(index) = self.selected else {
            return;
        };
        self.stop_preview();
        let path = self.sources[index].info.path.clone();
        let position = self.position;
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        match std::thread::Builder::new()
            .name("media-frame-step".into())
            .spawn(move || {
                let _ = tx.send(engine::step_frame_cancellable(
                    &path,
                    position,
                    frames,
                    &worker_cancel,
                ));
            }) {
            Ok(_) => {
                self.step_task = Some(FrameStep {
                    receiver: rx,
                    cancel,
                })
            }
            Err(error) => self.error = Some(format!("Could not start frame stepping. {error}")),
        }
    }
    fn preview_ui(&mut self, ui: &mut egui::Ui, styled: bool) {
        self.preview_styled = styled;
        if !self.preview_allowed() {
            ui.weak("Preview is available when the active operation finishes.");
            return;
        }
        if !styled {
            self.refresh_preview_after = None;
        }
        let Some(index) = self.selected else {
            ui.label("Choose a discovered video to preview.");
            return;
        };
        if let Some(first_stream_omitted) = preview_scope_notice(&self.sources[index]) {
            ui.weak("Source preview uses the first video stream. Keep choices do not change this preview. Review the generated output separately.");
            if first_stream_omitted && self.tool == Tool::Tracks {
                ui.colored_label(
                    crate::themes::current(ui.ctx()).warning,
                    "The first source video stream shown in preview is not kept in the output.",
                );
            }
        }
        let duration = self.sources[index].info.duration;
        let width = ui.available_width();
        let height = preview_height(width, ui.ctx().content_rect().height());
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::click());
        ui.painter()
            .rect_filled(rect, 6.0, crate::themes::current(ui.ctx()).background);
        if let Some(texture) = &self.preview_texture {
            let scale =
                (rect.width() / texture.size_vec2().x).min(rect.height() / texture.size_vec2().y);
            let target = egui::Rect::from_center_size(rect.center(), texture.size_vec2() * scale);
            ui.painter().image(
                texture.id(),
                target,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Load Preview",
                egui::FontId::proportional(16.0),
                crate::themes::current(ui.ctx()).muted,
            );
            if response.clicked() {
                self.request_preview();
            }
        }
        if response.hovered() && self.wheel_scrub {
            let wheel = ui.input_mut(|input| {
                let delta = input.raw_scroll_delta.y;
                input.raw_scroll_delta = Vec2::ZERO;
                input.smooth_scroll_delta = Vec2::ZERO;
                delta
            });
            self.wheel_accumulator += wheel;
            if self.wheel_accumulator.abs() >= 40.0 && self.step_task.is_none() {
                let direction = self.wheel_accumulator.signum();
                self.wheel_accumulator -= direction * 40.0;
                let modifiers = ui.input(|i| i.modifiers);
                self.step(if direction < 0.0 {
                    frame_amount(modifiers, self.frame_step)
                } else {
                    -frame_amount(modifiers, self.frame_step)
                });
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(if self.playing { "Pause" } else { "Play" })
                .clicked()
            {
                if self.playing {
                    self.stop_preview();
                    self.request_preview();
                } else {
                    if let Some((start, end)) = self.preview_range {
                        if self.position < start || self.position >= end {
                            self.position = start;
                        }
                    } else if self.position >= duration {
                        self.position = 0.0;
                    }
                    self.playing = true;
                    self.play_clock = Some(Instant::now());
                    self.request_preview();
                    self.refresh_preview_audio();
                }
            }
            if ui
                .button("Back")
                .on_hover_text("Selected step; Ctrl/Command: 5 frames, Shift: 10, Alt/Option: 100.")
                .clicked()
            {
                self.step(-frame_amount(ui.input(|i| i.modifiers), self.frame_step));
            }
            if ui
                .button("Forward")
                .on_hover_text("Selected step; Ctrl/Command: 5 frames, Shift: 10, Alt/Option: 100.")
                .clicked()
            {
                self.step(frame_amount(ui.input(|i| i.modifiers), self.frame_step));
            }
            egui::ComboBox::from_id_salt("media-step")
                .selected_text(format!(
                    "{} {}",
                    self.frame_step,
                    if self.frame_step == 1 {
                        "Frame"
                    } else {
                        "Frames"
                    }
                ))
                .show_ui(ui, |ui| {
                    for step in [1, 5, 10, 100] {
                        ui.selectable_value(
                            &mut self.frame_step,
                            step,
                            format!("{step} {}", if step == 1 { "Frame" } else { "Frames" }),
                        );
                    }
                });
            ui.add(Checkbox::new(&mut self.wheel_scrub, "Wheel Scrub"));
            if ui.add(Checkbox::new(&mut self.muted, "Mute")).changed() {
                self.refresh_preview_audio();
            }
            if ui.button("Load Preview").clicked() {
                self.request_preview();
            }
        });
        ui.horizontal_wrapped(|ui|{
            ui.spacing_mut().slider_width=110.0;
            let previous=self.preview_audio_stream;
            let tracks=self.sources[index].tracks.iter().filter(|row|row.track.kind=="audio"&&(self.tool!=Tool::Tracks||row.keep)).map(|row|(row.track.index,format!("{} · {} · {}",row.track.index+1,row.track.language,row.track.codec))).collect::<Vec<_>>();
            egui::ComboBox::from_id_salt("media-preview-audio-track").selected_text(self.preview_audio_stream.and_then(|index|tracks.iter().find(|(track,_)|*track==index)).map(|(_,label)|label.as_str()).unwrap_or("Automatic Audio Track")).show_ui(ui,|ui|{
                ui.selectable_value(&mut self.preview_audio_stream,None,"Automatic Audio Track");
                for (track,label) in &tracks {ui.selectable_value(&mut self.preview_audio_stream,Some(*track),label);}
            }).response.on_hover_text("Choose sound for preview. This control does not change which audio tracks are retained in the output.");
            if previous!=self.preview_audio_stream {self.refresh_preview_audio();}
            if ui.add(egui::Slider::new(&mut self.preview_volume,0..=100).text("Volume").suffix("%")).changed() {self.audio.set_volume(if self.muted{0}else{self.preview_volume});}
            let before=self.playback_speed;
            egui::ComboBox::from_id_salt("media-playback-speed").selected_text(format!("{}×",self.playback_speed)).show_ui(ui,|ui|{for speed in [0.5,0.75,1.0,1.25,1.5,2.0] {ui.selectable_value(&mut self.playback_speed,speed,format!("{speed}×"));}});
            if before!=self.playback_speed {self.play_clock=Some(Instant::now());self.refresh_preview_audio();}
            let mut range_enabled=self.preview_range.is_some();
            if ui.add(Checkbox::new(&mut range_enabled,"Review Range")).changed() {self.preview_range=range_enabled.then_some((0.0,duration));self.repeat_preview=range_enabled;if self.playing {self.refresh_preview_audio();}}
            if let Some((mut start,mut end))=self.preview_range {
                if ui.button("Set Start Here").clicked(){start=self.position.min((end-0.1).max(0.0));self.preview_range=Some((start,end));}
                if ui.button("Set End Here").clicked()&&self.position>start+0.1 {end=self.position;self.preview_range=Some((start,end));if self.playing{self.refresh_preview_audio();}}
                ui.add(Checkbox::new(&mut self.repeat_preview,"Loop"));
                ui.label(format!("{} to {}",seconds_time(start),seconds_time(end)));
            }
        });
        let changed = ui
            .scope(|ui| {
                ui.spacing_mut().slider_width = ui.available_width();
                ui.add(
                    egui::Slider::new(&mut self.position, 0.0..=duration.max(0.001))
                        .show_value(false),
                )
                .changed()
            })
            .inner;
        ui.label(format!(
            "{} / {}",
            seconds_time(self.position),
            seconds_time(duration)
        ));
        if changed {
            self.stop_preview();
            self.request_preview();
        }
        if self.preview_pending {
            ui.horizontal(|ui| {
                crate::pixel_activity::show(ui);
                ui.label("Rendering Preview");
            });
        }
        if self.playing || self.preview_pending {
            ui.ctx().request_repaint_after(Duration::from_millis(25));
        }
    }
}

fn frame_amount(modifiers: egui::Modifiers, selected: i32) -> i32 {
    if modifiers.alt {
        100
    } else if modifiers.shift {
        10
    } else if modifiers.ctrl || modifiers.command {
        5
    } else {
        selected
    }
}
fn seconds_time(seconds: f64) -> String {
    format_timecode((seconds.max(0.0) * 1000.0).round() as u64)
}
fn source_check_fraction(check: &engine::SourceCheckProgress) -> f32 {
    if check.total_bytes == 0 {
        1.0
    } else {
        (check.completed_bytes as f64 / check.total_bytes as f64).clamp(0.0, 1.0) as f32
    }
}
fn source_check_ui(ui: &mut egui::Ui, check: &engine::SourceCheckProgress) {
    ui.label(if check.reused {
        "Source Contents Verified From Protected Read".into()
    } else {
        format!(
            "SHA-256 · {:.2} Of {:.2} GiB",
            check.completed_bytes as f64 / 1_073_741_824.0,
            check.total_bytes as f64 / 1_073_741_824.0
        )
    });
    crate::progress_ui::show(
        ui,
        source_check_fraction(check),
        ui.available_width().max(100.0),
        12.0,
    );
}
fn parse_cuts(rows: &[CutEditor; 4]) -> Result<Vec<engine::CutRange>, String> {
    rows.iter()
        .filter(|r| r.enabled)
        .map(|r| {
            let start = parse_timecode(&r.start)? as f64 / 1000.0;
            let end = parse_timecode(&r.end)? as f64 / 1000.0;
            if end <= start {
                return Err("Each removal must end after it starts.".into());
            }
            Ok(engine::CutRange { start, end })
        })
        .collect()
}

// Apply the reviewed existing-track order into the target's existing-track
// slots. Target-added subtitles retain their own relative order and positions;
// an added subtitle belonging to the template is never copied to another video.
fn map_subtitle_order(
    template: &[engine::SubtitleTrackRef],
    mapping: &HashMap<u32, u32>,
    target: &[engine::SubtitleTrackRef],
    tracks: &[TrackChoice],
    added_count: usize,
) -> (Vec<engine::SubtitleTrackRef>, bool) {
    use engine::SubtitleTrackRef as Ref;
    let valid = tracks
        .iter()
        .filter(|row| row.track.kind == "subtitle")
        .map(|row| row.track.index)
        .collect::<HashSet<_>>();
    let mut existing = HashSet::new();
    let mut added = HashSet::new();
    let mut slots = Vec::new();
    let mut uncertain = false;
    for reference in target {
        match reference {
            Ref::Existing(stream) if valid.contains(stream) && existing.insert(*stream) => {
                slots.push(reference.clone())
            }
            Ref::Added(index) if *index < added_count && added.insert(*index) => {
                slots.push(reference.clone())
            }
            _ => uncertain = true,
        }
    }
    for row in tracks.iter().filter(|row| row.track.kind == "subtitle") {
        if existing.insert(row.track.index) {
            slots.push(Ref::Existing(row.track.index));
        }
    }
    for index in 0..added_count {
        if added.insert(index) {
            slots.push(Ref::Added(index));
        }
    }
    let mut used = HashSet::new();
    let mut order = Vec::new();
    for reference in template {
        if let Ref::Existing(stream) = reference {
            match mapping
                .get(stream)
                .copied()
                .filter(|mapped| valid.contains(mapped))
            {
                Some(mapped) if used.insert(mapped) => order.push(mapped),
                Some(_) => uncertain = true,
                None => uncertain = true,
            }
        }
    }
    for reference in &slots {
        if let Ref::Existing(stream) = reference
            && used.insert(*stream)
        {
            order.push(*stream);
        }
    }
    let mut order = order.into_iter();
    let result = slots
        .into_iter()
        .map(|reference| match reference {
            Ref::Existing(stream) => Ref::Existing(order.next().unwrap_or(stream)),
            added => added,
        })
        .collect();
    (result, uncertain)
}

fn has_unfinished_subtitle_cues(document: &SubtitleDocument) -> bool {
    let preserve_imported = document.imported_ass.is_some() && !document.replace_imported_styles;
    document.cues.iter().any(|cue| {
        cue.text.trim().is_empty()
            && !(preserve_imported
                && cue.ass.as_ref().is_some_and(|raw| {
                    raw.original_plain_text == cue.text && !raw.raw_text.trim().is_empty()
                }))
    })
}

#[derive(Default)]
struct EncodingControlsProbe {
    header_enabled: bool,
    help_enabled: Vec<bool>,
    values_enabled: Vec<bool>,
    quality_target: Option<(egui::Id, egui::Rect)>,
}

fn encoding_controls(
    ui: &mut egui::Ui,
    settings: &mut Settings,
    enabled: bool,
) -> EncodingControlsProbe {
    // Sliders can normalise an out-of-range value even without user input.
    // Render a copy while locked so inspecting settings cannot change them.
    let mut locked = (!enabled).then(|| settings.clone());
    let settings = locked.as_mut().unwrap_or(settings);
    let mut probe = EncodingControlsProbe::default();
    let open = ui
        .ctx()
        .data(|data| data.get_temp::<bool>(egui::Id::new("media-encoding-probe-open")))
        .unwrap_or(false);
    let header=egui::CollapsingHeader::new("Video Encoding").default_open(open).show(ui,|ui|{
        probe.help_enabled.push(crate::ui_help::label(ui,"media-codec-help","Codec","H.264 has the widest playback support. HEVC is usually more efficient. AV1 can save more space but needs newer players and may be much slower on the CPU.").enabled());
        let codec=ui.add_enabled_ui(enabled,|ui|egui::ComboBox::from_id_salt("media-codec").selected_text(match settings.advanced_encoding.video_codec.as_str(){"h264"=>"H.264","av1"=>"AV1",_=>"HEVC"}).show_ui(ui,|ui|{
            for (key,label) in [("h264","H.264"),("hevc","HEVC"),("av1","AV1")] {ui.selectable_value(&mut settings.advanced_encoding.video_codec,key.into(),label);}
        })).inner.response;
        probe.values_enabled.push(codec.enabled());
        probe.help_enabled.push(crate::ui_help::label(ui,"media-encoder-help","Encoder","CPU encoding usually favours compression efficiency. GPU encoding is normally faster but may need more space at comparable quality. Hardware and driver support are tested before processing.").enabled());
        let encoder=ui.add_enabled_ui(enabled,|ui|egui::ComboBox::from_id_salt("media-encoder").selected_text(match settings.encoder.as_str(){"nvidia"=>"NVIDIA GPU · NVENC","intel"=>"Intel GPU · Quick Sync","amd"=>"AMD GPU · AMF",_=>"CPU · Software"}).show_ui(ui,|ui|{
            for (key,label) in [("cpu","CPU · Software"),("nvidia","NVIDIA GPU · NVENC"),("intel","Intel GPU · Quick Sync"),("amd","AMD GPU · AMF")] {ui.selectable_value(&mut settings.encoder,key.into(),label);}
        })).inner.response;
        probe.values_enabled.push(encoder.enabled());
        if settings.advanced_encoding.rate_control=="quality" {
            let gpu=settings.encoder!="cpu";
            probe.help_enabled.push(crate::ui_help::label(ui,"media-quality-help",if gpu {"Quality (CQ)"}else{"Quality (CRF)"},"Lower values retain more detail and usually produce larger output. Quality targets differ between codecs and CPU/GPU encoders; the numbers are not comparable.").enabled());
            let value=if gpu {&mut settings.gpu_quality}else{&mut settings.crf};
            let quality=ui.add_enabled(enabled,egui::Slider::new(value,if gpu {1..=51}else{18..=28}).clamping(egui::SliderClamping::Edits).show_value(true));
            probe.values_enabled.push(quality.enabled());probe.quality_target=Some((quality.id,quality.rect));
        } else {
            probe.help_enabled.push(crate::ui_help::label(ui,"media-bitrate-help","Video Bitrate","Average video bitrate target. Audio, subtitles and container overhead add to the final size.").enabled());
            let bitrate=ui.add_enabled(enabled,egui::DragValue::new(&mut settings.advanced_encoding.video_bitrate_kbps).range(100..=200_000).suffix(" kbit/s"));probe.values_enabled.push(bitrate.enabled());
        }
        if settings.encoder=="nvidia" {
            probe.help_enabled.push(crate::ui_help::label(ui,"media-effort-help","Effort","Higher effort uses more encoding work. It does not change playback speed.").enabled());
            let mut effort=settings.gpu_preset.strip_prefix('p').and_then(|s|s.parse::<u8>().ok()).unwrap_or(6);
            let control=ui.add_enabled(enabled,egui::Slider::new(&mut effort,1..=7));probe.values_enabled.push(control.enabled());
            if control.changed() && enabled {settings.gpu_preset=format!("p{effort}");}
        } else if settings.encoder=="cpu" {
            probe.help_enabled.push(crate::ui_help::label(ui,"media-preset-help","Speed","Slower presets spend more encoding time to improve compression efficiency. Picture quality is selected separately.").enabled());
            let speed=ui.add_enabled_ui(enabled,|ui|egui::ComboBox::from_id_salt("media-cpu-speed").selected_text(&settings.preset).show_ui(ui,|ui|{for preset in ["veryfast","fast","medium","slow","slower"]{ui.selectable_value(&mut settings.preset,preset.into(),preset);}})).inner.response;
            probe.values_enabled.push(speed.enabled());
        } else {ui.weak("Speed: Automatic").on_hover_text("The hardware driver's default effort is used for this encoder.");}
        probe.help_enabled.push(crate::ui_help::label(ui,"media-resolution-help","Resolution","Resolution is a maximum. Smaller videos retain their dimensions and are never enlarged.").enabled());
        let resolution=ui.add_enabled_ui(enabled,|ui|egui::ComboBox::from_id_salt("media-resolution").selected_text(if settings.max_height==0{"Original Resolution".into()}else{format!("{}p Maximum",settings.max_height)}).show_ui(ui,|ui|{ui.selectable_value(&mut settings.max_height,0,"Original Resolution");for height in [2160,1440,1080,720,480]{ui.selectable_value(&mut settings.max_height,height,format!("{height}p Maximum"));}})).inner.response;
        probe.values_enabled.push(resolution.enabled());
        probe.help_enabled.push(crate::ui_help::label(ui,"media-frame-rate-help","Frame Rate","Keep Original preserves the source frame rate. A maximum reduces faster progressive video without increasing slower sources.").enabled());
        let rate=ui.add_enabled_ui(enabled,|ui|egui::ComboBox::from_id_salt("media-frame-rate").selected_text(crate::model::frame_rate_label(&settings.max_frame_rate)).show_ui(ui,|ui|{
            for &(key,label) in crate::model::FRAME_RATE_OPTIONS {ui.selectable_value(&mut settings.max_frame_rate,key.into(),label);}
        })).inner.response;probe.values_enabled.push(rate.enabled());
        egui::CollapsingHeader::new("Advanced Encoding").id_salt("media-advanced-encoding").show(ui,|ui|{ui.add_enabled_ui(enabled,|ui|{
            egui::ComboBox::from_id_salt("media-rate-mode").selected_text(if settings.advanced_encoding.rate_control=="bitrate" {"Average Bitrate"}else{"Constant Quality (Recommended)"}).show_ui(ui,|ui|{
                ui.selectable_value(&mut settings.advanced_encoding.rate_control,"quality".into(),"Constant Quality (Recommended)");ui.selectable_value(&mut settings.advanced_encoding.rate_control,"bitrate".into(),"Average Bitrate");
            });
            let two_pass=settings.encoder=="cpu"&&settings.advanced_encoding.video_codec=="h264"&&settings.advanced_encoding.rate_control=="bitrate";
            ui.add_enabled(two_pass,Checkbox::new(&mut settings.advanced_encoding.multipass,"Two-pass Encoding")).on_hover_text("CPU H.264 with average bitrate only. Adds an analysis pass to improve bitrate distribution.");
            if !two_pass {settings.advanced_encoding.multipass=false;}
            egui::ComboBox::from_id_salt("media-audio-mode").selected_text(match settings.advanced_encoding.audio_mode.as_str(){"aac"=>"Audio: AAC","opus"=>"Audio: Opus",_=>"Audio: Passthrough"}).show_ui(ui,|ui|{
                for (key,label) in [("copy","Audio: Passthrough"),("aac","Audio: AAC"),("opus","Audio: Opus")] {ui.selectable_value(&mut settings.advanced_encoding.audio_mode,key.into(),label);}
            }).response.on_hover_text("Passthrough retains the original audio without quality loss. AAC favours compatibility. Opus favours efficiency and needs a compatible container/player.");
            if settings.advanced_encoding.audio_mode=="copy" {settings.advanced_encoding.audio_channels="original".into();}else {
                ui.horizontal_wrapped(|ui|{ui.label("Audio Bitrate");ui.add(egui::DragValue::new(&mut settings.advanced_encoding.audio_bitrate_kbps).range(32..=512).suffix(" kbit/s"));});
                egui::ComboBox::from_id_salt("media-audio-channels").selected_text(match settings.advanced_encoding.audio_channels.as_str(){"stereo"=>"Stereo","mono"=>"Mono",_=>"Keep Channels"}).show_ui(ui,|ui|{
                    for (key,label) in [("original","Keep Channels"),("stereo","Stereo"),("mono","Mono")] {ui.selectable_value(&mut settings.advanced_encoding.audio_channels,key.into(),label);}
                });
            }
            egui::CollapsingHeader::new("Picture Adjustments").id_salt("media-picture-adjustments").show(ui,|ui|{
                egui::Grid::new("media-crop-grid").num_columns(2).show(ui,|ui|{
                    for (label,value) in [("Crop Top",&mut settings.advanced_encoding.crop_top),("Crop Bottom",&mut settings.advanced_encoding.crop_bottom),("Crop Left",&mut settings.advanced_encoding.crop_left),("Crop Right",&mut settings.advanced_encoding.crop_right)] {
                        ui.label(label);ui.add(egui::DragValue::new(value).range(0..=8192).speed(2).suffix(" px")).on_hover_text("Even pixels only. Dimensions are checked before processing.");ui.end_row();
                    }
                });
                ui.add(Checkbox::new(&mut settings.advanced_encoding.deinterlace,"Deinterlace")).on_hover_text("Enable for interlaced footage only. Unnecessary filtering can soften progressive video.");
                egui::ComboBox::from_id_salt("media-denoise").selected_text(match settings.advanced_encoding.denoise.as_str(){"light"=>"Noise Reduction: Light","medium"=>"Noise Reduction: Medium",_=>"Noise Reduction: Off"}).show_ui(ui,|ui|{
                    for (key,label) in [("none","Noise Reduction: Off"),("light","Noise Reduction: Light"),("medium","Noise Reduction: Medium")] {ui.selectable_value(&mut settings.advanced_encoding.denoise,key.into(),label);}
                }).response.on_hover_text("Noise reduction may improve compression but can remove fine detail and grain.");
            });
        });});
        if enabled && (settings.encoder!="cpu"||settings.advanced_encoding.video_codec!="h264"||settings.advanced_encoding.rate_control!="bitrate") {settings.advanced_encoding.multipass=false;}
        if let Err(error)=settings.validate_encoding(){ui.colored_label(ui.visuals().warn_fg_color,error);}
    });
    probe.header_enabled = header.header_response.enabled();
    probe
}

// Only the explicit self-test entry point calls these hooks. All inputs are
// generated fixtures in an isolated root; no provider or power action is run.
impl MediaToolsUi {
    pub fn gui_test_load(
        &mut self,
        fixture: &[PathBuf],
        settings: &Settings,
    ) -> Result<(), String> {
        if fixture.len() < 2 {
            return Err("The native verification fixture is incomplete.".into());
        }
        self.work_root = PathBuf::from(&settings.work);
        self.reserve_bytes = 0;
        self.scanned_root = Some(PathBuf::from(&settings.source));
        self.muted = true;
        self.sources.push(Source::new(
            engine::probe(&fixture[0])?,
            std::fs::metadata(&fixture[0]).map(|m| m.len()).unwrap_or(0),
        ));
        self.sources
            .last_mut()
            .expect("generated source added")
            .approval = Some(engine::input_stamp(&fixture[0])?);
        self.select(0);
        let document = SubtitleDocument::import_path(&fixture[1])?;
        if !self.editor.replace_document(document.clone()) {
            return Err("The generated subtitle could not be loaded.".into());
        }
        self.sources[0].added.push(AddedSubtitle {
            draft: None,
            document,
            keep: true,
        });
        self.sources[0].active_subtitle = Some(0);
        self.editor_revision = self.editor.revision;
        Ok(())
    }
    pub fn gui_test_action(
        &mut self,
        action: crate::media_gui_test::MediaGuiAction,
        settings: &Settings,
    ) -> Result<(), String> {
        use crate::media_gui_test::MediaGuiAction as A;
        match action {
            A::ShowTracks => {
                self.tool = Tool::Tracks;
                self.subtitle_tab = SubtitleTab::Tracks;
            }
            A::ShowEditor => self.show_editor(),
            A::PreviewSubtitle => {
                self.show_editor();
                self.position = 0.7;
                self.preview_styled = true;
                self.request_preview();
            }
            A::ShowTrim => {
                self.stop_preview();
                self.tool = Tool::Trim;
                self.preview_styled = false;
                self.preview_texture = None;
                self.position = 0.8;
                self.request_preview();
            }
            A::StepForward => self.step(1),
            A::ShowAudio => {
                self.stop_preview();
                self.tool = Tool::Audio;
            }
            A::ShowMerge => {
                self.stop_preview();
                self.tool = Tool::Merge;
            }
            A::StopPreview => self.stop_preview(),
            action @ (A::QueueReviewedTracks | A::CancelQueuePreparation) => {
                self.stop_preview();
                self.tool = Tool::Tracks;
                self.subtitle_tab = SubtitleTab::Tracks;
                self.editor.output = SubtitleOutput::Both;
                self.output_container = "mkv".into();
                let source = self
                    .sources
                    .first_mut()
                    .ok_or("Generated source is missing.")?;
                let audio = source
                    .tracks
                    .iter()
                    .rfind(|r| r.track.kind == "audio")
                    .map(|r| r.track.index);
                let subtitle = source
                    .tracks
                    .iter()
                    .rfind(|r| r.track.kind == "subtitle")
                    .map(|r| r.track.index);
                for row in &mut source.tracks {
                    if row.track.kind == "audio" {
                        row.keep = Some(row.track.index) == audio;
                    }
                    if row.track.kind == "subtitle" {
                        row.keep = Some(row.track.index) == subtitle;
                    }
                }
                source.subtitle_order = vec![engine::SubtitleTrackRef::Added(0)];
                if let Some(stream) = subtitle {
                    source
                        .subtitle_order
                        .push(engine::SubtitleTrackRef::Existing(stream));
                }
                let jobs = self.build_jobs(settings)?;
                self.prepare_queue(jobs)?;
                if matches!(action, A::CancelQueuePreparation) {
                    self.stop();
                }
            }
            A::StartQueue => {
                self.stop_preview();
                self.running_rows = self
                    .queue
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.status == "Ready")
                    .map(|(i, _)| i)
                    .collect();
                self.work_generation = self.work_generation.wrapping_add(1);
                self.controller.start(
                    self.running_rows
                        .iter()
                        .map(|i| self.queue[*i].job.clone())
                        .collect(),
                )?;
                for i in &self.running_rows {
                    self.queue[*i].status = "Queued".into();
                }
            }
        }
        Ok(())
    }
    pub fn gui_test_state(&self) -> crate::media_gui_test::MediaGuiState {
        let source = self.selected.and_then(|i| self.sources.get(i));
        crate::media_gui_test::MediaGuiState {
            source_count: self.sources.len(),
            kept_audio: source
                .map(|s| {
                    s.tracks
                        .iter()
                        .filter(|r| r.keep && r.track.kind == "audio")
                        .count()
                })
                .unwrap_or(0),
            kept_subtitles: source
                .map(|s| {
                    s.tracks
                        .iter()
                        .filter(|r| r.keep && r.track.kind == "subtitle")
                        .count()
                })
                .unwrap_or(0),
            added_subtitles: source.map(|s| s.added.len()).unwrap_or(0),
            cue_count: self.editor.document.cues.len(),
            preview_ready: self.preview_texture.is_some(),
            preview_pending: self.preview_pending,
            position: self.position,
            queue_count: self.queue.len(),
            preparing: self.preparation.is_some(),
            approval_events: self.approval_events,
            preparation_cancellations: self.preparation_cancellations,
            approved_operations: self
                .queue
                .iter()
                .filter(|row| engine::has_complete_approval(&row.job))
                .count(),
            completed: self
                .queue
                .iter()
                .filter(|r| r.status.starts_with("Complete"))
                .count(),
            failed: self
                .queue
                .iter()
                .filter(|r| r.status.starts_with("Failed"))
                .count(),
            busy: self.is_busy(),
            has_error: self.error.is_some() || self.editor.error.is_some(),
        }
    }
}

fn operation_label(operation: &engine::Operation) -> &'static str {
    match operation {
        engine::Operation::Tracks { .. } => "Tracks & Subtitles",
        engine::Operation::ExtractAudio { .. } => "Extract Audio",
        engine::Operation::Merge { .. } => "Merge",
        engine::Operation::Trim { .. } => "Trim",
    }
}

fn validate_retained_track_types(tracks: &[TrackChoice]) -> Result<(), String> {
    let blocked = tracks
        .iter()
        .filter(|row| {
            row.keep
                && !matches!(
                    row.track.kind.as_str(),
                    "video" | "audio" | "subtitle" | "attachment"
                )
        })
        .map(|row| {
            format!(
                "stream {} ({}, {})",
                row.track.index, row.track.kind, row.track.codec
            )
        })
        .collect::<Vec<_>>();
    if blocked.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Cannot reliably preserve {}. In Tracks, explicitly uncheck these auxiliary tracks to create a copy without them, or retain the original without conversion. Nothing has been discarded.",
            blocked.join(", ")
        ))
    }
}

#[cfg(test)]
mod auxiliary_track_review_tests {
    #[test]
    fn unchecked_auxiliary_tracks_are_explicitly_omitted_and_kept_tracks_block() {
        let mut row = super::TrackChoice {
            track: super::engine::TrackInfo {
                index: 4,
                kind: "data".into(),
                codec: "bin_data".into(),
                language: "und".into(),
                title: String::new(),
                default: false,
                forced: false,
                channels: None,
            },
            keep: true,
            ordinal: 1,
        };
        assert!(
            super::validate_retained_track_types(&[row.clone()])
                .unwrap_err()
                .contains("stream 4")
        );
        row.keep = false;
        assert!(super::validate_retained_track_types(&[row.clone()]).is_ok());
        row.keep = true;
        row.track.kind = "unknown".into();
        assert!(super::validate_retained_track_types(&[row.clone()]).is_err());
        row.track.kind = "attachment".into();
        assert!(super::validate_retained_track_types(&[row]).is_ok());
    }
}

fn track_stream_caption(info: &engine::MediaInfo, track: &engine::TrackInfo) -> String {
    let cover_art = track.kind == "video"
        && !info
            .video_streams
            .iter()
            .any(|stream| stream["index"].as_u64() == Some(track.index as u64));
    format!(
        "{}{}",
        track.index,
        if cover_art { " · Cover Art" } else { "" }
    )
}
fn track_format_caption(info: &engine::MediaInfo, track: &engine::TrackInfo) -> String {
    let dimensions = info
        .video_streams
        .iter()
        .find(|stream| stream["index"].as_u64() == Some(track.index as u64))
        .and_then(|stream| Some((stream["width"].as_u64()?, stream["height"].as_u64()?)))
        .filter(|(width, height)| *width > 0 && *height > 0);
    if let Some((width, height)) = dimensions {
        format!("{} · {width}×{height}", track.codec)
    } else {
        format!(
            "{}{}",
            track.codec,
            track
                .channels
                .map(|channels| format!(" · {channels} ch"))
                .unwrap_or_default()
        )
    }
}

// Preview maps 0:v:0, which may be a picture track or attached cover art.
// Describe that source scope without claiming to preview the output selection.
fn preview_scope_notice(source: &Source) -> Option<bool> {
    let mut videos = source
        .info
        .tracks
        .iter()
        .filter(|track| track.kind == "video");
    let first = videos.next()?;
    videos.next()?;
    Some(
        source
            .tracks
            .iter()
            .find(|row| row.track.index == first.index)
            .is_some_and(|row| !row.keep),
    )
}

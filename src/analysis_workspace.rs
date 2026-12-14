// Language: en-GB
use super::*;
use crate::analysis_input::AnalysisInput;
use std::borrow::Cow;

#[cfg(test)]
#[path = "analysis_flow_tests.rs"]
mod analysis_flow_tests;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Quality {
    Crf(u8),
    Cq(u8),
    Bitrate(u32),
}

impl Quality {
    fn read(settings: &Settings) -> Self {
        if settings.advanced_encoding.rate_control == "bitrate" {
            Self::Bitrate(settings.advanced_encoding.video_bitrate_kbps)
        } else if settings.encoder == "cpu" {
            Self::Crf(settings.crf)
        } else {
            Self::Cq(settings.gpu_quality)
        }
    }
    fn apply(self, settings: &mut Settings) {
        match self {
            Self::Crf(value) => settings.crf = value,
            Self::Cq(value) => settings.gpu_quality = value,
            Self::Bitrate(value) => settings.advanced_encoding.video_bitrate_kbps = value,
        }
    }
    fn caption(self) -> String {
        match self {
            Self::Crf(value) => format!("CRF {value}"),
            Self::Cq(value) => format!("CQ {value}"),
            Self::Bitrate(value) => format!("{value} kbit/s"),
        }
    }
}

#[derive(Default)]
pub(super) struct AnalysisWorkspace {
    pub(super) input: AnalysisInput,
    pub(super) external: bool,
    quality: Option<Quality>,
    minimum: Option<f64>,
    sample_folder: Option<String>,
    queue_cache: AnalysisQueueCache,
    queue_search: String,
    pub(super) applied_signature: Option<String>,
    pub(super) notice: Option<String>,
    // Only keep report data. Temporary video excerpts are owned by the player.
    history: VecDeque<(Quality, Value)>,
}

impl AnalysisWorkspace {
    pub(super) fn settings<'a>(&self, base: &'a Settings) -> Cow<'a, Settings> {
        let mut result = Cow::Borrowed(base);
        if self.external
            && let Some(item) = &self.input.item
        {
            let settings = result.to_mut();
            settings.source = item.path.to_string_lossy().into_owned();
            settings.output_scope = "source-root".into();
        }
        if let Some(quality) = self.quality {
            quality.apply(result.to_mut());
        }
        if let Some(minimum) = self.minimum {
            result.to_mut().min_saving_percent = minimum;
        }
        if let Some(folder) = &self.sample_folder {
            result.to_mut().output = folder.clone();
        }
        result
    }

    fn apply(&mut self, base: &mut Settings) {
        if let Some(quality) = self.quality.take() {
            quality.apply(base);
        }
        if let Some(minimum) = self.minimum.take() {
            base.min_saving_percent = minimum;
        }
        self.applied_signature = Some(settings_signature(base));
    }

    pub(super) fn reset_trials(&mut self) {
        self.history.clear();
        self.quality = None;
        self.minimum = None;
        self.sample_folder = None;
        self.applied_signature = None;
        self.notice = None;
    }

    pub(super) fn remember(&mut self, settings: &Settings, report: &Value) {
        if self
            .input
            .item
            .as_ref()
            .is_none_or(|item| !estimate_matches_file(report, settings, &item.path))
        {
            return;
        }
        let quality = Quality::read(settings);
        self.history.retain(|(old, _)| *old != quality);
        self.history.push_front((quality, report.clone()));
        self.history.truncate(5);
    }
}

#[derive(Default)]
struct AnalysisQueueCache {
    revision: Option<u64>,
    duplicates: std::collections::HashSet<String>,
    query: String,
    matches: Vec<usize>,
}

fn analysis_name(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .to_lowercase()
}
impl AnalysisQueueCache {
    fn update(&mut self, queue: &[MediaItem], revision: u64, query: &str) {
        let changed = self.revision != Some(revision);
        if changed {
            let mut seen = std::collections::HashSet::new();
            self.duplicates.clear();
            for item in queue {
                let name = analysis_name(&item.path);
                if !seen.insert(name.clone()) {
                    self.duplicates.insert(name);
                }
            }
            self.revision = Some(revision);
        }
        if changed || self.query != query {
            self.matches = analysis_queue_matches(queue, query);
            self.query = query.to_owned();
        }
    }
    fn label(&self, p: &std::path::Path) -> String {
        let name = p.file_name().unwrap_or(p.as_os_str()).to_string_lossy();
        if self.duplicates.contains(&analysis_name(p))
            && let Some(parent) = p.parent()
        {
            return format!(
                "{} / {name}  ·  {}",
                parent
                    .file_name()
                    .unwrap_or(parent.as_os_str())
                    .to_string_lossy(),
                parent.display()
            );
        }
        name.into_owned()
    }
}

#[test]
fn analysis_cache_invalidates_same_length_and_disambiguates_names() {
    let mut c = AnalysisQueueCache::default();
    let mut q = ["a/video.mp4", "b/video.mp4"].map(|path| MediaItem {
        path: path.into(),
        ..Default::default()
    });
    c.update(&q, 1, "video");
    assert_ne!(c.label(&q[0].path), c.label(&q[1].path));
    q[1].path = "b/different.mp4".into();
    c.update(&q, 2, "video");
    assert_eq!(c.matches, [0]);
    assert_eq!(c.label(&q[0].path), "video.mp4");
    c.update(&q, 2, "different");
    assert_eq!(c.matches, [1]);
}

fn analysis_queue_matches(queue: &[MediaItem], search: &str) -> Vec<usize> {
    let search = search.trim().to_lowercase();
    if search.is_empty() {
        return (0..queue.len()).collect();
    }

    let terms: Vec<_> = search.split_whitespace().collect();
    queue
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let path = item.path.to_string_lossy().to_lowercase();
            let matches = path.contains(&search)
                || terms.iter().all(|term| {
                    path.split(|character: char| !character.is_alphanumeric())
                        .any(|word| word.starts_with(term))
                });
            matches.then_some(index)
        })
        .collect()
}

fn analysis_queue_picker(
    ui: &mut egui::Ui,
    queue: &[MediaItem],
    current: Option<&std::path::Path>,
    search_text: &mut String,
    cache: &mut AnalysisQueueCache,
    revision: u64,
) -> egui::InnerResponse<Option<Option<usize>>> {
    egui::ComboBox::from_id_salt("analysis-queue-source")
        .selected_text("From Queue")
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            let width = (ui.ctx().content_rect().width() - 48.0).clamp(150.0, 420.0);
            ui.set_min_width(width);
            ui.set_max_width(width);
            let search = ui.add(
                egui::TextEdit::singleline(search_text)
                    .id(egui::Id::new("analysis-queue-search"))
                    .hint_text("Search file names or folders")
                    .desired_width(width)
                    .char_limit(256),
            );
            search.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::TextEdit,
                    search.enabled(),
                    "Search the Analysis queue",
                )
            });
            cache.update(queue, revision, search_text);
            let matches = &cache.matches;
            if matches.is_empty() {
                ui.weak("No matching videos.");
                return None;
            }
            if matches.len() == 1
                && search.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
            {
                ui.close();
                return matches.first().copied();
            }
            let height = ui.spacing().interact_size.y;
            let mut chosen = None;
            egui::ScrollArea::vertical().max_height(280.0).show_rows(
                ui,
                height,
                matches.len(),
                |ui, range| {
                    for matched in range {
                        let index = matches[matched];
                        let path = &queue[index].path;
                        let response = ui.add(
                            egui::Button::selectable(
                                current == Some(path.as_path()),
                                cache.label(path),
                            )
                            .truncate(),
                        );
                        let full = path.display().to_string();
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Button,
                                response.enabled(),
                                current == Some(path.as_path()),
                                &full,
                            )
                        });
                        if response.has_focus() {
                            egui::Tooltip::for_widget(&response).show(|ui| {
                                ui.label(&full);
                            });
                        }
                        if response.on_hover_text(full).clicked() {
                            chosen = Some(index);
                            ui.close();
                        }
                    }
                },
            );
            chosen
        })
}

impl CompressionApp {
    pub(super) fn can_analyse_row(&self, index: usize) -> bool {
        let Some(item) = self.queue.get(index) else {
            return false;
        };
        let same = !self.file_review.external
            && self
                .file_review
                .input
                .item
                .as_ref()
                .is_some_and(|old| old.path == item.path);
        (self.page == Page::Analysis || !self.health.replacement_pending())
            && (same || self.controller_work_page != Page::Analysis || !self.controller.is_busy())
    }
    pub(super) fn select_review_row(&mut self, index: usize) -> bool {
        let Some(item) = self.queue.get(index).cloned() else {
            return false;
        };
        let same = self
            .file_review
            .input
            .item
            .as_ref()
            .is_some_and(|old| old.path == item.path);
        if !self.can_analyse_row(index) || !self.request_page(Page::Analysis) {
            return false;
        }
        if !same || self.file_review.external {
            self.reset_file_analysis();
            self.file_review.external = false;
            self.file_review.input.select_item(item);
        }
        true
    }

    pub(super) fn reset_file_analysis(&mut self) {
        self.clear_comparison();
        self.sample = None;
        self.analysis = None;
        self.file_review.reset_trials();
    }

    pub(super) fn analysis_page(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let idle = !self.is_busy() && !self.close_dialog && !self.setup_close_dialog;
        let can_choose = !self.other_work_busy() && !self.close_dialog && !self.setup_close_dialog;
        let reviewing = self.controller_work_page == Page::Analysis && self.controller.is_busy();
        let mut row = None;
        let mut choose = false;
        let empty = self.queue.is_empty()
            && self.file_review.input.item.is_none()
            && !self.file_review.input.pending()
            && !reviewing
            && self.file_review.input.error.is_none();
        if empty {
            let palette = crate::themes::current(ui.ctx());
            card(ui, |ui| {
                ui.vertical_centered(|ui| {
                    if ui.clip_rect().height() > 240.0 {
                        ui.add_space(16.0);
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(64.0, 64.0), egui::Sense::hover());
                        paint_source_drop_artwork(ui.painter(), rect, palette);
                        ui.heading("Compare compression settings");
                        ui.label("Preview a clip and estimate how much space you could save.");
                    }
                    ui.add_space(4.0);
                    choose = ui
                        .add_enabled(
                            can_choose,
                            egui::Button::new(
                                RichText::new("Choose Video…").color(palette.on_accent),
                            )
                            .fill(palette.accent),
                        )
                        .clicked();
                    ui.add_space(16.0);
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.heading("Analysis");
                choose = ui
                    .add_enabled(can_choose, egui::Button::new("Choose Video…"))
                    .clicked();
                if !self.queue.is_empty() {
                    ui.add_enabled_ui(!reviewing, |ui| {
                        let current = self
                            .file_review
                            .input
                            .item
                            .as_ref()
                            .map(|item| item.path.as_path());
                        let selector = analysis_queue_picker(
                            ui,
                            &self.queue,
                            current,
                            &mut self.file_review.queue_search,
                            &mut self.file_review.queue_cache,
                            self.queue_revision,
                        );
                        row = selector.inner.flatten();
                        let fits = ui
                            .clip_rect()
                            .expand(1.0)
                            .contains_rect(selector.response.rect);
                        ui.ctx().data_mut(|state| {
                            state.insert_temp(egui::Id::new("estimate-selector-fits"), fits)
                        });
                    });
                }
            });
        }
        if choose
            && let Some(path) = rfd::FileDialog::new()
                .set_title("Choose a video to analyse")
                .add_filter("Videos", crate::backend::VIDEO_INPUT_EXTENSIONS)
                .pick_file()
        {
            self.reset_file_analysis();
            self.file_review.external = true;
            self.file_review.input.select_path(path);
        }
        if let Some(index) = row {
            self.select_review_row(index);
        }
        if let Some(error) = &self.file_review.input.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if self.file_review.input.pending() && self.file_review.input.item.is_none() {
            ui.horizontal_wrapped(|ui| {
                ui.weak("Reading video details…");
                if ui.small_button("Cancel").clicked() {
                    self.file_review.input.clear();
                }
            });
        }
        let Some(item) = self.file_review.input.item.clone() else {
            if reviewing {
                self.progress_card(ui, actions);
            } else if !empty && !self.file_review.input.pending() {
                ui.label("Choose a video to preview it and compare compression settings.");
            }
            if self.can_load_sample() && ui.button("Load Sample").clicked() {
                actions.push(Action::LoadSample);
            }
            if let Some(notice) = &self.file_review.notice {
                ui.label(notice);
            }
            return;
        };
        let editable = idle && !self.file_review.input.pending();
        ui.add_space(4.0);
        card(ui, |ui| {
            let name = item
                .path
                .file_name()
                .unwrap_or(item.path.as_os_str())
                .to_string_lossy();
            ui.add(egui::Label::new(RichText::new(name).strong()).wrap())
                .on_hover_text(item.path.display().to_string());
            ui.horizontal_wrapped(|ui| {
                ui.label(format_bytes(item.size_bytes));
                if item.duration_seconds > 0.0 {
                    ui.label(format_duration(item.duration_seconds));
                }
                if item.width > 0 && item.height > 0 {
                    ui.label(format!("{} × {}", item.width, item.height));
                }
                if !item.codec.is_empty() {
                    ui.label(item.codec.to_uppercase());
                }
                if let Some(action) = file_review_button(ui, &item, editable, true) {
                    actions.push(action);
                }
            });
            egui::CollapsingHeader::new("File Details").show(ui, |ui| {
                ui.label(item.path.display().to_string());
                if item.fps > 0.0 {
                    ui.label(format!("{:.2} fps", item.fps));
                }
                if !item.audio.is_empty() {
                    ui.label(format!("Audio · {}", item.audio));
                }
                if !item.colour.is_empty() {
                    ui.label(format!("Colour · {}", item.colour));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open Original").clicked() {
                        actions.push(Action::Open(item.path.clone()));
                    }
                    if let Some(parent) = item.path.parent()
                        && ui.button("Original Location").clicked()
                    {
                        actions.push(Action::Open(parent.into()));
                    }
                    if let Some(output) = self
                        .queue_outputs
                        .get(&crate::queue_selection::key(&item.path))
                    {
                        if ui.button("Open Output").clicked() {
                            actions.push(Action::Open(output.clone()));
                        }
                        if let Some(parent) = output.parent()
                            && ui.button("Output Location").clicked()
                        {
                            actions.push(Action::Open(parent.into()));
                        }
                    }
                });
            });
        });
        ui.add_space(6.0);
        if reviewing {
            self.progress_card(ui, actions);
        }
        let has_picture = self.comparison_preview.is_some() || self.comparison_error.is_some();
        analysis_layout(ui, has_picture, |ui, show_player| {
            if show_player {
                self.preview_card(ui, actions);
                if self.analysis.is_some() && self.sample_matches_file(&item.path) {
                    card(ui, |ui| self.quality_results(ui));
                }
            } else {
                card(ui, |ui| self.saving_controls(ui, actions, &item, editable));
            }
        });
    }

    fn saving_controls(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Vec<Action>,
        item: &MediaItem,
        editable: bool,
    ) {
        let current = Quality::read(&self.settings);
        let previous = self.file_review.quality.unwrap_or(current);
        let mut trial = previous;
        let mut minimum = self
            .file_review
            .minimum
            .unwrap_or(self.settings.min_saving_percent);
        ui.strong("Compression settings");
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal_wrapped(|ui| {
                match &mut trial {
                    Quality::Crf(value) => {
                        let label = ui.label("Quality (CRF)");
                        ui.add(
                            egui::DragValue::new(value)
                                .range(18..=28)
                                .clamp_existing_to_range(false),
                        )
                        .labelled_by(label.id);
                    }
                    Quality::Cq(value) => {
                        let label = ui.label("Quality (CQ)");
                        ui.add(
                            egui::DragValue::new(value)
                                .range(0..=51)
                                .clamp_existing_to_range(false),
                        )
                        .labelled_by(label.id);
                    }
                    Quality::Bitrate(value) => {
                        let label = ui.label("Video bitrate");
                        ui.add(
                            egui::DragValue::new(value)
                                .range(100..=200_000)
                                .clamp_existing_to_range(false)
                                .speed(50)
                                .suffix(" kbit/s"),
                        )
                        .labelled_by(label.id);
                    }
                }
                let label = ui.label("Minimum Saving");
                ui.add(
                    egui::DragValue::new(&mut minimum)
                        .range(0.0..=99.9)
                        .clamp_existing_to_range(false)
                        .speed(0.5)
                        .suffix("%"),
                )
                .labelled_by(label.id);
            })
        });
        if trial != previous
            || minimum
                != self
                    .file_review
                    .minimum
                    .unwrap_or(self.settings.min_saving_percent)
        {
            self.file_review.notice = None;
        }
        if trial != previous {
            self.file_review.quality = (trial != current).then_some(trial);
            self.clear_comparison();
        }
        if minimum
            != self
                .file_review
                .minimum
                .unwrap_or(self.settings.min_saving_percent)
            && self
                .comparison_preview
                .as_ref()
                .is_some_and(|preview| !preview.is_original() && !self.comparison_is_estimate)
        {
            self.clear_comparison();
        }
        self.file_review.minimum = (minimum != self.settings.min_saving_percent).then_some(minimum);
        ui.weak(match trial {Quality::Bitrate(_)=>"Lower bitrate usually produces a smaller file. Minimum Saving is the reduction required to keep an output.",_=>"Higher quality numbers usually produce smaller files. Minimum Saving is the reduction required to keep an output."});
        ui.horizontal_wrapped(|ui| {
            if let Some(action) = file_review_button(ui, item, editable, false) {
                actions.push(action);
            }
            if ui
                .add_enabled(
                    editable
                        && (self.file_review.quality.is_some()
                            || self.file_review.minimum.is_some()),
                    egui::Button::new("Apply to Compression"),
                )
                .on_hover_text(
                    "Use this quality or bitrate and minimum saving for future compression.",
                )
                .clicked()
            {
                self.file_review.apply(&mut self.settings);
                self.file_review.notice = Some(format!(
                    "Applied to Compression · {} · {minimum:.1}% minimum saving",
                    trial.caption()
                ));
            }
        });
        if let Some(notice) = &self.file_review.notice {
            ui.label(notice);
        }
        // Return to any recent estimate for this video without retaining multiple clips.
        if !self.file_review.history.is_empty() {
            ui.separator();
            ui.strong("Tested settings");
            let mut chosen = None;
            for (quality, report) in &self.file_review.history {
                let saving = report["SavingPercent"].as_f64().unwrap_or_default();
                ui.horizontal_wrapped(|ui| {
                    let button = egui::Button::selectable(*quality == trial, quality.caption());
                    if ui.add_enabled(editable, button).clicked() {
                        chosen = Some(*quality);
                    }
                    if report["ContainerCopy"] == true {
                        ui.label("MKV track copy planned");
                    } else {
                        ui.label(format!(
                            "{} estimated · {:.1}% {}",
                            format_bytes(u64_field(report, "EstimatedOutputBytes")),
                            saving.abs(),
                            if saving < 0.0 { "larger" } else { "smaller" }
                        ));
                    }
                });
            }
            if let Some(quality) = chosen.filter(|value| *value != trial) {
                self.file_review.quality = (quality != current).then_some(quality);
                self.clear_comparison();
                trial = quality;
            }
        }
        if let Some((_, report)) = self
            .file_review
            .history
            .iter()
            .find(|(quality, _)| *quality == trial)
        {
            if report["ContainerCopy"] == true {
                ui.label("The picture and sound can be copied directly into MKV. Create a full sample to check all tracks and measure the final size.");
            } else {
                let low = report["SavingPercentLow"].as_f64().unwrap_or_default();
                let high = report["SavingPercentHigh"].as_f64().unwrap_or_default();
                ui.label(format!(
                    "Estimated output range {} – {}",
                    format_bytes(u64_field(report, "EstimatedOutputBytesLow")),
                    format_bytes(u64_field(report, "EstimatedOutputBytesHigh"))
                ));
                ui.weak(if low > 0.0 && low >= minimum {
                    "The entire estimated range meets your minimum saving."
                } else if high <= 0.0 || high < minimum {
                    "The estimated range falls below your minimum saving."
                } else {
                    "The estimated range crosses your minimum saving."
                });
                egui::CollapsingHeader::new("Estimate Details").show(ui,|ui|{
                    ui.label(format!("{} excerpts · {:.1} seconds sampled",u64_field(report,"ClipCount"),report["TestedSeconds"].as_f64().unwrap_or_default()));
                    ui.label(format!("Resolution {} × {} to {} × {}",u64_field(report,"OriginalWidth"),u64_field(report,"OriginalHeight"),u64_field(report,"OutputWidth"),u64_field(report,"OutputHeight")));
                    ui.weak("The range reflects variation between excerpts. A full sample measures the actual saving.");
                });
            }
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    editable && self.can_create_sample(),
                    egui::Button::new("Create Full Sample"),
                )
                .on_hover_text("Create a separate, verified full-length copy for review.")
                .clicked()
            {
                actions.push(Action::SampleSelected(item.path.clone()));
            }
            if ui
                .add_enabled(editable, egui::Button::new("Load Sample"))
                .clicked()
            {
                actions.push(Action::LoadSample);
            }
            if self.sample_matches_file(&item.path) {
                if ui
                    .add_enabled(editable, egui::Button::new("Compare Sample"))
                    .clicked()
                {
                    actions.push(Action::FullSampleComparison);
                }
                if ui
                    .add_enabled(editable, egui::Button::new("Measure Quality"))
                    .clicked()
                {
                    actions.push(Action::Analyse);
                }
            }
        });
        if !editable {
            ui.weak("File details are available now. Playback and trial encodes are available when active work finishes.");
        }
        egui::CollapsingHeader::new("Sample Folder").show(ui, |ui| {
            let path = self
                .file_review
                .sample_folder
                .as_deref()
                .unwrap_or(&self.settings.output);
            ui.label(if path.is_empty() {
                "Default sibling Compressed folder"
            } else {
                path
            });
            ui.weak("Choose another folder to keep full samples made with different settings.");
            ui.add_enabled_ui(editable, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Choose Folder…").clicked()
                        && let Some(folder) = rfd::FileDialog::new().pick_folder()
                    {
                        self.file_review.sample_folder = Some(folder.display().to_string());
                        self.clear_comparison();
                        self.file_review.history.clear();
                    }
                    if self.file_review.sample_folder.is_some()
                        && ui.button("Use Compression Folder").clicked()
                    {
                        self.file_review.sample_folder = None;
                        self.clear_comparison();
                        self.file_review.history.clear();
                    }
                })
            });
        });
    }
}

fn analysis_layout(
    ui: &mut egui::Ui,
    has_picture: bool,
    mut draw: impl FnMut(&mut egui::Ui, bool),
) {
    let width = ui.available_width();
    if has_picture && width >= 920.0 {
        ui.horizontal_top(|ui| {
            let controls = (width * 0.36).min(440.0);
            let viewer = width - controls - ui.spacing().item_spacing.x;
            for (column, player) in [(controls, false), (viewer, true)] {
                ui.allocate_ui_with_layout(
                    egui::vec2(column, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(column);
                        draw(ui, player);
                    },
                );
            }
        });
    } else {
        draw(ui, false);
        if has_picture {
            draw(ui, true);
        }
    }
}

pub(super) fn matches_trial(
    signature: &str,
    settings: &Settings,
    allow_threshold_change: bool,
) -> bool {
    let current = settings_signature(settings);
    if signature == current {
        return true;
    }
    allow_threshold_change
        && serde_json::from_str::<Settings>(signature).is_ok_and(|mut tested| {
            tested.min_saving_percent = settings.min_saving_percent;
            settings_signature(&tested) == current
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applying_a_trial_only_changes_the_active_quality_mode_and_saving_threshold() {
        for (encoder, mode, quality) in [
            ("cpu", "quality", Quality::Crf(25)),
            ("intel", "quality", Quality::Cq(30)),
            ("cpu", "bitrate", Quality::Bitrate(900)),
        ] {
            let base = Settings {
                source: "library".into(),
                output: "output".into(),
                encoder: encoder.into(),
                advanced_encoding: crate::model::AdvancedEncoding {
                    rate_control: mode.into(),
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut review = AnalysisWorkspace {
                external: true,
                quality: Some(quality),
                minimum: Some(32.0),
                sample_folder: Some("samples".into()),
                ..Default::default()
            };
            review.input.select_item(MediaItem {
                path: "elsewhere/movie.mp4".into(),
                ..Default::default()
            });
            let trial = review.settings(&base);
            assert_eq!(trial.source, "elsewhere/movie.mp4");
            assert_eq!(trial.output, "samples");
            assert_eq!(trial.min_saving_percent, 32.0);
            let mut expected = base.clone();
            quality.apply(&mut expected);
            expected.min_saving_percent = 32.0;
            let mut compression = base.clone();
            review.apply(&mut compression);
            assert_eq!(
                settings_signature(&compression),
                settings_signature(&expected)
            );
            assert_eq!(base.source, "library");
        }
    }

    #[test]
    fn threshold_only_edits_keep_the_encoded_excerpt_but_quality_edits_require_a_new_trial() {
        let base = Settings::default();
        let signature = settings_signature(&base);
        let mut changed = base.clone();
        changed.min_saving_percent += 5.0;
        assert!(matches_trial(&signature, &changed, true));
        assert!(!matches_trial(&signature, &changed, false));
        changed.crf += 2;
        assert!(!matches_trial(&signature, &changed, true));
    }

    #[test]
    fn analysis_controls_and_player_share_wide_windows_and_stack_in_narrow_windows() {
        for width in [1250.0, 520.0] {
            let ctx = egui::Context::default();
            let mut panels = Vec::new();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 820.0));
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        analysis_layout(ui, true, |ui, viewer| {
                            let rect = ui.allocate_space(egui::vec2(ui.available_width(), 90.0)).1;
                            panels.push((viewer, rect));
                        })
                    });
                },
            );
            assert_eq!(panels.len(), 2);
            let (controls, player) = (panels[0].1, panels[1].1);
            assert!(screen.contains_rect(controls) && screen.contains_rect(player));
            if width >= 920.0 {
                assert!(
                    player.left() >= controls.right()
                        && (controls.top() - player.top()).abs() < 1.0
                );
            } else {
                assert!(player.top() >= controls.bottom());
            }
        }
    }
}

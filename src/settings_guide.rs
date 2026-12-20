// Language: en-GB
//! In-app guidance for the existing settings. This page never changes a job.
use crate::model::Settings;
use eframe::egui::{self, RichText};

use std::borrow::Cow;

pub(crate) const FORMAT: &str = "Format & container";
pub(crate) const QUALITY: &str = "SSIM & VMAF scores";
const HOME: &str = "Current settings";

type Text = Cow<'static, str>;

enum Block {
    Body(Text),
    Note(&'static str),
    Warning(&'static str),
    Heading(&'static str),
    Value(&'static str, String),
    Link(&'static str, &'static str),
    Setting {
        label: String,
        description: &'static str,
        selected: bool,
    },
}

impl Block {
    fn content(&self) -> (&str, &str) {
        match self {
            Self::Body(text) => (text, ""),
            Self::Note(text) | Self::Warning(text) | Self::Heading(text) | Self::Link(text, _) => {
                (text, "")
            }
            Self::Value(label, value) => (label, value),
            Self::Setting {
                label, description, ..
            } => (label, description),
        }
    }
}

pub(crate) struct Topic {
    group: &'static str,
    title: &'static str,
    blocks: Vec<Block>,
}

pub(crate) fn section(
    topics: &mut Vec<Topic>,
    group: &'static str,
    title: &'static str,
    build: impl FnOnce(&mut Topic),
) {
    let mut topic = Topic {
        group,
        title,
        blocks: Vec::new(),
    };
    build(&mut topic);
    topics.push(topic);
}

impl Topic {
    pub(crate) fn text(&mut self, text: impl Into<Text>) {
        self.blocks.push(Block::Body(text.into()));
    }
    pub(crate) fn note(&mut self, text: &'static str) {
        self.blocks.push(Block::Note(text));
    }
    pub(crate) fn warning(&mut self, text: &'static str) {
        self.blocks.push(Block::Warning(text));
    }
    pub(crate) fn link(&mut self, caption: &'static str, url: &'static str) {
        self.blocks.push(Block::Link(caption, url));
    }
    pub(crate) fn value(&mut self, label: &'static str, value: String) {
        self.blocks.push(Block::Value(label, value));
    }
    fn heading(&mut self, text: &'static str) {
        self.blocks.push(Block::Heading(text));
    }
    fn setting(&mut self, label: &str, value: &str, description: &'static str, selected: bool) {
        let label = if value.is_empty() {
            label.to_owned()
        } else {
            format!("{label} · {value}")
        };
        self.blocks.push(Block::Setting {
            label,
            description,
            selected,
        });
    }
}

pub(crate) fn normalise(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if lower.contains("h.26") {
        lower.replace("h.26", "h26")
    } else {
        lower
    }
}

#[derive(Default)]
pub(crate) struct Search {
    words: Vec<String>,
}

impl Search {
    pub(crate) fn new(query: &str) -> Self {
        Self {
            words: normalise(query)
                .split_whitespace()
                .map(String::from)
                .collect(),
        }
    }
    pub(crate) fn active(&self) -> bool {
        !self.words.is_empty()
    }
    fn matches(&self, text: &str) -> bool {
        if !self.active() {
            return false;
        }
        let text = normalise(text);
        self.words.iter().any(|word| text.contains(word))
    }
    fn best_block(&self, topic: &Topic) -> Option<usize> {
        if !self.active() {
            return None;
        }
        let phrase = self.words.join(" ");
        topic
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, block)| {
                let (label, detail) = block.content();
                let text = normalise(&format!("{label} {detail}"));
                let coverage = self
                    .words
                    .iter()
                    .filter(|word| text.contains(*word))
                    .count();
                (coverage > 0)
                    .then_some(((text.contains(&phrase), coverage, std::cmp::Reverse(i)), i))
            })
            .max_by_key(|(score, _)| *score)
            .map(|(_, i)| i)
    }

    fn index(topics: &[Topic]) -> Vec<(String, String)> {
        topics
            .iter()
            .map(|topic| {
                let mut body = topic.group.to_owned();
                for block in &topic.blocks {
                    let (label, detail) = block.content();
                    body.push(' ');
                    body.push_str(label);
                    body.push(' ');
                    body.push_str(detail);
                }
                (normalise(topic.title), normalise(&body))
            })
            .collect()
    }
    pub(crate) fn matches_in(&self, index: &[(String, String)]) -> Vec<usize> {
        if !self.active() {
            return (0..index.len()).collect();
        }
        let mut matches = Vec::new();
        for (i, (title, body)) in index.iter().enumerate() {
            if self
                .words
                .iter()
                .all(|word| title.contains(word) || body.contains(word))
            {
                let hits = self
                    .words
                    .iter()
                    .filter(|word| title.contains(*word))
                    .count();
                matches.push((std::cmp::Reverse(hits), i));
            }
        }
        matches.sort_unstable();
        matches.into_iter().map(|(_, i)| i).collect()
    }
    #[cfg(test)]
    fn filter<'a>(&self, topics: &'a [Topic]) -> Vec<&'a Topic> {
        self.matches_in(&Self::index(topics))
            .into_iter()
            .map(|i| &topics[i])
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    Appearance,
    Zoom,
    Shortcuts,
    Sound,
    Instances,
    Providers,
}
impl Destination {
    fn for_topic(title: &str) -> Option<Self> {
        Some(match title {
            "Themes & colours" => Self::Appearance,
            "Interface zoom" => Self::Zoom,
            "Keyboard shortcuts & accessibility" => Self::Shortcuts,
            "Completion sound" => Self::Sound,
            "Multiple instances" => Self::Instances,
            "Subtitle providers" => Self::Providers,
            _ => return None,
        })
    }
}

#[derive(Default)]
struct GuideCache {
    settings: Option<Settings>,
    topics: Vec<Topic>,
    query: String,
    search: Search,
    index: Vec<(String, String)>,
    hits: Vec<usize>,
}
impl GuideCache {
    fn update(&mut self, settings: &Settings, query: &str) {
        let changed = self.settings.as_ref() != Some(settings);
        if changed {
            self.settings = Some(settings.clone());
            self.topics = topics(settings);
            self.index = Search::index(&self.topics);
        }
        if changed || self.query != query {
            self.query = query.into();
            self.search = Search::new(query);
            self.hits = self.search.matches_in(&self.index);
        }
    }
}
pub(crate) struct Guide {
    cache: GuideCache,
    query: String,
    browsing: &'static str,
    result: Option<&'static str>,
    reset: bool,
    reading: bool,
    pub(crate) destination: Option<Destination>,
}

impl Default for Guide {
    fn default() -> Self {
        Self {
            cache: GuideCache::default(),
            query: String::new(),
            browsing: HOME,
            result: None,
            reset: true,
            reading: false,
            destination: None,
        }
    }
}

pub(crate) fn search_field(
    ui: &mut egui::Ui,
    query: &mut String,
    id: egui::Id,
    hint: &'static str,
    label: &'static str,
) -> bool {
    if ui.is_enabled()
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.memory(|m| m.top_modal_layer().is_none())
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
    {
        ui.memory_mut(|m| m.request_focus(id));
    }

    let field = egui::TextEdit::singleline(query)
        .id(id)
        .hint_text(hint)
        .margin(egui::Margin::symmetric(10, 8))
        .char_limit(256)
        .desired_width((ui.available_width() - 98.0).clamp(50.0, 440.0));
    let response = ui.add(field);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, ui.is_enabled(), label)
    });
    let clear = !query.is_empty() && ui.button("Clear").clicked();
    if clear {
        query.clear();
        response.request_focus();
    }
    response.changed() || clear
}

impl Guide {
    pub(crate) fn open_topic(&mut self, title: &'static str) {
        self.query.clear();
        self.browsing = title;
        self.reading = true;
        self.result = None;
        self.reset = true;
    }

    fn search_box(&mut self, ui: &mut egui::Ui, wide: bool) {
        ui.horizontal_wrapped(|ui| {
            if wide {
                ui.heading("Settings Guide");
                ui.add_space(10.0);
            }
            if search_field(
                ui,
                &mut self.query,
                ui.make_persistent_id("settings-guide-search"),
                "Search the guide  (Ctrl+F)",
                "Search the settings guide",
            ) {
                self.result = None;
                self.reading = false;
                self.reset = true;
            }
        });
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, settings: &Settings) {
        let palette = crate::themes::current(ui.ctx());
        ui.visuals_mut().override_text_color = Some(palette.text);
        let line = ui.text_style_height(&egui::TextStyle::Body);
        let wide = ui.available_width() >= line * 44.0;
        let single = !wide && ui.available_height() < line * 28.0;
        let read_id = ui.make_persistent_id("guide-reader");
        let search_id = ui.make_persistent_id("settings-guide-search");
        let shortcuts = ui.is_enabled()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.memory(|m| m.top_modal_layer().is_none());
        if single
            && self.reading
            && shortcuts
            && ui.input(|i| i.key_pressed(egui::Key::F) && i.modifiers.command)
        {
            self.reading = false;
        }
        let reading = single && self.reading;
        if reading {
            if ui.button("Back to results").clicked()
                || (shortcuts
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
            {
                self.reading = false;
                ui.ctx().request_repaint();
                return;
            }
        } else {
            self.search_box(ui, wide);
        }
        ui.add_space(6.0);
        self.cache.update(settings, &self.query);
        let search = &self.cache.search;
        let results: Vec<_> = self
            .cache
            .hits
            .iter()
            .map(|&index| &self.cache.topics[index])
            .collect();
        let Some(first) = results.first() else {
            ui.add_space(18.0);
            ui.heading("No matching topics");
            ui.colored_label(
                palette.muted,
                "Try fewer words, or clear the search to browse all topics.",
            );
            return;
        };
        let active = if search.active() {
            self.result.unwrap_or(first.title)
        } else {
            self.browsing
        };
        let mut current = results
            .iter()
            .copied()
            .find(|t| t.title == active)
            .unwrap_or(first);
        let reset = std::mem::take(&mut self.reset) || active != current.title;
        let mut changed = false;
        let list = |ui: &mut egui::Ui| {
            let count = results.len();
            let caption = match (search.active(), count) {
                (false, _) => format!("All topics  ·  {count}"),
                (true, 1) => "1 match".to_owned(),
                _ => format!("{count} matches"),
            };
            let matches = ui.label(RichText::new(&caption).strong().color(palette.text));
            ui.ctx().accesskit_node_builder(matches.id, |node| {
                node.set_live(egui::accesskit::Live::Polite);
                node.set_label(caption);
            });
            ui.add_space(2.0);
            egui::ScrollArea::vertical()
                .id_salt("guide-topics")
                .min_scrolled_height(1.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let mut group = "";
                    for &topic in &results {
                        if !search.active() && group != topic.group {
                            ui.add_space(5.0);
                            ui.label(RichText::new(topic.group).color(palette.accent).strong());
                            group = topic.group;
                        }
                        let selected = topic.title == current.title;
                        let button =
                            egui::Button::new(RichText::new(topic.title).color(if selected {
                                palette.selection_text
                            } else {
                                palette.text
                            }))
                            .selected(selected)
                            .frame_when_inactive(selected)
                            .wrap()
                            .min_size(egui::vec2(ui.available_width(), line + 12.0));
                        let response = ui.push_id(topic.title, |ui| ui.add(button)).inner;
                        response.ctx.accesskit_node_builder(response.id, |node| {
                            node.set_role(egui::accesskit::Role::Tab);
                            node.set_label(topic.title);
                            node.set_selected(selected);
                            node.clear_toggled();
                        });
                        if selected && reset {
                            response.scroll_to_me(Some(egui::Align::Center));
                        }
                        if response.clicked() {
                            current = topic;
                            changed = true;
                        }
                    }
                });
        };
        let (w, h) = (ui.available_width(), ui.available_height());
        let list_size = if single {
            egui::vec2(w, h)
        } else if wide {
            egui::vec2((w * 0.29).clamp(16.0 * line, 21.0 * line), h)
        } else {
            egui::vec2(w, (h * 0.35).min(13.0 * line))
        };
        let layout = egui::Layout::top_down(egui::Align::Min);
        let gap = ui.spacing().item_spacing;
        let start = ui.cursor().min;
        let list_rect = egui::Rect::from_min_size(start, list_size);
        let mut article_rect = ui.available_rect_before_wrap();
        if single {
            // Compact windows show the list or the article, never overlapping panels.
        } else if wide {
            article_rect.min.x = list_rect.right() + gap.x + 4.0;
        } else {
            article_rect.min.y = list_rect.bottom() + gap.y + 4.0;
        }
        if !reading {
            ui.scope_builder(
                egui::UiBuilder::new()
                    .id_salt("guide-index")
                    .max_rect(list_rect)
                    .layout(layout),
                |ui| {
                    egui::Frame::new()
                        .inner_margin(12)
                        .corner_radius(12)
                        .fill(palette.panel)
                        .show(ui, list);
                },
            );
        }
        if search.active() {
            self.result = Some(current.title)
        } else {
            self.browsing = current.title
        }
        let jump =
            shortcuts && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F6));
        if changed || jump {
            self.reading = true;
            if jump && ui.memory(|m| m.has_focus(read_id)) {
                self.reading = false;
                ui.memory_mut(|m| m.request_focus(search_id));
            } else {
                ui.memory_mut(|m| m.request_focus(read_id));
            }
            ui.ctx().request_repaint();
        }
        if single && !reading {
            if self.reading {
                self.reset = true;
            }
            return;
        }
        let reader = ui.interact(
            article_rect,
            read_id,
            egui::Sense::focusable_noninteractive(),
        );
        reader.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Other,
                true,
                format!(
                    "{} article. F6 switches reading focus. Use Page Up, Page Down, Home or End.",
                    current.title
                ),
            )
        });
        let paging = if shortcuts && reader.has_focus() {
            ui.input_mut(|i| {
                [
                    egui::Key::PageUp,
                    egui::Key::PageDown,
                    egui::Key::Home,
                    egui::Key::End,
                ]
                .into_iter()
                .find(|key| i.consume_key(egui::Modifiers::NONE, *key))
            })
        } else {
            None
        };
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt("guide-content")
                .max_rect(article_rect)
                .layout(layout),
            |ui| {
                egui::Frame::new()
                    .inner_margin(if wide { 20 } else { 12 })
                    .corner_radius(12)
                    .fill(palette.card)
                    .show(ui, |ui| {
                        let mut scroll = egui::ScrollArea::vertical()
                            .id_salt("guide-article")
                            .min_scrolled_height(1.0)
                            .auto_shrink([false, false]);
                        if changed || reset {
                            scroll = scroll.vertical_scroll_offset(0.0);
                        }
                        let output = scroll.show(ui, |ui| {
                            let width = ui.available_width().min(line * 49.0);
                            ui.vertical_centered(|ui| {
                                ui.allocate_ui_with_layout(egui::vec2(width, 0.0), layout, |ui| {
                                    article(ui, current, search, changed || reset);
                                    if let Some(target) = Destination::for_topic(current.title)
                                        && ui.button("Open in App Settings").clicked()
                                    {
                                        self.destination = Some(target);
                                    }
                                });
                            });
                        });
                        #[cfg(test)]
                        {
                            let position = (reader.has_focus(), output.state.offset.y);
                            ui.ctx().data_mut(|data| {
                                data.insert_temp(egui::Id::new("test-guide-position"), position)
                            });
                        }
                        if let Some(key) = paging {
                            let step = output.inner_rect.height();
                            let end = (output.content_size.y - step).max(0.0);
                            let mut state = output.state;
                            state.offset.y = match key {
                                egui::Key::Home => 0.0,
                                egui::Key::End => end,
                                egui::Key::PageDown => state.offset.y + step * 0.9,
                                _ => state.offset.y - step * 0.9,
                            }
                            .clamp(0.0, end);
                            state.store(ui.ctx(), output.id);
                            ui.ctx().request_repaint();
                        }
                    });
            },
        );
        if reader.has_focus() {
            ui.painter().rect_stroke(
                article_rect,
                12,
                egui::Stroke::new(2.0_f32, palette.focus),
                egui::StrokeKind::Inside,
            );
        }
    }
}

// Keep the surrounding sentence readable even when several paragraphs match.
fn paragraph(ui: &mut egui::Ui, text: &str, base: egui::Color32, search: &Search) {
    if !search.active() {
        ui.colored_label(base, text);
        return;
    }
    let p = crate::themes::current(ui.ctx());
    let font = egui::TextStyle::Body.resolve(ui.style());
    let mut job = egui::text::LayoutJob::default();
    for part in text.split_inclusive(char::is_whitespace) {
        let highlight = search.matches(part);
        job.append(
            part,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: if highlight { p.accent } else { base },
                ..Default::default()
            },
        );
    }
    ui.label(job);
}

fn article(ui: &mut egui::Ui, topic: &Topic, search: &Search, reset: bool) {
    let p = crate::themes::current(ui.ctx());
    ui.set_width(ui.available_width());
    ui.label(RichText::new(topic.group).color(p.accent).strong());
    ui.heading(topic.title);
    ui.add_space(6.0);
    let reveal = if reset {
        search.best_block(topic)
    } else {
        None
    };
    for (index, block) in topic.blocks.iter().enumerate() {
        let (label, detail) = block.content();
        let found = search.matches(label) || search.matches(detail);
        let frame = if found {
            egui::Frame::new()
                .fill(p.panel)
                .inner_margin(10)
                .corner_radius(8)
        } else {
            egui::Frame::new()
        };
        let row = frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            let color = if found { p.accent } else { p.text };
            match block {
                Block::Body(text) => {
                    paragraph(ui, text, p.text, search);
                }
                Block::Warning(text) => {
                    ui.colored_label(p.warning, *text);
                }
                Block::Note(text) => {
                    paragraph(ui, text, p.muted, search);
                }
                Block::Heading(text) => {
                    ui.add_space(4.0);
                    ui.label(RichText::new(*text).strong().color(p.accent));
                }
                Block::Value(label, value) => {
                    let width = ui.available_width();
                    let line = ui.text_style_height(&egui::TextStyle::Body);
                    if width >= line * 22.0 {
                        ui.horizontal_top(|ui| {
                            ui.allocate_ui_with_layout(
                                egui::vec2(line * 10.0, 0.0),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    ui.set_width(line * 10.0);
                                    ui.colored_label(p.muted, *label);
                                },
                            );
                            ui.add(
                                egui::Label::new(RichText::new(value).strong().color(color)).wrap(),
                            );
                        });
                    } else {
                        ui.colored_label(p.muted, *label);
                        ui.colored_label(color, value);
                    }
                }
                Block::Setting {
                    label,
                    description,
                    selected,
                } => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(label).strong().color(if *selected {
                            p.accent
                        } else {
                            color
                        }));
                        if *selected {
                            ui.colored_label(p.accent, "Current");
                        }
                    });
                    paragraph(ui, description, p.text, search);
                }
                Block::Link(label, url) => {
                    ui.hyperlink_to(*label, *url);
                }
            }
        });
        if reveal == Some(index) {
            row.response.scroll_to_me(None);
        }
        ui.add_space(4.0);
    }
}

fn topics(settings: &Settings) -> Vec<Topic> {
    let mut topics = Vec::with_capacity(48);
    section(&mut topics, "Getting started", HOME, |topic| {
        let batch = if settings.max_batch_gib <= 0.0 {
            "Automatic".to_owned()
        } else {
            format!("Up to {:.1} GiB of originals", settings.max_batch_gib)
        };
        let quality = if settings.advanced_encoding.rate_control == "bitrate" {
            format!(
                "Video bitrate {} kbit/s",
                settings.advanced_encoding.video_bitrate_kbps
            )
        } else if settings.encoder != "cpu" {
            format!(
                "GPU Quality CQ {}  ·  {} preset",
                settings.gpu_quality,
                settings.gpu_preset.to_uppercase()
            )
        } else {
            format!("CPU CRF {}  ·  {} preset", settings.crf, settings.preset)
        };
        topic.value("Encoding", quality);
        topic.value(
            "Container",
            crate::format_guide::container_name(settings).to_owned(),
        );
        topic.value(
            "Resolution",
            if settings.max_height == 0 {
                "Keep original".to_owned()
            } else {
                format!(
                    "Up to {} pixels high. Smaller videos keep their dimensions.",
                    settings.max_height
                )
            },
        );
        topic.value(
            "Frame rate",
            crate::model::frame_rate_label(&settings.max_frame_rate)
                .replace("Keep Original", "Keep original"),
        );
        topic.value("Batch size", batch);
        topic.value(
            "Working-drive reserve",
            format!("{:.1} GiB", settings.reserve_gib),
        );
        topic.value(
            "Minimum saving",
            format!("{:.1}%", settings.min_saving_percent),
        );
        topic.note("Ctrl+F searches the guide. F6 switches reading focus. Use Page Up and Page Down to read long topics.");
        topic.heading("What this means");
        topic.text(if settings.include_efficient_codecs {
            "Existing HEVC / AV1: included for another lossy encode. A sample helps assess the extra quality loss."
        } else {
            "Existing HEVC / AV1 can be copied from MP4 into MKV. The selected processing options determine whether a fresh encode is needed."
        });
        if settings.advanced_encoding.rate_control == "bitrate" {
            topic.text("The selected bitrate sets the video data budget. Check a sample for detail loss in fast motion. CRF and CQ are inactive in this mode.");
        } else if settings.encoder != "cpu" {
            topic.text("GPU quality is a separate CQ setting. Review detail, motion and dark scenes when choosing the quality target.");
        } else {
            topic.text(match settings.crf {
                0..=20 => "The current quality setting favours detail retention. Check whether the saving is worthwhile before processing the library.",
                21..=24 => "The current quality setting trades some detail for smaller files. Inspect fine textures and moving scenes.",
                _ => "The current quality setting favours smaller files. Inspect dark gradients, grain, faces and fast motion particularly carefully.",
            });
        }
        if settings.min_saving_percent >= 50.0 {
            topic.warning("A high saving threshold can reject many completed encodes. It does not make the encoder compress harder.");
        }
        topic.note("Starting recommendation for CPU · x265: CRF 20, Balanced (medium), automatic batches, 100 GiB reserve and 10% minimum saving. A sample is recommended for judging quality, but it is not required to start a batch.",
        );
    });
    section(&mut topics, "Getting started", "Source & output", |topic| {
        topic.text("Use the icon at the top of the Compression sidebar to hide or reopen the settings. The app remembers your choice.");
        topic.setting("Move & Return",
            "",
            "Each original is copied to the working drive and verified before removal from the source. Compression and verification run locally, with the only original temporarily on the working drive. Verified results return to the source location with the original basenames and selected container extensions.",
            settings.replace_originals && settings.move_originals,
        );
        topic.setting("Copy & Replace",
            "",
            "Each original is copied to the working drive for local compression. The source original stays in place until its replacement has passed verification and publication checks. This needs temporary destination space.",
            settings.replace_originals && !settings.move_originals,
        );
        topic.setting("Copy To Separate Output",
            "",
            "Originals remain in place. With an explicit output selection, new runs keep the source folder name beneath that output and preserve its subfolders. Selecting Library as the source and Results as the output produces Results / Library. The container choice controls extensions.",
            !settings.replace_originals,
        );
        topic.text("Separate-output copying supports read-only source folders. Job storage and the output location must be writable. The output transaction is locked while the source is pinned for reading; source replacement and move modes still require source write access.");
        topic.text("Source, actual output and job storage must be separate folder trees. They can share a parent folder or drive. Use a separate local folder for job storage in App Settings.");
        topic.text("In replacement modes, the Sample folder holds the review copy; bulk results return to their source paths. New separate-copy batches require an output parent. The selected source folder name and its subfolders are kept inside it.");
        topic.text("A sample can use the default sibling review folder when its destination is blank. A single video uses its containing folder name. Saved batches retain their recorded destinations; current settings never redirect an existing recovery operation.");
        topic.text("Selecting locations and scanning do not create media-output folders. Processing creates the folders needed by accepted work. Cleanup removes only recorded, empty app-created output folders after their transaction locks are released. The selected output parent, pre-existing folders and folders containing other items are retained.");
        topic.note("A sample always keeps its source original. Leave the working folder intact while a run is active or recovery is pending. Stop & restore requests a controlled stop; restoration needs the source location to be reachable and writable.",
        );
    });
    section(
        &mut topics,
        "Getting started",
        "Encoding profiles",
        |topic| {
            topic.text("Profiles collect reusable picture, sound and container settings. Compatibility starts with H.264 in MP4, Balanced uses HEVC in Matroska, and Smaller Output uses AV1 in Matroska. These are starting points; playback support, encoding time and space saving depend on the source and destination device.");
            topic.text("Apply changes the encoding controls without changing source, output, job storage, file handling, CPU limits or queued work. Save New creates a named custom profile. Rename and Delete affect the saved profile; existing batches retain their settings snapshots.");
            topic.text("Import and Export exchange validated encoding choices only. Locations, account details and subtitle-provider credentials are excluded. Invalid values, duplicate names and oversized documents are rejected before the existing profile library changes.");
        },
    );
    crate::format_guide::add_topics(&mut topics, settings);
    section(
        &mut topics,
        "Formats & tracks",
        "Audio & subtitles",
        |topic| {
            topic.text("Passthrough is the default: supported audio, subtitle and attachment streams are copied. Optional AAC or Opus conversion changes audio only when explicitly selected. Audio bitrate and channel choices apply to each retained audio track; they are not a total across the programme.");
            topic.text("Keep Original channels avoids an explicit mixdown. Stereo requests two channels and can discard surround separation. Converting lossless or already compressed audio can lose information. AAC is a practical MP4 compatibility choice; use Matroska for Opus.");
            topic.text("Subtitle and attachment preservation checks remain active. A container that cannot retain a required stream is rejected rather than silently dropping it.");
            topic.text("Exact trimming and encoded merging must rebuild their audio timeline. Their default is AAC at 192 kbit/s even when compression passthrough is selected. Explicit AAC or Opus choices use the selected bitrate and channels. Direct compatible merging and track-only copying retain their separate passthrough behaviour.");
            topic.text("Media Tools provides explicit track selection, reordering, subtitle additions, styling and audio extraction. Check discovered tracks to keep, arrange them in the required order and review the output container before queuing the task. No language is automatically selected for retention.");
            topic.text("Timing edits remain pending until Apply Timing or Enter. Pending edits must be applied or reverted before changing cues, leaving Media Tools, exporting or queuing subtitles. Invalid text stays visible for correction; the previous valid timing is retained. Revert Timing restores the committed cue values.");
            topic.text("Subtitle Undo and Redo share up to 100 steps within an estimated 64 MiB history budget. Older steps are discarded when the budget is reached. Oversized snapshots cannot be recorded; a visible notice explains this and the current document remains open. Title, language and cue edits support Undo and Redo.");
            topic.note("Separate subtitle files can remain alongside a video; embedding depends on container support, while burning styled subtitles permanently changes the picture. These are deliberate Media Tools choices, separate from ordinary library compression.",
        );
        },
    );
    section(
        &mut topics,
        "Formats & tracks",
        "Auxiliary data tracks",
        |topic| {
            topic.value(
                "Omit auxiliary data tracks",
                if settings.omit_auxiliary_data_tracks {
                    "On"
                } else {
                    "Off (default)"
                }
                .to_owned(),
            );
            topic.text("Data tracks can contain timecode or camera metadata. They are separate from picture, sound and subtitles.");
            topic.heading("Retry skipped videos");
            topic.text("If you can discard this metadata, enable Omit Auxiliary Data Tracks under Compression > Encoding. Tick the skipped videos in the queue and choose Process Selected.");
            topic.text("For a saved batch, choose Resume With Data Tracks Omitted when this is the only setting you changed.");
            topic.warning("If you need the metadata or do not recognise a stream, use Review Tracks before deciding what to keep.");
        },
    );
    section(
        &mut topics,
        "Formats & tracks",
        "Chapters & programme metadata",
        |topic| {
            topic.text("Merging offsets ordinary chapters to each joined part. Trimming keeps the chapter portions that remain and updates their times. Programme metadata comes from the first merged video or the original trimmed video. Chapter times and retained tags are verified before publication.");
            topic.text("Matroska retains additional chapter tags. MP4 supports ordinary chapter titles but cannot retain every auxiliary chapter field; choose Matroska when these fields are present. Invalid, overlapping or shifted chapter timelines require individual review rather than being silently discarded.");
            topic.text("Encoded merging requires a known square-pixel picture. Compatible direct merging preserves other pixel aspect ratios. The preview honours the source display aspect ratio, including anamorphic video.");
            topic.text("Subtitle, burn-in and companion assets are included in queue approval hashes. Changing one after queuing holds the operation for fresh review instead of silently using different content.");
        },
    );
    section(
        &mut topics,
        "Formats & tracks",
        "Disc import & backup",
        |topic| {
            topic.text("Media Tools > Discs uses the separately installed MakeMKV engine. Select a physical disc, image or disc folder, read the titles, choose an output and add titles to the shared queue.");
            topic.text("Import copies the selected titles without video compression. MakeMKV track-selection preferences apply. Review imported audio and subtitles in Audio & Subtitles before compression. Chapters and supported track metadata are retained by the engine.");
            topic.text("Disc Backup is available for physical discs only. Decrypt Backup requests the engine's supported decryption. Licensing and drive compatibility remain controlled by MakeMKV.");
            topic.text("Stop After Current Title saves the queue after the current title completes. Restart processing with the remaining ready jobs selected. After an interruption, review retained output before retrying into a new destination. Originals are never replaced or deleted.");
            topic.text("Output is checked for readable media metadata. A full Integrity & Repair scan provides a deeper decode check. Streaming is not supported by the inspected engine version. Firmware tools and registration stay in MakeMKV.");
        },
    );
    section(&mut topics, "Video encoding", "Codec & encoder", |topic| {
        topic.text("H.264 has broad playback compatibility. HEVC can provide useful savings at the cost of greater decoding requirements. AV1 can be efficient but software encoding can take considerably longer and older players may lack support. No codec guarantees a particular saving or picture quality.");
        topic.text("CPU uses x264, x265 or AOM AV1 for the selected codec. NVIDIA, Intel and AMD use their supported hardware encoders. A compatible GPU, driver and FFmpeg build are required; choosing a vendor does not establish that the device supports every codec.");
        topic.text("A short capability encode checks the selected hardware and source format before an original is moved. Unsupported combinations fail with an explanation instead of silently switching to another encoder.");
        topic.text("Software presets trade encoding time against compression effort. NVIDIA exposes P1 to P7. Other hardware encoders use their supported defaults. Hardware encoding can finish sooner but may produce a larger result for similar visible quality.");
        topic.text("Quality numbers are encoder-specific. Matching CPU, GPU or codec values do not establish matching quality or size. Compare a sample using the intended player before replacing a library.");
        topic.link(
            "FFmpeg: encoder documentation",
            "https://ffmpeg.org/ffmpeg-codecs.html",
        );
    });
    section(
        &mut topics,
        "Video encoding",
        "Quality & video bitrate",
        |topic| {
            topic.text("Quality is the recommended default. It targets visual quality and allows bitrate and size to vary with picture complexity. A lower quality number retains more detail and usually requires more space. It is not a percentage reduction.");
            topic.text("Average Bitrate targets the video stream in kbit/s. A rough video-only size is bitrate multiplied by duration and divided by eight. Audio, subtitles, attachments and container overhead add to the result; this is not an exact final-size guarantee.");
            topic.text("Two-pass H.264 software encoding analyses the picture before the final encode to distribute an average bitrate more effectively. It takes extra time and is available only for the supported CPU H.264 bitrate workflow. Quality mode and hardware encoders do not use this option.");
            topic.text("Minimum Saving remains an independent acceptance check. A bitrate target or quality selection does not override preservation, validation or source-recovery rules.");
        },
    );
    section(
        &mut topics,
        "Video encoding",
        "CPU picture quality (CRF 18 to 28)",
        |topic| {
            let active =
                settings.encoder == "cpu" && settings.advanced_encoding.rate_control != "bitrate";
            topic.text("For CPU · x265, CRF means Constant Rate Factor. Lower values favour picture detail and usually produce larger files. Higher values permit more detail loss to reduce size. CRF targets quality rather than a fixed bitrate or file size.");
            topic.text("Default: CRF 20. These bands are practical starting guidance; they are not quality guarantees.");
            topic.setting("18–19",
            "More detail",
            "Conservative settings for retaining fine texture. Savings may be modest with an already efficient source.",
            active && settings.crf <= 19,
        );
            topic.setting(
                "20–21",
                "High quality",
                "A detail-focused starting point. Compare motion, texture and dark scenes.",
                active && (20..=21).contains(&settings.crf),
            );
            topic.setting(
                "22–23",
                "Balance quality and size",
                "A stronger size/detail trade-off. Inspect faces, foliage and small text.",
                active && (22..=23).contains(&settings.crf),
            );
            topic.setting(
                "24–25",
                "Prioritise smaller files",
                "More detail loss is accepted; fine texture may soften or disappear.",
                active && (24..=25).contains(&settings.crf),
            );
            topic.setting("26–28",
            "Stronger compression",
            "More visible artefacts are possible. Inspect grain, dark gradients and fast motion carefully.",
            active && settings.crf >= 26,
        );
            topic.note("All exposed picture encoders are lossy at these settings. CRF is not a percentage, and a particular value cannot promise a particular saving. Different codecs and GPU quality values use different scales.",
        );
            topic.link("Official x265 explanation of CRF", "https://x265.readthedocs.io/en/master/cli.html#quality-rate-control-and-rate-distortion-options");
        },
    );
    section(
        &mut topics,
        "Video encoding",
        "CPU speed presets",
        |topic| {
            topic.text("The CPU preset controls how much work x265 spends looking for efficient compression. Slower presets generally improve compression efficiency, at the cost of more encoding time. They do not change playback speed.");
            topic.text("Default: Balanced, which passes the medium preset to FFmpeg.");
            topic.setting(
                "Very fast",
                "veryfast",
                "Prioritises finishing sooner; can give up some compression efficiency.",
                settings.encoder == "cpu" && settings.preset == "veryfast",
            );
            topic.setting(
                "Fast",
                "fast",
                "A time-saving compromise when Balanced takes too long.",
                settings.encoder == "cpu" && settings.preset == "fast",
            );
            topic.setting(
                "Balanced",
                "medium",
                "The default compromise between encoding time and compression efficiency.",
                settings.encoder == "cpu" && settings.preset == "medium",
            );
            topic.setting("Slow",
            "slow",
            "Spends more time on compression decisions; useful if extra processing time is acceptable.",
            settings.encoder == "cpu" && settings.preset == "slow",
        );
            topic.setting("Slower",
            "slower",
            "More computation again; the additional space saving may be small for some material.",
            settings.encoder == "cpu" && settings.preset == "slower",
        );
            topic.note("Benchmark the same video at the same CRF when comparing presets. There is no fixed speed multiplier or guaranteed size ordering for every source.",
        );
            topic.link(
                "Official x265 preset trade-offs",
                "https://x265.readthedocs.io/en/master/presets.html",
            );
        },
    );
    section(&mut topics, "Video encoding", "Resolution", |topic| {
        topic.text("Default: Keep original. The Resolution selector in the sidebar can instead limit the output height to 2160, 1440, 1080, 720 or 480 pixels. This is a maximum, not a request to enlarge smaller videos.");
        topic.text("When a video is taller than the chosen limit, it is reduced while preserving its aspect ratio. The encoder uses an even output width for compatibility. Videos at or below the height limit are not upscaled.");
        topic.text("For example, reducing 3840 × 2160 video to 1920 × 1080 reduces the pixel count by 75%. That does not mean the file will be 75% smaller: scene detail, motion, CRF and copied audio or subtitle streams all affect the final size.");
        topic.text("A lower resolution can give a useful saving when a large original is viewed mainly on a phone or smaller screen. Fine text and distant detail are reduced permanently. Use 1080 as a trial for 4K footage, then review it on the largest intended playback screen.");
        topic.warning("A sample made at another resolution does not represent this setting. CRF still targets visual quality, so neither a height limit nor CRF guarantees a particular output size.");
    });
    section(&mut topics, "Video encoding", "Frame rate", |topic| {
        topic.text(format!(
            "Current: {}. Default: Keep Original.",
            crate::model::frame_rate_label(&settings.max_frame_rate)
        ));
        topic.text("Frame rate is the number of video frames displayed each second. Keep Original preserves the source timing. A maximum frame rate reduces only progressive videos above the selected limit; lower-rate videos are never increased. The same cap can be applied to a mixed batch.");
        topic.text("Available caps are 25, 29.97, 30, 50, 59.94 and 60 fps. The 29.97 and 59.94 choices use the exact broadcast fractions 30000/1001 and 60000/1001. These settings discard frames during encoding without speeding up the programme or changing the audio timing.");
        topic.text("Reducing 50 fps to 25 fps keeps an even cadence, taking one frame for each pair. Motion becomes less smooth. Reducing 50 fps to 30 fps needs uneven frame selection and can produce judder, especially in pans, sport and camera movement. For 59.94 fps material, 29.97 fps provides the corresponding even reduction.");
        topic.text("Fewer encoded frames can reduce processing time and file size, but the saving is not proportional to the frame count. Codec decisions, picture quality, scene movement and copied audio all contribute. A 50-to-25 conversion does not promise a 50% saving. Estimate Saving and a sample use the selected cap.");
        topic.text("Interlaced footage uses fields. A source reported as 25 interlaced frames per second can contain 50 fields, which is different from 50 progressive frames. Frame Rate does not silently deinterlace. The separate Deinterlace control must be explicitly enabled for supported interlaced conversion; unknown frame rates still require review.");
        topic.text("Lowering the frame rate permits a fresh encode of an existing HEVC or AV1 video. For MP4 to MKV, a compatible video already below the cap can be copied directly if no other processing is required.");
        topic.note("Start with Keep Original. For space-saving trials on 50 fps progressive footage, compare 25 fps with the original motion before processing a batch. SSIM/VMAF compare matching selected frames and do not measure the smoothness lost by discarding frames.",
        );
        topic.link(
            "FFmpeg: frame-rate conversion filter",
            "https://ffmpeg.org/ffmpeg-filters.html#fps",
        );
    });
    section(&mut topics, "Video encoding", "Picture filters", |topic| {
        topic.text("Filters are optional and start disabled. Crop removes the entered number of pixels from each edge before resizing. Values must leave a valid picture with supported dimensions; invalid crops are rejected before source movement. Cropping permanently removes content and is not automatic black-bar detection.");
        topic.text("Deinterlace converts supported field-based video to progressive frames. Denoise can reduce picture noise but also removes texture; choose the lightest useful setting and review motion and fine detail. Filtering can add CPU work even when a hardware encoder is selected.");
        topic.text("HDR and unsupported colour or complex-stream inputs retain their preservation safeguards. These controls do not add HDR conversion or tone mapping. Quality measurements after cropping or filtering must be interpreted against the changed picture.");
    });
    section(
        &mut topics,
        "Video encoding",
        "Re-encoding HEVC & AV1",
        |topic| {
            topic.heading(if settings.include_efficient_codecs {
                "Current choice: re-encode existing HEVC / AV1 videos."
            } else {
                "Current choice: skip further compression of HEVC / AV1 (default)."
            });
            topic.text("Efficient codec: skipped is a precaution against another lossy encode. HEVC and AV1 files can still have high bitrates; the codec name does not establish that a file is already as small as it can reasonably be.");
            topic.text("Enable Re-encode HEVC / AV1 in the sidebar to attempt further compression. The output uses the selected codec. This permits further quality loss and may give little or no saving with an already compact source.");
            topic.text("With CPU · x265, try CRF 22–24 and the Slow preset on one sample for stronger compression. If more space is needed and that quality is acceptable, compare a fresh sample at CRF 24–26. These are practical trial settings, not promised quality levels or compression ratios.");
            topic.text("Slow can improve compression efficiency but takes longer. A higher CRF accepts more detail loss. Minimum saving only decides whether to accept a completed encode; increasing it does not make files smaller.");
            topic.warning("If using a sample to choose settings, create a new one after changing those settings. HDR and other preservation safeguards still apply when processing without a sample.");
            topic.text("With Matroska selected, compatible HEVC or AV1 in MP4 can be copied into an MKV without re-encoding. If the selected resolution, frame rate or other encoding settings require a change, the video is encoded and checked against Minimum Saving.");
        },
    );
    section(
        &mut topics,
        "Analysis & quality",
        "Processing & sample review",
        |topic| {
            topic.text("During processing, the top strip shows the active operation, remaining compression videos and estimated finish when available. Details opens timing and results.");
            topic.text("Open Analysis and use Choose Video… to inspect a file, or From Queue to review a scanned video. Preview File opens the original in EncBy’s player. Estimate Saving encodes short excerpts for a size estimate and picture comparison. Create Full Sample measures the actual change in size, and Measure Quality compares the full sample with its original.");
            topic.text("Try a quality or bitrate setting and run the estimate again to see how that video responds. Minimum Saving is the threshold for accepting an output. Apply to Compression copies your trial settings when you are ready to use them for a batch.");
            topic.text("Use Scan Source to list videos without processing them. When the Compression queue is empty, you can also drop videos or folders from File Explorer into the window. Drop several items from the same parent folder to scan them together. Check the count, destination and file handling beside Process Source or Process Selected. Process Source still discovers and processes a new source in one step. More Actions includes Process All Remaining.");
            topic.text("Saved batches show videos left to process or held for review. Resume Batch uses the saved settings. When your only change is enabling data-track omission, Resume With Data Tracks Omitted also retries videos skipped solely for data tracks.");
            topic.text("For a review batch that preserves every original, choose Copy To Separate Output and select a separate output folder. Review those copies, then use Review All Completed Outputs to move them back and choose whether to retain or replace matched originals. Replacement modes do not pause for manual review after each output.");
            topic.text("To reopen a saved sample, select the matching source, output, job storage and encoding settings, then choose Load Sample in Analysis. Verification checks both files against the completed sample record. Large files can take time to verify.");
            topic.text("A successful load restores the size comparison and review controls. A changed, missing or incomplete sample cannot be loaded; create a new sample for another review copy. Loading a sample does not start processing.");
            topic.note("If Create Sample failed, retry Create Sample after resolving the reported error. Retained staging is recovery data, not a completed review sample. Keep retained originals and journals until recovery has finished.",
        );
        },
    );
    section(
        &mut topics,
        "Analysis & quality",
        "Estimate saving",
        |topic| {
            topic.text("Estimate Saving encodes short excerpts of the selected video using the current settings, then estimates its full compressed size. It applies to that video; it is not a measured saving for every file in the directory.");
            topic.text("The estimated size and saving range are approximate. An excerpt can contain more or less movement, grain or detail than the rest of the video. Copied audio and other streams can also make a duration-based estimate less accurate.");
            topic.text("Use a representative part of the video where possible. Changing CRF, preset, resolution, frame rate, container or the selected file requires a new estimate. No estimate establishes that the quality is acceptable.");
            topic.note("Create Sample compresses one complete video and shows its actual original and compressed sizes. Review its picture and sound when choosing settings. A mixed library can achieve different savings on different videos.",
        );
        },
    );
    section(
        &mut topics,
        "Analysis & quality",
        "Minimum saving (0 to 99.9%)",
        |topic| {
            topic.text(format!(
                "Current: {:.1}%. Default: 10%.",
                settings.min_saving_percent
            ));
            topic.text("This is an acceptance threshold applied after encoding. At 10%, a 5 GiB original needs a result of 4.5 GiB or smaller. If it saves less, the original is retained or restored and the compressed result is discarded.");
            topic.text("Lower the threshold to accept modest savings. Raise it to avoid replacing files for a small gain. Raising it does not alter CRF, improve quality or force a smaller output; an unsuccessful attempt can still take the full encoding time.");
            topic.note("Even at 0%, a re-encoded output must be smaller than its original. Container-only conversions can be similar in size and still require stream and decode verification.",
        );
        },
    );
    section(
        &mut topics,
        "Analysis & quality",
        "Picture comparison & measurements",
        |topic| {
            topic.text("Picture Comparison loads automatically after Estimate Saving or a full sample. An estimate keeps one temporary representative excerpt, normally eight seconds near the middle; its label states where it starts in the original. Short videos are compared in full. The original side uses the matching source offset, so both pictures show the same point in time.");
            topic.text("Open Full Screen enlarges the synchronised side-by-side view. Play and Pause control both pictures together; the Position slider pauses while dragged and seeks both pictures on release. Refresh Frame reloads the selected position. Escape exits full screen, and Space toggles playback there. Comparison playback runs at 24 fps, with aspect ratio preserved and up to 1920 × 1080 pixels per pane. It does not change the encoded video's frame rate or dimensions.");
            topic.text("The built-in comparison can play sound from the original or compressed side, with audio-track selection, mute and volume. Only one side supplies sound at a time. Seeking, playback speed and loop controls help review the same interval repeatedly. Sound follows the playback device clock instead of the decoder's speed.");
            topic.text("Text subtitle tracks can be selected for each picture. Unsupported bitmap subtitle formats require review in a compatible external player. Subtitle selections and sound controls change preview only; they do not edit or encode the media.");
            topic.text("Open Original and Open Sample or Open Excerpt use the default player for full-resolution checks. The temporary estimate excerpt is removed when replaced or the app closes normally; full samples remain available for review. The in-house player uses the existing FFmpeg tools and Windows audio output, without a separate player runtime.");
            topic.text("Create Sample and Estimate Saving help compare results before processing. A batch can also start directly. Compare Full Sample switches back when one is available. Measure Quality analyses the full sample using the available SSIM and VMAF filters. It shows progress for each pass and an estimated time remaining once enough processing data is available.");
            topic.note("After settings change, an older sample no longer represents them. One sample does not establish the quality of every type of footage in a mixed library.",
        );
        },
    );
    section(&mut topics, "Analysis & quality", QUALITY, |topic| {
        topic.heading("SSIM · Structural Similarity Index");
        topic.text("Compares brightness, contrast and image structure between matching frames. Scores are usually between 0 and 1 for ordinary video comparisons; higher is more similar, and 1 means identical compared images. SSIM 0.9557 indicates high structural similarity, not 95.57% retained picture quality.");
        topic.heading("VMAF · Video Multimethod Assessment Fusion");
        topic.text("Netflix's model predicts perceived picture quality from several image measurements. The usual scale is 0 to 100, with higher scores closer to the reference under that model. A score near 100 is a near-reference prediction, not proof of identical pixels. VMAF 75.6170 is below near-reference level; inspect the visible differences. It does not mean 75.6170% quality remains.");
        topic.text("There is no universal pass mark. Compare scores using the same model and processing method. Content, display size and viewing distance affect how useful a score is. A whole-video average can hide poor scenes; inspect motion, small text, grain and dark areas, and check sound separately.");
        topic.warning("For a reduced-resolution sample, the original is resized to the output dimensions before scoring. These numbers do not measure all detail removed by downscaling. Compare the full-size original visually as well.");
        topic.warning("For a reduced-frame-rate sample, the reference uses the same frame selection before scoring. The numbers do not measure lost motion smoothness; compare playback at each original and output frame rate.");
        topic.warning("Cropping and deinterlacing are matched in the reference for comparable picture geometry and timing. Cropped-away content is outside the score. Reference noise remains unchanged so denoising differences remain visible to the metrics; inspect the result to judge whether those changes are useful.");
        topic.link(
            "SSIM: original authors' explanation",
            "https://www.cns.nyu.edu/~lcv/ssim/",
        );
        topic.link(
            "VMAF: Netflix's score interpretation",
            "https://netflixtechblog.com/vmaf-the-journey-continues-44b51ee9ed12",
        );
        topic.link(
            "VMAF: model assumptions and limitations",
            "https://github.com/Netflix/vmaf/blob/master/resource/doc/faq.md",
        );
    });
    section(
        &mut topics,
        "Analysis & quality",
        "Output & preservation checks",
        |topic| {
            topic.text("For supported inputs, the video is re-encoded to HEVC. Resolution stays the same unless a lower maximum height is selected; progressive frame rate stays the same unless a lower maximum frame rate is selected. Audio and other supported streams are copied rather than re-encoded. Keep original retains the complete filename; MP4 or MKV retains the basename and changes the extension where needed.");
            topic.text("The engine validates the result before publishing. Some inputs are skipped for preservation, including existing HEVC/AV1 by default, HDR, interlaced material without explicit deinterlacing, rotation and unsupported containers or stream layouts. Read the queue and log for the actual reason.");
            topic.text("When reviewing a sample, compare several points: detailed and dark scenes, rapid movement, faces and on-screen text. Play the sample on the intended mobile or TV playback device, and listen for synchronisation issues.");
            topic.note("Passing automated validation establishes structural checks; it does not establish identical visual quality.",
        );
            topic.link(
                "Official FFmpeg libx265 options",
                "https://ffmpeg.org/ffmpeg-codecs.html#libx265",
            );
        },
    );
    section(
        &mut topics,
        "Queue & recovery",
        "Queue, selection & columns",
        |topic| {
            topic.text("The queue starts collapsed and opens when work is added. Bottom is the default position; the right dock falls back to the bottom when the available width is too small. Use the icon at the start of the queue bar to collapse or reopen it. Processing continues while the panel is collapsed.");
            topic.text("Newly scanned videos start selected. Completed videos are deselected automatically. A completed row can be checked again for review or return; it is excluded from Process Selected. Select All and Select None apply to the displayed compression rows.");
            topic.text("The All view combines operations. Its Compression Actions menu affects compression rows only. Integrity & Repair and Media Tools have their own actions and selection controls.");
            topic.text("The essential columns are visible by default. Open Queue Management > Columns in the queue menu to show technical columns. Drag header boundaries to resize; double-click a boundary to fit its contents. Each table remembers its columns and sorting. Reset Columns is available in the menu and by right-clicking a header.");
            topic.text("Analyse File opens the focused video in the Analysis tab. Removing or clearing rows changes only the queue view. Undo restores the most recent removal during the current session; its availability ends when the source or processing context changes. Large removals can exceed the bounded Undo allowance, with a message explaining if Undo is unavailable.");
        },
    );
    section(
        &mut topics,
        "Queue & recovery",
        "Shared queue dock",
        |topic| {
            topic.text("Compression, Integrity & Repair and Media Tools share a queue dock. It follows the current page. Choose View > All Operations for a combined list. For a file preview, saving estimate or quality measurements, open Analysis.");
            topic.text("The dock starts collapsed so an empty queue leaves room for the main controls. New queue items or results open it automatically. The collapse button keeps it closed during ordinary progress updates; adding more items reveals it again. Clearing the visible queue collapses it, while Activity and Log remain accessible.");
            topic.text("App Settings > General > Queue Dock selects Bottom or Right. Position and preferred size are saved. Both positions can be resized or collapsed. Compact windows use the bottom while retaining the selected right-hand preference.");
            topic.text("When results load, automatic sizing allows several rows where space permits. Dragging the dock divider sets a preferred size. A smaller window can temporarily limit that size without replacing the saved preference. Reset Dock Layout restores automatic sizing.");
            topic.text("Compression rows have selection checkboxes. Ctrl-click toggles individual rows; Shift-click selects a range in the displayed sort order. Queue Actions remains available without a mouse context menu. Process Selected uses checked videos. Process All Remaining runs the unfinished queue. Before a scan, Process Source uses the chosen source and its subfolders.");
            topic.text("Add Videos and Add Subfolder append metadata within the selected source folder without starting processing. Duplicate paths are ignored. Remove Selected Rows (previously Remove From Queue) leaves media untouched. Removed compression rows stay out until added again or rescanned. Integrity removal hides a result without changing its saved report or compression avoidance. Media Tools removal cancels an unstarted queue entry and retains source and published media.");
            topic.text("Right-click a row for relevant selection, processing, recovery and location actions. Each action has its own line, with secondary actions grouped in short submenus. Repair Container and Salvage Playable Content are directly available for integrity results. Open Original and Open Output open media; location actions open their folders. Output actions become available when the recorded location exists. Active operations disable queue mutation and conflicting processing actions.");
            topic.text("Clear Queue clears the displayed operation list without deleting media. Integrity reports and compression avoidance remain available after clearing the integrity view.");
            topic.text("Start Selected is available beside Add Selected To Queue in Media Tools and in the queue. Verified outputs leave the pending count and are deselected automatically.");
            topic.text("For a verified single-video track copy, Replace Original… opens a return preview. Review the source and destination and confirm replacement. The app verifies both files before removing the matched original.");
            topic.text("In Media Tools, stopping leaves unstarted tasks Ready. Retry Selected rechecks failed or stopped tasks before returning them to Ready; completed tasks cannot be retried. If a source has changed since review or an output already exists, review and queue a new task instead.");
            topic.text("Adding Media Tools tasks prepares full SHA-256 source approvals in the background. Byte progress and cancellation remain available; ordinary discovery stays metadata-only. Starting a task verifies those approved bytes again. Protected input handles remain held during processing, with a further content check for network or uncertain source volumes before publication. Large sources require additional reads for these checks.");
            topic.text("Column headings remain visible while scrolling. Click a heading to sort, drag its right divider to resize, or double-click the divider to fit the contents. Repeat the double-click to restore the previous width. Flexible columns fill available space.");
        },
    );
    section(
        &mut topics,
        "Queue & recovery",
        "Progress & estimated time",
        |topic| {
            topic.text("Completed counts verified returned outputs. Skipped videos and failures are shown separately; stages never count as additional videos. Total is the selected batch size, including skipped entries. A maximum resolution does not itself skip videos already at that resolution.");
            topic.text("Overall ETA uses eligible queued videos' duration, selected output resolution and frame rate, combined with observed processing time. Known HEVC/AV1 skips are excluded when re-encoding is off and the frame-rate cap does not reduce the source rate. Input file size alone is not an encoding-work measure. The displayed range is approximate; current-operation ETA is shown while the overall estimate learns or details are missing.");
            topic.text("Sample quality estimates are hidden after 15 seconds without a progress update. The last measured percentage remains visible and the display explains that it is waiting for fresh progress.");
            topic.text("Measure Quality compares a full sample with its original. Analysis shows the measurements when they are ready.");
            topic.text("ETA starts after at least 15 seconds of measurable progress. Recent throughput is combined with the overall rate so sustained slowdowns affect the estimate. Paused time is excluded, and estimates are hidden when progress stalls.");
            topic.text("Ranges describe observed variation, not a guaranteed finish time. Copying, encoding, decoding and verification are measured separately. A current-step estimate does not include later stages that have not been measured; unknown estimates show Calculating.");
            topic.text("Current Step describes the work reported by the active stage. Whole File and Overall are separate scopes; a new stage is not evidence that its complete file or library has finished. Preparing, waiting and unavailable progress remain labelled rather than being presented as measured completion.");
            topic.text("After the CPU budget changes, recent throughput can differ from the previous rate. An estimate returns to Calculating until enough fresh progress is available. Pauses and stalls must not be treated as processing throughput.");
            topic.text("Compression metadata probes have a 90-second deadline and bounded output capture. Timeout, cancellation or excessive metadata stops that tool process; the transaction retains or restores its original. Encoding progress and diagnostic tails are also bounded during long runs.");
        },
    );
    section(
        &mut topics,
        "Queue & recovery",
        "Saved batches & resume",
        |topic| {
            topic.text("Compression batches save their exact queue and processing settings before media work starts. Paused, stopped or interrupted batches appear under Saved Batch after reopening. Review Queue loads the saved list; Resume Batch restores recorded completed results and checks each remaining source before processing with the saved settings. Completed media is not checked again. Manual batches never restart automatically.");
            topic.text("Resume Batch keeps its recorded destinations and settings. A fresh run can use a different output or encoding settings after checking that the recorded source is unchanged. An existing completed destination is never silently overwritten.");
            topic.text("Verified completed outputs are hash-checked and skipped. A valid staged copy or validated output can be reused by the engine. An incomplete encode restarts only that video. Changed or unavailable items remain for review while independent items can continue. Missing original content cannot be recreated.");
            topic.text("Stop After Current Video finishes verification and return before saving the remaining queue and stopping. Concurrent mode finishes all already-active videos. Finish Current Video & Close then closes safely. Resume Batch restores the saved manifest without a folder rescan or full media recheck; each pending source is validated before processing. An active recovery checkpoint remains until completion.");
            topic.text("Recovery records remain separate from Remember This Location and temporary cleanup. Keep the selected job storage available until pending recovery is resolved. Saved elapsed time continues after reopening, excluding time while the app was closed. ETA is measured again after continuation.");
        },
    );
    section(
        &mut topics,
        "Queue & recovery",
        "Return completed videos",
        |topic| {
            topic.text("On Compression, open More Actions and choose Review All Completed Outputs. The app reviews the listed videos, or scans the selected source first if the queue is empty. The queue context menu provides Return > Return Selected with its item count, plus Return > Return This Video for the row under the pointer. A return scan does not change the compression queue. Use the same job storage that was used for compression. Nothing is moved until the preview is confirmed.");
            topic.text("The movable return-review window keeps the main app available for navigation and settings. It does not reserve the files while reviewing; every selected pair is checked again before the return starts. The preview shows each original, completed copy and proposed return location. The completed container extension is retained, so an MKV returns beside its MP4 original. Unmatched, incomplete and conflicting pairs require review. Returning to the same container requires Replace After Verification; the original is retained under a recorded temporary backup until the returned copy is verified.");
            topic.text("Originals are kept by default. Replace After Verification permanently removes only the matched, unchanged original after its returned copy has passed full content verification. Confirmation is required. Removal does not use the Recycle Bin.");
            topic.text("Move to Source removes the separate completed copy only after the returned copy has been verified. Copy to Source keeps both completed copies. Existing identical returned media can be recognised on a retry; different destination content is never overwritten.");
            topic.text("After an in-app move, empty output folders are removed only when their creation and identity are recorded. Older batches without ownership records, externally moved outputs and unverified folders remain for review. The result shows removed and retained folders, with reasons where available.");
            topic.text("After reopening, use More Actions with the same job storage. Review Pending Original Returns retries files held by Move & Return. Review Manual Output Returns continues an interrupted return of separate compressed copies. Both use the recorded paths, even when no source is selected.");
            topic.text("After an interrupted compression transfer, reconnect the source or destination and retry the return. EncBy verifies its recorded partial and continues copying from the verified byte count. It reclaims its own inactive file locks and keeps disputed files available for review.");
            topic.text("Stop cancels at a safe boundary. Retry Folder Cleanup checks the returned copies and removes verified empty output folders.");
        },
    );
    section(
        &mut topics,
        "Queue & recovery",
        "Integrity, repair & salvage",
        |topic| {
            topic.text("Use Choose Folders to scan directories or Choose Video Files to check one or more videos. Both offer the same recovery controls.");
            topic.text("A full integrity scan decodes readable video and audio. No Errors Detected means this check found no decoder errors; it does not verify original content or torrent pieces.");
            topic.text("Decode Coverage is a media timeline, not a disk-sector scan. Green marks decoded coverage without detected errors, red marks detected or approximate error regions, grey marks untested time, and amber marks deliberately concealed output intervals. Labels and time details accompany the colours.");
            topic.text("Repair Container remuxes readable tracks without changing their codecs. Salvage Playable Content re-encodes recoverable picture and sound into a separate copy, which can omit damaged material. Originals remain unchanged.");
            topic.text("Container repair and salvage have separate attempt histories: Not Attempted, Queued, In Progress, Succeeded, Failed or Stopped. Older reports without an attempt record show Unknown. A failed container repair does not mean salvage has been attempted.");
            topic.text("A strict decode check can stop at the first error. Time beyond that point is Untested, rather than proven missing. Validated output and unverified output are labelled separately; a failed retry retains any previously validated output.");
            topic.text("Conceal Short Gaps is off by default. It can repeat a decoded frame and generate silence only for identifiable internal gaps up to 2 seconds each, with a combined 10-second limit. Unknown or long gaps require review; an unverified tail is never automatically padded.");
            topic.text("Fill Short Video Gaps checks the highlighted result after ordinary recovery. It can generate one to three missing pictures between two readable frames in a continuous shot. Preview AI Frame Repair compares the affected sections and the local report marks their timestamps. The generated copy retains the existing audio tracks.");
            topic.warning("Matching file size, adding filler or passing a decode check cannot make an incomplete torrent complete. Torrent verification requires the exact expected bytes. Repair and salvage reports retain this distinction.");
        },
    );
    section(
        &mut topics,
        "Performance & storage",
        "CPU limit & background processing",
        |topic| {
            topic.text("CPU Limit is a maximum combined CPU allowance for processing tools, including concurrent encoders. It is available beside Pause, Resume and Stop, in the collapsed queue and under App Settings > General > Processing Resources.");
            topic.text("The Active CPU Limit starts at 100%, which removes the processing cap. Background Processing is off by default; enabling it selects a separate remembered limit starting at 50%. Background Processing also lowers the Windows scheduling priority of processing tools and asks Windows to give bulk file reads and writes lower priority. This helps other apps, including browsers playing audio. The slider sets the CPU limit for the selected mode from 10% to 100%.");
            topic.text("The CPU cap and scheduling priority update during a run. In Background Processing, new batch and sample encodes also use fewer codec and filter threads to reduce short bursts of CPU demand. An encode already in progress keeps its thread count until it finishes. This can extend processing time.");
            topic.text("The percentage is an upper budget, not a target utilisation or a total-app or GPU limit. Storage transfers, hardware encoding and source complexity can keep actual CPU usage below it. The interface, previews and Rust copy/hash workers remain outside the processing cap.");
            topic.text("If a change fails, the controls show the applied mode and CPU limit. Retry Worker Update sends an accepted change to the running batch again. Time estimates refresh as new work completes.");
            topic.text("Processing settings remain locked while work is active. Section headings, scrolling and click-to-open help remain available for reviewing the settings without changing the running job.");
        },
    );
    section(
        &mut topics,
        "Performance & storage",
        "Processing mode & concurrent files",
        |topic| {
            topic.text("Sequential completes the transfer, compression, verification and return of one video before starting the next. It is the recommended starting point, gives one encode access to the available CPU or GPU resources and limits how many originals are staged at once.");
            topic.text("Concurrent allows two to four videos to encode at once, starting at two. It can help when a single encode leaves spare resources, but extra jobs compete for CPU, GPU encoding capacity, memory, video memory and disk or network bandwidth. It may reduce the speed of each file and does not guarantee a faster batch.");
            topic.text("Concurrency does not increase free storage. The admitted group must still fit the working-drive reserve and input cap, and staged originals remain protected until publication or restoration finishes. Large 4K videos can need substantially more memory than smaller files.");
            topic.note("Start with Sequential. Increase concurrency gradually only while the PC, graphics card and storage have capacity. Lower the limit if the PC becomes unresponsive or an encoder reports insufficient resources.",
        );
        },
    );
    section(
        &mut topics,
        "Performance & storage",
        "Drive reserve (50 to 300 GiB)",
        |topic| {
            topic.text(format!(
                "Current: {:.1} GiB. Default: 100 GiB.",
                settings.reserve_gib
            ));
            topic.text("This is space the job aims to leave free on the local working drive. It is excluded from the staging budget; it is not the amount allocated to a batch.");
            topic.text("A larger reserve leaves more room for Windows and other applications, but reduces the size of batches that can fit. A smaller reserve allows larger batches while leaving less spare capacity.");
            topic.note("The engine checks free space again during transfers and encoding. Other programs can still consume space. GiB uses 1,073,741,824 bytes, so figures can differ from a drive's advertised GB capacity.",
        );
        },
    );
    section(
        &mut topics,
        "Performance & storage",
        "Batch size (Auto or 1 to 400 GiB)",
        |topic| {
            topic.text("Default: Automatic. Sequential completes one video at a time within the available working space. Concurrent schedules a limited group within the active-file limit, available space and reserve. Larger folders are handled in smaller groups; the complete library does not have to fit locally.");
            topic.text("A manual limit caps the original video bytes admitted together. In Sequential mode it applies to the individual video; in Concurrent mode it also limits the admitted group. It does not cap output size or change picture quality. Free-space checks still apply.");
            topic.text("Sequential returns or restores each video before starting the next. Concurrent can keep several local originals while files finish independently. A smaller input cap can reduce how many videos can be admitted together.");
            topic.warning("A single video larger than a manual cap is skipped; files are never split into pieces. Raise the cap or use Automatic for that file.");
            topic.note("Allow space for both local originals and compressed outputs. The engine budgets conservatively, including an additional publication copy when output shares the working volume. A manual 100 GiB input cap can therefore require substantially more than 100 GiB free.",
        );
        },
    );
    section(
        &mut topics,
        "Performance & storage",
        "Job storage & temporary files",
        |topic| {
            topic.text("Job storage, compression controls, file handling, installer choices and App Settings are saved automatically. Source and output preferences are restored only when Remember This Location is ticked; both checkboxes are off by default. Saved batches retain the locations needed for recovery independently. Saving waits briefly after an edit, with a final save on normal exit. Manual batches wait for you to resume them after reopening.");
            topic.text("App Settings > General > Job Storage & Cleanup contains Job Storage Location. It chooses the local folder used for staging and job control files. The default is a dedicated Job Storage folder beside the executable. Browse selects another local fixed-drive folder; Use Default restores the default. This location must remain separate from the source and video output trees.");
            topic.text("Staged media uses its jobs subfolder. Private engine scripts, controls and progress files use app-runs and are cleared after the worker exits and its final report has been saved. Comparison playback streams frames in memory. One temporary estimate excerpt uses app-estimates until it is replaced or the app closes normally. Finished recovery records are saved with local job history and their working folders are cleared. Pending recovery data remains protected.");
            topic.text("Clean Temporary Files verifies inactive originals and local copies before removing safe leftovers. It preserves moved originals, unresolved recovery data and unpublished validated results. Large-file verification can take time. Open Job Reports opens the reports folder under local app data; failed or stopped runs also retain their diagnostic log there.");
            topic.text("On normal exit, completed or safely stopped integrity runs containing only their report are archived to local job reports and removed from job storage. Integrity folders containing recovered media, unverified outputs, incomplete work or unrecognised items are retained. Closing to the notification area keeps the app running and does not trigger exit cleanup.");
            topic.warning("Changing Job Storage Location does not move existing jobs or recovery data. Select the previous location to resume those jobs. Do not remove job storage while recovery is pending.");
            topic.note("Settings are stored in %LOCALAPPDATA%\\EncBy\\settings-en-GB.json. These local preferences contain selected paths. Scan results, running-job state and the session avoid list are not restored. Missing or invalid saved values use defaults; saved paths are retained even when their drives are temporarily unavailable.",
        );
        },
    );
    section(
        &mut topics,
        "App & automation",
        "Watch folders & handled history",
        |topic| {
            topic.text("Profiles select source, destination, readiness delay and processing settings. Queue For Review waits for approval; Process Automatically starts stable discoveries while the app is open. New or reset profiles use review mode unless automatic processing is explicitly enabled.");
            topic.text("Retry Now checks selected failures and starts the jobs that are ready. Return to Queue puts them back in Awaiting Review. They wait for Start Selected, even in automatic profiles.");
            topic.text("Handled Source History remembers unchanged sources after Clear Finished Queue. A complete, readable profile scan retires only records for absent or changed sources. Partial, cancelled, offline and unreadable scans retain their protection. A previously absent source that returns can be discovered again after its stable period; existing output destinations remain protected.");
            topic.text("Profiles > Handled Source History shows capacity and offers confirmed profile or global resets. Resetting retains media and queue entries, switches affected profiles to Queue For Review and returns waiting approvals to review. Save or discard profile edits first. History cannot be reset while its scan or processing work is active.");
            topic.text("History capacity is reserved before processing begins. If it is full, new work waits for safe pruning or an explicit reset instead of creating an output whose completion cannot be recorded. Exported watcher and completion-hook scripts enqueue discoveries; processing still follows the saved profile and requires the app to be open.");
        },
    );
    section(
        &mut topics,
        "App & automation",
        "Themes & colours",
        |topic| {
            topic.text("Open App Settings > Themes & Colours to select a colour theme, adjust contrast or create a custom theme. Custom themes also control the font family and size. Reset Theme restores the built-in palette.");
        },
    );
    section(&mut topics, "App & automation", "Interface zoom", |topic| {
        topic.text("Open App Settings > Interface Zoom. Zoom changes the size of the whole interface from 75% to 200%. Choose Reset to 100% to restore the default scale. Compact settings windows also offer a 100% button.");
    });
    section(
        &mut topics,
        "App & automation",
        "Keyboard shortcuts & accessibility",
        |topic| {
            topic.text("In Accessibility & Shortcuts, enable Larger Controls, Stronger Keyboard Focus Indicator, Reduce Interface Animation or Show Keybinds. Use Change to assign a shortcut and Escape to cancel capture.");
            topic.text("In App Settings and the Settings Guide, Ctrl+F focuses search. Type a setting name or a few keywords to filter the list. Clear restores the previous section. In the guide, F6 switches focus between the search and article. Use Page Up, Page Down, Home and End to read.");
        },
    );
    section(
        &mut topics,
        "App & automation",
        "Completion sound",
        |topic| {
            topic.text("Choose a finished sound in App Settings > General > Completion Sound. Preview a built-in sound, add your own or turn sound off.");
        },
    );
    section(
        &mut topics,
        "App & automation",
        "Multiple instances",
        |topic| {
            topic.text("Allow Multiple Instances is off by default. Enable it under App Settings > Startup & Window Behaviour to open separate windows. Windows share preferences. The last saved choices apply when you next open the app.");
        },
    );
    section(
        &mut topics,
        "App & automation",
        "Turn off displays",
        |topic| {
            topic.text("Choose Turn Off Displays in the top bar or the Power menu in a compact window. Cancel during the two-second countdown if needed. Processing continues while the screens are off. Move the mouse or press a key to wake the displays.");
            topic.note(
                "Shut down when done is a separate option for turning off the PC after processing.",
            );
        },
    );
    section(
        &mut topics,
        "App & automation",
        "Subtitle providers",
        |topic| {
            topic.text("Subtitle provider edits remain a draft until saved. Save or discard settings and any masked credential replacement before selecting another provider. Closing the app offers Save, Discard or Keep Editing; hiding the window retains the draft.");
            topic.text("Discard Unsaved Changes And Close suppresses further subtitle-draft saving for that close attempt. Keep App Open cancels the exit intent and resumes normal draft protection; it does not cancel an already requested safe stop or restoration.");
        },
    );
    section(
        &mut topics,
        "App & automation",
        "App settings & tray icon",
        |topic| {
            topic.text("App Settings > General > Startup & Window Behaviour controls Windows startup, the notification-area icon and window behaviour. Start With Windows is off until explicitly enabled for the current Windows account. It opens the app at sign-in from its current location. Manual batches do not resume; enabled automatic watched-folder profiles can process new media while the app is open. Windows Startup Apps can independently disable launch, and moving the app can require updating its startup registration.");
            topic.text("Show Notification-Area Icon is enabled by default. Minimise To Notification Area and Hide to notification area when clicking X (formerly Minimise On Close) are disabled by default, so closing the window follows the normal safe-close flow unless that setting is changed. These window choices are saved locally with the other preferences.");
            topic.text("Click the icon to hide or restore the window. Right-click for Show EncBy, App Settings, Open Job Reports and Exit. Compression offers Stop After Current Video or Stop After Active Videos and Stop & Restore. Resume Batch continues a saved batch. Media queues offer Pause Queue, Resume and Stop Queue. Disc jobs offer Stop After Current Title, Cancel Stop After Title and Stop Disc Task.");
            topic.text("With Hide to notification area when clicking X enabled, closing the window hides it in the notification area and active work continues. Show EncBy restores the window. Exit in the icon menu follows the app's safe-close flow, including stopping and restoring pending moved originals where required. Wait for completion before removing the working drive.");
            topic.note("Windows may place the icon in its notification-area overflow. If the icon cannot be created, the app keeps the window accessible and shows the error in App Settings. Hiding the window does not reduce encoding work or start a batch.",
        );
        },
    );
    section(
        &mut topics,
        "App & automation",
        "Power & shutdown",
        |topic| {
            topic.text("Prevent Sleep While Processing is recommended and enabled by default. It requests that Windows stay awake while active work, including transfers and recovery, is running. The display can still turn off. Sleep prevention is released when work finishes or is paused and is re-applied when work resumes.");
            topic.text("This setting does not prevent manual sleep, shutdown, a flat battery or power loss. Keep the working drive connected and allow restoration to finish before closing or switching off the PC.");
            topic.text("Turn on Shut down when done in the queue bar or compact Power menu to shut down the PC after processing. This option resets to off each time you open EncBy.");
            topic.text("Empty runs, samples and estimates are excluded.");
            topic.text("A finished compression batch or finite Media Tools queue starts a 60-second countdown, including when individual items fail.");
            topic.text(
            "Stopped runs, recovery failures and continuous monitoring do not trigger shutdown.",
        );
            topic.text("Select Cancel Shutdown in the top bar to cancel immediately.");
            topic.text("Windows is asked to shut down when the countdown finishes. Applications are not forcibly closed, so unsaved work can block shutdown.");
        },
    );
    topics
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guide_content_uses_supported_glyphs_and_unique_titles() {
        let ctx = egui::Context::default();
        let _ =
            ctx.run(Default::default(), |ctx| {
                let all = topics(&Settings {
                    min_saving_percent: 80.0,
                    ..Settings::default()
                });
                let mut names = std::collections::HashSet::new();
                ctx.fonts_mut(|fonts| {
                    let font = egui::FontId::proportional(14.0);
                    for topic in &all {
                        assert!(names.insert(topic.title));
                        assert!(!topic.blocks.is_empty());
                        for text in [topic.group, topic.title].into_iter().chain(
                            topic.blocks.iter().flat_map(|block| {
                                let (a, b) = block.content();
                                [a, b]
                            }),
                        ) {
                            assert!(fonts.has_glyphs(&font, text), "Missing glyph in {text}");
                        }
                    }
                });
                assert_eq!(names.len(), 48);
                for title in [HOME, QUALITY, FORMAT] {
                    assert!(names.contains(title));
                }
            });
    }
    #[test]
    fn searches_text_inside_topics_values_warnings_and_links() {
        let mut settings = Settings::default();
        let all = topics(&settings);
        let by_query = |q: &str| Search::new(q).filter(&all);
        assert_eq!(by_query(" \t ").len(), all.len());
        assert_eq!(
            by_query("  camera   AUXILIARY ")[0].title,
            "Auxiliary data tracks"
        );
        assert_eq!(by_query("  vmaf ")[0].title, QUALITY);
        assert!(
            by_query("VideoLAN")
                .iter()
                .any(|t| t.title.starts_with("MKV"))
        );
        assert!(
            by_query("h264")
                .iter()
                .any(|t| t.title == "Codec & container")
        );
        assert!(by_query("high saving threshold").is_empty());
        settings.min_saving_percent = 77.3;
        let updated = topics(&settings);
        for query in ["high saving threshold", "77.3%"] {
            assert!(
                Search::new(query)
                    .filter(&updated)
                    .iter()
                    .any(|t| t.title == HOME)
            );
        }
        assert!(by_query("noneofthesewords").is_empty());
    }
    #[test]
    fn inactive_encoding_options_are_never_marked_current() {
        for (encoder, mode, crf, preset) in [
            ("cpu", "quality", 1, 1),
            ("cpu", "bitrate", 0, 1),
            ("nvidia", "quality", 0, 0),
            ("nvidia", "bitrate", 0, 0),
        ] {
            let mut settings = Settings {
                encoder: encoder.into(),
                ..Settings::default()
            };
            settings.advanced_encoding.rate_control = mode.into();
            let all = topics(&settings);
            let selected = |name: &str| {
                all.iter()
                    .find(|topic| topic.title.starts_with(name))
                    .unwrap()
                    .blocks
                    .iter()
                    .filter(|b| matches!(b, Block::Setting { selected: true, .. }))
                    .count()
            };
            assert_eq!(selected("CPU picture"), crf);
            assert_eq!(selected("CPU speed"), preset);
        }
    }

    fn frame(guide: &mut Guide, ctx: &egui::Context, events: Vec<egui::Event>, width: f32) {
        let input = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 700.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                guide.show(ui, &Settings::default());
                assert!(
                    ui.min_rect().width() <= width + 1.0,
                    "overflow at {width} for {}",
                    guide.browsing
                );
            });
        });
    }
    #[test]
    fn compact_guide_can_enter_page_and_leave_reader_with_keyboard() {
        use egui::Key;
        let ctx = egui::Context::default();
        let mut guide = Guide::default();
        let mut step = |key: Option<Key>| {
            let events = key
                .into_iter()
                .map(|key| egui::Event::Key {
                    key,
                    modifiers: Default::default(),
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                })
                .collect();
            for events in [events, vec![]] {
                let _ = ctx.run(
                    egui::RawInput {
                        events,
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(320.0, 240.0),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default()
                            .show(ctx, |ui| guide.show(ui, &Settings::default()));
                    },
                );
            }
            (
                guide.reading,
                ctx.data(|data| data.get_temp::<(bool, f32)>(egui::Id::new("test-guide-position"))),
            )
        };
        assert!(!step(None).0);
        assert_eq!(step(Some(Key::F6)), (true, Some((true, 0.0))));
        let page = step(Some(Key::PageDown)).1.unwrap().1;
        assert!(page > 0.0);
        assert!(step(Some(Key::PageUp)).1.unwrap().1 < page);
        assert!(step(Some(Key::End)).1.unwrap().1 >= page);
        assert_eq!(step(Some(Key::Home)).1.unwrap().1, 0.0);
        assert!(!step(Some(Key::F6)).0);
        assert!(step(Some(Key::F6)).0);
        assert!(!step(Some(Key::Escape)).0);
    }

    #[test]
    fn exact_setting_wins_and_cache_reuses_the_article() {
        let mut c = GuideCache::default();
        let mut settings = Settings::default();
        let query = "Hide to notification area when clicking X";
        c.update(&settings, query);
        let article = c
            .topics
            .iter()
            .find(|t| t.title == "App settings & tray icon")
            .unwrap();
        let i = c.search.best_block(article).unwrap();
        assert!(article.blocks[i].content().0.contains(query));
        let first = c.topics.as_ptr();
        c.update(&settings, query);
        assert_eq!(first, c.topics.as_ptr());
        c.update(&settings, "nonexistentxyz");
        assert!(c.hits.is_empty());
        settings.crf = 21;
        c.update(&settings, "");
        assert_eq!(c.hits.len(), c.topics.len());
        assert_eq!(c.settings.unwrap().crf, 21);
    }
    #[test]
    fn guide_finds_visible_commands_and_legacy_terms() {
        let all = topics(&Settings::default());
        for query in [
            "Hide to notification area when clicking X",
            "Minimise On Close",
            "Remove Selected Rows",
            "Remove From Queue",
            "Stop Disc Task",
            "Pause Queue",
        ] {
            assert!(!Search::new(query).filter(&all).is_empty(), "{query}");
        }
    }
    #[test]
    fn settings_topics_have_working_search_and_destinations() {
        let all = topics(&Settings::default());
        for query in [
            "Themes & colours",
            "Interface zoom",
            "Keyboard shortcuts & accessibility",
            "Completion sound",
            "Multiple instances",
            "Subtitle providers",
        ] {
            let matches = Search::new(query).filter(&all);
            assert!(
                matches
                    .iter()
                    .any(|t| t.title == query && Destination::for_topic(t.title).is_some()),
                "{query}"
            );
        }
    }

    #[test]
    fn live_typing_reselects_and_clearing_restores_browsing() {
        let ctx = egui::Context::default();
        let mut guide = Guide::default();
        guide.open_topic(FORMAT);
        frame(&mut guide, &ctx, vec![], 980.0);
        assert!(!ctx.wants_keyboard_input());
        let key = |key, modifiers| egui::Event::Key {
            key,
            modifiers,
            physical_key: None,
            pressed: true,
            repeat: false,
        };
        let ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        frame(
            &mut guide,
            &ctx,
            vec![key(egui::Key::F, ctrl), egui::Event::Text("crf".into())],
            980.0,
        );
        assert!(guide.result.unwrap().contains("CRF"));
        frame(
            &mut guide,
            &ctx,
            vec![egui::Event::Text(" 23".into())],
            980.0,
        );
        assert_eq!(guide.query, "crf 23");
        assert!(guide.result.unwrap().contains("CRF"));
        frame(
            &mut guide,
            &ctx,
            vec![egui::Event::Text("xyz".into())],
            980.0,
        );
        assert!(guide.result.is_none());
        frame(
            &mut guide,
            &ctx,
            vec![
                key(egui::Key::A, ctrl),
                key(egui::Key::Backspace, egui::Modifiers::NONE),
            ],
            980.0,
        );
        assert!(guide.query.is_empty());
        assert_eq!(guide.browsing, FORMAT);
        frame(
            &mut guide,
            &ctx,
            vec![egui::Event::Text("auxiliary".into())],
            980.0,
        );
        assert_eq!(guide.result, Some("Auxiliary data tracks"));
        guide.open_topic(QUALITY);
        frame(&mut guide, &ctx, vec![], 980.0);
        assert_eq!(guide.browsing, QUALITY);
        assert!(guide.query.is_empty() && guide.result.is_none());
    }
    #[test]
    fn all_articles_fit_in_stacked_and_side_by_side_views() {
        let ctx = egui::Context::default();
        let mut guide = Guide::default();
        for topic in topics(&Settings::default()) {
            guide.open_topic(topic.title);
            for width in [380.0, 760.0, 1240.0] {
                frame(&mut guide, &ctx, vec![], width);
            }
        }
    }
}

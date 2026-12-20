// Language: en-GB
//! Searchable navigation for the editable settings. Never index user values or credentials.
use crate::accessibility::{self, AccessibilityPreferences};
use crate::settings_guide::{Search, normalise, search_field};
use eframe::egui::{self, RichText};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum Section {
    #[default]
    General,
    Resources,
    Dock,
    Startup,
    Sound,
    Power,
    Preferences,
    Appearance,
    Zoom,
    Accessibility,
    SubtitleProviders,
    Setup,
    About,
}

use Section::*;

pub(crate) const SHORTCUTS: [Section; 6] = [
    General,
    Appearance,
    SubtitleProviders,
    Accessibility,
    Setup,
    About,
];

impl From<crate::settings_guide::Destination> for Section {
    fn from(target: crate::settings_guide::Destination) -> Self {
        use crate::settings_guide::Destination;
        match target {
            Destination::Zoom => Zoom,
            Destination::Appearance => Appearance,
            Destination::Shortcuts => Accessibility,
            Destination::Providers => SubtitleProviders,
            Destination::Instances => Startup,
            Destination::Sound => Sound,
        }
    }
}

impl Section {
    const ALL: [Self; 13] = [
        General,
        Resources,
        Dock,
        Startup,
        Sound,
        Power,
        Preferences,
        Appearance,
        Zoom,
        Accessibility,
        SubtitleProviders,
        Setup,
        About,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            General => "Job Storage & Cleanup",
            Resources => "Processing Resources",
            Dock => "Queue Dock",
            Startup => "Startup & Window Behaviour",
            Sound => "Completion Sound",
            Power => "Power & Completion",
            Preferences => "Preference Storage",
            Appearance => "Themes & Colours",
            Zoom => "Interface Zoom",
            Accessibility => "Accessibility & Shortcuts",
            SubtitleProviders => "Subtitle Providers",
            Setup => "Install & Setup",
            About => "About",
        }
    }

    fn group(self) -> &'static str {
        match self {
            General | Resources | Dock | Startup | Sound | Power | Preferences => "General",
            Appearance | Zoom | Accessibility => "Appearance & Accessibility",
            SubtitleProviders | Setup | About => "Tools & Information",
        }
    }

    // Nested settings use the same labels and aliases for matching and opening the result.
    fn groups(self) -> &'static [(&'static str, &'static str)] {
        match self {
            General => &[
                (
                    "Space Limits",
                    "working drive reserve keep free space automatic batch size gib on",
                ),
                ("Storage Details", "staging recovery"),
            ],
            Appearance => &[(
                "Custom Theme Creator",
                "font family size contrast text preview accent palette draft background",
            )],
            Accessibility => &[
                ("Keyboard Shortcuts", "bindings keybind remap hotkeys"),
                (
                    "Accessibility",
                    "larger controls stronger focus indicator reduce motion interface animation navigation hints show keybinds",
                ),
            ],
            Setup => &[
                (
                    "Required Tools",
                    "check dependencies winget windows package manager powershell ffmpeg ffprobe",
                ),
                (
                    "Disc Engine",
                    "dvd blu ray makemkv optical choose installed open reload saved disc queue",
                ),
                ("Shortcuts", "desktop start menu apply remove"),
                ("Current App Location", "path"),
                (
                    "Install a Copy",
                    "installation folder browse remove uninstall update check use default",
                ),
                ("Setup Results", ""),
            ],
            SubtitleProviders => &[
                ("Credentials", "password api key username account"),
                ("Provider Requirements & Data Sharing", "privacy"),
                (
                    "Provider Connection",
                    "authentication default languages endpoints https download test search",
                ),
                ("Provider Removal", "remove delete"),
            ],
            _ => &[],
        }
    }

    fn target(self, query: &str) -> Option<&'static str> {
        let query = query.to_ascii_lowercase();
        let mut best = None;
        let mut score = 0;
        for &(title, aliases) in self.groups() {
            let terms = format!("{} {}", title.to_ascii_lowercase(), aliases);
            let hits = query
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| word.len() >= 2 && terms.contains(word))
                .count();
            if hits > score {
                score = hits;
                best = Some(title);
            }
        }
        best
    }

    fn keywords(self) -> &'static str {
        match self {
            General => {
                "location work folder disk clean temporary files open job reports browse use default"
            }
            Resources => {
                "cpu limit usage budget background processing priority performance percent"
            }
            Dock => {
                "position bottom right side bar visibility collapsed hide reset layout panel size"
            }
            Startup => {
                "start with windows sign in launch allow multiple instances show notification area icon tray hide minimize minimise close when clicking x behavior restore"
            }
            Sound => {
                "finished finish done notification alert audio volume preview stop custom add import move original into app storage wav mp3 ogg flac remove silent off play"
            }
            Power => {
                "shutdown shut down when done prevent sleep awake processing display monitor screen countdown"
            }
            Preferences => {
                "saved settings remember source output location resume batch reopening automatic watched folders"
            }
            Appearance => {
                "theme color colour reset firebug firefly neon purple midnight blue charcoal warm dark forest high contrast"
            }
            Zoom => "scale interface size magnification 100% reset larger smaller",
            Accessibility => "keys",
            SubtitleProviders => "subtitles opensubtitles custom provider",
            Setup => {
                "tools setup first run welcome wizard automatic updates github download version"
            }
            About => {
                "encby version build licence license credits third party notices automatic updates github"
            }
        }
    }

    fn label(self, ui: &egui::Ui, prefs: &AccessibilityPreferences) -> egui::WidgetText {
        if let Some(i) = SHORTCUTS.iter().position(|s| *s == self) {
            accessibility::navigation_label(
                ui.style(),
                prefs,
                accessibility::Action::SubTab(i),
                self.title(),
            )
        } else {
            self.title().into()
        }
    }
}

#[derive(Default)]
pub(crate) struct Browser {
    query: String,
    browsing: Section,
    result: Option<Section>,
    hits: Vec<Section>,
    reset: bool,
}

pub(crate) struct Pane {
    pub rect: egui::Rect,
    pub section: Section,
    pub reset: bool,
    pub compact: bool,
    pub only_match: bool,
    reveal: Option<&'static str>,
}

impl Browser {
    pub(crate) fn open_tools(&mut self) {
        self.open(Setup);
        self.query = "Required Tools".into();
        self.filter();
    }
    pub(crate) fn open(&mut self, section: Section) {
        self.query.clear();
        self.browsing = section;
        self.result = None;
        self.reset = true;
    }

    pub(crate) fn current(&self) -> Section {
        self.result.unwrap_or(self.browsing)
    }

    fn filter(&mut self) {
        let search = Search::new(&self.query.replace(['-', '_', '/'], " "));
        self.hits.clear();
        if search.active() {
            let index: Vec<_> = Section::ALL
                .iter()
                .map(|s| {
                    (
                        normalise(s.title()),
                        normalise(&format!(
                            "{} {} {}",
                            s.group(),
                            s.keywords(),
                            s.groups()
                                .iter()
                                .map(|(title, terms)| format!("{title} {terms}"))
                                .collect::<Vec<_>>()
                                .join(" ")
                        )),
                    )
                })
                .collect();
            self.hits.extend(
                search
                    .matches_in(&index)
                    .into_iter()
                    .map(|i| Section::ALL[i]),
            );
        }
        self.result = self.hits.first().copied();
        self.reset = true;
    }

    fn choose(&mut self, section: Section) {
        if self.result.is_some() {
            self.result = Some(section);
        } else {
            self.browsing = section;
        }
        self.reset = true;
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        prefs: &AccessibilityPreferences,
    ) -> Option<Pane> {
        let line = ui.text_style_height(&egui::TextStyle::Body);
        let wide = ui.available_width() >= line * 54.0 && ui.available_height() >= line * 20.0;
        let palette = crate::themes::current(ui.ctx());
        let search_id = ui.make_persistent_id("app-settings-search");
        ui.horizontal_wrapped(|ui| {
            if wide {
                ui.heading("App Settings");
                ui.add_space(10.0);
            }
            if search_field(
                ui,
                &mut self.query,
                search_id,
                if ui.available_width() < 270.0 {
                    "Search settings"
                } else {
                    "Search settings  (Ctrl+F)"
                },
                "Search app settings",
            ) {
                self.filter();
            }
        });
        let filtering = self.result.is_some();
        let hits = if filtering {
            &self.hits[..]
        } else {
            &Section::ALL[..]
        };
        let count = match (filtering, hits.len()) {
            (false, _) => format!("All sections  ·  {}", hits.len()),
            (true, 1) => "1 match".into(),
            (_, n) => format!("{n} matches"),
        };
        let announce = |ui: &mut egui::Ui, text: &str| {
            let response = ui.label(RichText::new(text).strong());
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_live(egui::accesskit::Live::Polite);
                node.set_label(text);
            });
        };
        if !filtering && !self.query.trim().is_empty() {
            ui.add_space(8.0);
            announce(ui, "No matching settings");
            ui.colored_label(
                palette.muted,
                "Try fewer words, or clear the search to browse all settings.",
            );
            return None;
        }
        let mut rect = ui.available_rect_before_wrap();
        let mut active = self.current();
        if wide {
            let width = (rect.width() * 0.29).clamp(16.0 * line, 21.0 * line);
            let mut list = rect;
            list.max.x = list.min.x + width;
            rect.min.x = list.right() + ui.spacing().item_spacing.x + 4.0;
            ui.scope_builder(
                egui::UiBuilder::new()
                    .id_salt("settings-index")
                    .max_rect(list),
                |ui| {
                    egui::Frame::new()
                        .inner_margin(12)
                        .corner_radius(12)
                        .fill(palette.panel)
                        .show(ui, |ui| {
                            announce(ui, &count);
                            egui::ScrollArea::vertical()
                                .id_salt("settings-list")
                                .min_scrolled_height(1.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let mut group = "";
                                    for &section in hits {
                                        if !filtering && group != section.group() {
                                            group = section.group();
                                            ui.add_space(5.0);
                                            ui.label(
                                                RichText::new(group).strong().color(palette.accent),
                                            );
                                        }
                                        let selected = section == active;
                                        let response = ui
                                            .push_id(section, |ui| {
                                                ui.visuals_mut().override_text_color =
                                                    Some(if selected {
                                                        palette.selection_text
                                                    } else {
                                                        palette.text
                                                    });
                                                ui.add(
                                                    egui::Button::new(section.label(ui, prefs))
                                                        .selected(selected)
                                                        .frame_when_inactive(selected)
                                                        .wrap()
                                                        .min_size(egui::vec2(
                                                            ui.available_width(),
                                                            line + 12.0,
                                                        )),
                                                )
                                            })
                                            .inner;
                                        response.ctx.accesskit_node_builder(response.id, |node| {
                                            node.set_role(egui::accesskit::Role::Tab);
                                            node.set_label(section.title());
                                            node.set_selected(selected);
                                            node.clear_toggled();
                                        });
                                        if selected && self.reset {
                                            response.scroll_to_me(Some(egui::Align::Center));
                                        }
                                        if response.clicked() {
                                            active = section;
                                        }
                                    }
                                });
                        });
                },
            );
        }
        let only_match = hits.len() == 1;
        if active != self.current() {
            self.choose(active);
        }
        let reset = std::mem::take(&mut self.reset);
        Some(Pane {
            only_match,
            rect,
            section: active,
            reset,
            compact: !wide,
            reveal: if filtering && reset {
                active.target(&self.query)
            } else {
                None
            },
        })
    }

    pub(crate) fn compact_selector(
        &mut self,
        ui: &mut egui::Ui,
        prefs: &mut AccessibilityPreferences,
    ) {
        let mut active = self.current();
        let hits = if self.result.is_some() {
            &self.hits[..]
        } else {
            &Section::ALL[..]
        };
        ui.horizontal_wrapped(|ui| {
            let reset = prefs.zoom_percent != 100;
            let width = (ui.available_width() - if reset { 75.0 } else { 0.0 }).clamp(65.0, 320.0);
            ui.allocate_ui_with_layout(
                egui::vec2(width, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    egui::ComboBox::from_id_salt("settings-section")
                        .width(width)
                        .truncate()
                        .selected_text(active.title())
                        .show_ui(ui, |ui| {
                            for &section in hits {
                                ui.selectable_value(&mut active, section, section.label(ui, prefs));
                            }
                        })
                        .response
                        .on_hover_text(active.title());
                },
            );
            if reset
                && ui
                    .button("100%")
                    .on_hover_text("Reset interface zoom to 100%")
                    .clicked()
            {
                prefs.zoom_percent = 100;
                ui.ctx().set_zoom_factor(1.0);
            }
            if self.result.is_some() && ui.available_width() > 110.0 && ui.available_height() > 60.0
            {
                ui.label(if hits.len() == 1 {
                    "1 match".into()
                } else {
                    format!("{} matches", hits.len())
                });
            }
        });
        if active != self.current() {
            self.choose(active);
            ui.ctx().request_repaint();
        }
    }
}

const REVEAL: &str = "app-settings-reveal";
impl Pane {
    pub(crate) fn builder(&self) -> egui::UiBuilder {
        let mut builder = egui::UiBuilder::new()
            .id_salt(("settings-content", self.section))
            .max_rect(self.rect);
        if self.reset
            && let Some(title) = self.reveal
        {
            builder =
                builder.ui_stack_info(egui::UiStackInfo::default().with_tag_value(REVEAL, title));
        }
        builder
    }
}

// Scope the request to this frame and this pane so a user can collapse a match again.
pub(crate) fn reveal(ui: &egui::Ui, title: &str) -> Option<bool> {
    if ui
        .stack()
        .iter()
        .any(|layer| layer.tags().get_downcast::<&'static str>(REVEAL).copied() == Some(title))
    {
        ui.scroll_to_cursor(Some(egui::Align::TOP));
        Some(true)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_section_is_reachable_by_title_and_nested_controls_have_routes() {
        let mut browser = Browser::default();
        for section in Section::ALL {
            browser.query = section.title().into();
            browser.filter();
            assert_eq!(browser.current(), section, "{}", section.title());
            for &(label, _) in section.groups() {
                browser.query = label.into();
                browser.filter();
                assert!(browser.hits.contains(&section), "{label}");
                assert_eq!(section.target(label), Some(label), "{label}");
            }
        }
        for (query, section, target) in [
            ("FFmpeg", Setup, Some("Required Tools")),
            ("desktop shortcuts", Setup, Some("Shortcuts")),
            ("disc makeMKV", Setup, Some("Disc Engine")),
            ("subtitle api key", SubtitleProviders, Some("Credentials")),
            ("font size", Appearance, Some("Custom Theme Creator")),
            ("batch size", General, Some("Space Limits")),
            ("cpu limit", Resources, None),
            ("show notification-area icon", Startup, None),
            ("shutdown", Power, None),
            ("queue position", Dock, None),
            ("mp3", Sound, None),
            ("volume", Sound, None),
            ("Open Job Reports", General, None),
            ("desktop shortcut", Setup, Some("Shortcuts")),
        ] {
            browser.query = query.into();
            browser.filter();
            assert_eq!(browser.result, Some(section), "{query}");
            assert_eq!(section.target(query), target, "{query}");
        }
    }

    #[test]
    fn filtered_selection_is_temporary_and_explicit_navigation_clears_search() {
        let mut browser = Browser::default();
        browser.open(Dock);
        browser.query = "completion".into();
        browser.filter();
        assert_eq!(browser.hits, vec![Sound, Power]);
        browser.choose(Power);
        assert_eq!(browser.current(), Power);
        browser.query.clear();
        browser.filter();
        assert_eq!(browser.current(), Dock);
        for &section in &SHORTCUTS {
            browser.query = "cpu".into();
            browser.filter();
            browser.open(section);
            assert!(browser.query.is_empty());
            assert_eq!(browser.current(), section);
        }
    }

    #[test]
    fn guide_links_override_an_unrelated_filter() {
        use crate::settings_guide::Destination;
        let mut browser = Browser::default();
        for (target, section) in [
            (Destination::Zoom, Zoom),
            (Destination::Appearance, Appearance),
            (Destination::Providers, SubtitleProviders),
            (Destination::Sound, Sound),
            (Destination::Shortcuts, Accessibility),
            (Destination::Instances, Startup),
        ] {
            browser.query = "cpu".into();
            browser.filter();
            browser.open(target.into());
            assert_eq!(browser.current(), section);
            assert!(browser.query.is_empty());
            assert!(browser.reset);
        }
    }

    #[test]
    fn live_search_keyboard_clear_and_compact_results() {
        use egui::{Event, Key, Modifiers};
        for (width, height) in [(1240., 880.), (520., 360.), (208., 96.)] {
            let ctx = egui::Context::default();
            let mut browser = Browser::default();
            browser.open(Sound);
            let mut prefs = AccessibilityPreferences::default();
            let initial = serde_json::to_value(&prefs).unwrap();
            let mut frame = |events: Vec<Event>| {
                let mut selected = None;
                let input = egui::RawInput {
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, height),
                    )),
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ctx, |ui| {
                            if let Some(pane) = browser.show(ui, &prefs) {
                                assert!(pane.rect.height() >= 36.0, "{:?}", pane.rect);
                                selected = Some(pane.section);
                                ui.scope_builder(pane.builder(), |ui| {
                                    if pane.compact {
                                        browser.compact_selector(ui, &mut prefs);
                                    }
                                    if pane.reveal == Some("Required Tools") && pane.reset {
                                        assert_eq!(reveal(ui, "Required Tools"), Some(true));
                                        assert_eq!(reveal(ui, "Credentials"), None);
                                    }
                                });
                            }
                            assert!(ui.min_rect().width() <= width + 1.0, "{:?}", ui.min_rect());
                        });
                });
                selected
            };
            let ctrl = Modifiers::COMMAND | Modifiers::CTRL;
            let key = |key, modifiers| Event::Key {
                key,
                modifiers,
                physical_key: None,
                pressed: true,
                repeat: false,
            };
            assert_eq!(frame(vec![]), Some(Sound));
            assert_eq!(
                frame(vec![key(Key::F, ctrl), Event::Text("ffm".into())]),
                Some(Setup)
            );
            assert_eq!(frame(vec![Event::Text("peg".into())]), Some(Setup));
            assert_eq!(frame(vec![Event::Text("zzz".into())]), None);
            assert_eq!(
                frame(vec![
                    key(Key::A, ctrl),
                    key(Key::Backspace, Modifiers::NONE)
                ]),
                Some(Sound)
            );
            assert_eq!(initial, serde_json::to_value(&prefs).unwrap());
        }
    }
}

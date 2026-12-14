// Language: en-GB
// Application shortcuts are resolved before widgets, but never consume normal
// editing keys. Native digit classification is transient and local to this UI
// thread: no text, account details or keyboard history is recorded.
use crate::themes::Checkbox;
use eframe::egui::{self, Event, Key, Modifiers};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

// Shortcut IDs are persisted in preferences independently of the tab's position.
pub const TOP_TAB_LABELS: [&str; 7] = [
    "Compression",
    "Integrity & Repair",
    "Media Tools",
    "Watch Folders",
    "Settings Guide",
    "App Settings",
    "Analysis",
];
pub const ANALYSIS_TAB: usize = 6;
pub const TOP_TAB_ORDER: [usize; 7] = [0, ANALYSIS_TAB, 1, 2, 3, 4, 5];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    TopTab(usize),
    SubTab(usize),
    ZoomIn,
    ZoomOut,
    ZoomReset,
    OpenSettings,
    OpenShortcuts,
    OpenInstallSetup,
    OpenAbout,
    OpenFormatGuide,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Shortcut {
    pub key: String,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
}

impl Shortcut {
    fn new(key: &str, ctrl: bool, alt: bool, shift: bool) -> Self {
        Self {
            key: key.into(),
            ctrl,
            alt,
            shift,
        }
    }
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if self.alt {
            parts.push("Alt".to_owned());
        }
        if self.shift {
            parts.push("Shift".to_owned());
        }
        parts.push(match self.key.as_str() {
            "Plus" => "+".into(),
            "Minus" => "-".into(),
            value => value.into(),
        });
        parts.join(" + ")
    }
    fn validate(&self) -> Result<(), String> {
        let key = Key::from_name(&self.key).ok_or("Choose a supported keyboard key.")?;
        if matches!(
            key,
            Key::Tab
                | Key::Escape
                | Key::Enter
                | Key::Space
                | Key::Backspace
                | Key::Delete
                | Key::ArrowLeft
                | Key::ArrowRight
                | Key::ArrowUp
                | Key::ArrowDown
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
                | Key::Insert
                | Key::Copy
                | Key::Cut
                | Key::Paste
                | Key::BrowserBack
        ) {
            return Err(
                "That key is reserved for navigation, editing or operating-system controls.".into(),
            );
        }
        if self.ctrl
            && !self.alt
            && matches!(
                key,
                Key::A
                    | Key::C
                    | Key::V
                    | Key::X
                    | Key::Z
                    | Key::Y
                    | Key::S
                    | Key::O
                    | Key::N
                    | Key::W
                    | Key::Q
                    | Key::F
                    | Key::H
                    | Key::K
            )
        {
            // Ctrl+Shift+K is the deliberate application-shortcuts default.
            if !(key == Key::K && self.shift) {
                return Err(
                    "That shortcut is reserved for standard text, document or window commands."
                        .into(),
                );
            }
        }
        if reserved_local_key(key, self.ctrl, self.alt, self.shift) {
            return Err(
                "This key is reserved for guide navigation or the focused row menu.".into(),
            );
        }
        if self.alt && matches!(key, Key::F4) {
            return Err("Alt + F4 is reserved for closing the window.".into());
        }
        Ok(())
    }
    fn matches(&self, key: Key, modifiers: Modifiers) -> bool {
        if modifiers.mac_cmd || self.ctrl != modifiers.ctrl || self.alt != modifiers.alt {
            return false;
        }
        let Some(expected) = Key::from_name(&self.key) else {
            return false;
        };
        if expected == Key::Plus && matches!(key, Key::Plus | Key::Equals) {
            // Ctrl+= is the standard alternative to Ctrl++ on keyboards where
            // '+' shares the '=' key. Shift is optional only for this alias.
            return !self.shift || modifiers.shift;
        }
        expected == key && self.shift == modifiers.shift
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyBinding {
    pub action: Action,
    pub shortcut: Option<Shortcut>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessibilityPreferences {
    pub zoom_percent: u16,
    pub larger_controls: bool,
    pub reduced_motion: bool,
    pub strong_focus: bool,
    pub navigation_hints: bool,
    pub bindings: Vec<KeyBinding>,
}
impl Default for AccessibilityPreferences {
    fn default() -> Self {
        Self {
            zoom_percent: 100,
            larger_controls: false,
            reduced_motion: false,
            strong_focus: true,
            navigation_hints: false,
            bindings: default_bindings(),
        }
    }
}
impl AccessibilityPreferences {
    pub(crate) fn migrate_navigation_order(&mut self, version: u64) -> Result<(), String> {
        let legacy_pages: Vec<Action> = match version {
            1 => vec![
                Action::TopTab(0),
                Action::TopTab(1),
                Action::TopTab(2),
                Action::TopTab(4),
                Action::OpenFormatGuide,
                Action::OpenInstallSetup,
                Action::TopTab(5),
                Action::OpenAbout,
                Action::TopTab(3),
            ],
            2 => vec![
                Action::TopTab(0),
                Action::TopTab(1),
                Action::TopTab(2),
                Action::OpenFormatGuide,
                Action::TopTab(3),
                Action::OpenInstallSetup,
                Action::TopTab(4),
                Action::TopTab(5),
                Action::OpenAbout,
            ],
            3 => vec![
                Action::TopTab(0),
                Action::TopTab(1),
                Action::TopTab(2),
                Action::OpenFormatGuide,
                Action::TopTab(3),
                Action::TopTab(4),
                Action::TopTab(5),
            ],
            4 => (0..6).map(Action::TopTab).collect(),
            _ => return Err("The saved navigation order cannot be migrated.".into()),
        };
        let legacy_actions: Vec<_> = (0..legacy_pages.len())
            .map(Action::TopTab)
            .chain((0..9).map(Action::SubTab))
            .chain([
                Action::ZoomIn,
                Action::ZoomOut,
                Action::ZoomReset,
                Action::OpenSettings,
                Action::OpenShortcuts,
            ])
            .chain(if version >= 3 {
                vec![Action::OpenInstallSetup, Action::OpenAbout]
            } else {
                Vec::new()
            })
            .chain((version == 4).then_some(Action::OpenFormatGuide))
            .collect();
        self.validate_actions(&legacy_actions)?;
        let defaults_unchanged = self.bindings.iter().all(|binding| {
            let Action::TopTab(index) = binding.action else {
                return true;
            };
            binding.shortcut == Some(Shortcut::new(&(index + 1).to_string(), false, false, false))
        });
        // A customised group keeps every old page's shortcut, including its
        // unchanged defaults. Remapping only the edited entries can duplicate
        // actions or lose the keys assigned to the remaining semantic pages.
        let mut mapped = self.bindings.clone();
        if defaults_unchanged {
            mapped.retain(|binding| !matches!(binding.action, Action::TopTab(_)));
        } else {
            for binding in &mut mapped {
                if let Action::TopTab(index) = binding.action {
                    binding.action = legacy_pages[index];
                }
            }
        }
        self.bindings = default_bindings()
            .into_iter()
            .map(|mut binding| {
                if let Some(old) = mapped.iter().find(|old| old.action == binding.action) {
                    binding.shortcut = old.shortcut.clone();
                } else if binding.action == Action::TopTab(ANALYSIS_TAB)
                    && mapped.iter().any(|old| {
                        old.shortcut
                            .as_ref()
                            .is_some_and(|shortcut| shortcut.matches(Key::Num7, Modifiers::NONE))
                    })
                {
                    binding.shortcut = None;
                }
                binding
            })
            .collect();
        self.validate()
    }
    pub fn validate(&self) -> Result<(), String> {
        self.validate_actions(&actions())
    }
    fn validate_actions(&self, expected: &[Action]) -> Result<(), String> {
        if !(75..=200).contains(&self.zoom_percent) {
            return Err("Interface zoom must be between 75% and 200%.".into());
        }
        if self.bindings.len() != expected.len() {
            return Err("The shortcut list is incomplete or contains extra actions.".into());
        }
        let mut action_ids = HashSet::new();
        let mut shortcuts = HashSet::new();
        for binding in &self.bindings {
            if !expected.contains(&binding.action) || !action_ids.insert(binding.action) {
                return Err("The shortcut list contains an invalid or repeated action.".into());
            }
            if let Some(shortcut) = &binding.shortcut {
                shortcut.validate()?;
                let mut canonical = shortcut.clone();
                canonical.key = Key::from_name(&canonical.key)
                    .ok_or("Choose a supported keyboard key.")?
                    .name()
                    .into();
                if canonical.key == "Equals" {
                    canonical.key = "Plus".into();
                }
                if canonical.key == "Plus" {
                    canonical.shift = false;
                }
                if !shortcuts.insert(canonical) {
                    return Err("Two actions cannot use the same shortcut.".into());
                }
            }
        }
        Ok(())
    }
}

fn actions() -> Vec<Action> {
    TOP_TAB_ORDER
        .into_iter()
        .map(Action::TopTab)
        .chain((0..9).map(Action::SubTab))
        .chain([
            Action::ZoomIn,
            Action::ZoomOut,
            Action::ZoomReset,
            Action::OpenSettings,
            Action::OpenShortcuts,
            Action::OpenInstallSetup,
            Action::OpenAbout,
            Action::OpenFormatGuide,
        ])
        .collect()
}
pub fn default_bindings() -> Vec<KeyBinding> {
    actions()
        .into_iter()
        .map(|action| {
            let shortcut = match action {
                Action::OpenInstallSetup | Action::OpenAbout | Action::OpenFormatGuide => {
                    return KeyBinding {
                        action,
                        shortcut: None,
                    };
                }
                Action::TopTab(index) => {
                    Shortcut::new(&(index + 1).to_string(), false, false, false)
                }
                Action::SubTab(index) => {
                    Shortcut::new(&(index + 1).to_string(), true, false, false)
                }
                Action::ZoomIn => Shortcut::new("Plus", true, false, false),
                Action::ZoomOut => Shortcut::new("Minus", true, false, false),
                Action::ZoomReset => Shortcut::new("0", true, false, false),
                Action::OpenSettings => Shortcut::new("Comma", true, false, false),
                Action::OpenShortcuts => Shortcut::new("K", true, false, true),
            };
            KeyBinding {
                action,
                shortcut: Some(shortcut),
            }
        })
        .collect()
}
fn action_label(action: Action) -> String {
    match action {
        Action::TopTab(index) => TOP_TAB_LABELS.get(index).unwrap_or(&"Top Tab").to_string(),
        Action::SubTab(index) => format!("Submenu {}", index + 1),
        Action::ZoomIn => "Increase Zoom".into(),
        Action::ZoomOut => "Decrease Zoom".into(),
        Action::ZoomReset => "Reset Zoom".into(),
        Action::OpenSettings => "Open App Settings".into(),
        Action::OpenShortcuts => "Open Shortcuts & Accessibility".into(),
        Action::OpenInstallSetup => "Open Install & Setup".into(),
        Action::OpenAbout => "Open About".into(),
        Action::OpenFormatGuide => "Open Format Guide".into(),
    }
}
pub fn hint(preferences: &AccessibilityPreferences, action: Action) -> String {
    preferences
        .bindings
        .iter()
        .find(|item| item.action == action)
        .and_then(|item| item.shortcut.as_ref())
        .map(Shortcut::label)
        .unwrap_or_else(|| "Unassigned".into())
}
pub fn navigation_label(
    style: &egui::Style,
    preferences: &AccessibilityPreferences,
    action: Action,
    label: &str,
) -> egui::WidgetText {
    if !preferences.navigation_hints {
        return label.to_owned().into();
    }
    let shortcut = preferences
        .bindings
        .iter()
        .find(|binding| binding.action == action)
        .and_then(|binding| binding.shortcut.as_ref());
    let Some(shortcut) = shortcut else {
        return label.to_owned().into();
    };
    let font =
        egui::FontSelection::Default.resolve_with_fallback(style, egui::TextStyle::Button.into());
    let format = egui::TextFormat {
        font_id: font.clone(),
        color: egui::Color32::PLACEHOLDER,
        valign: egui::Align::BOTTOM,
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    job.append(&format!("{label} "), 0.0, format);
    job.append(
        &shortcut.label(),
        0.0,
        egui::TextFormat {
            font_id: egui::FontId {
                size: (font.size * 0.7).max(9.0),
                family: font.family,
            },
            color: egui::Color32::PLACEHOLDER,
            valign: egui::Align::TOP,
            ..Default::default()
        },
    );
    job.into()
}
fn digit(key: Key) -> Option<u8> {
    match key {
        Key::Num0 => Some(0),
        Key::Num1 => Some(1),
        Key::Num2 => Some(2),
        Key::Num3 => Some(3),
        Key::Num4 => Some(4),
        Key::Num5 => Some(5),
        Key::Num6 => Some(6),
        Key::Num7 => Some(7),
        Key::Num8 => Some(8),
        Key::Num9 => Some(9),
        _ => None,
    }
}
fn event_key(key: Key, physical: Option<Key>) -> Key {
    physical.filter(|key| digit(*key).is_some()).unwrap_or(key)
}
fn editing_text(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.focused())
        .is_some_and(|id| egui::TextEdit::load_state(ctx, id).is_some())
}
#[test]
fn editing_preserves_punctuation_altgr_and_local_shortcuts() {
    for key in [Key::Comma, Key::Minus, Key::A] {
        for m in [
            Modifiers::NONE,
            Modifiers::SHIFT,
            Modifiers::CTRL | Modifiers::ALT,
        ] {
            assert!(!safe_to_trigger(Action::ZoomIn, key, m, true, true));
        }
    }
    assert!(!safe_to_trigger(
        Action::ZoomIn,
        Key::F6,
        Modifiers::NONE,
        false,
        true
    ));
    assert!(!safe_to_trigger(
        Action::ZoomIn,
        Key::F10,
        Modifiers::SHIFT,
        false,
        true
    ));
    assert!(safe_to_trigger(
        Action::ZoomOut,
        Key::Minus,
        Modifiers::CTRL,
        true,
        true
    ));
}

fn reserved_local_key(key: Key, ctrl: bool, alt: bool, shift: bool) -> bool {
    !ctrl && !alt && (key == Key::F6 || (key == Key::F10 && shift))
}

fn safe_to_trigger(
    action: Action,
    key: Key,
    modifiers: Modifiers,
    editing: bool,
    top_row: bool,
) -> bool {
    if digit(key).is_some() && !top_row {
        return false;
    }
    if editing
        && !matches!(
            action,
            Action::ZoomIn
                | Action::ZoomOut
                | Action::ZoomReset
                | Action::OpenSettings
                | Action::OpenShortcuts
        )
    {
        return false;
    }
    if reserved_local_key(key, modifiers.ctrl, modifiers.alt, modifiers.shift) {
        return false;
    }
    // Text includes punctuation, dead keys and AltGr (Ctrl+Alt on Windows).
    if editing
        && (!modifiers.ctrl || modifiers.alt)
        && !matches!(
            key,
            Key::F1
                | Key::F2
                | Key::F3
                | Key::F4
                | Key::F5
                | Key::F6
                | Key::F7
                | Key::F8
                | Key::F9
                | Key::F10
                | Key::F11
                | Key::F12
                | Key::F13
                | Key::F14
                | Key::F15
                | Key::F16
                | Key::F17
                | Key::F18
                | Key::F19
                | Key::F20
                | Key::F21
                | Key::F22
                | Key::F23
                | Key::F24
                | Key::F25
                | Key::F26
                | Key::F27
                | Key::F28
                | Key::F29
                | Key::F30
                | Key::F31
                | Key::F32
                | Key::F33
                | Key::F34
                | Key::F35
        )
    {
        return false;
    }
    true
}

pub struct Runtime {
    native: native_digits::Guard,
    origins: Vec<(u8, bool)>,
    capture: Option<Action>,
    message: Option<String>,
    error: Option<String>,
    base_style: Option<egui::Style>,
}
impl Default for Runtime {
    fn default() -> Self {
        Self {
            native: native_digits::Guard::install(),
            origins: Vec::new(),
            capture: None,
            message: None,
            error: None,
            base_style: None,
        }
    }
}
impl Runtime {
    /// Scope numeric classification to this app's native window. Native file
    /// dialogues run on the same thread, but their input must never become
    /// evidence for an application shortcut.
    pub fn bind_window(&mut self, creation: &eframe::CreationContext<'_>) {
        #[cfg(windows)]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let window = creation
                .window_handle()
                .ok()
                .and_then(|handle| match handle.as_raw() {
                    RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
                    _ => None,
                })
                .unwrap_or(0);
            self.native.bind_window(window);
        }
        #[cfg(not(windows))]
        let _ = creation;
        self.origins.clear();
    }
    /// End capture when its controls are no longer visible. Page navigation
    /// must call this before processing further keyboard input.
    pub fn cancel_capture(&mut self) {
        if self.capture.take().is_some() {
            self.error = None;
            self.message = None;
        }
    }
    // Narrow hooks used only by the explicit generated native verification UI.
    pub(crate) fn gui_test_capture(&mut self, action: Option<Action>) {
        self.capture = action;
        self.error = None;
        self.message = None;
    }
    pub(crate) fn gui_test_state(&self) -> (bool, bool) {
        (self.capture.is_some(), self.error.is_some())
    }
    /// Call from eframe::App::raw_input_hook. This only classifies digit events;
    /// regular keyboard input remains present for all controls and text fields.
    pub fn capture_native_input(&mut self, raw: &egui::RawInput) {
        let mut native = native_digits::take();
        self.origins.clear();
        for event in &raw.events {
            if let Event::Key {
                key,
                physical_key,
                pressed: true,
                ..
            } = event
                && let Some(number) = digit(event_key(*key, *physical_key))
            {
                let origin = native
                    .iter()
                    .position(|(value, _)| *value == number)
                    .and_then(|index| native.remove(index))
                    .map(|(_, top_row)| top_row)
                    .unwrap_or(false);
                self.origins.push((number, origin));
            }
        }
    }
    pub fn apply(&mut self, ctx: &egui::Context, preferences: &AccessibilityPreferences) {
        ctx.options_mut(|options| options.zoom_with_keyboard = false);
        ctx.set_zoom_factor(f32::from(preferences.zoom_percent.clamp(75, 200)) / 100.0);
        let base = self
            .base_style
            .get_or_insert_with(|| (*ctx.style()).clone());
        ctx.style_mut(|style| {
            style.spacing.button_padding = if preferences.larger_controls {
                egui::vec2(
                    base.spacing.button_padding.x.max(16.0),
                    base.spacing.button_padding.y.max(11.0),
                )
            } else {
                base.spacing.button_padding
            };
            style.spacing.interact_size = if preferences.larger_controls {
                egui::vec2(base.spacing.interact_size.x.max(44.0), 36.0)
            } else {
                base.spacing.interact_size
            };
            style.spacing.icon_width = if preferences.larger_controls {
                base.spacing.icon_width.max(20.0)
            } else {
                base.spacing.icon_width
            };
            style.animation_time = if preferences.reduced_motion {
                0.0
            } else {
                base.animation_time
            };
            style.scroll_animation = if preferences.reduced_motion {
                egui::style::ScrollAnimation::none()
            } else {
                base.scroll_animation
            };
            style.explanation_tooltips = true;
            style.visuals.widgets.active.bg_stroke.width =
                if preferences.strong_focus { 2.5 } else { 1.5 };
        });
    }
    pub fn begin_frame(
        &mut self,
        ctx: &egui::Context,
        preferences: &mut AccessibilityPreferences,
    ) -> Vec<Action> {
        self.apply(ctx, preferences);
        let editing = editing_text(ctx);
        let capturing = self.capture.is_some();
        let events = ctx.input(|input| input.events.clone());
        let mut origins = self.origins.clone().into_iter();
        let mut result = Vec::new();
        let mut consumed = Vec::new();
        for event in events {
            let Event::Key {
                key,
                physical_key,
                pressed: true,
                repeat,
                modifiers,
            } = event
            else {
                continue;
            };
            let key = event_key(key, physical_key);
            let top_row = if digit(key).is_some() {
                origins.next().is_some_and(|(_, top_row)| top_row)
            } else {
                true
            };
            if let Some(action) = self.capture {
                if modifiers.mac_cmd {
                    self.error = Some("Windows-logo and Command modifiers are not supported for custom shortcuts.".into());
                    // Leave the event available to the platform instead of
                    // silently assigning a shortcut without its logo modifier.
                    continue;
                }
                consumed.push((key, modifiers));
                if key == Key::Escape {
                    self.capture = None;
                    self.error = None;
                    self.message = Some("Shortcut capture cancelled.".into());
                    continue;
                }
                if repeat {
                    continue;
                }
                if digit(key).is_some() && !top_row {
                    self.error = Some(
                        "Use the number row above the letters. Numpad shortcuts are excluded."
                            .into(),
                    );
                    continue;
                }
                let mut shortcut =
                    Shortcut::new(key.name(), modifiers.ctrl, modifiers.alt, modifiers.shift);
                if matches!(key, Key::Plus | Key::Equals) {
                    shortcut.key = "Plus".into();
                    shortcut.shift = false;
                }
                let mut candidate = preferences.clone();
                if let Some(binding) = candidate
                    .bindings
                    .iter_mut()
                    .find(|binding| binding.action == action)
                {
                    binding.shortcut = Some(shortcut);
                }
                match candidate.validate() {
                    Ok(()) => {
                        *preferences = candidate;
                        self.capture = None;
                        self.error = None;
                        self.message = Some("Shortcut saved.".into());
                    }
                    Err(error) => self.error = Some(error),
                }
                continue;
            }
            if let Some(binding) = preferences.bindings.iter().find(|binding| {
                binding
                    .shortcut
                    .as_ref()
                    .is_some_and(|shortcut| shortcut.matches(key, modifiers))
            }) {
                if !safe_to_trigger(binding.action, key, modifiers, editing, top_row) {
                    continue;
                }
                if repeat && !matches!(binding.action, Action::ZoomIn | Action::ZoomOut) {
                    continue;
                }
                match binding.action {
                    Action::ZoomIn => {
                        preferences.zoom_percent =
                            preferences.zoom_percent.saturating_add(10).min(200)
                    }
                    Action::ZoomOut => {
                        preferences.zoom_percent =
                            preferences.zoom_percent.saturating_sub(10).max(75)
                    }
                    Action::ZoomReset => preferences.zoom_percent = 100,
                    action => result.push(action),
                }
                consumed.push((key, modifiers));
            }
        }
        if !consumed.is_empty() {
            ctx.input_mut(|input| {
                input.events.retain(|event| match event {
                    Event::Key {
                        key,
                        physical_key,
                        modifiers,
                        ..
                    } => !consumed.contains(&(event_key(*key, *physical_key), *modifiers)),
                    Event::Text(_) if capturing => false,
                    Event::Text(text) => !consumed.iter().any(|(key, modifiers)| {
                        !modifiers.ctrl && !modifiers.alt && key.name().eq_ignore_ascii_case(text)
                    }),
                    _ => true,
                })
            });
            self.apply(ctx, preferences);
        }
        self.origins.clear();
        result
    }
    pub fn show_settings(&mut self, ui: &mut egui::Ui, preferences: &mut AccessibilityPreferences) {
        egui::CollapsingHeader::new("Accessibility").open(crate::settings_browser::reveal(ui,"Accessibility")).default_open(true).show(ui, |ui| {
            ui.add(Checkbox::new(&mut preferences.larger_controls, "Larger Controls")).on_hover_text("Increases button, checkbox and slider target sizes without changing media resolution.");
            ui.add(Checkbox::new(&mut preferences.strong_focus, "Stronger Keyboard Focus Indicator")).on_hover_text("Adds a thicker border to the focused or active control. Tab and Shift + Tab move between controls.");
            ui.add(Checkbox::new(&mut preferences.reduced_motion, "Reduce Interface Animation")).on_hover_text("Reduces section, scrolling and activity animation. Processing status and video playback remain available.");
            ui.add(Checkbox::new(&mut preferences.navigation_hints, "Show Keybinds")).on_hover_text("Shows assigned keybinds as smaller, raised text beside tab labels. Shortcuts remain active when these labels are hidden.");
            ui.label("Tab / Shift + Tab: move focus. Enter / Space: activate a focused control. Arrow keys: adjust focused sliders or select options. Escape: dismiss menus.");
        });
        ui.add_space(8.0);
        let shortcuts = egui::CollapsingHeader::new("Keyboard Shortcuts").open(crate::settings_browser::reveal(ui,"Keyboard Shortcuts")).default_open(true).show(ui, |ui| {
            ui.label("Number shortcuts use the row above the letters. Submenu shortcuts apply to the current page. Navigation shortcuts are suspended while editing text.");
            if !self.native.available() { ui.colored_label(ui.visuals().warn_fg_color, "Native number-row detection is unavailable. Numeric shortcuts are disabled; normal number entry remains available."); }
            if self.capture.is_none() && let Some(message)=&self.message { ui.label(message); }
            egui::ScrollArea::horizontal().id_salt("application-shortcuts-scroll").auto_shrink([false,true]).show(ui,|ui| {
            egui::Grid::new("application-shortcut-bindings").num_columns(4).spacing(egui::vec2(16.0, 7.0)).striped(true).show(ui, |ui| {
                for index in 0..preferences.bindings.len() {
                    let action = preferences.bindings[index].action;
                    ui.label(action_label(action));
                    ui.monospace(hint(preferences, action));
                    if self.capture==Some(action) {
                        let cancel=ui.button("Cancel");
                        if cancel.clicked(){self.cancel_capture();}
                        ui.vertical(|ui|{
                            ui.set_max_width(240.0);
                            ui.label("Press keys or Escape");
                            if let Some(error)=&self.error{ui.colored_label(ui.visuals().error_fg_color,error);}
                        });
                    }else{
                        let change=ui.button("Change");
                        change.widget_info(||egui::WidgetInfo::labeled(egui::WidgetType::Button,change.enabled(),format!("Change shortcut for {}",action_label(action))));
                        if change.clicked() { self.capture = Some(action); self.error = None; self.message = None; change.scroll_to_me(Some(egui::Align::Center)); }
                        let clear=ui.button("Clear").on_hover_text("Disable this shortcut.");
                        clear.widget_info(||egui::WidgetInfo::labeled(egui::WidgetType::Button,clear.enabled(),format!("Clear shortcut for {}",action_label(action))));
                        if clear.clicked() { preferences.bindings[index].shortcut = None; }
                    }
                    ui.end_row();
                }
            });
            });
            if ui.button("Restore Default Shortcuts").clicked() { preferences.bindings = default_bindings(); self.capture = None; self.error = None; self.message = Some("Default shortcuts restored.".into()); }
        });
        // Check the target state as well as visibility, so closing animation
        // cannot leave capture active after its heading has been collapsed.
        let shortcuts_open =
            egui::collapsing_header::CollapsingState::load(ui.ctx(), shortcuts.header_response.id)
                .is_some_and(|state| state.is_open());
        if !shortcuts_open || shortcuts.body_returned.is_none() {
            self.cancel_capture();
        }
        self.apply(ui.ctx(), preferences);
    }
}

pub fn show_appearance(
    ui: &mut egui::Ui,
    preferences: &mut AccessibilityPreferences,
    reveal: bool,
) {
    ui.add_space(8.0);
    if reveal {
        ui.scroll_to_cursor(Some(egui::Align::TOP));
    }
    egui::CollapsingHeader::new("Interface Zoom").default_open(true).open(reveal.then_some(true)).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add(egui::Slider::new(&mut preferences.zoom_percent, 75..=200).suffix("%").text("Zoom")).on_hover_text("Scales text and controls. Media dimensions and export quality remain unchanged.");
            if ui.button("Reset to 100%").clicked() { preferences.zoom_percent = 100; }
        });
        ui.label(format!("Increase: {}. Decrease: {}. Reset: {}.", hint(preferences, Action::ZoomIn), hint(preferences, Action::ZoomOut), hint(preferences, Action::ZoomReset)));
    });
    ui.ctx()
        .set_zoom_factor(f32::from(preferences.zoom_percent) / 100.0);
}

#[cfg(windows)]
mod native_digits {
    use crate::windows_native::{Message, take_message};
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        ffi::c_void,
        marker::PhantomData,
        rc::Rc,
    };
    type HookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetWindowsHookExW(
            kind: i32,
            callback: Option<HookProc>,
            module: isize,
            thread: u32,
        ) -> isize;
        fn UnhookWindowsHookEx(hook: isize) -> i32;
        fn CallNextHookEx(hook: isize, code: i32, wparam: usize, lparam: isize) -> isize;
        fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            parameter: *mut c_void,
        ) -> isize;
        fn DestroyWindow(hwnd: isize) -> i32;
        fn GetWindowThreadProcessId(hwnd: isize, process: *mut u32) -> u32;
        fn PostMessageW(hwnd: isize, message: u32, wparam: usize, lparam: isize) -> i32;

    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn GetModuleHandleW(name: *const u16) -> isize;
    }
    thread_local! {
        static DIGITS: RefCell<VecDeque<(u8, bool)>> = const { RefCell::new(VecDeque::new()) };
        static TARGET_WINDOW: Cell<isize> = const { Cell::new(0) };
    }
    unsafe extern "system" fn callback(code: i32, wparam: usize, lparam: isize) -> isize {
        if code >= 0 && wparam == 1 && lparam != 0 {
            let message = unsafe { &*(lparam as *const Message) };
            let target = TARGET_WINDOW.with(Cell::get);
            if target != 0 && message.hwnd == target && matches!(message.message, 0x100 | 0x104) {
                let origin = match message.wparam {
                    0x30..=0x39 => Some(((message.wparam - 0x30) as u8, true)),
                    0x60..=0x69 => Some(((message.wparam - 0x60) as u8, false)),
                    _ => None,
                };
                if let Some(origin) = origin {
                    DIGITS.with(|digits| {
                        let mut digits = digits.borrow_mut();
                        if digits.len() == 64 {
                            digits.pop_front();
                        }
                        digits.push_back(origin);
                    });
                }
            }
        }
        unsafe { CallNextHookEx(0, code, wparam, lparam) }
    }
    pub struct Guard {
        handle: isize,
        window: isize,
        _thread_bound: PhantomData<Rc<()>>,
    }
    impl Guard {
        pub fn install() -> Self {
            let handle = unsafe { SetWindowsHookExW(3, Some(callback), 0, GetCurrentThreadId()) };
            Self {
                handle,
                window: 0,
                _thread_bound: PhantomData,
            }
        }
        pub fn bind_window(&mut self, window: isize) {
            self.window = if window != 0
                && unsafe {
                    GetWindowThreadProcessId(window, std::ptr::null_mut()) == GetCurrentThreadId()
                } {
                window
            } else {
                0
            };
            TARGET_WINDOW.with(|target| target.set(self.window));
            DIGITS.with(|digits| digits.borrow_mut().clear());
        }
        pub fn available(&self) -> bool {
            self.handle != 0 && self.window != 0
        }
        fn release(&mut self) -> bool {
            // Stop observing input even if Windows refuses to remove the hook.
            TARGET_WINDOW.with(|target| {
                if target.get() == self.window {
                    target.set(0);
                }
            });
            self.window = 0;
            if self.handle == 0 {
                return true;
            }
            let released = unsafe { UnhookWindowsHookEx(self.handle) } != 0;
            if released {
                self.handle = 0;
            }
            released
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.release();
            DIGITS.with(|digits| digits.borrow_mut().clear());
        }
    }
    pub fn take() -> VecDeque<(u8, bool)> {
        DIGITS.with(|digits| digits.borrow_mut().drain(..).collect())
    }
    pub fn self_test() -> Result<Vec<&'static str>, String> {
        let mut guard = Guard::install();
        if guard.handle == 0 {
            return Err(
                "Application-thread keyboard-origin detection could not be installed.".into(),
            );
        }
        let class: Vec<_> = "STATIC\0".encode_utf16().collect();
        let title: Vec<_> = "Generated accessibility verification\0"
            .encode_utf16()
            .collect();
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                1,
                1,
                0,
                0,
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null_mut(),
            )
        };
        if hwnd == 0 {
            return Err("The isolated keyboard verification window could not be created.".into());
        }
        struct Window(isize);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe {
                    DestroyWindow(self.0);
                }
            }
        }
        let _window = Window(hwnd);
        let other = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                1,
                1,
                0,
                0,
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null_mut(),
            )
        };
        if other == 0 {
            return Err(
                "The second isolated keyboard verification window could not be created.".into(),
            );
        }
        let _other_window = Window(other);
        guard.bind_window(hwnd);
        if !guard.available() {
            return Err(
                "Keyboard-origin detection could not be bound to the isolated application window."
                    .into(),
            );
        }
        fn pump(hwnd: isize, vk: usize) -> Result<(), String> {
            if unsafe { PostMessageW(hwnd, 0x100, vk, 1) } == 0 {
                return Err("The generated keyboard event could not be queued.".into());
            }
            let mut message = Message::default();
            if !take_message(&mut message, hwnd, 0x100, 0x100) {
                return Err("The generated keyboard event was not received.".into());
            }
            Ok(())
        }
        let _ = take();
        pump(hwnd, 0x31)?;
        pump(hwnd, 0x61)?;
        if take() != [(1, true), (1, false)] {
            return Err("Top-row and numpad origins were not distinguished.".into());
        }
        // A same-thread native dialogue may consume number keys without
        // producing egui events. Those origins must never match later app input.
        pump(other, 0x31)?;
        pump(hwnd, 0x61)?;
        if take() != [(1, false)] {
            return Err(
                "Other-window top-row input contaminated application numpad classification.".into(),
            );
        }
        pump(other, 0x61)?;
        pump(hwnd, 0x31)?;
        if take() != [(1, true)] {
            return Err(
                "Other-window numpad input contaminated application top-row classification.".into(),
            );
        }
        if !guard.release() {
            return Err("The application-thread keyboard hook did not release.".into());
        }
        pump(hwnd, 0x32)?;
        if !take().is_empty() {
            return Err("Keyboard classification continued after release.".into());
        }
        Ok(vec![
            "Application-thread native hook",
            "Top-row digit classification",
            "Numpad digit classification",
            "Native-dialogue input excluded from application shortcuts",
            "Other-window input cannot misclassify numpad or top-row digits",
            "Hook release",
            "Both owned hidden test windows cleaned up",
        ])
    }
}

#[cfg(not(windows))]
mod native_digits {
    pub struct Guard;
    impl Guard {
        pub fn install() -> Self {
            Self
        }
        pub fn available(&self) -> bool {
            false
        }
    }
    pub fn take() -> std::collections::VecDeque<(u8, bool)> {
        Default::default()
    }
    pub fn self_test() -> Result<Vec<&'static str>, String> {
        Err("Native digit-origin verification is available on Windows.".into())
    }
}

pub fn self_test() -> Result<serde_json::Value, String> {
    let mut checks = native_digits::self_test()?;
    let modifiers = Modifiers::NONE;
    if !safe_to_trigger(Action::TopTab(0), Key::Num1, modifiers, false, true)
        || safe_to_trigger(Action::TopTab(0), Key::Num1, modifiers, false, false)
        || safe_to_trigger(Action::TopTab(0), Key::Num1, modifiers, true, true)
    {
        return Err("Numeric shortcut or editing protection verification failed.".into());
    }
    checks.extend([
        "Top-row navigation accepted",
        "Numpad navigation refused",
        "Text-edit navigation protection",
    ]);
    AccessibilityPreferences::default().validate()?;
    checks.push("Default shortcut validation");
    let context = egui::Context::default();
    let editor_id = egui::Id::new("generated-accessibility-editor");
    let mut text = String::new();
    let _ = context.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(editor_id))
                .request_focus();
        });
    });
    if !editing_text(&context) {
        return Err("Text-edit focus was not recognised.".into());
    }
    context.memory_mut(|memory| memory.surrender_focus(editor_id));
    if editing_text(&context) {
        return Err("Text-edit focus classification remained active after release.".into());
    }
    checks.push("Native-interface text-edit focus recognition");
    Ok(serde_json::json!({"Language":"en-GB","Status":"Passed","Checks":checks}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn legacy_preferences() -> AccessibilityPreferences {
        AccessibilityPreferences {
            bindings: (0..9)
                .map(|index| KeyBinding {
                    action: Action::TopTab(index),
                    shortcut: Some(Shortcut::new(&(index + 1).to_string(), false, false, false)),
                })
                .chain(default_bindings().into_iter().filter(|binding| {
                    !matches!(
                        binding.action,
                        Action::TopTab(_)
                            | Action::OpenInstallSetup
                            | Action::OpenAbout
                            | Action::OpenFormatGuide
                    )
                }))
                .collect(),
            ..Default::default()
        }
    }
    #[test]
    fn legacy_migration_keeps_new_defaults_or_preserves_the_entire_customised_group() {
        for version in [1, 2] {
            let mut defaults = legacy_preferences();
            defaults.bindings[9].shortcut = Some(Shortcut::new("F1", false, false, false));
            defaults.migrate_navigation_order(version).unwrap();
            defaults.validate().unwrap();
            for index in 0..TOP_TAB_LABELS.len() {
                assert_eq!(
                    hint(&defaults, Action::TopTab(index)),
                    (index + 1).to_string()
                );
            }
            assert_eq!(hint(&defaults, Action::OpenInstallSetup), "Unassigned");
            assert_eq!(hint(&defaults, Action::OpenAbout), "Unassigned");
            assert_eq!(hint(&defaults, Action::SubTab(0)), "F1");
            let mut customised = legacy_preferences();
            customised.bindings[0].shortcut = None;
            customised.bindings[if version == 1 { 3 } else { 6 }].shortcut =
                Some(Shortcut::new("F2", false, false, false));
            customised.bindings[5].shortcut = Some(Shortcut::new("F8", false, false, false));
            customised.bindings[if version == 1 { 7 } else { 8 }].shortcut = None;
            customised.bindings[18].shortcut = Some(Shortcut::new("1", false, false, false));
            customised.migrate_navigation_order(version).unwrap();
            customised.validate().unwrap();
            assert_eq!(hint(&customised, Action::TopTab(0)), "Unassigned");
            assert_eq!(hint(&customised, Action::TopTab(4)), "F2");
            assert_eq!(
                hint(&customised, Action::OpenFormatGuide),
                if version == 1 { "5" } else { "4" }
            );
            assert_eq!(
                hint(&customised, Action::TopTab(3)),
                if version == 1 { "9" } else { "5" }
            );
            assert_eq!(hint(&customised, Action::OpenInstallSetup), "F8");
            assert_eq!(hint(&customised, Action::OpenAbout), "Unassigned");
            assert_eq!(hint(&customised, Action::ZoomIn), "1");
        }
    }
    #[test]
    fn previous_seven_tab_order_preserves_custom_pages_and_nested_actions() {
        let make_previous = || AccessibilityPreferences {
            zoom_percent: 140,
            larger_controls: true,
            navigation_hints: true,
            bindings: (0..7)
                .map(|index| KeyBinding {
                    action: Action::TopTab(index),
                    shortcut: Some(Shortcut::new(&(index + 1).to_string(), false, false, false)),
                })
                .chain(default_bindings().into_iter().filter(|binding| {
                    !matches!(binding.action, Action::TopTab(_) | Action::OpenFormatGuide)
                }))
                .collect(),
            ..Default::default()
        };
        let mut defaults = make_previous();
        defaults
            .bindings
            .iter_mut()
            .find(|binding| binding.action == Action::OpenAbout)
            .unwrap()
            .shortcut = Some(Shortcut::new("F8", false, false, false));
        defaults.migrate_navigation_order(3).unwrap();
        defaults.validate().unwrap();
        assert_eq!(
            TOP_TAB_ORDER.map(|index| TOP_TAB_LABELS[index]),
            [
                "Compression",
                "Analysis",
                "Integrity & Repair",
                "Media Tools",
                "Watch Folders",
                "Settings Guide",
                "App Settings"
            ]
        );
        for index in 0..6 {
            assert_eq!(
                hint(&defaults, Action::TopTab(index)),
                (index + 1).to_string()
            );
        }
        assert_eq!(hint(&defaults, Action::OpenFormatGuide), "Unassigned");
        assert_eq!(hint(&defaults, Action::OpenAbout), "F8");
        assert_eq!(defaults.zoom_percent, 140);
        assert!(defaults.larger_controls);
        assert!(defaults.navigation_hints);
        let mut custom = make_previous();
        custom
            .bindings
            .iter_mut()
            .find(|binding| binding.action == Action::TopTab(3))
            .unwrap()
            .shortcut = Some(Shortcut::new("F4", false, false, false));
        custom
            .bindings
            .iter_mut()
            .find(|binding| binding.action == Action::OpenInstallSetup)
            .unwrap()
            .shortcut = Some(Shortcut::new("F8", false, false, false));
        custom
            .bindings
            .iter_mut()
            .find(|binding| binding.action == Action::SubTab(2))
            .unwrap()
            .shortcut = None;
        custom.migrate_navigation_order(3).unwrap();
        custom.validate().unwrap();
        assert_eq!(hint(&custom, Action::OpenFormatGuide), "F4");
        for (action, key) in [
            (Action::TopTab(3), "5"),
            (Action::TopTab(4), "6"),
            (Action::TopTab(5), "7"),
            (Action::OpenInstallSetup, "F8"),
            (Action::SubTab(2), "Unassigned"),
        ] {
            assert_eq!(hint(&custom, action), key);
        }
    }
    #[test]
    fn defaults_are_complete_unique_and_serialisable() {
        let config = AccessibilityPreferences::default();
        config.validate().unwrap();
        assert_eq!(config.bindings.len(), 24);
        assert_eq!(
            serde_json::from_str::<AccessibilityPreferences>(
                &serde_json::to_string(&config).unwrap()
            )
            .unwrap(),
            config
        );
        assert_eq!(
            serde_json::from_str::<AccessibilityPreferences>("{}").unwrap(),
            config
        );
    }
    #[test]
    fn rejects_duplicate_incomplete_reserved_and_out_of_range_settings() {
        let mut config = AccessibilityPreferences {
            zoom_percent: 201,
            ..Default::default()
        };
        assert!(config.validate().is_err());
        config.zoom_percent = 75;
        config.validate().unwrap();
        config.bindings[1].shortcut = config.bindings[0].shortcut.clone();
        assert!(config.validate().is_err());
        config = AccessibilityPreferences::default();
        config.bindings[0].shortcut = Some(Shortcut::new("C", true, false, false));
        assert!(config.validate().is_err());
        config = AccessibilityPreferences::default();
        config.bindings.pop();
        assert!(config.validate().is_err());
        config = AccessibilityPreferences::default();
        config.bindings[0].shortcut = None;
        config.validate().unwrap();
    }
    #[test]
    fn shortcuts_do_not_steal_typing_or_accept_numpad_navigation() {
        assert!(safe_to_trigger(
            Action::TopTab(0),
            Key::Num1,
            Modifiers::NONE,
            false,
            true
        ));
        assert!(!safe_to_trigger(
            Action::TopTab(0),
            Key::Num1,
            Modifiers::NONE,
            false,
            false
        ));
        assert!(!safe_to_trigger(
            Action::TopTab(0),
            Key::Num1,
            Modifiers::NONE,
            true,
            true
        ));
        assert!(!safe_to_trigger(
            Action::SubTab(0),
            Key::Num1,
            Modifiers::CTRL,
            true,
            true
        ));
        assert!(safe_to_trigger(
            Action::ZoomIn,
            Key::Plus,
            Modifiers::CTRL,
            true,
            true
        ));
        assert!(!safe_to_trigger(
            Action::ZoomIn,
            Key::A,
            Modifiers::NONE,
            true,
            true
        ));
    }
    #[test]
    fn duplicate_validation_canonicalises_supported_key_aliases() {
        for alias in ["Digit1", "Numpad1"] {
            let mut preferences = AccessibilityPreferences::default();
            preferences.bindings[1].shortcut = Some(Shortcut::new(alias, false, false, false));
            assert!(
                preferences.validate().is_err(),
                "numeric alias {alias} must not bypass duplicate validation"
            );
        }
        for (first, alias) in [("A", "a"), ("Comma", ","), ("Plus", "Equal")] {
            let mut preferences = AccessibilityPreferences::default();
            preferences.bindings[0].shortcut = Some(Shortcut::new(first, false, false, false));
            preferences.bindings[1].shortcut = Some(Shortcut::new(alias, false, false, false));
            assert!(
                preferences.validate().is_err(),
                "key alias {alias} must not bypass duplicate validation"
            );
            preferences.bindings[1].shortcut = None;
            preferences.validate().unwrap();
        }
    }
    #[test]
    fn logo_modified_capture_is_rejected_without_assigning_or_consuming_the_key() {
        let context = egui::Context::default();
        let mut runtime = Runtime::default();
        let mut preferences = AccessibilityPreferences::default();
        let original = preferences.clone();
        runtime.gui_test_capture(Some(Action::TopTab(0)));
        let modifiers = Modifiers {
            mac_cmd: true,
            ..Modifiers::NONE
        };
        let input = egui::RawInput {
            events: vec![Event::Key {
                key: Key::F9,
                physical_key: Some(Key::F9),
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let _ = context.run(input, |ctx| {
            assert!(runtime.begin_frame(ctx, &mut preferences).is_empty());
            assert!(
                ctx.input(|input| input.events.iter().any(|event| matches!(event,
                Event::Key { key: Key::F9, modifiers, .. } if modifiers.mac_cmd)))
            );
        });
        assert_eq!(preferences, original);
        assert_eq!(runtime.gui_test_state(), (true, true));
        let input = egui::RawInput {
            events: vec![
                Event::Key {
                    key: Key::F9,
                    physical_key: Some(Key::F9),
                    pressed: false,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Key {
                    key: Key::F9,
                    physical_key: Some(Key::F9),
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let _ = context.run(input, |ctx| {
            assert!(runtime.begin_frame(ctx, &mut preferences).is_empty());
        });
        assert_eq!(
            preferences.bindings[0].shortcut,
            Some(Shortcut::new("F9", false, false, false))
        );
        assert_eq!(runtime.gui_test_state(), (false, false));
    }
    #[test]
    fn plus_alias_accepts_conventional_layouts_and_exact_modifiers() {
        let plus = Shortcut::new("Plus", true, false, false);
        assert!(plus.matches(Key::Equals, Modifiers::CTRL));
        assert!(plus.matches(Key::Plus, Modifiers::CTRL | Modifiers::SHIFT));
        assert!(!plus.matches(Key::Equals, Modifiers::NONE));
        assert!(!plus.matches(Key::Plus, Modifiers::CTRL | Modifiers::ALT));
        let numeric = Shortcut::new("1", true, false, false);
        assert!(numeric.matches(Key::Num1, Modifiers::CTRL));
        assert!(!numeric.matches(Key::Num1, Modifiers::CTRL | Modifiers::SHIFT));
    }
    #[test]
    fn disabled_and_reassigned_bindings_have_accurate_labels() {
        let mut config = AccessibilityPreferences::default();
        assert!(!config.navigation_hints);
        assert_eq!(hint(&config, Action::TopTab(0)), "1");
        config.bindings[0].shortcut = None;
        assert_eq!(hint(&config, Action::TopTab(0)), "Unassigned");
        config.bindings[0].shortcut = Some(Shortcut::new("F1", false, false, false));
        config.validate().unwrap();
        assert_eq!(hint(&config, Action::TopTab(0)), "F1");
        config.navigation_hints = false;
        assert_eq!(
            navigation_label(
                &egui::Style::default(),
                &config,
                Action::TopTab(0),
                "Compression"
            )
            .text(),
            "Compression"
        );
    }
    #[test]
    fn visible_keybinds_use_raised_text_and_current_button_style() {
        let mut preferences = AccessibilityPreferences {
            navigation_hints: true,
            ..Default::default()
        };
        preferences.bindings[0].shortcut = Some(Shortcut::new("F9", true, true, true));
        preferences.validate().unwrap();
        let mut style = egui::Style::default();
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::monospace(20.0));
        let label = navigation_label(&style, &preferences, Action::TopTab(0), "Compression");
        assert_eq!(label.text(), "Compression Ctrl + Alt + Shift + F9");
        let egui::WidgetText::LayoutJob(job) = label else {
            panic!("visible keybinds must retain separate text formatting");
        };
        assert_eq!(job.sections.len(), 2);
        assert_eq!(
            job.sections[0].format.font_id,
            egui::FontId::monospace(20.0)
        );
        assert_eq!(job.sections[0].format.valign, egui::Align::BOTTOM);
        assert_eq!(
            job.sections[1].format.font_id,
            egui::FontId::monospace(14.0)
        );
        assert_eq!(job.sections[1].format.valign, egui::Align::TOP);
        assert_eq!(job.sections[1].format.color, egui::Color32::PLACEHOLDER);
        style.override_font_id = Some(egui::FontId::proportional(12.0));
        let egui::WidgetText::LayoutJob(job) =
            navigation_label(&style, &preferences, Action::TopTab(0), "Compression")
        else {
            panic!("visible keybind formatting must be retained");
        };
        assert_eq!(
            job.sections[0].format.font_id,
            egui::FontId::proportional(12.0)
        );
        assert_eq!(
            job.sections[1].format.font_id,
            egui::FontId::proportional(9.0)
        );
        preferences.bindings[0].shortcut = None;
        assert_eq!(
            navigation_label(&style, &preferences, Action::TopTab(0), "Compression").text(),
            "Compression"
        );
        preferences.bindings[0].shortcut = Some(Shortcut::new("F9", true, true, true));
        preferences.navigation_hints = false;
        assert_eq!(
            navigation_label(&style, &preferences, Action::TopTab(0), "Compression").text(),
            "Compression"
        );
    }
    #[test]
    fn cancelled_capture_preserves_bindings_and_text_entry() {
        let context = egui::Context::default();
        let editor = egui::Id::new("cancelled-shortcut-capture-editor");
        let mut runtime = Runtime::default();
        let mut preferences = AccessibilityPreferences::default();
        let original = preferences.clone();
        let mut text = String::new();
        let _ = context.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.add(egui::TextEdit::singleline(&mut text).id(editor))
                    .request_focus();
            });
        });
        runtime.gui_test_capture(Some(Action::TopTab(0)));
        runtime.cancel_capture();
        let input = egui::RawInput {
            events: vec![
                Event::Key {
                    key: Key::Z,
                    physical_key: Some(Key::Z),
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Text("z".into()),
            ],
            ..Default::default()
        };
        let _ = context.run(input, |ctx| {
            assert!(runtime.begin_frame(ctx, &mut preferences).is_empty());
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.add(egui::TextEdit::singleline(&mut text).id(editor));
            });
        });
        assert_eq!(text, "z");
        assert_eq!(preferences, original);
        assert_eq!(runtime.gui_test_state(), (false, false));
    }
    #[test]
    fn collapsing_shortcuts_cancels_capture_immediately() {
        let context = egui::Context::default();
        let mut runtime = Runtime::default();
        let mut preferences = AccessibilityPreferences::default();
        let first = context.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                runtime.show_settings(ui, &mut preferences);
            });
        });
        let position = first
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) if text.galley.job.text == "Keyboard Shortcuts" => {
                    Some(text.pos + egui::vec2(3.0, 3.0))
                }
                _ => None,
            })
            .expect("the keyboard-shortcuts heading must be rendered");
        runtime.gui_test_capture(Some(Action::TopTab(0)));
        for pressed in [true, false] {
            let input = egui::RawInput {
                events: vec![
                    Event::PointerMoved(position),
                    Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = context.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    runtime.show_settings(ui, &mut preferences);
                });
            });
        }
        assert_eq!(runtime.gui_test_state(), (false, false));
    }
    #[test]
    fn ordinary_control_focus_does_not_block_numeric_navigation() {
        let context = egui::Context::default();
        let _ = context.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.button("Generated Focus Control").request_focus();
            });
        });
        assert!(!editing_text(&context));
    }
}

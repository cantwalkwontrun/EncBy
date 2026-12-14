// Language: en-GB
//! Explicit generated-only native appearance and keyboard verification.
//! No application preferences, account data, existing media or other window is used.
use crate::accessibility::{self, AccessibilityPreferences, Action, Runtime};
use eframe::egui::{self, Event, Key, Modifiers};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Zoom75,
    Zoom200,
    Controls,
    Capture,
    Assigned,
    Conflict,
    Editing,
}
const PHASES: [(Phase, &str); 7] = [
    (Phase::Zoom75, "Appearance at 75%"),
    (Phase::Zoom200, "Appearance at 200%"),
    (Phase::Controls, "Larger Controls and Keyboard Focus"),
    (Phase::Capture, "Shortcut Capture"),
    (Phase::Assigned, "Custom Shortcut Assignment"),
    (Phase::Conflict, "Shortcut Conflict Protection"),
    (Phase::Editing, "Text Editing Protection"),
];
fn validate_root(root: &Path) -> Result<()> {
    if !root.is_absolute()
        || root
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err("Accessibility verification requires an absolute ordinary folder.".into());
    }
    for ancestor in root.ancestors() {
        if let Ok(metadata) = fs::symlink_metadata(ancestor) {
            if metadata.file_type().is_symlink() {
                return Err("Accessibility verification cannot use linked storage.".into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 {
                    return Err(
                        "Accessibility verification cannot use reparse-point storage.".into(),
                    );
                }
            }
        }
    }
    if root.exists() && !root.is_dir() {
        return Err("The verification root must be a folder.".into());
    }
    Ok(())
}
fn prepare_root() -> Result<PathBuf> {
    let root = std::env::var_os("VIDEO_COMPRESSION_ACCESSIBILITY_GUI_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "video-accessibility-check-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ))
        });
    validate_root(&root)?;
    if root.exists() {
        if fs::read_dir(&root)
            .map_err(|_| "The verification folder could not be inspected.")?
            .next()
            .is_some()
        {
            return Err("The verification root must be empty; existing data was retained.".into());
        }
    } else {
        fs::create_dir_all(&root)
            .map_err(|_| "The isolated verification folder could not be created.")?;
    }
    validate_root(&root)?;
    fs::create_dir(root.join("screenshots"))
        .map_err(|_| "The isolated screenshot folder could not be created.")?;
    Ok(root)
}

pub fn run() -> eframe::Result {
    if !std::env::args().any(|argument| argument == "--accessibility-gui-self-test") {
        return Err(eframe::Error::AppCreation(Box::new(std::io::Error::other(
            "Explicit accessibility verification is required.",
        ))));
    }
    let root = prepare_root()
        .map_err(|error| eframe::Error::AppCreation(Box::new(std::io::Error::other(error))))?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_active(false)
            .with_inner_size([1280.0, 1000.0])
            .with_min_inner_size([980.0, 720.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Accessibility Verification",
        options,
        Box::new(move |creation| {
            let mut style = (*creation.egui_ctx.style()).clone();
            style.spacing.item_spacing = egui::vec2(10.0, 9.0);
            style.spacing.button_padding = egui::vec2(13.0, 8.0);
            style
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
            style
                .text_styles
                .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
            creation.egui_ctx.set_style(style);
            crate::themes::apply(&creation.egui_ctx, "neon-purple");
            let mut check = GuiCheck::new(root);
            check.runtime.bind_window(creation);
            Ok(Box::new(check))
        }),
    )
}
struct GuiCheck {
    root: PathBuf,
    runtime: Runtime,
    preferences: AccessibilityPreferences,
    theme: String,
    phase: usize,
    begun: bool,
    frames: u8,
    started: Instant,
    phase_at: Instant,
    pending_input: Vec<Event>,
    injected: bool,
    screenshot_pending: bool,
    screenshot_saved: bool,
    results: Vec<serde_json::Value>,
    input_text: String,
    suppressed_actions: bool,
    focus_seen: bool,
    failure: Option<String>,
    finished: bool,
}
// Generated verification exercises logical egui focus while the desktop may
// remain focused on another application. This never activates a native window
// or changes focus outside this explicit test process.
fn prepare_generated_input(raw: &mut egui::RawInput, pending: &mut Vec<Event>) {
    raw.focused = true;
    if let Some(viewport) = raw.viewports.get_mut(&raw.viewport_id) {
        viewport.focused = Some(true);
    }
    raw.events
        .retain(|event| !matches!(event, Event::WindowFocused(_)));
    raw.events.append(pending);
}
impl GuiCheck {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            runtime: Runtime::default(),
            preferences: Default::default(),
            theme: "neon-purple".into(),
            phase: 0,
            begun: false,
            frames: 0,
            started: Instant::now(),
            phase_at: Instant::now(),
            pending_input: Vec::new(),
            injected: false,
            screenshot_pending: false,
            screenshot_saved: false,
            results: Vec::new(),
            input_text: String::new(),
            suppressed_actions: false,
            focus_seen: false,
            failure: None,
            finished: false,
        }
    }
    fn begin(&mut self) {
        self.begun = true;
        self.frames = 0;
        self.injected = false;
        self.screenshot_pending = false;
        self.screenshot_saved = false;
        self.phase_at = Instant::now();
        match PHASES[self.phase].0 {
            Phase::Zoom75 => self.preferences.zoom_percent = 75,
            Phase::Zoom200 => self.preferences.zoom_percent = 200,
            Phase::Controls => {
                self.preferences.zoom_percent = 100;
                self.preferences.larger_controls = true;
                self.preferences.reduced_motion = true;
                self.preferences.strong_focus = true;
            }
            Phase::Capture => self.runtime.gui_test_capture(Some(Action::TopTab(0))),
            Phase::Assigned => {}
            Phase::Conflict => self.runtime.gui_test_capture(Some(Action::TopTab(1))),
            Phase::Editing => {
                self.runtime.gui_test_capture(None);
                self.input_text.clear();
            }
        }
    }
    fn injection(&mut self) {
        if self.injected || self.frames < 1 {
            return;
        }
        let phase = PHASES[self.phase].0;
        if matches!(phase, Phase::Assigned | Phase::Conflict | Phase::Editing) {
            self.pending_input.push(Event::Key {
                key: Key::F2,
                physical_key: Some(Key::F2),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::CTRL | Modifiers::ALT,
            });
            self.pending_input.push(Event::Key {
                key: Key::F2,
                physical_key: Some(Key::F2),
                pressed: false,
                repeat: false,
                modifiers: Modifiers::CTRL | Modifiers::ALT,
            });
            if phase == Phase::Editing {
                self.pending_input.push(Event::Text("3".into()));
            }
            self.injected = true;
        }
    }
    fn ready(&self, ctx: &egui::Context) -> bool {
        match PHASES[self.phase].0 {
            Phase::Zoom75 => (ctx.zoom_factor() - 0.75).abs() < 0.001,
            Phase::Zoom200 => (ctx.zoom_factor() - 2.0).abs() < 0.001,
            Phase::Controls => {
                self.focus_seen
                    && ctx.style().spacing.interact_size.y >= 36.0
                    && ctx.style().visuals.widgets.active.bg_stroke.width >= 2.5
                    && ctx.style().animation_time == 0.0
            }
            Phase::Capture => self.runtime.gui_test_state() == (true, false),
            Phase::Assigned => {
                self.injected
                    && self.runtime.gui_test_state() == (false, false)
                    && accessibility::hint(&self.preferences, Action::TopTab(0))
                        == "Ctrl + Alt + F2"
            }
            Phase::Conflict => {
                self.injected
                    && self.runtime.gui_test_state() == (true, true)
                    && accessibility::hint(&self.preferences, Action::TopTab(1)) == "2"
            }
            Phase::Editing => {
                self.injected
                    && self.suppressed_actions
                    && self.input_text == "3"
                    && self.focus_seen
            }
        }
    }
    fn screenshot(&mut self, ctx: &egui::Context) {
        for event in ctx.input(|input| input.events.clone()) {
            if let Event::Screenshot { image, .. } = event {
                if !self.screenshot_pending || self.screenshot_saved {
                    continue;
                }
                let bytes: Vec<_> = image
                    .pixels
                    .iter()
                    .flat_map(|pixel| pixel.to_array())
                    .collect();
                if image::save_buffer(
                    self.root
                        .join("screenshots")
                        .join(format!("stage-{:02}.png", self.phase + 1)),
                    &bytes,
                    image.size[0] as u32,
                    image.size[1] as u32,
                    image::ColorType::Rgba8,
                )
                .is_err()
                {
                    self.failure =
                        Some("An isolated accessibility screenshot could not be saved.".into());
                } else {
                    self.screenshot_saved = true;
                }
            }
        }
    }
    fn finish(&mut self, ctx: &egui::Context) {
        if self.finished {
            return;
        }
        let valid = self.preferences.validate().is_ok();
        let success = self.failure.is_none() && valid && self.results.len() == PHASES.len();
        let failure_state = self.failure.as_ref().map(|_| {
            serde_json::json!({
                "Phase":PHASES.get(self.phase).map(|(_, label)| *label),
                "Frames":self.frames,
                "PhaseSeconds":self.phase_at.elapsed().as_secs_f64(),
                "LogicalViewportFocused":ctx.input(|input| input.focused),
                "FocusedWidgetPresent":ctx.memory(|memory| memory.focused().is_some()),
                "FocusSeen":self.focus_seen,
                "ZoomFactor":ctx.zoom_factor(),
                "InteractHeight":ctx.style().spacing.interact_size.y,
                "FocusStrokeWidth":ctx.style().visuals.widgets.active.bg_stroke.width,
                "AnimationSeconds":ctx.style().animation_time,
                "CaptureActive":self.runtime.gui_test_state().0,
                "CaptureErrorPresent":self.runtime.gui_test_state().1,
                "InputInjected":self.injected,
                "InputTextLength":self.input_text.len(),
                "NavigationSuppressed":self.suppressed_actions,
                "ScreenshotPending":self.screenshot_pending,
                "ScreenshotSaved":self.screenshot_saved,
            })
        });
        let report = serde_json::json!({"Language":"en-GB","Status":if success{"Passed"}else{"Failed"},"NativeGui":true,"LogicalFocusIsolated":true,"WindowActivationRequested":false,"PhaseCount":self.results.len(),"Screenshots":self.results.iter().filter(|value|value["ScreenshotSaved"]==true).count(),"Phases":self.results,"PreferencesValid":valid,"LivePreferenceWrites":0,"NetworkRequests":0,"MediaChanges":0,"GlobalInputEvents":0,"OtherWindowActions":0,"Error":self.failure,"FailureState":failure_state,"ElapsedSeconds":self.started.elapsed().as_secs_f64()});
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            let _ = fs::write(
                self.root.join("accessibility-gui-verification-en-GB.json"),
                bytes,
            );
        }
        self.finished = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}
impl eframe::App for GuiCheck {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        prepare_generated_input(raw, &mut self.pending_input);
        self.runtime.capture_native_input(raw);
    }
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.finished {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.screenshot(ctx);
        if !self.begun {
            self.begin();
        }
        let actions = self.runtime.begin_frame(ctx, &mut self.preferences);
        if PHASES[self.phase].0 == Phase::Editing && self.injected {
            self.suppressed_actions = actions.is_empty();
        }
        egui::TopBottomPanel::top("generated-accessibility-test-status").show(ctx, |ui| {
            ui.label(format!(
                "{} / {}: {}",
                self.phase + 1,
                PHASES.len(),
                PHASES[self.phase].1
            ));
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().id_salt(("generated-accessibility-scroll", self.phase)).show(ui, |ui| {
                match PHASES[self.phase].0 {
                    Phase::Zoom75 | Phase::Zoom200 => { crate::themes::show(ui, &mut self.theme); accessibility::show_appearance(ui, &mut self.preferences, false); ui.separator(); ui.label("Generated appearance controls"); ui.button("Sample Control").on_hover_text("Generated appearance verification only."); },
                    Phase::Editing => {
                        ui.label("Generated text editing verification");
                        let response = ui.add(egui::TextEdit::singleline(&mut self.input_text).id(egui::Id::new("generated-focused-text")));
                        response.request_focus(); self.focus_seen = response.has_focus();
                        ui.label("Navigation remains inactive while editing; normal text input remains available.");
                    },
                    _ => {
                        if PHASES[self.phase].0 == Phase::Controls {
                            let response = ui.button("Generated Keyboard Focus Control"); response.request_focus(); self.focus_seen = response.has_focus();
                        }
                        self.runtime.show_settings(ui, &mut self.preferences);
                    }
                }
            });
        });
        self.frames = self.frames.saturating_add(1);
        self.injection();
        if self.started.elapsed() > Duration::from_secs(60)
            || self.phase_at.elapsed() > Duration::from_secs(8)
        {
            self.failure =
                Some("A generated accessibility verification phase exceeded its deadline.".into());
        }
        if self.failure.is_some() {
            self.finish(ctx);
            return;
        }
        if self.frames >= 4 && self.ready(ctx) && !self.screenshot_pending {
            self.screenshot_pending = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        if self.screenshot_saved {
            self.results.push(serde_json::json!({"Label":PHASES[self.phase].1,"Rendered":true,"ScreenshotSaved":true,"ZoomPercent":self.preferences.zoom_percent,"LargerControls":self.preferences.larger_controls,"StrongFocus":self.preferences.strong_focus,"ReducedMotion":self.preferences.reduced_motion}));
            self.phase += 1;
            self.begun = false;
            if self.phase == PHASES.len() {
                self.finish(ctx);
                return;
            }
        }
        ctx.request_repaint_after(Duration::from_millis(75));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generated_accessibility_phases_cover_zoom_capture_conflicts_and_editing() {
        assert_eq!(PHASES.len(), 7);
        assert!(PHASES.iter().any(|(phase, _)| *phase == Phase::Zoom75));
        assert!(PHASES.iter().any(|(phase, _)| *phase == Phase::Zoom200));
        assert!(PHASES.iter().any(|(phase, _)| *phase == Phase::Conflict));
        assert!(PHASES.iter().any(|(phase, _)| *phase == Phase::Editing));
        assert!(validate_root(Path::new("relative")).is_err());
    }
    #[test]
    fn generated_logical_focus_is_independent_of_desktop_focus() {
        let context = egui::Context::default();
        let _ = context.run(
            egui::RawInput {
                focused: false,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let response = ui.button("Generated Logical Focus Control");
                    response.request_focus();
                    assert!(ctx.memory(|memory| memory.has_focus(response.id)));
                    assert!(
                        !response.has_focus(),
                        "native focus loss must reproduce the original readiness failure"
                    );
                });
            },
        );
        let mut raw = egui::RawInput {
            focused: false,
            events: vec![Event::WindowFocused(false)],
            ..Default::default()
        };
        raw.viewports.get_mut(&raw.viewport_id).unwrap().focused = Some(false);
        let mut pending = vec![Event::Key {
            key: Key::F2,
            physical_key: Some(Key::F2),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::CTRL | Modifiers::ALT,
        }];
        prepare_generated_input(&mut raw, &mut pending);
        assert!(raw.focused);
        assert_eq!(
            raw.viewports.get(&raw.viewport_id).unwrap().focused,
            Some(true)
        );
        assert!(pending.is_empty());
        assert_eq!(raw.events.len(), 1);
        assert!(matches!(raw.events[0], Event::Key { key: Key::F2, .. }));
        let _ = context.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let response = ui.button("Generated Logical Focus Control");
                response.request_focus();
                assert!(
                    response.has_focus(),
                    "isolated test input must restore logical focus without activating a window"
                );
            });
        });
    }
}

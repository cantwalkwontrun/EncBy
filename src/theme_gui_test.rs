// Language: en-GB
//! Explicit, isolated native rendering verification. Generated widget input is
//! confined to egui; no desktop input, application preferences or media is used.
use eframe::egui::{self, Color32, Event, LayerId, PointerButton, Rect, Response, epaint::Shape};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;
fn validate_root(root: &Path) -> Result<()> {
    if !root.is_absolute()
        || root.file_name().is_none()
        || root
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err(
            "Theme verification requires an absolute ordinary folder below a drive root.".into(),
        );
    }
    for ancestor in root.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(
                        "Theme verification cannot use files or linked storage as folders.".into(),
                    );
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if metadata.file_attributes() & 0x400 != 0 {
                        return Err("Theme verification cannot use reparse-point storage.".into());
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("The verification storage could not be inspected.".into()),
        }
    }
    Ok(())
}
fn prepare_root() -> Result<PathBuf> {
    let root = std::env::var_os("VIDEO_COMPRESSION_THEME_GUI_TEST_ROOT")
        .map(PathBuf::from)
        .ok_or("An isolated theme-verification storage location is required.")?;
    validate_root(&root)?;
    if root.exists() {
        if fs::read_dir(&root)
            .map_err(|_| "The verification folder could not be inspected.")?
            .next()
            .is_some()
        {
            return Err(
                "The verification folder must be empty; existing data was retained.".into(),
            );
        }
    } else {
        fs::create_dir_all(&root).map_err(|_| "The verification folder could not be created.")?;
    }
    validate_root(&root)?;
    fs::create_dir(root.join("screenshots"))
        .map_err(|_| "The screenshot folder could not be created.")?;
    Ok(root)
}
pub fn run() -> eframe::Result {
    if !std::env::args().any(|argument| argument == "--themes-gui-self-test") {
        return Err(eframe::Error::AppCreation(Box::new(std::io::Error::other(
            "Explicit theme verification is required.",
        ))));
    }
    let root = prepare_root()
        .map_err(|error| eframe::Error::AppCreation(Box::new(std::io::Error::other(error))))?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_active(false)
            .with_inner_size([1280.0, 900.0])
            .with_min_inner_size([1100.0, 800.0]),
        renderer: eframe::Renderer::Glow,
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "Theme Verification",
        options,
        Box::new(move |creation| {
            let mut style = (*creation.egui_ctx.style()).clone();
            style.spacing.item_spacing = egui::vec2(12.0, 10.0);
            style.spacing.button_padding = egui::vec2(14.0, 8.0);
            style.spacing.slider_width = 290.0;
            style.animation_time = 0.0;
            style
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
            style
                .text_styles
                .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
            creation.egui_ctx.set_style(style);
            Ok(Box::new(ThemeCheck::new(root)))
        }),
    )
}
#[derive(Default)]
struct Paint {
    rects: Vec<egui::epaint::RectShape>,
    circles: Vec<egui::epaint::CircleShape>,
    texts: Vec<egui::epaint::TextShape>,
}
fn paint_count(ctx: &egui::Context, layer: LayerId) -> usize {
    ctx.graphics(|graphics| {
        graphics
            .get(layer)
            .map(|list| list.all_entries().len())
            .unwrap_or(0)
    })
}
fn paint_since(ctx: &egui::Context, layer: LayerId, start: usize) -> Paint {
    fn collect(shape: &Shape, paint: &mut Paint) {
        match shape {
            Shape::Rect(rect) => paint.rects.push(rect.clone()),
            Shape::Circle(circle) => paint.circles.push(*circle),
            Shape::Text(text) => paint.texts.push(text.clone()),
            Shape::Vec(shapes) => {
                for shape in shapes {
                    collect(shape, paint);
                }
            }
            _ => {}
        }
    }
    ctx.graphics(|graphics| {
        let mut paint = Paint::default();
        if let Some(list) = graphics.get(layer) {
            for shape in list.all_entries().skip(start) {
                collect(&shape.shape, &mut paint);
            }
        }
        paint
    })
}
fn luminance(colour: Color32) -> f64 {
    let channel = |value: u8| {
        let v = value as f64 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(colour.r()) + 0.7152 * channel(colour.g()) + 0.0722 * channel(colour.b())
}
fn contrast(first: Color32, second: Color32) -> f64 {
    let (a, b) = (luminance(first), luminance(second));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}
fn contrast_over(colour: Color32, background: Color32) -> f64 {
    let [red, green, blue, alpha] = colour.to_srgba_unmultiplied();
    let opacity = alpha as f64 / 255.0;
    let blend = |foreground: u8, back: u8| {
        (foreground as f64 * opacity + back as f64 * (1.0 - opacity)).round() as u8
    };
    contrast(
        Color32::from_rgb(
            blend(red, background.r()),
            blend(green, background.g()),
            blend(blue, background.b()),
        ),
        background,
    )
}
fn bounds_ok(rect: Rect, screen: Rect) -> bool {
    rect.is_finite()
        && rect.width() > 0.0
        && rect.height() > 0.0
        && screen.expand(1.0).contains_rect(rect)
}
fn finite_paint(paint: &Paint) -> bool {
    paint.rects.iter().all(|shape| {
        shape.rect.is_finite() && shape.rect.width() >= 0.0 && shape.rect.height() >= 0.0
    }) && paint
        .circles
        .iter()
        .all(|shape| shape.center.is_finite() && shape.radius.is_finite() && shape.radius > 0.0)
}
fn surface_check(response: &Response, paint: &Paint, background: Color32, screen: Rect) -> bool {
    bounds_ok(response.rect, screen)
        && finite_paint(paint)
        && paint.rects.iter().any(|shape| {
            shape.rect.area() > 0.0
                && (contrast_over(shape.fill, background) > 1.05
                    || shape.stroke.width > 0.0
                        && contrast_over(shape.stroke.color, background) >= 3.0)
        })
}
fn handle_contrast(
    paint: &Paint,
    bounds: Rect,
    rail: &egui::epaint::RectShape,
) -> Option<(f64, &'static str)> {
    let boundary = |fill: Color32, stroke: egui::Stroke| {
        contrast_over(fill, rail.fill).max(if stroke.width > 0.0 {
            contrast_over(stroke.color, rail.fill)
        } else {
            1.0
        })
    };
    if let Some(handle) = paint.circles.iter().find(|shape| {
        shape.radius >= 3.0
            && shape.radius <= 32.0
            && bounds.expand(8.0).contains_rect(Rect::from_center_size(
                shape.center,
                egui::Vec2::splat(shape.radius * 2.0),
            ))
    }) {
        return Some((boundary(handle.fill, handle.stroke), "Circle"));
    }
    paint
        .rects
        .iter()
        .find(|shape| {
            // The compact thumb is taller than the rail. This excludes both the
            // long rail and a short trailing-fill segment near the minimum value.
            shape.rect.is_finite()
                && shape.rect.height() >= rail.rect.height() + 2.0
                && shape.rect.height() <= 64.0
                && (3.0..=64.0).contains(&shape.rect.width())
                && shape.rect.width() <= shape.rect.height() * 3.0
                && bounds.expand(8.0).contains_rect(shape.rect)
        })
        .map(|handle| (boundary(handle.fill, handle.stroke), "Rectangle"))
}
fn slider_check(
    response: &Response,
    paint: &Paint,
    background: Color32,
    screen: Rect,
) -> Result<Value> {
    let rail = paint
        .rects
        .iter()
        .filter(|shape| shape.rect.width() >= 60.0 && (1.0..=16.0).contains(&shape.rect.height()))
        .max_by(|a, b| a.rect.width().total_cmp(&b.rect.width()))
        .ok_or("The slider rail has no measurable area.")?;
    let rail_contrast = contrast(rail.fill, background);
    let (handle_contrast, handle_shape) = handle_contrast(paint, response.rect, rail)
        .ok_or("The slider handle has no bounded visible geometry.")?;
    if !bounds_ok(response.rect, screen)
        || !finite_paint(paint)
        || rail.fill.a() != 255
        || rail_contrast < 2.99
        || handle_contrast < 2.99
    {
        return Err(format!(
            "The slider rail or handle is indistinct, transparent or outside the visible layout. Rail contrast: {rail_contrast:.2}; handle contrast: {handle_contrast:.2}."
        ));
    }
    Ok(
        json!({"RailWidth":rail.rect.width(),"RailHeight":rail.rect.height(),"RailContrast":rail_contrast,"HandleContrast":handle_contrast,"HandleShape":handle_shape,"FiniteBoundedGeometry":true}),
    )
}
struct ThemeCheck {
    root: PathBuf,
    phase: usize,
    frames: usize,
    step: usize,
    step_frames: usize,
    begun: bool,
    started: Instant,
    phase_at: Instant,
    pending: Vec<Event>,
    hovered: bool,
    pressed: bool,
    focused: bool,
    screenshot_pending: bool,
    screenshot_saved: bool,
    finished: bool,
    failure: Option<String>,
    results: Vec<Value>,
    checks: Value,
    text: String,
    slider: f64,
}
impl ThemeCheck {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            phase: 0,
            frames: 0,
            step: 0,
            step_frames: 0,
            begun: false,
            started: Instant::now(),
            phase_at: Instant::now(),
            pending: Vec::new(),
            hovered: false,
            pressed: false,
            focused: false,
            screenshot_pending: false,
            screenshot_saved: false,
            finished: false,
            failure: None,
            results: Vec::new(),
            checks: Value::Null,
            text: "Generated input text".into(),
            slider: 42.0,
        }
    }
    fn begin(&mut self, ctx: &egui::Context) {
        crate::themes::apply(ctx, crate::themes::CHOICES[self.phase].0);
        self.begun = true;
        self.frames = 0;
        self.step = 0;
        self.step_frames = 0;
        self.hovered = false;
        self.pressed = false;
        self.focused = false;
        self.screenshot_pending = false;
        self.screenshot_saved = false;
        self.phase_at = Instant::now();
        self.pending.push(Event::PointerGone);
    }
    fn screenshot(&mut self, ctx: &egui::Context) {
        for event in ctx.input(|input| input.events.clone()) {
            if let Event::Screenshot { image, .. } = event {
                if !self.screenshot_pending || self.screenshot_saved {
                    continue;
                }
                let bytes = image
                    .pixels
                    .iter()
                    .flat_map(|pixel| pixel.to_array())
                    .collect::<Vec<_>>();
                if image.size[0] < 800
                    || image.size[1] < 600
                    || image::save_buffer(
                        self.root
                            .join("screenshots")
                            .join(format!("theme-{:02}.png", self.phase + 1)),
                        &bytes,
                        image.size[0] as u32,
                        image.size[1] as u32,
                        image::ColorType::Rgba8,
                    )
                    .is_err()
                {
                    self.failure =
                        Some("A native theme screenshot could not be saved completely.".into());
                } else {
                    self.screenshot_saved = true;
                }
            }
        }
    }
    fn fixture(&mut self, ui: &mut egui::Ui) -> (Response, Response, Result<Value>) {
        let p = crate::themes::current(ui.ctx());
        let screen = ui.ctx().content_rect();
        let layer = ui.layer_id();
        let mut hover = None;
        let mut press = None;
        let mut checks = json!({});
        let mut slider_result = Err("The slider was not rendered.".into());
        egui::Frame::new()
            .fill(p.card)
            .stroke(egui::Stroke::new(1.0_f32, p.border))
            .corner_radius(8)
            .inner_margin(18)
            .show(ui, |ui| {
                ui.strong("Controls On A Card Surface");
                ui.horizontal_wrapped(|ui| {
                    for (state, visual) in [
                        ("Normal", ui.visuals().widgets.inactive),
                        ("Hover Style", ui.visuals().widgets.hovered),
                        ("Pressed Style", ui.visuals().widgets.active),
                    ] {
                        ui.scope(|ui| {
                            ui.style_mut().visuals.widgets.inactive = visual;
                            let start = paint_count(ui.ctx(), layer);
                            let response = ui.button(state);
                            checks[state] = json!(surface_check(
                                &response,
                                &paint_since(ui.ctx(), layer, start),
                                p.card,
                                screen
                            ));
                        });
                    }
                    let start = paint_count(ui.ctx(), layer);
                    let disabled = ui.add_enabled(false, egui::Button::new("Disabled"));
                    let paint = paint_since(ui.ctx(), layer, start);
                    checks["Disabled"] = json!(
                        !disabled.enabled()
                            && bounds_ok(disabled.rect, screen)
                            && finite_paint(&paint)
                            && !paint.rects.is_empty()
                    );
                });
                ui.separator();
                ui.label("Quality Slider");
                let start = paint_count(ui.ctx(), layer);
                let slider =
                    ui.add(egui::Slider::new(&mut self.slider, 0.0..=100.0).show_value(false));
                slider_result = slider_check(
                    &slider,
                    &paint_since(ui.ctx(), layer, start),
                    p.card,
                    screen,
                );
                ui.add_enabled(
                    false,
                    egui::Slider::new(&mut 60.0, 0.0..=100.0).text("Disabled Slider"),
                );
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    let start = paint_count(ui.ctx(), layer);
                    let selected = ui.selectable_label(true, "Selected Tab");
                    checks["SelectedTab"] = json!(surface_check(
                        &selected,
                        &paint_since(ui.ctx(), layer, start),
                        p.card,
                        screen
                    ));
                    let _ = ui.selectable_label(false, "Unselected Tab");
                });
                ui.label("Text Input With Keyboard Focus");
                let start = paint_count(ui.ctx(), layer);
                let input = ui.add(
                    egui::TextEdit::singleline(&mut self.text)
                        .desired_width(440.0)
                        .id_salt("generated-theme-focus"),
                );
                input.request_focus();
                self.focused |= input.has_focus();
                checks["TextInput"] = json!(surface_check(
                    &input,
                    &paint_since(ui.ctx(), layer, start),
                    p.card,
                    screen
                ));
                ui.label("Processing Progress · 61%");
                let start = paint_count(ui.ctx(), layer);
                let progress = ui.add(
                    egui::ProgressBar::new(0.61)
                        .desired_width(440.0)
                        .fill(p.progress),
                );
                let paint = paint_since(ui.ctx(), layer, start);
                checks["Progress"] = json!(
                    bounds_ok(progress.rect, screen)
                        && finite_paint(&paint)
                        && paint.rects.len() >= 2
                        && paint.rects.iter().any(|shape| shape.rect.width() > 20.0
                            && contrast_over(shape.fill, p.card) >= 3.0)
                );
                ui.label("Progress Values Outside The Fill");
                let mut external_readable = true;
                ui.horizontal_wrapped(|ui| {
                    for fraction in [0.0, 0.03, 0.5, 1.0] {
                        let start = paint_count(ui.ctx(), layer);
                        let shown = crate::progress_ui::show(ui, fraction, 110.0, 12.0);
                        let paint = paint_since(ui.ctx(), layer, start);
                        external_readable &= bounds_ok(shown.response.rect, screen)
                            && !shown.track_rect.intersects(shown.label_rect)
                            && finite_paint(&paint)
                            && paint
                                .rects
                                .iter()
                                .all(|shape| !shape.rect.intersects(shown.label_rect))
                            && paint.texts.iter().any(|shape| {
                                shown
                                    .label_rect
                                    .expand(0.5)
                                    .contains_rect(Rect::from_min_size(
                                        shape.pos,
                                        shape.galley.size(),
                                    ))
                                    && shape.galley.job.text.ends_with('%')
                                    && shape.galley.job.sections.iter().all(|section| {
                                        contrast(section.format.color, p.card) >= 4.5
                                            && contrast(section.format.color, p.panel) >= 4.5
                                    })
                            });
                    }
                });
                checks["ExternalPercentages"] = json!(external_readable);
                ui.label("Scrollable Queue");
                let start = paint_count(ui.ctx(), layer);
                let scroll = egui::ScrollArea::vertical()
                    .id_salt(("generated-theme-scroll", self.phase))
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .max_height(110.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for index in 1..=14 {
                            ui.label(format!("Generated Queue Item {index}"));
                        }
                    });
                let paint = paint_since(ui.ctx(), layer, start);
                checks["Scrollbar"] = json!(
                    bounds_ok(scroll.inner_rect, screen)
                        && scroll.content_size.y > scroll.inner_rect.height()
                        && finite_paint(&paint)
                        && paint.rects.iter().any(|shape| shape.rect.width() <= 20.0
                            && shape.rect.width() > 0.0
                            && shape.rect.height() >= 20.0
                            && contrast_over(shape.fill, p.card) > 1.05)
                );
                ui.separator();
                ui.horizontal(|ui| {
                    hover = Some(ui.button("Hover Target"));
                    press = Some(ui.button("Press Target"));
                    ui.weak("Generated logical input only");
                });
            });
        checks["TextContrast"] = json!(contrast(p.text, p.card) >= 4.5);
        let result = match slider_result {
            Ok(slider) => {
                checks["Slider"] = slider;
                let failed = checks
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, value)| key.as_str() != "Slider" && *value != &json!(true))
                    .map(|(key, _)| key.as_str())
                    .collect::<Vec<_>>();
                if failed.is_empty() {
                    Ok(checks.clone())
                } else {
                    Err(format!(
                        "Themed widget checks failed: {}.",
                        failed.join(", ")
                    ))
                }
            }
            Err(error) => {
                checks["SliderError"] = json!(error);
                Err(error)
            }
        };
        self.checks = checks;
        (hover.unwrap(), press.unwrap(), result)
    }
    fn finish(&mut self, ctx: &egui::Context) {
        let mut custom = crate::themes::CustomTheme::from_builtin(
            "custom-gallery",
            "Custom Gallery",
            "forest-dark",
        );
        custom.font_family = crate::themes::ThemeFont::Monospace;
        custom.font_size = 20;
        let custom_themes = vec![custom];
        let custom_valid = crate::themes::validate_custom_themes(&custom_themes);
        if let Err(error) = &custom_valid {
            self.failure.get_or_insert_with(|| {
                format!("The generated custom-theme fixture is invalid: {error}")
            });
        }
        let passed = self.failure.is_none() && self.results.len() == crate::themes::CHOICES.len();
        let report = json!({"Language":"en-GB","Status":if passed {"Passed"} else {"Failed"},"NativeGui":true,"PhaseCount":self.results.len(),"Phases":self.results,"CustomThemesFixture":custom_themes,"CustomThemesFixtureValid":custom_valid.is_ok(),"Checks":["Opaque slider rail contrast and bounded geometry","Visible contrasting slider handles","Buttons and disabled controls","Generated logical hover and pressed states","Selected tabs and focused text inputs","Progress bars and visible scrollbars","Readable card text"],"WindowActivationRequested":false,"GlobalInputEvents":0,"LivePreferenceWrites":0,"NetworkRequests":0,"MediaChanges":0,"Error":self.failure,"FailurePhase":crate::themes::CHOICES.get(self.phase).map(|entry| entry.0),"FailureChecks":self.checks,"ElapsedSeconds":self.started.elapsed().as_secs_f64()});
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            let _ = fs::write(self.root.join("theme-gui-verification-en-GB.json"), bytes);
        }
        self.finished = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}
impl eframe::App for ThemeCheck {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        raw.focused = true;
        if let Some(viewport) = raw.viewports.get_mut(&raw.viewport_id) {
            viewport.focused = Some(true);
        }
        raw.events
            .retain(|event| !matches!(event, Event::WindowFocused(_)));
        raw.events.append(&mut self.pending);
    }
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.finished {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.screenshot(ctx);
        if !self.begun {
            self.begin(ctx);
        }
        egui::TopBottomPanel::top("generated-theme-status").show(ctx, |ui| {
            ui.strong(format!(
                "{} / {} · {}",
                self.phase + 1,
                crate::themes::CHOICES.len(),
                crate::themes::CHOICES[self.phase].1
            ));
        });
        let mut responses = None;
        egui::CentralPanel::default().show(ctx, |ui| {
            responses = Some(self.fixture(ui));
        });
        let (hover, press, audit) = responses.unwrap();
        self.frames += 1;
        self.step_frames += 1;
        if let Ok(checks) = &audit {
            self.checks = checks.clone();
        }
        if self.step_frames >= 3 {
            match self.step {
                0 => {
                    self.pending.push(Event::PointerMoved(hover.rect.center()));
                    self.step = 1;
                    self.step_frames = 0;
                }
                1 => {
                    self.hovered |= hover.hovered();
                    self.pending.push(Event::PointerMoved(press.rect.center()));
                    self.pending.push(Event::PointerButton {
                        pos: press.rect.center(),
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Default::default(),
                    });
                    self.step = 2;
                    self.step_frames = 0;
                }
                2 => {
                    self.pressed |= press.is_pointer_button_down_on();
                    self.pending.push(Event::PointerButton {
                        pos: press.rect.center(),
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: Default::default(),
                    });
                    self.pending.push(Event::PointerGone);
                    self.step = 3;
                    self.step_frames = 0;
                }
                _ if !self.screenshot_pending => {
                    match audit {
                        Ok(checks) => self.checks = checks,
                        Err(error) => self.failure = Some(error),
                    }
                    if !(self.hovered && self.pressed && self.focused) {
                        self.failure = Some(
                            "Generated hover, pressed or keyboard-focus state was not observed."
                                .into(),
                        );
                    }
                    if self.failure.is_none() {
                        self.screenshot_pending = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                            egui::UserData::default(),
                        ));
                    }
                }
                _ => {}
            }
        }
        if self.started.elapsed() > Duration::from_secs(60)
            || self.phase_at.elapsed() > Duration::from_secs(8)
        {
            self.failure = Some("Native theme verification exceeded its deadline.".into());
        }
        if self.failure.is_some() {
            self.finish(ctx);
            return;
        }
        if self.screenshot_saved {
            self.results.push(json!({"Theme":crate::themes::CHOICES[self.phase].0,"Label":crate::themes::CHOICES[self.phase].1,"Checks":self.checks,"HoverObserved":self.hovered,"PressedObserved":self.pressed,"KeyboardFocusObserved":self.focused,"ScreenshotSaved":true}));
            self.phase += 1;
            self.begun = false;
            if self.phase == crate::themes::CHOICES.len() {
                self.finish(ctx);
                return;
            }
        }
        ctx.request_repaint_after(Duration::from_millis(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn contrast_uses_standard_linear_light_reference_values() {
        assert!((contrast(Color32::WHITE, Color32::BLACK) - 21.0).abs() < 0.00001);
        assert!((contrast(Color32::WHITE, Color32::WHITE) - 1.0).abs() < 0.00001);
        assert!(
            (contrast_over(Color32::TRANSPARENT, Color32::from_rgb(30, 30, 30)) - 1.0).abs()
                < 0.00001
        );
        assert!(validate_root(Path::new("relative")).is_err());
    }
    #[test]
    fn handle_geometry_accepts_circle_and_rectangle_but_rejects_rail_and_trailing_fill() {
        let bounds = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(300.0, 30.0));
        let rail = egui::epaint::RectShape::filled(
            Rect::from_min_max(egui::pos2(6.0, 11.0), egui::pos2(294.0, 19.0)),
            4,
            Color32::from_gray(128),
        );
        let mut paint = Paint {
            rects: vec![rail.clone()],
            circles: Vec::new(),
            texts: Vec::new(),
        };
        let short_fill = egui::epaint::RectShape::filled(
            Rect::from_min_max(egui::pos2(6.0, 11.0), egui::pos2(13.0, 19.0)),
            4,
            Color32::BLACK,
        );
        paint.rects.push(short_fill);
        assert!(handle_contrast(&paint, bounds, &rail).is_none());
        paint.circles.push(egui::epaint::CircleShape {
            center: bounds.center(),
            radius: 8.0,
            fill: Color32::BLACK,
            stroke: egui::Stroke::NONE,
        });
        let (contrast, shape) = handle_contrast(&paint, bounds, &rail).unwrap();
        assert!(contrast >= 3.0);
        assert_eq!(shape, "Circle");
        paint.circles.clear();
        paint.rects.push(egui::epaint::RectShape::filled(
            Rect::from_center_size(bounds.center(), egui::vec2(12.0, 18.0)),
            3,
            Color32::BLACK,
        ));
        let (contrast, shape) = handle_contrast(&paint, bounds, &rail).unwrap();
        assert!(contrast >= 3.0);
        assert_eq!(shape, "Rectangle");
        let thumb = paint.rects.last_mut().unwrap();
        thumb.fill = rail.fill;
        thumb.stroke = egui::Stroke::new(2.0_f32, Color32::BLACK);
        assert!(handle_contrast(&paint, bounds, &rail).unwrap().0 >= 3.0);
        paint.rects.last_mut().unwrap().rect =
            Rect::from_center_size(egui::pos2(900.0, 900.0), egui::vec2(12.0, 18.0));
        assert!(handle_contrast(&paint, bounds, &rail).is_none());
    }
}

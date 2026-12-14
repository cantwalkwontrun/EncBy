// Language: en-GB
//! Opaque dark themes. Normalisation conservatively protects text at 4.5:1
//! and controls/focus at 3:1. egui shares foregrounds with handle outlines.
use eframe::egui::{self, Color32};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub background: Color32,
    pub panel: Color32,
    pub sidebar: Color32,
    pub card: Color32,
    pub accent: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub border: Color32,
    pub input: Color32,
    pub popup: Color32,
    pub on_accent: Color32,
    pub button: Color32,
    pub button_hover: Color32,
    pub button_pressed: Color32,
    pub button_disabled: Color32,
    pub button_text: Color32,
    pub rail: Color32,
    pub handle: Color32,
    pub progress_track: Color32,
    pub progress: Color32,
    pub selection: Color32,
    pub selection_text: Color32,
    pub focus: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub error: Color32,
}
pub const CHOICES: [(&str, &str); 7] = [
    ("neon-purple", "Neon Purple"),
    ("firefly-inspired", "Firebug"),
    ("midnight-blue", "Midnight Blue"),
    ("charcoal", "Charcoal"),
    ("warm-dark", "Warm Dark"),
    ("forest-dark", "Forest Dark"),
    ("high-contrast", "High Contrast Dark"),
];
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeFont {
    #[default]
    Proportional,
    Monospace,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeColours {
    pub background: [u8; 3],
    pub panel: [u8; 3],
    pub card: [u8; 3],
    pub input: [u8; 3],
    pub popup: [u8; 3],
    pub text: [u8; 3],
    pub muted: [u8; 3],
    pub accent: [u8; 3],
    pub on_accent: [u8; 3],
    pub border: [u8; 3],
    pub button: [u8; 3],
    pub button_hover: [u8; 3],
    pub button_pressed: [u8; 3],
    pub button_disabled: [u8; 3],
    pub button_text: [u8; 3],
    pub rail: [u8; 3],
    pub progress_track: [u8; 3],
    pub progress: [u8; 3],
    pub selection: [u8; 3],
    pub focus: [u8; 3],
    pub success: [u8; 3],
    pub warning: [u8; 3],
    pub error: [u8; 3],
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CustomTheme {
    pub id: String,
    pub name: String,
    pub colours: ThemeColours,
    pub font_family: ThemeFont,
    pub font_size: u8,
}
impl Default for ThemeColours {
    fn default() -> Self {
        normalise_colours(raw_colours("neon-purple"))
    }
}
impl Default for CustomTheme {
    fn default() -> Self {
        Self::from_builtin("custom-draft", "Custom Theme", "neon-purple")
    }
}
impl CustomTheme {
    pub fn from_builtin(id: &str, name: &str, preset: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            colours: normalise_colours(raw_colours(preset)),
            font_family: ThemeFont::Proportional,
            font_size: 14,
        }
    }
    pub fn normalised(&self) -> Self {
        let mut result = self.clone();
        result.colours = normalise_colours(result.colours);
        result.font_size = result.font_size.clamp(12, 20);
        result
    }
}
pub fn valid(name: &str) -> bool {
    CHOICES.iter().any(|(id, _)| *id == name)
}
pub fn label(name: &str) -> &'static str {
    CHOICES
        .iter()
        .find(|(id, _)| *id == name)
        .map(|(_, label)| *label)
        .unwrap_or("Neon Purple")
}
fn rgb(value: u32) -> [u8; 3] {
    [(value >> 16) as u8, (value >> 8) as u8, value as u8]
}
fn colour(value: [u8; 3]) -> Color32 {
    Color32::from_rgb(value[0], value[1], value[2])
}
fn luminance(value: [u8; 3]) -> f64 {
    let c = value.map(|v| {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    });
    c[0] * 0.2126 + c[1] * 0.7152 + c[2] * 0.0722
}
pub fn contrast(a: Color32, b: Color32) -> f64 {
    let a = luminance([a.r(), a.g(), a.b()]);
    let b = luminance([b.r(), b.g(), b.b()]);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}
fn blend(a: [u8; 3], b: [u8; 3], n: u16) -> [u8; 3] {
    std::array::from_fn(|i| ((u16::from(a[i]) * (255 - n) + u16::from(b[i]) * n + 127) / 255) as u8)
}
fn bounded_luminance(mut value: [u8; 3], minimum: f64, maximum: f64) -> [u8; 3] {
    if luminance(value) > maximum {
        let original = value;
        for step in 1..=255 {
            value = blend(original, [0; 3], step);
            if luminance(value) <= maximum {
                break;
            }
        }
    }
    if luminance(value) < minimum {
        let original = value;
        for step in 1..=255 {
            value = blend(original, [255; 3], step);
            if luminance(value) >= minimum {
                break;
            }
        }
    }
    value
}
fn light_text(value: [u8; 3], backgrounds: &[[u8; 3]], ratio: f64) -> [u8; 3] {
    let maximum = backgrounds
        .iter()
        .map(|v| luminance(*v))
        .fold(0.0, f64::max);
    bounded_luminance(value, (ratio * (maximum + 0.05) - 0.05).min(1.0), 1.0)
}
fn contrasting_text(value: [u8; 3], background: [u8; 3]) -> [u8; 3] {
    if contrast(colour(value), colour(background)) >= 4.5 {
        return value;
    }
    let target = if contrast(Color32::BLACK, colour(background))
        >= contrast(Color32::WHITE, colour(background))
    {
        [0; 3]
    } else {
        [255; 3]
    };
    for step in 1..=255 {
        let candidate = blend(value, target, step);
        if contrast(colour(candidate), colour(background)) >= 4.5 {
            return candidate;
        }
    }
    target
}
fn raw_colours(name: &str) -> ThemeColours {
    let v = match name {
        "firefly-inspired" => [
            0x0a0a0a, 0x0b0e13, 0x10131a, 0xc7dc00, 0xb8bbc6, 0xa9adb9, 0x405469,
        ],
        "midnight-blue" => [
            0x0b1020, 0x151e33, 0x1c2b46, 0x8eb9ff, 0xedf1fc, 0xb3c3db, 0x3e5274,
        ],
        "charcoal" => [
            0x111111, 0x1b1b1b, 0x292929, 0xb9c1ce, 0xeeeeee, 0xc1c1c1, 0x484848,
        ],
        "warm-dark" => [
            0x17110e, 0x241c17, 0x34291f, 0xf4c68d, 0xf6eee4, 0xd0bcaa, 0x5a4a3c,
        ],
        "forest-dark" => [
            0x0b1410, 0x14231a, 0x21372a, 0x9bd6a0, 0xedf5ed, 0xb6cbb9, 0x3f5b49,
        ],
        "high-contrast" => [
            0x030303, 0x0c0c0c, 0x202020, 0xd6bbff, 0xffffff, 0xdfdfdf, 0x969696,
        ],
        _ => [
            0x0a090e, 0x14131a, 0x1c1a24, 0xb677ff, 0xf0ecf6, 0xb9b1c8, 0x493460,
        ],
    }
    .map(rgb);
    let mut colours = ThemeColours {
        background: v[0],
        panel: v[1],
        card: v[2],
        input: v[0],
        popup: v[2],
        text: v[4],
        muted: v[5],
        accent: v[3],
        on_accent: v[0],
        border: v[6],
        button: blend(v[2], v[3], 18),
        button_hover: blend(v[2], v[3], 34),
        button_pressed: blend(v[2], v[3], 48),
        button_disabled: v[1],
        button_text: v[4],
        rail: blend(v[6], [255; 3], 72),
        progress_track: rgb(0x050509),
        progress: v[3],
        selection: blend(v[0], v[3], 135),
        focus: v[3],
        success: rgb(0x82e9ac),
        warning: rgb(0xffcf75),
        error: rgb(0xff9caa),
    };
    if name == "firefly-inspired" {
        // Firebug uses neutral near-black controls and yellow-green emphasis.
        // Keep the shared contrast protection for text, rails and focus.
        colours.input = rgb(0x0c0d10);
        colours.popup = rgb(0x11141b);
        colours.button = rgb(0x171a20);
        colours.button_hover = rgb(0x23272e);
        colours.button_pressed = rgb(0x2d323b);
        colours.rail = rgb(0x737b88);
        colours.progress_track = rgb(0x030405);
        colours.selection = rgb(0x555b25);
        colours.focus = rgb(0xc7dc00);
    }
    colours
}
fn normalise_colours(mut c: ThemeColours) -> ThemeColours {
    c.background = bounded_luminance(c.background, 0.0, 0.02);
    c.panel = bounded_luminance(c.panel, 0.0, 0.03);
    c.card = bounded_luminance(c.card, 0.0, 0.04);
    c.input = bounded_luminance(c.input, 0.0, 0.04);
    c.popup = bounded_luminance(c.popup, 0.0, 0.04);
    c.button = bounded_luminance(c.button, 0.0, 0.06);
    c.button_hover = bounded_luminance(c.button_hover, 0.0, 0.06);
    c.button_pressed = bounded_luminance(c.button_pressed, 0.0, 0.06);
    c.button_disabled = bounded_luminance(c.button_disabled, 0.0, 0.04);
    let surfaces = [c.background, c.panel, c.card, c.input, c.popup];
    let controls = [
        c.background,
        c.panel,
        c.card,
        c.input,
        c.popup,
        c.button,
        c.button_hover,
        c.button_pressed,
        c.button_disabled,
    ];
    let maximum = surfaces.iter().map(|v| luminance(*v)).fold(0.0, f64::max);
    c.rail = bounded_luminance(c.rail, 3.05 * (maximum + 0.05) - 0.05, 0.25);
    c.progress_track = bounded_luminance(c.progress_track, 0.0, 0.004);
    c.selection = bounded_luminance(
        c.selection,
        3.1 * (luminance(c.progress_track) + 0.05) - 0.05,
        0.15,
    );
    c.progress = light_text(c.progress, &[c.progress_track], 3.1);
    c.text = light_text(
        c.text,
        &[c.card, c.panel, c.input, c.popup, c.selection],
        4.55,
    );
    c.muted = light_text(c.muted, &controls, 4.55);
    c.accent = light_text(c.accent, &controls, 4.55);
    c.on_accent = contrasting_text(c.on_accent, c.accent);
    c.border = light_text(c.border, &controls, 3.05);
    c.button_text = light_text(c.button_text, &controls, 4.55);
    c.button_text = light_text(c.button_text, &[c.rail], 3.05);
    c.focus = light_text(c.focus, &controls, 4.55);
    c.focus = light_text(c.focus, &[c.rail], 3.05);
    c.success = light_text(c.success, &controls, 4.55);
    c.warning = light_text(c.warning, &controls, 4.55);
    c.error = light_text(c.error, &controls, 4.55);
    c
}
// Separate the settings column from the main card without adding another rule.
// Derive the shade at runtime so existing custom themes need no new saved field.
fn sidebar_colour(c: &ThemeColours) -> Color32 {
    if luminance(c.card) > 0.018 {
        return colour(blend(c.panel, [0; 3], 155));
    }
    let tint = blend(c.panel, c.border, 60);
    // Leave the same contrast headroom for text and controls as on other surfaces.
    let text = [
        c.text,
        c.muted,
        c.button_text,
        c.accent,
        c.focus,
        c.success,
        c.warning,
        c.error,
    ];
    let limit = text
        .into_iter()
        .map(|fg| (luminance(fg) + 0.05) / 4.5 - 0.05)
        .chain([c.border, c.rail].map(|fg| (luminance(fg) + 0.05) / 3.0 - 0.05))
        .fold(0.032, f64::min);
    // Enforce the upper bound last: rounding an RGB channel up to reach a
    // minimum can otherwise exceed a custom theme's contrast budget.
    let tint = bounded_luminance(tint, 0.024, 0.032);
    colour(bounded_luminance(tint, 0.0, limit))
}

fn as_palette(c: &ThemeColours) -> Palette {
    Palette {
        background: colour(c.background),
        panel: colour(c.panel),
        sidebar: sidebar_colour(c),
        card: colour(c.card),
        accent: colour(c.accent),
        text: colour(c.text),
        muted: colour(c.muted),
        border: colour(c.border),
        input: colour(c.input),
        popup: colour(c.popup),
        on_accent: colour(c.on_accent),
        button: colour(c.button),
        button_hover: colour(c.button_hover),
        button_pressed: colour(c.button_pressed),
        button_disabled: colour(c.button_disabled),
        button_text: colour(c.button_text),
        rail: colour(c.rail),
        handle: colour(c.button_text),
        progress_track: colour(c.progress_track),
        progress: colour(c.progress),
        selection: colour(c.selection),
        selection_text: colour(c.text),
        focus: colour(c.focus),
        success: colour(c.success),
        warning: colour(c.warning),
        error: colour(c.error),
    }
}
pub fn palette(name: &str) -> Palette {
    as_palette(&normalise_colours(raw_colours(name)))
}
fn readable(p: &Palette) -> bool {
    let surfaces = [p.background, p.panel, p.sidebar, p.card, p.input, p.popup];
    let controls = [
        p.button,
        p.button_hover,
        p.button_pressed,
        p.button_disabled,
    ];
    let level = |v: Color32| luminance([v.r(), v.g(), v.b()]);
    surfaces.iter().all(|bg| level(*bg) <= 0.04)
        && controls.iter().all(|bg| level(*bg) <= 0.06)
        && level(p.progress_track) <= 0.004
        && level(p.selection) <= 0.15
        && level(p.rail) <= 0.25
        && surfaces.iter().all(|bg| {
            contrast(p.text, *bg) >= 4.5
                && contrast(p.button_text, *bg) >= 4.5
                && contrast(p.border, *bg) >= 3.0
                && contrast(p.rail, *bg) >= 3.0
                && contrast(p.muted, *bg) >= 4.5
        })
        && controls.iter().all(|bg| {
            contrast(p.button_text, *bg) >= 4.5
                && contrast(p.muted, *bg) >= 4.5
                && contrast(p.border, *bg) >= 3.0
        })
        && contrast(p.handle, p.rail) >= 3.0
        && contrast(p.focus, p.rail) >= 3.0
        && contrast(p.on_accent, p.accent) >= 4.5
        && contrast(p.selection_text, p.selection) >= 4.5
        && contrast(p.text, p.selection) >= 4.5
        && contrast(p.selection, p.progress_track) >= 3.0
        && contrast(p.progress, p.progress_track) >= 3.0
        && surfaces.iter().chain(controls.iter()).all(|bg| {
            [p.accent, p.focus, p.success, p.warning, p.error]
                .iter()
                .all(|fg| contrast(*fg, *bg) >= 4.5)
        })
}
fn valid_identity(t: &CustomTheme) -> bool {
    t.id.starts_with("custom-")
        && t.id.len() > 7
        && t.id.len() <= 64
        && t.id
            .bytes()
            .all(|v| v.is_ascii_lowercase() || v.is_ascii_digit() || v == b'-')
        && !t.name.trim().is_empty()
        && t.name.chars().count() <= 48
        && t.name.len() <= 192 && t.name.chars().all(|c| {
        !c.is_control()
            && !matches!(c,'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
    })
}
pub fn validate_custom_themes(themes: &[CustomTheme]) -> Result<(), String> {
    if themes.len() > 8 {
        return Err("A maximum of eight custom themes can be saved.".into());
    }
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for theme in themes {
        if !valid_identity(theme) || !ids.insert(&theme.id) {
            return Err("Custom theme identifiers and names must be valid and unique.".into());
        }
        let name = theme.name.trim().to_lowercase();
        if !names.insert(name.clone())
            || CHOICES
                .iter()
                .any(|(_, label)| label.to_lowercase() == name)
        {
            return Err(
                "Custom theme names must be distinct and cannot match a built-in theme.".into(),
            );
        }
        if !(12..=20).contains(&theme.font_size) {
            return Err("Theme font size must be between 12 and 20 points.".into());
        }
        if !readable(&as_palette(&theme.colours)) {
            return Err("Custom theme colours do not meet the readability limits. Normalise the draft before saving.".into());
        }
    }
    Ok(())
}
pub fn selected_valid(name: &str, themes: &[CustomTheme]) -> bool {
    valid(name)
        || (validate_custom_themes(themes).is_ok() && themes.iter().any(|theme| theme.id == name))
}
pub fn current(ctx: &egui::Context) -> Palette {
    ctx.data(|data| data.get_temp::<Palette>(egui::Id::new("application-theme-palette")))
        .unwrap_or_else(|| palette("neon-purple"))
}

/// The standard egui checkbox with the current theme's accent on the tick.
#[must_use = "Add the checkbox to a UI to display it"]
pub(crate) struct Checkbox<'a>(egui::Checkbox<'a>);

impl<'a> Checkbox<'a> {
    pub(crate) fn new(checked: &'a mut bool, label: impl egui::IntoAtoms<'a>) -> Self {
        Self(egui::Checkbox::new(checked, label))
    }

    pub(crate) fn without_text(checked: &'a mut bool) -> Self {
        Self(egui::Checkbox::without_text(checked))
    }

    pub(crate) fn indeterminate(self, mixed: bool) -> Self {
        Self(self.0.indeterminate(mixed))
    }
}

impl egui::Widget for Checkbox<'_> {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let disabled = !ui.is_enabled();
        let visuals = ui.visuals_mut();
        let widgets = visuals.widgets.clone();
        let text_override = visuals.override_text_color;
        // egui shares the tick and label colour. Pin the label colour for this
        // widget and use the theme's darker button fills behind the accent.
        visuals
            .override_text_color
            .get_or_insert(widgets.inactive.text_color());
        let accent = visuals.hyperlink_color;
        for state in [
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
        ] {
            state.bg_fill = if disabled {
                widgets.noninteractive.bg_fill
            } else {
                state.weak_bg_fill
            };
            // Keep the square checkbox distinct from a radio button.
            state.corner_radius = egui::CornerRadius::same(2);
            state.fg_stroke.color = accent;
        }

        let response = self.0.ui(ui);
        let visuals = ui.visuals_mut();
        visuals.widgets = widgets;
        visuals.override_text_color = text_override;
        response
    }
}

fn visuals(p: Palette) -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    v.panel_fill = p.panel;
    v.indent_has_left_vline = false;
    v.window_fill = p.popup;
    v.extreme_bg_color = p.progress_track;
    v.text_edit_bg_color = Some(p.input);
    v.code_bg_color = p.input;
    v.faint_bg_color = p.card;
    v.override_text_color = None;
    v.weak_text_color = Some(p.muted);
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.error;
    v.window_stroke = egui::Stroke::new(1.0_f32, p.border);
    v.selection.bg_fill = p.selection;
    v.selection.stroke = egui::Stroke::new(2.0_f32, p.selection_text);
    v.text_cursor.stroke = egui::Stroke::new(2.0_f32, p.focus);
    v.disabled_alpha = 1.0;
    v.slider_trailing_fill = false;
    for widget in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        widget.corner_radius = egui::CornerRadius::same(7);
        widget.bg_fill = p.rail;
        widget.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
        widget.fg_stroke = egui::Stroke::new(2.0_f32, p.button_text);
    }
    v.widgets.inactive.weak_bg_fill = p.button;
    v.widgets.hovered.weak_bg_fill = p.button_hover;
    v.widgets.active.weak_bg_fill = p.button_pressed;
    v.widgets.open.weak_bg_fill = p.button_pressed;
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.5_f32, p.focus);
    v.widgets.active.bg_stroke = egui::Stroke::new(2.5_f32, p.focus);
    v.widgets.open.bg_stroke = egui::Stroke::new(1.5_f32, p.focus);
    v.widgets.noninteractive.bg_fill = p.button_disabled;
    v.widgets.noninteractive.weak_bg_fill = p.button_disabled;
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, p.text);
    v
}
fn apply_typography(style: &mut egui::Style, family: ThemeFont, size: u8) {
    let size = f32::from(size.clamp(12, 20));
    let family = match family {
        ThemeFont::Proportional => egui::FontFamily::Proportional,
        ThemeFont::Monospace => egui::FontFamily::Monospace,
    };
    style.override_font_id = None;
    style.override_text_style = None;
    for text in [egui::TextStyle::Body, egui::TextStyle::Button] {
        style
            .text_styles
            .insert(text, egui::FontId::new(size, family.clone()));
    }
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new((size - 2.0).max(12.0), family.clone()),
    );
    style.text_styles.insert(
        egui::TextStyle::Heading,
        egui::FontId::new(size + 9.0, family),
    );
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, egui::FontId::monospace(size));
    style.spacing.scroll.floating = false;
    style.spacing.scroll.foreground_color = true;
    style.spacing.scroll.bar_width = 12.0;
    style.spacing.scroll.handle_min_length = 28.0;
    style.spacing.scroll.dormant_handle_opacity = 1.0;
    style.spacing.scroll.active_handle_opacity = 1.0;
    style.spacing.scroll.interact_handle_opacity = 1.0;
    style.spacing.scroll.dormant_background_opacity = 1.0;
    style.spacing.scroll.active_background_opacity = 1.0;
    style.spacing.scroll.interact_background_opacity = 1.0;
    style.spacing.slider_rail_height = 6.0;
}
pub fn apply(ctx: &egui::Context, name: &str) {
    apply_saved(ctx, name, &[]);
}
pub fn apply_saved(ctx: &egui::Context, name: &str, themes: &[CustomTheme]) {
    let selected = if selected_valid(name, themes) {
        name
    } else {
        "neon-purple"
    };
    let theme = themes
        .iter()
        .find(|theme| theme.id == selected)
        .filter(|_| validate_custom_themes(themes).is_ok());
    let (p, font, size) = theme
        .map(|theme| {
            (
                as_palette(&theme.colours),
                theme.font_family,
                theme.font_size,
            )
        })
        .unwrap_or_else(|| (palette(selected), ThemeFont::Proportional, 14));
    ctx.data_mut(|data| {
        data.insert_temp(egui::Id::new("application-theme"), selected.to_owned());
        data.insert_temp(egui::Id::new("application-theme-palette"), p);
    });
    ctx.style_mut(|style| {
        style.visuals = visuals(p);
        apply_typography(style, font, size);
    });
}
pub fn reset(ctx: &egui::Context, name: &mut String) {
    *name = "neon-purple".into();
    apply(ctx, name);
}
fn selected_label(name: &str, themes: &[CustomTheme]) -> String {
    themes
        .iter()
        .find(|theme| theme.id == name)
        .map(|theme| theme.name.clone())
        .unwrap_or_else(|| label(name).into())
}
pub fn show(ui: &mut egui::Ui, name: &mut String) {
    ui.label("Colour Theme");
    let before = name.clone();
    egui::ComboBox::from_id_salt("application-theme-choice")
        .selected_text(label(name))
        .show_ui(ui, |ui| {
            for (id, label) in CHOICES {
                ui.selectable_value(name, id.into(), label);
            }
        });
    if *name != before {
        apply(ui.ctx(), name);
    }
}

#[derive(Clone)]
enum DraftAction {
    New,
    Edit(String),
    Reset,
}

#[derive(Clone)]
pub(crate) struct EditorState {
    pending: Option<DraftAction>,
    draft: CustomTheme,
    editing: Option<String>,
    preset: String,
    error: Option<String>,
    notice: Option<String>,
    confirm_remove: bool,
}
impl Default for EditorState {
    fn default() -> Self {
        Self {
            pending: None,
            draft: CustomTheme::default(),
            editing: None,
            preset: "neon-purple".into(),
            error: None,
            notice: None,
            confirm_remove: false,
        }
    }
}
impl EditorState {
    fn clear_feedback(&mut self) {
        self.confirm_remove = false;
        self.notice = None;
        self.error = None;
    }

    pub(crate) fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub(crate) fn draft(&self) -> &CustomTheme {
        &self.draft
    }
    pub(crate) fn save_failed(&mut self) {
        self.notice = None;
        self.error=Some("Theme not saved. Your draft is still here. Check that settings are writable and try again.".into());
    }
    pub(crate) fn cancel_switch(&mut self) {
        self.pending = None;
    }
    pub(crate) fn save_before_exit(&mut self, themes: &mut Vec<CustomTheme>) -> Result<(), String> {
        self.cancel_switch();
        if self.save(themes) {
            Ok(())
        } else {
            Err(self
                .error
                .clone()
                .unwrap_or_else(|| "Check your theme settings.".into()))
        }
    }
    pub(crate) fn dirty(&self, themes: &[CustomTheme]) -> bool {
        if let Some(id) = &self.editing {
            return !themes
                .iter()
                .any(|theme| &theme.id == id && theme == &self.draft);
        }
        let base = CustomTheme {
            id: self.draft.id.clone(),
            ..Default::default()
        };
        self.draft != base
    }
    fn switch(&mut self, action: DraftAction, themes: &[CustomTheme]) {
        self.pending = None;
        self.clear_feedback();
        match action {
            DraftAction::Reset => self.reset_draft(),
            DraftAction::New => {
                *self = Self::default();
                self.draft.id = fresh_id(themes);
            }
            DraftAction::Edit(id) => {
                if let Some(theme) = themes.iter().find(|theme| theme.id == id) {
                    self.draft = theme.clone();
                    self.editing = Some(id);
                }
            }
        }
    }
    fn request(&mut self, action: DraftAction, themes: &[CustomTheme]) {
        if self.dirty(themes) {
            self.clear_feedback();
            self.pending = Some(action);
        } else {
            self.switch(action, themes);
        }
    }

    fn reset_draft(&mut self) {
        self.clear_feedback();
        self.draft = CustomTheme::from_builtin(&self.draft.id, &self.draft.name, &self.preset);
        self.notice = Some("Draft Reset".into());
    }

    fn save(&mut self, themes: &mut Vec<CustomTheme>) -> bool {
        self.clear_feedback();
        let mut candidate = self.draft.normalised();
        if self.editing.is_none() {
            candidate.id = fresh_id(themes);
        }
        let mut library = themes.clone();
        if let Some(theme) = library.iter_mut().find(|theme| theme.id == candidate.id) {
            *theme = candidate.clone();
        } else {
            library.push(candidate.clone());
        }
        if let Err(error) = validate_custom_themes(&library) {
            self.error = Some(error);
            return false;
        }
        *themes = library;
        self.editing = Some(candidate.id.clone());
        self.draft = candidate;
        self.notice = Some("Theme Saved".into());
        true
    }
}

fn fresh_id(themes: &[CustomTheme]) -> String {
    (1..=10_000)
        .map(|n| format!("custom-theme-{n}"))
        .find(|id| !themes.iter().any(|theme| theme.id == *id))
        .unwrap_or_else(|| "custom-theme-new".into())
}
pub fn show_preferences(
    ui: &mut egui::Ui,
    name: &mut String,
    themes: &mut Vec<CustomTheme>,
    state: &mut EditorState,
) {
    let before = name.clone();
    ui.label("Colour Theme");
    egui::ComboBox::from_id_salt("application-theme-choice")
        .selected_text(selected_label(name, themes))
        .show_ui(ui, |ui| {
            for (id, label) in CHOICES {
                ui.selectable_value(name, id.into(), label);
            }
            for theme in themes.iter() {
                ui.selectable_value(name, theme.id.clone(), &theme.name);
            }
        });
    if *name != before {
        apply_saved(ui.ctx(), name, themes);
    }
    // This recovery control uses fixed readable visuals, independent of drafts.
    let reset_theme = ui.scope(|ui| {
        ui.visuals_mut()
            .clone_from(&visuals(palette("neon-purple")));
        apply_typography(ui.style_mut(), ThemeFont::Proportional, 14);
        ui.button("Reset Theme").clicked()
    });
    if reset_theme.inner {
        reset(ui.ctx(), name);
    }
    let id = egui::Id::new("custom-theme-editor-state");
    if reset_theme.inner || *name != before {
        state.clear_feedback();
    }
    let expanded = std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_some()
        && std::env::var_os("VIDEO_COMPRESSION_THEME_EDITOR_EXPANDED").is_some();
    let mut header = egui::CollapsingHeader::new("Custom Theme Creator")
        .id_salt("custom-theme-creator")
        .open(crate::settings_browser::reveal(ui, "Custom Theme Creator"))
        .default_open(false);
    if expanded {
        header = header.open(Some(true));
    }
    header.show(ui,|ui| {
        ui.weak("Draft changes affect the preview only. Readability normalisation adjusts colours before preview and saving. Saved controls and text remain opaque; font size and interface zoom are separate.");
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(themes.len()<8,egui::Button::new("New Theme")).clicked() {state.request(DraftAction::New,themes);}
            egui::ComboBox::from_id_salt("custom-theme-edit-choice").selected_text(state.editing.as_ref().and_then(|id|themes.iter().find(|t|&t.id==id)).map(|t|t.name.as_str()).unwrap_or("Select Saved Theme")).show_ui(ui,|ui| {for theme in themes.iter() {if ui.selectable_label(state.editing.as_ref()==Some(&theme.id),&theme.name).clicked() {state.request(DraftAction::Edit(theme.id.clone()),themes);}}});
        });
        let previous = (state.confirm_remove || state.notice.is_some() || state.error.is_some())
            .then(|| state.draft.clone());
        ui.horizontal_wrapped(|ui| {ui.label("Theme Name");ui.add(egui::TextEdit::singleline(&mut state.draft.name).char_limit(48).desired_width(240.0));});
        let reset_draft = ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("custom-theme-preset").selected_text(label(&state.preset)).show_ui(ui,|ui| {
                for (id, label) in CHOICES {
                    if ui.selectable_value(&mut state.preset,id.into(),label).changed() {
                        state.clear_feedback();
                    }
                }
            });
            ui.button("Reset Draft To Preset").clicked()
        });
        colour_group(ui,"Surfaces",expanded,|ui| {let c=&mut state.draft.colours;colour_edit(ui,"Background",&mut c.background);colour_edit(ui,"Panels",&mut c.panel);colour_edit(ui,"Cards",&mut c.card);colour_edit(ui,"Input Fields",&mut c.input);colour_edit(ui,"Popups",&mut c.popup);});
        colour_group(ui,"Text & Highlights",expanded,|ui| {let c=&mut state.draft.colours;colour_edit(ui,"Text",&mut c.text);colour_edit(ui,"Secondary Text",&mut c.muted);colour_edit(ui,"Highlight & Links",&mut c.accent);colour_edit(ui,"Text On Highlight",&mut c.on_accent);colour_edit(ui,"Borders",&mut c.border);colour_edit(ui,"Keyboard Focus",&mut c.focus);colour_edit(ui,"Selection",&mut c.selection);});
        colour_group(ui,"Buttons & Bars",expanded,|ui| {let c=&mut state.draft.colours;colour_edit(ui,"Buttons",&mut c.button);colour_edit(ui,"Hovered Buttons",&mut c.button_hover);colour_edit(ui,"Pressed Buttons",&mut c.button_pressed);colour_edit(ui,"Disabled Buttons",&mut c.button_disabled);colour_edit(ui,"Button Text & Handle Outlines",&mut c.button_text);colour_edit(ui,"Slider Rails",&mut c.rail);colour_edit(ui,"Progress Tracks",&mut c.progress_track);colour_edit(ui,"Progress Fill",&mut c.progress);});
        colour_group(ui,"Status Colours",expanded,|ui| {let c=&mut state.draft.colours;colour_edit(ui,"Success",&mut c.success);colour_edit(ui,"Warning",&mut c.warning);colour_edit(ui,"Error",&mut c.error);});
        editor_group(ui,"Font",expanded,|ui| {ui.horizontal_wrapped(|ui| {ui.selectable_value(&mut state.draft.font_family,ThemeFont::Proportional,"Proportional");ui.selectable_value(&mut state.draft.font_family,ThemeFont::Monospace,"Monospace");});ui.add(egui::Slider::new(&mut state.draft.font_size,12..=20).text("Base Font Size"));});
        if reset_draft.inner {
            state.request(DraftAction::Reset,themes);
        } else if previous.is_some_and(|draft| draft != state.draft) {
            state.clear_feedback();
        }
        let preview=state.draft.normalised();if preview!=state.draft {ui.weak("The preview includes readability adjustments. Normalise Draft Colours displays the exact values that will be saved.");}
        if ui.button("Normalise Draft Colours").clicked() {
            state.clear_feedback();
            state.draft=preview.clone();
            state.notice=Some("Draft Colours Normalised".into());
        }
        preview_ui(ui,&preview);
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(state.editing.is_some()||themes.len()<8,egui::Button::new("Save & Apply Theme")).clicked() && state.save(themes) {
                name.clone_from(&state.draft.id);
                apply_saved(ui.ctx(),name,themes);
            }
            if ui.add_enabled(state.editing.is_some(),egui::Button::new("Remove Custom Theme")).clicked() {
                state.clear_feedback();
                state.confirm_remove=true;
            }
        });
        if state.confirm_remove
            && let Some(saved) = themes.iter().find(|t| Some(&t.id) == state.editing.as_ref())
        {
            let message = format!("Remove the saved theme “{}”?", saved.name);
            ui.horizontal_wrapped(|ui| {
                ui.label(message);
                if ui.button("Confirm Removal").clicked() {
                    if let Some(id) = state.editing.take() {
                        themes.retain(|theme| theme.id != id);
                        if *name == id {
                            reset(ui.ctx(), name);
                        }
                    }
                    *state = EditorState::default();
                    state.draft.id = fresh_id(themes);
                }
                if ui.button("Cancel").clicked() {
                    state.confirm_remove = false;
                }
            });
        }
        if let Some(error) = &state.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if let Some(notice) = &state.notice {
            ui.weak(notice);
        }
    });
    if let Some(action) = state.pending.clone() {
        let response = egui::Modal::new(id.with("unsaved")).show(ui.ctx(), |ui| {
            ui.set_max_width((ui.ctx().content_rect().width() - 48.0).clamp(120.0, 370.0));
            ui.heading("Save theme changes?");
            ui.label("Continuing will replace your current draft.");
            if let Some(error) = &state.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Save").clicked() && state.save(themes) {
                    if *name == state.draft.id {
                        apply_saved(ui.ctx(), name, themes);
                    }
                    state.switch(action.clone(), themes);
                }
                if ui.button("Discard").clicked() {
                    state.switch(action, themes);
                }
                if ui.button("Cancel").clicked() {
                    state.pending = None;
                }
            });
        });
        if response.should_close() {
            state.pending = None;
        }
    }
}
fn editor_group(ui: &mut egui::Ui, label: &str, expanded: bool, body: impl FnOnce(&mut egui::Ui)) {
    let mut header = egui::CollapsingHeader::new(label)
        .id_salt(("custom-theme-group", label))
        .default_open(false);
    if expanded {
        header = header.open(Some(true));
    }
    header.show(ui, body);
}
fn colour_group(ui: &mut egui::Ui, label: &str, expanded: bool, body: impl FnOnce(&mut egui::Ui)) {
    editor_group(ui, label, expanded, |ui| {
        egui::ScrollArea::horizontal()
            .id_salt(("theme-colour-scroll", label))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Grid::new(("theme-colour-grid", label))
                    .num_columns(2)
                    .spacing([14.0, 8.0])
                    .show(ui, body);
            });
    });
}
fn colour_edit(ui: &mut egui::Ui, label: &str, value: &mut [u8; 3]) -> egui::Response {
    let label_width = ui.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(
                "Button Text & Handle Outlines".into(),
                egui::TextStyle::Body.resolve(ui.style()),
                Color32::WHITE,
            )
            .size()
            .x
    }) + 1.0;
    let label = ui
        .allocate_ui_with_layout(
            egui::vec2(label_width, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center).with_main_align(egui::Align::Min),
            |ui| {
                ui.set_min_width(label_width);
                ui.label(label)
            },
        )
        .inner;
    let response = ui.color_edit_button_srgb(value).labelled_by(label.id);
    ui.end_row();
    response
}
fn preview_ui(ui: &mut egui::Ui, theme: &CustomTheme) {
    let p = as_palette(&theme.colours);
    ui.label("Draft Preview");
    ui.scope(|ui| {
        ui.visuals_mut().clone_from(&visuals(p));
        apply_typography(ui.style_mut(), theme.font_family, theme.font_size);
        egui::Frame::new()
            .fill(p.card)
            .stroke(egui::Stroke::new(1.0_f32, p.border))
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.label("Preview Text");
                ui.weak("Secondary Text");
                ui.horizontal_wrapped(|ui| {
                    let _ = ui.button("Button");
                    ui.add_enabled(false, egui::Button::new("Disabled"));
                    let _ = ui.selectable_label(true, "Selected");
                });
                let mut input = "Input Field".to_owned();
                ui.text_edit_singleline(&mut input);
                let mut value = 55.0;
                ui.add(egui::Slider::new(&mut value, 0.0..=100.0).text("Slider"));
                ui.add(egui::ProgressBar::new(0.55).fill(p.progress));
                ui.label("Progress: 55%");
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(p.success, "Success");
                    ui.colored_label(p.warning, "Warning");
                    ui.colored_label(p.error, "Error");
                });
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn theme_exit_preserves_unsaved_edits_until_decided() {
        let mut editor = EditorState::default();
        let mut themes = Vec::new();
        editor.draft.name = "A new theme".into();
        editor.request(DraftAction::New, &themes);
        assert!(editor.pending() && editor.dirty(&themes));
        editor.cancel_switch();
        assert!(editor.dirty(&themes) && themes.is_empty());
        editor.save_before_exit(&mut themes).unwrap();
        assert!(!editor.pending() && !editor.dirty(&themes));
        assert_eq!(themes[0].name, "A new theme");
    }
    #[test]
    fn changing_an_edited_draft_requires_a_decision() {
        let mut state = EditorState::default();
        let mut themes = Vec::new();
        assert!(state.save(&mut themes));
        let saved = themes[0].clone();
        for action in [
            DraftAction::New,
            DraftAction::Edit(saved.id.clone()),
            DraftAction::Reset,
        ] {
            state.draft.name = "Unsaved".into();
            state.request(action, &themes);
            assert!(state.pending.take().is_some());
            assert_eq!(state.draft.name, "Unsaved");
            assert_eq!(themes[0], saved);
        }
        state.switch(DraftAction::Edit(saved.id.clone()), &themes);
        assert!(!state.dirty(&themes));
        state.request(DraftAction::New, &themes);
        assert!(state.pending.is_none() && state.editing.is_none());
    }
    #[test]
    fn saving_or_resetting_a_theme_cancels_pending_removal() {
        let mut state = EditorState::default();
        let mut themes = Vec::new();
        assert!(state.save(&mut themes));
        state.confirm_remove = true;
        state.draft.name = "Renamed theme".into();
        assert!(state.save(&mut themes));
        assert!(!state.confirm_remove);
        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0].name, "Renamed theme");
        state.confirm_remove = true;
        state.reset_draft();
        assert!(!state.confirm_remove);
        assert_eq!(state.editing.as_ref(), Some(&themes[0].id));
    }

    #[test]
    fn invalid_theme_save_clears_success_and_keeps_the_saved_theme() {
        let mut state = EditorState::default();
        let mut themes = Vec::new();
        assert!(state.save(&mut themes));
        assert!(state.notice.is_some());
        let saved = themes.clone();
        state.confirm_remove = true;
        state.draft.name.clear();
        assert!(!state.save(&mut themes));
        assert_eq!(themes, saved);
        assert!(!state.confirm_remove);
        assert!(state.notice.is_none());
        assert!(state.error.is_some());
    }

    #[test]
    fn custom_theme_colour_controls_form_an_aligned_column() {
        for zoom in [1.0, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let mut swatches = Vec::new();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(500.0, 400.0),
                )),
                ..Default::default()
            };
            for _ in 0..3 {
                swatches.clear();
                let _ = ctx.run(input.clone(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        for (group, labels) in [
                            ("Generated Colours", ["Short", "Medium", "Brief"]),
                            (
                                "Other Colours",
                                ["A much longer colour label", "Medium", "Brief"],
                            ),
                        ] {
                            colour_group(ui, group, true, |ui| {
                                for label in labels {
                                    let mut value = [25, 50, 75];
                                    swatches.push(colour_edit(ui, label, &mut value).rect);
                                }
                            });
                        }
                    });
                });
            }
            assert_eq!(swatches.len(), 6);
            assert!(
                swatches
                    .iter()
                    .all(|rect| (rect.left() - swatches[0].left()).abs() < 0.5
                        && (rect.width() - swatches[0].width()).abs() < 0.5)
            );
        }
    }
    #[test]
    fn built_in_themes_have_visible_rails_and_readable_control_states() {
        let mut backgrounds = HashSet::new();
        for (name, _) in CHOICES {
            let p = palette(name);
            assert!(valid(name));
            assert!(backgrounds.insert(p.background.to_array()));
            assert!(
                contrast(p.sidebar, p.card) >= 1.15,
                "Sidebar merges into {name} workspace"
            );
            assert!(readable(&p), "Unreadable built-in theme {name}");
            let ctx = egui::Context::default();
            apply(&ctx, name);
            let style = ctx.style();
            assert_eq!(current(&ctx), p);
            let widgets = &style.visuals.widgets;
            for widget in [
                &widgets.inactive,
                &widgets.hovered,
                &widgets.active,
                &widgets.open,
            ] {
                assert_eq!(widget.corner_radius, egui::CornerRadius::same(7));
            }
            assert_eq!(style.visuals.widgets.inactive.bg_fill, p.rail);
            assert!(contrast(style.visuals.widgets.inactive.bg_fill, p.card) >= 3.0);
            assert!(contrast(style.visuals.widgets.inactive.fg_stroke.color, p.rail) >= 3.0);
            assert_eq!(style.visuals.widgets.open.fg_stroke.color, p.button_text);
            assert_eq!(style.visuals.disabled_alpha, 1.0);
            assert!(!style.spacing.scroll.floating);
            assert_eq!(style.spacing.scroll.dormant_handle_opacity, 1.0);
        }
        assert!(!valid("unknown"));
    }
    #[test]
    fn checkbox_ticks_use_each_themes_accent_and_leave_label_and_neighbour_styles_intact() {
        let mut custom =
            CustomTheme::from_builtin("custom-tick-test", "Custom Tick", "neon-purple");
        custom.colours.accent = [95, 201, 233];
        let themes = [custom.normalised()];
        let ctx = egui::Context::default();
        for name in CHOICES
            .iter()
            .map(|(name, _)| *name)
            .chain(std::iter::once(themes[0].id.as_str()))
        {
            apply_saved(&ctx, name, &themes);
            let p = current(&ctx);
            for (enabled, checked, fill) in [
                (true, true, p.button),
                (true, false, p.button),
                (false, true, p.button_disabled),
            ] {
                let mut bounds = egui::Rect::NOTHING;
                let output = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let style = ui.visuals().widgets.clone();
                        let mut state = checked;
                        let response =
                            ui.add_enabled(enabled, Checkbox::new(&mut state, "Generated option"));
                        bounds = response.rect;
                        assert_eq!(response.enabled(), enabled);
                        assert_eq!(ui.visuals().widgets, style);
                        assert_eq!(ui.visuals().override_text_color, None);
                    });
                });
                let mut tick = None;
                let mut box_fill = None;
                let mut label = None;
                for clipped in output.shapes {
                    match clipped.shape {
                        egui::Shape::Path(path) if path.points.len() == 3 => {
                            tick = Some(path.stroke.color)
                        }
                        egui::Shape::Rect(rect) if bounds.contains_rect(rect.rect) => {
                            box_fill = Some(rect.fill)
                        }
                        egui::Shape::Text(text) if text.galley.text() == "Generated option" => {
                            label = Some(text.galley.job.sections[0].format.color);
                        }
                        _ => {}
                    }
                }
                assert_eq!(
                    tick,
                    checked.then_some(egui::epaint::ColorMode::Solid(p.accent)),
                    "{name}"
                );
                assert_eq!(box_fill, Some(fill), "{name}");
                assert_eq!(label, Some(p.button_text), "{name}");
                assert!(contrast(p.accent, fill) >= 4.5, "{name}");
            }
            assert!(contrast(p.accent, p.button_hover) >= 4.5, "{name}");
            assert!(contrast(p.accent, p.button_pressed) >= 4.5, "{name}");
        }
        assert_eq!(current(&ctx), as_palette(&themes[0].colours));
    }
    #[test]
    fn hostile_colours_are_normalised_and_invalid_saved_themes_fall_back() {
        for value in [[0; 3], [255; 3], [255, 0, 255], [0, 255, 0], [15, 15, 15]] {
            let mut draft = CustomTheme::default();
            let fields = serde_json::to_value(&draft.colours).unwrap();
            draft.colours = serde_json::from_value(serde_json::Value::Object(
                fields
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(|key| (key.clone(), serde_json::json!(value)))
                    .collect(),
            ))
            .unwrap();
            let safe = draft.normalised();
            assert!(validate_custom_themes(std::slice::from_ref(&safe)).is_ok());
            assert!(readable(&as_palette(&safe.colours)));
            let ctx = egui::Context::default();
            if validate_custom_themes(std::slice::from_ref(&draft)).is_err() {
                apply_saved(&ctx, &draft.id, std::slice::from_ref(&draft));
                assert_eq!(current(&ctx), palette("neon-purple"));
            }
        }
    }
    #[test]
    fn invalid_library_identity_and_font_settings_cannot_replace_a_safe_theme() {
        let mut theme = CustomTheme::from_builtin("custom-test-a", "Readable A", "forest-dark");
        let ctx = egui::Context::default();
        apply_saved(&ctx, &theme.id, std::slice::from_ref(&theme));
        assert_eq!(current(&ctx), as_palette(&theme.colours));
        assert_ne!(current(&ctx), palette("neon-purple"));
        theme.font_size = 0;
        assert!(validate_custom_themes(std::slice::from_ref(&theme)).is_err());
        apply_saved(&ctx, &theme.id, std::slice::from_ref(&theme));
        assert_eq!(current(&ctx), palette("neon-purple"));
        for id in ["neon-purple", "custom-", "custom-../unsafe", "CUSTOM-test"] {
            theme.id = id.into();
            theme.font_size = 14;
            assert!(validate_custom_themes(std::slice::from_ref(&theme)).is_err());
        }
        theme = CustomTheme::default();
        theme.name = "x".repeat(49);
        assert!(validate_custom_themes(std::slice::from_ref(&theme)).is_err());
        theme.name = "Hidden\u{202e} Name".into();
        assert!(validate_custom_themes(std::slice::from_ref(&theme)).is_err());
        theme = CustomTheme::default();
        assert!(validate_custom_themes(&vec![theme.clone(); 9]).is_err());
        assert!(validate_custom_themes(&[theme.clone(), theme]).is_err());
    }
    #[test]
    fn fonts_and_reset_are_bounded_and_independent_of_zoom() {
        let theme = CustomTheme {
            font_family: ThemeFont::Monospace,
            font_size: 20,
            ..Default::default()
        };
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(1.5);
        // egui applies requested zoom at the start of the next pass.
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        assert_eq!(ctx.zoom_factor(), 1.5);
        apply_saved(&ctx, &theme.id, std::slice::from_ref(&theme));
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        assert_eq!(ctx.zoom_factor(), 1.5);
        assert_eq!(
            ctx.style().text_styles[&egui::TextStyle::Body],
            egui::FontId::monospace(20.0)
        );
        let mut name = theme.id.clone();
        reset(&ctx, &mut name);
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        assert_eq!(name, "neon-purple");
        assert_eq!(ctx.zoom_factor(), 1.5);
        assert_eq!(
            ctx.style().text_styles[&egui::TextStyle::Body],
            egui::FontId::proportional(14.0)
        );
    }
    #[test]
    fn saved_control_labels_and_duplicate_display_names_are_rejected() {
        let theme = CustomTheme::default();
        let mut hidden = theme.clone();
        hidden.colours.button_text = hidden.colours.card;
        assert!(validate_custom_themes(&[hidden]).is_err());
        let mut duplicate = theme.clone();
        duplicate.id = "custom-another".into();
        duplicate.name = " custom theme ".into();
        assert!(validate_custom_themes(&[theme, duplicate]).is_err());
    }
}

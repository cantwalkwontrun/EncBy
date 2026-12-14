// Language: en-GB
//! Compact progress with an external, independently readable percentage.
use eframe::egui::{self, Rect, Sense, Stroke, StrokeKind, TextStyle, Vec2};

pub struct ProgressResponse {
    pub response: egui::Response,
    pub track_rect: Rect,
    pub label_rect: Rect,
}

/// Keep the percentage outside the fill, on the surrounding theme surface.
/// If the available width is too small, place the value beneath the track.
pub fn show(
    ui: &mut egui::Ui,
    fraction: f32,
    preferred_track_width: f32,
    track_height: f32,
) -> ProgressResponse {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let preferred = if preferred_track_width.is_finite() {
        preferred_track_width.clamp(24.0, 600.0)
    } else {
        110.0
    };
    let track_height = if track_height.is_finite() {
        track_height.clamp(4.0, 40.0)
    } else {
        12.0
    };
    let palette = crate::themes::current(ui.ctx());
    let text = format!(
        "{}%",
        if fraction >= 1.0 {
            100
        } else {
            (fraction * 100.0).floor() as u32
        }
    );
    let galley = ui.fonts_mut(|fonts| {
        fonts.layout_no_wrap(
            text.clone(),
            TextStyle::Body.resolve(ui.style()),
            palette.text,
        )
    });
    let label_size = galley.size() + Vec2::new(8.0, 4.0);
    let gap = ui.spacing().item_spacing.x.max(4.0);
    let width = (preferred + gap + label_size.x).min(ui.available_width().max(1.0));
    let inline = width >= 24.0 + gap + label_size.x;
    let height = if inline {
        track_height.max(label_size.y)
    } else {
        track_height + 4.0 + label_size.y
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let track_rect = if inline {
        Rect::from_min_size(
            egui::pos2(rect.left(), rect.center().y - track_height * 0.5),
            Vec2::new(width - gap - label_size.x, track_height),
        )
    } else {
        Rect::from_min_size(rect.min, Vec2::new(width, track_height))
    };
    let label_rect = if inline {
        Rect::from_min_size(
            egui::pos2(
                track_rect.right() + gap,
                rect.center().y - label_size.y * 0.5,
            ),
            label_size,
        )
    } else {
        Rect::from_min_size(
            egui::pos2(rect.left(), track_rect.bottom() + 4.0),
            Vec2::new(label_size.x.min(width), label_size.y),
        )
    };
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(track_rect, track_height * 0.5, palette.progress_track);
        if fraction > 0.0 {
            let fill = Rect::from_min_size(
                track_rect.min,
                Vec2::new(track_rect.width() * fraction, track_rect.height()),
            );
            painter.rect_filled(fill, track_height * 0.5, palette.progress);
        }
        painter.rect_stroke(
            track_rect,
            track_height * 0.5,
            Stroke::new(1.0_f32, palette.border),
            StrokeKind::Inside,
        );
        // Extremely small hosts may clip the value; the full accessible value
        // and tooltip remain available. Normal app dock widths fit it in full.
        painter
            .with_clip_rect(label_rect.intersect(ui.clip_rect()))
            .galley(label_rect.min + Vec2::new(4.0, 2.0), galley, palette.text);
    }
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(
            egui::WidgetType::ProgressIndicator,
            ui.is_enabled(),
            text.clone(),
        );
        info.value = Some(f64::from(fraction) * 100.0);
        info
    });
    ProgressResponse {
        response: response.on_hover_text(text),
        track_rect,
        label_rect,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Color32;

    fn contrast(a: Color32, b: Color32) -> f64 {
        let luminance = |c: Color32| {
            let linear = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    fn frame(theme: &str, fraction: f32, width: f32, font_size: f32) -> (Rect, Rect, Rect) {
        let ctx = egui::Context::default();
        crate::themes::apply(&ctx, theme);
        let mut style = (*ctx.style()).clone();
        style
            .text_styles
            .insert(TextStyle::Body, egui::FontId::monospace(font_size));
        ctx.set_style(style);
        let mut result = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(width + 16.0, 180.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let shown = show(ui, fraction, 110.0, 12.0);
                    result = Some((shown.response.rect, shown.track_rect, shown.label_rect));
                });
            },
        );
        result.unwrap()
    }

    #[test]
    fn external_percentages_have_theme_contrast_and_never_overlap_the_fill() {
        for theme in [
            "neon-purple",
            "firefly-inspired",
            "midnight-blue",
            "charcoal",
            "warm-dark",
            "forest-dark",
            "high-contrast",
        ] {
            let ctx = egui::Context::default();
            crate::themes::apply(&ctx, theme);
            let palette = crate::themes::current(&ctx);
            assert!(
                contrast(palette.text, palette.panel) >= 4.5,
                "{theme}: label contrast"
            );
            assert!(
                contrast(palette.progress, palette.progress_track) >= 3.0,
                "{theme}: progress contrast"
            );
            for fraction in [0.0, 0.03, 0.5, 1.0] {
                let (outer, track, label) = frame(theme, fraction, 240.0, 14.0);
                assert!(
                    !track.intersects(label),
                    "{theme}: overlapping percentage at {fraction}"
                );
                assert!(outer.contains_rect(track) && outer.contains_rect(label));
                assert!(label.width() > 15.0 && label.height() >= 14.0);
            }
        }
    }

    #[test]
    fn narrow_large_font_hosts_wrap_the_percentage_without_covering_the_track() {
        for fraction in [0.0, 0.03, 0.5, 1.0, f32::NAN, f32::INFINITY] {
            let (outer, track, label) = frame("high-contrast", fraction, 60.0, 20.0);
            assert!(!track.intersects(label));
            assert!(label.top() >= track.bottom());
            assert!(outer.contains_rect(track) && outer.contains_rect(label));
            assert!(outer.width() <= 60.01 && outer.is_finite());
        }
    }
}

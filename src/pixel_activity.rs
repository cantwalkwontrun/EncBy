// Language: en-GB
//! Original pixel hourglass. No image decoding, downloaded artwork or busy loop.
use eframe::egui::{self, Pos2, Rect, Vec2};
use std::time::Duration;
const STEP_SECONDS: f64 = 0.2;
const OUTLINE: [(u8, u8); 28] = [
    (1, 0),
    (2, 0),
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (1, 8),
    (2, 8),
    (3, 8),
    (4, 8),
    (5, 8),
    (6, 8),
    (7, 8),
    (1, 1),
    (2, 2),
    (3, 3),
    (3, 4),
    (3, 5),
    (2, 6),
    (1, 7),
    (7, 1),
    (6, 2),
    (5, 3),
    (5, 4),
    (5, 5),
    (6, 6),
    (7, 7),
];
const TOP: [(u8, u8); 9] = [
    (4, 3),
    (4, 2),
    (3, 2),
    (5, 2),
    (4, 1),
    (3, 1),
    (5, 1),
    (2, 1),
    (6, 1),
];
const BOTTOM: [(u8, u8); 9] = [
    (4, 7),
    (3, 7),
    (5, 7),
    (2, 7),
    (6, 7),
    (4, 6),
    (3, 6),
    (5, 6),
    (4, 5),
];
fn phase(seconds: f64, reduced: bool) -> usize {
    if reduced {
        2
    } else if !seconds.is_finite() {
        0
    } else {
        ((seconds.max(0.0) / STEP_SECONDS).floor() as u64 % 6) as usize
    }
}
fn pixels(step: usize) -> impl Iterator<Item = (u8, u8, bool)> {
    let s = step % 6;
    OUTLINE
        .into_iter()
        .map(|(x, y)| (x, y, false))
        .chain(
            TOP.into_iter()
                .take([9, 7, 5, 3, 1, 0][s])
                .map(|(x, y)| (x, y, true)),
        )
        .chain(
            BOTTOM
                .into_iter()
                .take([0, 1, 3, 5, 7, 9][s])
                .map(|(x, y)| (x, y, true)),
        )
        .chain(std::iter::once((4, 4, true)).take(usize::from((1..=4).contains(&s))))
}
fn geometry(rect: Rect, ppp: f32) -> (Pos2, f32) {
    let cell_px = (rect.width().min(rect.height()) * ppp / 9.0)
        .floor()
        .max(1.0);
    let origin_px = (rect.center().to_vec2() * ppp - Vec2::splat(cell_px * 4.5)).round();
    (
        Pos2::new(origin_px.x / ppp, origin_px.y / ppp),
        cell_px / ppp,
    )
}
#[derive(Clone, Copy)]
pub enum Status {
    Paused,
    Stopped,
}

pub fn show_status(ui: &mut egui::Ui, status: Status) -> egui::Response {
    let (label, help) = match status {
        Status::Paused => ("Paused", "Paused. Resume continues the saved queue."),
        Status::Stopped => (
            "Stopped",
            "Processing has stopped. Review the saved batch to continue.",
        ),
    };
    let ppp = ui.pixels_per_point();
    let size = ui.spacing().icon_width.clamp(18.0, 32.0).max(9.0 / ppp);
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Image, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let (origin, cell) = geometry(rect, ppp);
        let colour = crate::themes::current(ui.ctx()).accent;
        for y in 1..8 {
            for x in 1..8 {
                if matches!(status, Status::Stopped) || x <= 2 || x >= 6 {
                    ui.painter().rect_filled(
                        Rect::from_min_size(
                            origin + egui::vec2(x as f32 * cell, y as f32 * cell),
                            Vec2::splat(cell),
                        ),
                        0.0,
                        colour,
                    );
                }
            }
        }
    }
    response.on_hover_text(help)
}

pub fn show(ui: &mut egui::Ui) -> egui::Response {
    let ppp = ui.pixels_per_point();
    let size = ui.spacing().icon_width.clamp(18.0, 32.0).max(9.0 / ppp);
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::ProgressIndicator,
            ui.is_enabled(),
            "Processing",
        )
    });
    if ui.is_rect_visible(rect) {
        let reduced = ui.style().animation_time <= 0.0;
        let step = phase(ui.input(|i| i.time), reduced);
        let (origin, cell) = geometry(rect, ppp);
        let palette = crate::themes::current(ui.ctx());
        for (x, y, sand) in pixels(step) {
            ui.painter().rect_filled(
                Rect::from_min_size(
                    origin + egui::vec2(x as f32 * cell, y as f32 * cell),
                    Vec2::splat(cell),
                ),
                0.0,
                if sand { palette.progress } else { palette.text },
            );
        }
        if !reduced {
            ui.ctx()
                .request_repaint_after(Duration::from_secs_f64(STEP_SECONDS));
        }
    }
    response.on_hover_text("Processing")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_frame_keeps_nine_grains_and_has_no_overlapping_pixels() {
        for frame in 0..6 {
            let cells: Vec<_> = pixels(frame).collect();
            assert_eq!(cells.iter().filter(|p| p.2).count(), 9);
            let occupied: std::collections::BTreeSet<_> =
                cells.iter().map(|p| (p.0, p.1)).collect();
            assert_eq!(occupied.len(), cells.len());
            assert!(cells.iter().all(|p| p.0 < 9 && p.1 < 9));
        }
    }
    #[test]
    fn frames_loop_and_sand_moves() {
        assert_ne!(pixels(0).collect::<Vec<_>>(), pixels(3).collect::<Vec<_>>());
        assert_eq!(pixels(0).collect::<Vec<_>>(), pixels(6).collect::<Vec<_>>());
        assert_eq!(phase(0.0, false), 0);
        assert_eq!(phase(0.41, false), 2);
        assert_eq!(phase(1.21, false), 0);
    }
    #[test]
    fn reduced_motion_is_static_and_nonfinite_time_is_safe() {
        assert_eq!(phase(0.0, true), phase(99.0, true));
        assert_eq!(phase(f64::NAN, false), 0);
        assert_eq!(phase(f64::INFINITY, false), 0);
    }
    #[test]
    fn pixel_edges_are_crisp_at_fractional_and_high_dpi() {
        let rect = Rect::from_min_size(Pos2::new(13.0, 17.0), Vec2::splat(18.0));
        for ppp in [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0] {
            let (origin, cell) = geometry(rect, ppp);
            for (x, y, _) in pixels(2) {
                let point = (origin + egui::vec2(x as f32 * cell, y as f32 * cell)).to_vec2() * ppp;
                assert!((point.x - point.x.round()).abs() < 0.001);
                assert!((point.y - point.y.round()).abs() < 0.001);
                assert!((cell * ppp - (cell * ppp).round()).abs() < 0.001);
            }
        }
    }
    #[test]
    fn only_active_visible_animation_requests_periodic_repaints() {
        for reduced in [false, true] {
            let ctx = egui::Context::default();
            ctx.style_mut(|s| s.animation_time = if reduced { 0.0 } else { 0.15 });
            let mut delay = Duration::ZERO;
            for index in 0..5 {
                let output = ctx.run(
                    egui::RawInput {
                        time: Some(index as f64),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            show(ui);
                        });
                    },
                );
                delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            }
            if reduced {
                assert!(
                    delay > Duration::from_secs(10),
                    "static indicator scheduled animation: {delay:?}"
                );
            } else {
                assert!(delay <= Duration::from_millis(250));
            }
        }
    }
    #[test]
    fn stopped_and_paused_symbols_do_not_schedule_animation() {
        for status in [Status::Stopped, Status::Paused] {
            let ctx = egui::Context::default();
            let mut delay = Duration::ZERO;
            for index in 0..5 {
                let output = ctx.run(
                    egui::RawInput {
                        time: Some(index as f64),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            show_status(ui, status);
                        });
                    },
                );
                delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            }
            assert!(
                delay > Duration::from_secs(10),
                "static status scheduled animation: {delay:?}"
            );
        }
    }
}

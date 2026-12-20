// Language: en-GB
//! Release notes are untrusted text. Only the validated release tag can form a link.
use super::{News, VERSION};
use crate::themes::{self, Palette};
use eframe::egui::{self, Color32, RichText, Stroke, vec2};

const ID: &str = "encby-update-news";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Later,
    Install,
    Download,
    Release,
}

pub(super) fn blocked(ctx: &egui::Context) -> bool {
    egui::Popup::is_any_open(ctx)
        || ctx.memory(|m| {
            m.top_modal_layer()
                .is_some_and(|layer| layer.id != egui::Id::new(ID))
        })
}

pub(super) fn summary(body: &str) -> String {
    let mut notes = String::new();
    for line in body.lines() {
        let line = line.trim();
        let heading = line.trim_start_matches('#').trim();
        if line.starts_with('#') {
            if ["Upgrading", "Installation", "Downloads", "Checksums"]
                .iter()
                .any(|name| heading.eq_ignore_ascii_case(name))
            {
                break;
            }
            if ["What's new", "What’s new", "Changes"]
                .iter()
                .any(|name| heading.eq_ignore_ascii_case(name))
            {
                continue;
            }
        }
        if heading.is_empty() || heading.starts_with("<!--") {
            continue;
        }
        let text = heading
            .strip_prefix("- ")
            .or_else(|| heading.strip_prefix("* "))
            .unwrap_or(heading);
        if !notes.is_empty() {
            notes.push('\n');
        }
        for ch in text.replace("**", "").chars() {
            if notes.len() >= 4096 {
                notes.push('…');
                return notes;
            }
            if !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
                notes.push(ch);
            }
        }
    }
    notes
}

fn badge(ui: &mut egui::Ui, p: Palette) {
    let Some(logo) = crate::about::brand_texture(ui.ctx()) else {
        return;
    };
    let (rect, _) = ui.allocate_exact_size(vec2(58., 56.), egui::Sense::hover());
    let paint = ui.painter();
    paint.image(
        logo.id(),
        egui::Rect::from_min_size(rect.min, vec2(48., 48.)),
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
        Color32::WHITE,
    );
    let c = rect.max - vec2(12., 12.);
    paint.circle_filled(c, 14., p.popup);
    paint.circle_filled(c, 12., p.accent);
    let ink = Stroke::new(2.0_f32, p.on_accent);
    paint.line_segment([c + vec2(0., 6.), c - vec2(0., 5.)], ink);
    paint.add(egui::Shape::line(
        vec![c + vec2(-5.5, 0.), c - vec2(0., 5.5), c + vec2(5.5, 0.)],
        ink,
    ));
}

fn header(ui: &mut egui::Ui, news: &News, p: Palette) {
    ui.horizontal(|ui| {
        if ui.available_width() >= 260. {
            badge(ui, p);
            ui.add_space(5.);
        }
        ui.vertical(|ui| {
            ui.label(RichText::new("What’s new").size(24.).strong().color(p.text));
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("v{VERSION} installed")).color(p.muted));
                let (rect, _) = ui.allocate_exact_size(vec2(14., 14.), egui::Sense::hover());
                let tip = rect.center() + vec2(6., 0.);
                let stroke = Stroke::new(1.4_f32, p.muted);
                ui.painter()
                    .line_segment([tip - vec2(12., 0.), tip], stroke);
                ui.painter().add(egui::Shape::line(
                    vec![tip - vec2(4., 4.), tip, tip - vec2(4., -4.)],
                    stroke,
                ));
                let version = news.tag.trim_start_matches('v');
                let accent = if themes::contrast(p.accent, p.popup) >= 4.5 {
                    p.accent
                } else {
                    p.text
                };
                ui.label(
                    RichText::new(format!("v{version} available"))
                        .strong()
                        .color(accent),
                );
            });
        });
    });
}

pub(super) fn show(ctx: &egui::Context, news: &News, action: Action) -> Option<Action> {
    let (label, hint) = match action {
        Action::Install => (
            "Install update",
            "EncBy will close to install the update. Reopen it afterwards. Choose Later to install on your next normal exit.",
        ),
        Action::Download => (
            "Download update",
            "EncBy will verify the installer before offering to close. You can keep working while it downloads.",
        ),
        Action::Release => (
            "View release",
            "Open GitHub to download this release manually. EncBy will stay open.",
        ),
        Action::Later => return None,
    };
    let p = themes::current(ctx);
    let screen = ctx.content_rect();
    let width = (screen.width() - 24.).clamp(180., 556.);
    let pad = if width < 400. { 12 } else { 24 };
    let compact = width - 2. * (pad as f32) < 270.;
    let height = (screen.height() - if compact { 140. } else { 100. }).clamp(50., 430.);
    let frame = egui::Frame::popup(&ctx.style())
        .inner_margin(0)
        .stroke(Stroke::NONE)
        .fill(p.popup)
        .corner_radius(16);
    let modal = egui::Modal::new(egui::Id::new(ID))
        .frame(frame)
        .backdrop_color(Color32::from_black_alpha(145))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 0.;
            egui::ScrollArea::vertical()
                .id_salt(("notes", &news.tag))
                .max_height(height)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    content(ui, news, action, hint, pad, p);
                });
            let footer = egui::Frame::new()
                .fill(p.panel)
                .corner_radius(egui::CornerRadius {
                    sw: 16,
                    se: 16,
                    ..Default::default()
                })
                .inner_margin(egui::Margin {
                    left: pad,
                    right: pad,
                    top: 4,
                    bottom: 16,
                });
            footer
                .show(ui, |ui| buttons(ui, compact, label, action, p))
                .inner
        });
    if modal.should_close() {
        Some(Action::Later)
    } else {
        modal.inner
    }
}

fn content(ui: &mut egui::Ui, news: &News, action: Action, hint: &str, pad: i8, p: Palette) {
    egui::Frame::new().inner_margin(pad).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 5.;
        header(ui, news, p);
        ui.add_space(12.);
        if news.notes.is_empty() {
            ui.label("A newer version of EncBy is available. No change summary was published.");
        } else {
            for paragraph in news.notes.lines() {
                ui.label(RichText::new(paragraph).color(p.text));
                ui.add_space(6.);
            }
        }
        if action != Action::Release {
            ui.hyperlink_to("Full release notes", news.url());
        }
    });
    egui::Frame::new()
        .fill(p.panel)
        .inner_margin(egui::Margin::symmetric(pad, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(16., 16.), egui::Sense::hover());
                let c = r.center();
                ui.painter()
                    .circle_stroke(c, 6.5, Stroke::new(1.2_f32, p.muted));
                ui.painter().circle_filled(c - vec2(0., 3.), 1., p.muted);
                ui.painter()
                    .line_segment([c, c + vec2(0., 3.5)], Stroke::new(1.5_f32, p.muted));
                ui.add(egui::Label::new(RichText::new(hint).color(p.text)).wrap());
            });
        });
}

fn buttons(
    ui: &mut egui::Ui,
    compact: bool,
    label: &str,
    action: Action,
    p: Palette,
) -> Option<Action> {
    ui.set_width(ui.available_width());
    ui.spacing_mut().item_spacing = vec2(12., 6.);
    let layout = if compact {
        egui::Layout::top_down_justified(egui::Align::Center)
    } else {
        egui::Layout::right_to_left(egui::Align::Center)
    };
    ui.with_layout(layout, |ui| {
        let primary = egui::Button::new(RichText::new(label).strong().color(p.on_accent))
            .fill(p.accent)
            .stroke(Stroke::NONE)
            .corner_radius(20)
            .min_size(vec2(150., 38.));
        let accept = ui.add(primary);
        let later = ui.add(
            egui::Button::new("Later")
                .corner_radius(20)
                .min_size(vec2(80., 38.)),
        );
        #[cfg(test)]
        ui.ctx()
            .data_mut(|d| d.insert_temp(egui::Id::new("news-controls"), [accept.rect, later.rect]));
        if later.clicked() {
            Some(Action::Later)
        } else if accept.clicked() {
            Some(action)
        } else {
            None
        }
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_is_bounded_and_excludes_setup_instructions() {
        assert_eq!(
            summary(
                "## What’s new\n\n- **Playback.** Smoother.\r\n* More themes.\n## Upgrading\nRun setup."
            ),
            "Playback. Smoother.\nMore themes."
        );
        assert!(summary(&"🚀".repeat(5000)).len() < 4110);
        assert_eq!(summary("a\u{202e}b"), "ab");
    }

    #[test]
    fn actions_stay_visible_and_accessible_with_long_notes_and_narrow_layouts() {
        for (width, height) in [(1240., 880.), (490., 360.), (320., 240.), (240., 180.)] {
            for (action, label) in [
                (Action::Install, "Install update"),
                (Action::Download, "Download update"),
                (Action::Release, "View release"),
            ] {
                let ctx = egui::Context::default();
                ctx.enable_accesskit();
                themes::apply(&ctx, "firefly-inspired");
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(width, height));
                let news = News {
                    tag: "v0.22.105".into(),
                    notes: summary(&"Changes to the queue and processing. ".repeat(140)),
                };
                let mut tree = None;
                for frame in 0..4 {
                    let out = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ctx| {
                            assert!(!blocked(ctx));
                            assert_eq!(show(ctx, &news, action), None);
                        },
                    );
                    if frame == 3 && width >= 490. {
                        let logo = crate::about::brand_texture(&ctx).unwrap();
                        assert!(ctx.tessellate(out.shapes, out.pixels_per_point).iter().any(|job| {
                            matches!(&job.primitive, egui::epaint::Primitive::Mesh(mesh) if mesh.texture_id == logo.id())
                        }));
                    }
                    tree = out.platform_output.accesskit_update;
                }
                let tree = tree.unwrap();
                for title in [label, "Later"] {
                    assert!(
                        tree.nodes
                            .iter()
                            .any(|(_, n)| n.role() == egui::accesskit::Role::Button
                                && n.label() == Some(title))
                    );
                }
                let [primary, later] = ctx
                    .data(|d| d.get_temp::<[egui::Rect; 2]>(egui::Id::new("news-controls")))
                    .unwrap();
                assert!(
                    screen.contains_rect(primary)
                        && screen.contains_rect(later)
                        && !primary.intersects(later),
                    "{screen:?} {primary:?} {later:?}"
                );
            }
        }
    }
}

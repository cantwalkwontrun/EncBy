// Language: en-GB
use crate::settings_browser::Section;
use eframe::egui;

#[derive(Default)]
pub(crate) struct Wizard {
    step: usize,
    error: Option<String>,
}

pub(crate) enum Outcome {
    Stay,
    Done,
    Open(Section),
}

impl Wizard {
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        setup: &mut crate::setup_ui::SetupUi,
        work: &str,
    ) -> Outcome {
        let mut exit = Outcome::Stay;
        let screen = ctx.content_rect().size();
        let modal = egui::Modal::new(egui::Id::new("first-run")).show(ctx, |ui| {
            ui.set_width((screen.x - 48.).clamp(100., 500.));
            // Keep the controls in reach when the storage path or tool report wraps.
            let body_height = (screen.y - 116.).clamp(64., 248.);
            ui.set_height(body_height + 54.);
            ui.colored_label(
                crate::themes::current(ctx).accent,
                format!("EncBy    ·    Step {} of 3", self.step + 1),
            );
            egui::ScrollArea::vertical()
                .id_salt(self.step)
                .min_scrolled_height(1.)
                .max_height(body_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    match self.step {
                        0 => {
                            ui.heading("Welcome to EncBy");
                            ui.label("Compress, check and repair videos on this PC. Start with a small test video and keep a backup of your originals.");
                            ui.label("Check the tools you need and see where work is stored. You can reopen this guide from App Settings.");
                        }
                        1 => {
                            ui.heading("Check your video tools");
                            ui.label("EncBy uses PowerShell 7, FFmpeg and FFprobe. Checking looks for local tools without installing anything.");
                            setup.welcome_check(ui);
                            if ui.button("Review Required Tools").clicked() {
                                exit = Outcome::Open(Section::Setup);
                            }
                        }
                        _ => {
                            ui.heading("Where your videos go");
                            ui.label("Job storage");
                            ui.add(egui::Label::new(egui::RichText::new(work).monospace()).wrap());
                            ui.label("Move & Return can temporarily keep the only original here. Leave this folder intact until all jobs finish.");
                            ui.label("To leave originals in place, choose Copy To Separate Output under Compression before starting.");
                            if ui.button("Review Job Storage").clicked() {
                                exit = Outcome::Open(Section::General);
                            }
                        }
                    }
                    if let Some(e) = &self.error {
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                });
            ui.add_space(6.);
            ui.horizontal_wrapped(|ui| {
                if self.step > 0 && ui.button("Back").clicked() {
                    self.step -= 1;
                }
                if ui.button(if self.step == 2 { "Finish" } else { "Next" }).clicked() {
                    if self.step == 2 {
                        exit = Outcome::Done;
                    } else {
                        self.step += 1;
                    }
                }
                if self.step < 2 && ui.button("Skip setup").clicked() {
                    exit = Outcome::Done;
                }
            });
        });
        if modal.should_close() {
            exit = Outcome::Done;
        }
        if !matches!(exit, Outcome::Stay)
            && let Err(error) = crate::profile::finished()
        {
            self.error = Some(error);
            return Outcome::Stay;
        }
        exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_pages_show_navigation_and_storage_at_both_widths() {
        let mut setup = crate::setup_ui::SetupUi::new(&Default::default());
        let work = r"C:\Example\Job Storage";
        for width in [400.0, 1240.0] {
            let ctx = egui::Context::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 600.0));
            for (step, labels) in [
                ["Welcome to EncBy", "Next", "Skip setup"],
                ["Check now", "Review Required Tools", "Back"],
                [work, "Review Job Storage", "Finish"],
            ]
            .into_iter()
            .enumerate()
            {
                let mut wizard = Wizard { step, error: None };
                let mut draw = || {
                    ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ctx| {
                            assert!(matches!(wizard.show(ctx, &mut setup, work), Outcome::Stay));
                        },
                    )
                };
                // Allow the centred modal to measure itself before checking its contents.
                draw();
                let frame = draw();
                for label in labels {
                    assert!(frame.shapes.iter().any(|shape|matches!(&shape.shape,
                        egui::Shape::Text(text) if text.galley.text()==label && screen.intersect(shape.clip_rect).contains_rect(text.galley.rect.translate(text.pos.to_vec2()))
                    )), "Missing or offscreen at {width}: {label}");
                }
            }
        }
    }
}

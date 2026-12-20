// Language: en-GB
//! Local application information. The caller handles opening embedded licences.
use eframe::egui::{self, RichText};

/// Returns true only when the user requests the local licence notices.
pub fn show(ui: &mut egui::Ui) -> bool {
    ui.visuals_mut().override_text_color = Some(crate::themes::current(ui.ctx()).text);
    egui::Frame::new()
        .fill(crate::themes::current(ui.ctx()).card)
        .stroke(egui::Stroke::new(
            1.0_f32,
            crate::themes::current(ui.ctx()).border,
        ))
        .inner_margin(14.0)
        .corner_radius(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                if let Some(texture) = brand_texture(ui.ctx()) {
                    ui.image((texture.id(), egui::vec2(56.0, 56.0)))
                        .on_hover_text("EncBy icon");
                }
                ui.label(RichText::new(crate::APP_NAME).size(24.0).strong());
            });
        });
    ui.add_space(10.0);
    section(ui, "Version", |ui| {
        ui.label(
            RichText::new(env!("CARGO_PKG_VERSION"))
                .strong()
                .color(crate::themes::current(ui.ctx()).accent),
        );
    });

    section(ui, "Runtime Tools", |ui| {
        ui.label(
            RichText::new("PowerShell 7 · FFmpeg · FFprobe")
                .strong()
                .color(crate::themes::current(ui.ctx()).accent),
        );
        ui.label("FFmpeg compresses and checks video. FFprobe reads media information. PowerShell 7 runs the transfer and processing workflow.");
        ui.label("Use Install & Setup in App Settings to check these tools and install any that are missing.");
    });

    let mut open_licences = false;
    section(ui, "Licences & Help", |ui| {
        ui.label("Third-party licence notices are bundled with the application and can be opened locally.");
        open_licences = ui.button("Open Licence Notices").clicked();
        ui.add_space(6.0);
        ui.hyperlink_to(
            "FFmpeg documentation",
            "https://ffmpeg.org/documentation.html",
        );
        ui.hyperlink_to(
            "PowerShell documentation",
            "https://learn.microsoft.com/en-gb/powershell/",
        );
        ui.hyperlink_to("VLC media player", "https://www.videolan.org/vlc/");
    });
    open_licences
}

fn section(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(crate::themes::current(ui.ctx()).card)
        .stroke(egui::Stroke::new(
            1.0_f32,
            crate::themes::current(ui.ctx()).border,
        ))
        .inner_margin(14.0)
        .corner_radius(10.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(title)
                    .size(17.0)
                    .strong()
                    .color(crate::themes::current(ui.ctx()).accent),
            );
            ui.add_space(4.0);
            add_contents(ui);
        });
    ui.add_space(10.0);
}

pub(crate) fn brand_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let id = egui::Id::new("about-brand-icon");
    if let Some(texture) = ctx.data(|data| data.get_temp::<egui::TextureHandle>(id)) {
        return Some(texture);
    }
    let image = image::load_from_memory(include_bytes!("../icon.png"))
        .ok()?
        .into_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let texture = ctx.load_texture(
        "encby-brand-icon",
        egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw()),
        egui::TextureOptions::LINEAR,
    );
    ctx.data_mut(|data| data.insert_temp(id, texture.clone()));
    Some(texture)
}

#[cfg(test)]
mod tests {
    #[test]
    fn about_reuses_the_verified_bundled_icon_texture() {
        let context = eframe::egui::Context::default();
        let first = super::brand_texture(&context).unwrap();
        let second = super::brand_texture(&context).unwrap();
        assert_eq!(first.id(), second.id());
        assert_eq!(first.size(), [256, 256]);
    }
}

// Language: en-GB
use crate::themes::Checkbox;
use crate::{backend, dependency_installer, setup};
use eframe::egui::{self, RichText};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;

enum WorkerResult {
    Initialised(Result<setup::SetupPaths, String>),
    Destination(Option<PathBuf>),
    Status(Result<String, String>),
    Report(Result<setup::SetupReport, String>),
    Dependencies(setup::DependencyReport),
    Message(Result<String, String>),
}

pub struct SetupUi {
    current_exe: Option<PathBuf>,
    destination: String,
    default_destination: bool,
    desktop_shortcut: bool,
    start_menu_shortcut: bool,
    default_paths: Option<setup::SetupPaths>,
    dependencies: Option<setup::DependencyReport>,
    status: String,
    messages: Vec<String>,
    error: Option<String>,
    operation: String,
    busy: Arc<AtomicBool>,
    sender: mpsc::Sender<WorkerResult>,
    receiver: mpsc::Receiver<WorkerResult>,
    confirm_dependency: Option<dependency_installer::Package>,
}

impl SetupUi {
    pub fn new(preferences: &crate::preferences::SetupPreferences) -> Self {
        let (sender, receiver) = mpsc::channel();
        let mut value = Self {
            current_exe: std::env::current_exe().ok(),
            destination: preferences.destination.clone(),
            default_destination: preferences.destination.is_empty(),
            desktop_shortcut: preferences.desktop_shortcut,
            start_menu_shortcut: preferences.start_menu_shortcut,
            default_paths: None,
            dependencies: None,
            status: "Installation has not been checked.".into(),
            messages: Vec::new(),
            error: None,
            operation: String::new(),
            busy: Arc::new(AtomicBool::new(false)),
            sender,
            receiver,
            confirm_dependency: None,
        };
        value.start("Reading the default installation folder…", || {
            WorkerResult::Initialised(setup::default_paths())
        });
        value
    }

    pub fn preferences(&self) -> crate::preferences::SetupPreferences {
        crate::preferences::SetupPreferences {
            destination: if self.default_destination {
                String::new()
            } else {
                self.destination.clone()
            },
            desktop_shortcut: self.desktop_shortcut,
            start_menu_shortcut: self.start_menu_shortcut,
        }
    }

    /// Only the explicit preferences GUI self-test uses this setter. It does
    /// not install anything or create a shortcut.
    pub fn apply_test_preferences(&mut self, preferences: &crate::preferences::SetupPreferences) {
        self.destination = preferences.destination.clone();
        self.default_destination = preferences.destination.is_empty();
        self.desktop_shortcut = preferences.desktop_shortcut;
        self.start_menu_shortcut = preferences.start_menu_shortcut;
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    fn start(&mut self, description: &str, task: impl FnOnce() -> WorkerResult + Send + 'static) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        self.operation = description.into();
        self.error = None;
        let sender = self.sender.clone();
        let busy = self.busy.clone();
        if let Err(error) = thread::Builder::new()
            .name("encby-setup".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                let result = result.unwrap_or_else(|_| {
                    WorkerResult::Message(Err(
                        "The setup task stopped unexpectedly. No further setup action was started."
                            .into(),
                    ))
                });
                let _ = sender.send(result);
                busy.store(false, Ordering::Release);
            })
        {
            self.busy.store(false, Ordering::Release);
            self.error = Some(format!("Could not start the setup task. {error}"));
        }
    }

    pub fn poll(&mut self) {
        while let Ok(result) = self.receiver.try_recv() {
            match result {
                WorkerResult::Initialised(Ok(paths)) => {
                    if self.default_destination {
                        self.destination = paths.install_dir.to_string_lossy().into_owned();
                    }
                    self.default_paths = Some(paths);
                }
                WorkerResult::Initialised(Err(error)) => self.error = Some(error),
                WorkerResult::Destination(Some(path)) => {
                    self.destination = path.to_string_lossy().into_owned();
                    self.default_destination = false;
                    self.status = "Installation has not been checked for this folder.".into();
                }
                WorkerResult::Destination(None) => {}
                WorkerResult::Status(Ok(status)) => self.status = status,
                WorkerResult::Status(Err(error)) => self.error = Some(error),
                WorkerResult::Dependencies(report) => {
                    self.dependencies = Some(report);
                    self.messages.push(
                        "Dependency checks completed. Nothing was installed or upgraded.".into(),
                    );
                }
                WorkerResult::Report(Ok(report)) => {
                    self.messages.extend(report.messages);
                    if let Some(path) = report.installed_exe {
                        self.status = format!("Installed executable: {}", path.display());
                    }
                }
                WorkerResult::Report(Err(error)) => self.error = Some(error),
                WorkerResult::Message(Ok(message)) => self.messages.push(message),
                WorkerResult::Message(Err(error)) => self.error = Some(error),
            }
        }
        if self.messages.len() > 30 {
            self.messages.drain(..self.messages.len() - 30);
        }
    }

    fn check_tools(&mut self) {
        self.start("Checking installed tools and versions…", || {
            WorkerResult::Dependencies(setup::check_dependencies())
        });
    }

    pub(crate) fn welcome_check(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_enabled(!self.is_busy(), egui::Button::new("Check now"))
            .clicked()
        {
            self.check_tools();
        }
        if self.is_busy() {
            ui.label(&self.operation);
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(150));
        } else if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        } else if let Some(tools) = &self.dependencies {
            for (name, tool) in [
                ("PowerShell 7", &tools.powershell),
                ("FFmpeg", &tools.ffmpeg),
                ("FFprobe", &tools.ffprobe),
            ] {
                ui.label(format!(
                    "{name} · {}",
                    if tool.available {
                        "Available"
                    } else {
                        "Missing or unavailable"
                    }
                ));
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, media_busy: bool) {
        self.poll();
        ui.visuals_mut().override_text_color = Some(crate::themes::current(ui.ctx()).text);
        let enabled = !media_busy && !self.is_busy();
        if media_busy {
            ui.label(
                RichText::new(
                    "Finish or stop the current media task before changing the installation.",
                )
                .color(ui.visuals().warn_fg_color),
            );
        } else if self.is_busy() {
            ui.horizontal(|ui| {
                crate::pixel_activity::show(ui);
                ui.label(
                    RichText::new(&self.operation).color(crate::themes::current(ui.ctx()).accent),
                );
            });
        }
        ui.add_space(8.0);
        card(ui, "setup-current-location", "Current App Location", |ui| {
            if let Some(path) = &self.current_exe {
                ui.add(
                    egui::Label::new(RichText::new(path.display().to_string()).monospace()).wrap(),
                );
            } else {
                ui.label(
                    RichText::new("The current executable location is unavailable.")
                        .color(ui.visuals().warn_fg_color),
                );
            }
            crate::ui_help::info(
                ui,
                "installed-resources-help",
                "The app contains its compression engine and interface resources. PowerShell 7, FFmpeg and FFprobe are separate runtime tools.",
            );
        });
        ui.add_space(10.0);
        card(ui, "setup-install-copy", "Install a Copy", |ui| {
            muted(
                ui,
                "This creates a manual copy. For Windows Installed apps registration, use the EncBy MSI instead.",
            );
            crate::ui_help::info(
                ui,
                "installation-help",
                "The default location is in local application data and does not require administrator access.\nInstall / Update copies this running version and applies the shortcut choices.\nIt does not download a newer version or open a second copy.",
            );
            ui.add_enabled_ui(enabled, |ui| {
                ui.label(RichText::new("Location").strong()).on_hover_text(
                    "Choose an app installation folder separate from media and job storage.",
                );
                ui.horizontal_wrapped(|ui| {
                    let width = crate::ui_help::location_field_width(ui, &["Browse…"], 100.0);
                    if ui
                        .add(egui::TextEdit::singleline(&mut self.destination).desired_width(width))
                        .changed()
                    {
                        self.default_destination = false;
                        self.status = "Installation has not been checked for this folder.".into();
                    }
                    if ui.button("Browse…").clicked() {
                        let initial = PathBuf::from(self.destination.trim());
                        self.start("Choosing an installation folder…", move || {
                            let mut dialog = rfd::FileDialog::new()
                                .set_title("Choose the EncBy installation folder");
                            if initial.is_dir() {
                                dialog = dialog.set_directory(initial);
                            }
                            WorkerResult::Destination(dialog.pick_folder())
                        });
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.add(Checkbox::new(
                        &mut self.desktop_shortcut,
                        "Desktop Shortcut",
                    ));
                    ui.add(Checkbox::new(
                        &mut self.start_menu_shortcut,
                        "Start Menu Shortcut",
                    ));
                    if ui.small_button("Use Default").clicked()
                        && let Some(paths) = &self.default_paths
                    {
                        self.destination = paths.install_dir.to_string_lossy().into_owned();
                        self.default_destination = true;
                        self.status = "Installation has not been checked for this folder.".into();
                    }
                });
                ui.add_space(6.0);
                let has_destination = !self.destination.trim().is_empty();
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            has_destination,
                            egui::Button::new(
                                RichText::new("Install / Update")
                                    .strong()
                                    .color(crate::themes::current(ui.ctx()).on_accent),
                            )
                            .fill(crate::themes::current(ui.ctx()).accent),
                        )
                        .clicked()
                    {
                        let options = setup::InstallOptions {
                            destination: PathBuf::from(self.destination.trim()),
                            desktop_shortcut: self.desktop_shortcut,
                            start_menu_shortcut: self.start_menu_shortcut,
                        };
                        self.start(
                            "Installing the app copy and selected shortcuts…",
                            move || WorkerResult::Report(setup::install(&options)),
                        );
                    }
                    if ui
                        .add_enabled(has_destination, egui::Button::new("Check Installation"))
                        .clicked()
                    {
                        let destination = PathBuf::from(self.destination.trim());
                        self.start("Checking the selected installation folder…", move || {
                            WorkerResult::Status(setup::installed_status(&destination))
                        });
                    }
                    if ui
                        .add_enabled(has_destination, egui::Button::new("Open Location"))
                        .clicked()
                    {
                        let destination = PathBuf::from(self.destination.trim());
                        self.start("Opening the installation folder…", move || {
                            WorkerResult::Message(
                                backend::open_path(&destination)
                                    .map(|_| "Opened the selected installation folder.".into()),
                            )
                        });
                    }
                });
            });
            ui.label(RichText::new(&self.status).color(crate::themes::current(ui.ctx()).muted));
        });
        ui.add_space(10.0);
        card(ui, "setup-shortcuts", "Shortcuts", |ui| {
            crate::ui_help::info(
                ui,
                "shortcuts-help",
                "Apply the selected shortcut choices to this installation. Removing a shortcut retains the installed app.",
            );
            if let Some(paths) = &self.default_paths {
                muted(
                    ui,
                    &format!("Desktop: {}", paths.desktop_shortcut.display()),
                );
                muted(
                    ui,
                    &format!("Start menu: {}", paths.start_menu_shortcut.display()),
                );
            }
            ui.add_enabled_ui(enabled && !self.destination.trim().is_empty(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Apply Shortcuts").clicked() {
                        let destination = PathBuf::from(self.destination.trim());
                        let desktop = self.desktop_shortcut;
                        let start_menu = self.start_menu_shortcut;
                        self.start("Applying shortcut choices…", move || {
                            WorkerResult::Report(setup::manage_shortcuts(
                                &destination,
                                desktop,
                                start_menu,
                            ))
                        });
                    }
                    if ui.button("Remove this app copy’s shortcuts").clicked() {
                        let destination = PathBuf::from(self.destination.trim());
                        self.start(
                            "Removing shortcuts for the selected app copy…",
                            move || {
                                WorkerResult::Report(setup::remove_owned_shortcuts(&destination))
                            },
                        );
                    }
                });
            });
            ui.separator();
            ui.label(RichText::new("Removing EncBy").strong());
            muted(
                ui,
                "MSI installation: use Windows Settings > Apps > Installed apps. Settings, saved batches and job storage stay on this PC.",
            );
            muted(
                ui,
                "Manual copy: remove its shortcuts here, close the app, then remove the application and its installation record from the selected folder. Keep job storage until every moved original has been returned. This page never deletes media, job storage or an installation folder recursively.",
            );
        });
        ui.add_space(10.0);
        card(ui, "setup-required-tools", "Required Tools", |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(enabled, egui::Button::new("Check dependencies"))
                    .clicked()
                {
                    self.check_tools();
                }
            });
            muted(
                ui,
                "Checks are read-only. Working tools are never upgraded automatically. After installing a tool, close and reopen the app if Windows has not refreshed its PATH.",
            );
            if let Some(report) = &self.dependencies {
                dependency_row(ui, "PowerShell 7", &report.powershell);
                dependency_row(ui, "FFmpeg", &report.ffmpeg);
                dependency_row(ui, "FFprobe", &report.ffprobe);
                dependency_row(ui, "Windows Package Manager (winget)", &report.winget);
                let missing_powershell = !report.powershell.available;
                let missing_ffmpeg = !report.ffmpeg.available || !report.ffprobe.available;
                let can_install = report.winget.available && enabled;
                if missing_powershell || missing_ffmpeg {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if missing_powershell
                            && ui
                                .add_enabled(
                                    can_install,
                                    egui::Button::new("Review PowerShell installation…"),
                                )
                                .clicked()
                        {
                            self.confirm_dependency =
                                Some(dependency_installer::Package::PowerShell);
                        }
                        if missing_ffmpeg
                            && ui
                                .add_enabled(
                                    can_install,
                                    egui::Button::new("Review FFmpeg installation…"),
                                )
                                .clicked()
                        {
                            self.confirm_dependency = Some(dependency_installer::Package::FFmpeg);
                        }
                    });
                    if !report.winget.available {
                        muted(
                            ui,
                            "winget is unavailable. Use the official installation instructions below, then check dependencies again.",
                        );
                    }
                }
            } else {
                ui.label(
                    RichText::new("Dependencies have not been checked in this session.")
                        .color(crate::themes::current(ui.ctx()).muted),
                );
            }
            ui.horizontal_wrapped(|ui| {
                ui.hyperlink_to("PowerShell installation instructions", "https://learn.microsoft.com/powershell/scripting/install/installing-powershell-on-windows");
                ui.hyperlink_to("FFmpeg downloads", "https://ffmpeg.org/download.html");
                ui.hyperlink_to("winget installation instructions", "https://learn.microsoft.com/windows/package-manager/winget/");
            });
        });
        if self.error.is_some() || !self.messages.is_empty() {
            ui.add_space(10.0);
            card(ui, "setup-results", "Setup Results", |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("Clear").clicked() {
                        self.messages.clear();
                        self.error = None;
                    }
                });
                if let Some(error) = &self.error {
                    ui.add(
                        egui::Label::new(RichText::new(error).color(ui.visuals().error_fg_color))
                            .wrap(),
                    );
                }
                for message in &self.messages {
                    ui.add(
                        egui::Label::new(
                            RichText::new(message).color(crate::themes::current(ui.ctx()).muted),
                        )
                        .wrap(),
                    );
                }
            });
        }
        self.dependency_confirmation(ui.ctx(), enabled);
    }

    fn dependency_confirmation(&mut self, ctx: &egui::Context, enabled: bool) {
        let Some(package) = self.confirm_dependency else {
            return;
        };
        let title = match package {
            dependency_installer::Package::PowerShell => "Install PowerShell 7",
            dependency_installer::Package::FFmpeg => "Install FFmpeg and FFprobe",
        };
        let command = dependency_installer::command_preview(package);
        let mut install = false;
        let mut cancel = false;
        let viewport = ctx.content_rect();
        let width = (viewport.width() - 40.0).clamp(80.0, 650.0);
        egui::Window::new(title).id(egui::Id::new("setup-dependency-review")).collapsible(false).resizable(false)
            .min_width(80.0).default_width(width).max_width(width).anchor(egui::Align2::CENTER_CENTER,[0.0,0.0]).show(ctx,|ui| {
            let text_height=(viewport.height()-ui.spacing().interact_size.y-ui.spacing().window_margin.sum().y-80.0).max(40.0);
            egui::ScrollArea::vertical().max_height(text_height).show(ui,|ui|{
                ui.label("This downloads and installs the missing tool for the current Windows account using Windows Package Manager. A visible console displays progress and any installer prompts.");
                ui.add_space(8.0);
                ui.label(RichText::new("Command to run").strong().color(crate::themes::current(ui.ctx()).accent));
                ui.add(egui::Label::new(RichText::new(command).monospace()).wrap());
                ui.add_space(8.0);
                muted(ui, "Check dependencies again after installation to verify the result.");
            });
            ui.horizontal_wrapped(|ui| {
                install = ui.add_enabled(enabled, egui::Button::new("Install")).clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if cancel {
            self.confirm_dependency = None;
        }
        if install {
            self.confirm_dependency = None;
            self.start(
                "Waiting for the dependency installer to finish…",
                move || WorkerResult::Message(dependency_installer::install(package)),
            );
        }
    }
}

fn dependency_row(ui: &mut egui::Ui, name: &str, status: &setup::DependencyStatus) {
    ui.add_space(7.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(name).strong());
        ui.label(
            RichText::new(if status.available {
                "Available"
            } else {
                "Not available"
            })
            .color(if status.available {
                crate::themes::current(ui.ctx()).accent
            } else {
                ui.visuals().warn_fg_color
            }),
        );
        if !status.version.trim().is_empty() {
            ui.label(RichText::new(&status.version).color(crate::themes::current(ui.ctx()).muted));
        }
    });
    if !status.detail.trim().is_empty() {
        ui.add(
            egui::Label::new(
                RichText::new(&status.detail)
                    .size(12.0)
                    .color(crate::themes::current(ui.ctx()).muted),
            )
            .wrap(),
        );
    }
}

fn card(ui: &mut egui::Ui, id: &str, title: &str, contents: impl FnOnce(&mut egui::Ui)) {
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
            egui::CollapsingHeader::new(
                RichText::new(title)
                    .size(17.0)
                    .strong()
                    .color(crate::themes::current(ui.ctx()).accent),
            )
            .id_salt(id)
            .open(crate::settings_browser::reveal(ui, title))
            .default_open(false)
            .show(ui, contents);
        });
}

fn muted(ui: &mut egui::Ui, text: &str) {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .color(crate::themes::current(ui.ctx()).muted)
                .size(12.0),
        )
        .wrap(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_review_actions_stay_visible_and_cancel_works_in_compact_windows() {
        for size in [egui::vec2(300.0, 200.0), egui::vec2(1000.0, 740.0)] {
            let ctx = egui::Context::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let mut setup = SetupUi::new(&Default::default());
            setup.confirm_dependency = Some(dependency_installer::Package::FFmpeg);
            let mut frame = |events| {
                ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        setup.dependency_confirmation(ctx, false);
                    },
                )
            };
            frame(Vec::new());
            frame(Vec::new());
            let painted = frame(Vec::new());
            for label in ["Install", "Cancel"] {
                let (bounds, clip) = painted
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.job.text == label => Some((
                            text.galley.rect.translate(text.pos.to_vec2()),
                            shape.clip_rect,
                        )),
                        _ => None,
                    })
                    .expect("Dependency review button was painted");
                assert!(
                    screen.contains_rect(bounds) && clip.contains_rect(bounds),
                    "Clipped {label} at {size:?}"
                );
                if label == "Cancel" {
                    for pressed in [true, false] {
                        frame(vec![
                            egui::Event::PointerMoved(bounds.center()),
                            egui::Event::PointerButton {
                                pos: bounds.center(),
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: Default::default(),
                            },
                        ]);
                    }
                }
            }
            assert!(setup.confirm_dependency.is_none());
        }
    }
}

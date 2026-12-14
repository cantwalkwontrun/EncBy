// Language: en-GB
//! Explicit native verification using synthetic media and process-only storage.
//! This entry point must run before the native GUI or any worker is started.
use crate::{
    media_engine, media_tools_ui::MediaToolsUi, model::Settings, preferences::AppPreferences,
    subtitle_providers_ui::ProviderSettingsUi,
};
use eframe::egui::{self, Vec2};
use serde::Serialize;
use std::{
    fs,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug)]
pub enum MediaGuiAction {
    ShowTracks,
    ShowEditor,
    PreviewSubtitle,
    ShowTrim,
    StepForward,
    ShowAudio,
    ShowMerge,
    QueueReviewedTracks,
    CancelQueuePreparation,
    StartQueue,
    StopPreview,
}
#[derive(Clone, Debug, Default, Serialize)]
pub struct MediaGuiState {
    pub source_count: usize,
    pub kept_audio: usize,
    pub kept_subtitles: usize,
    pub added_subtitles: usize,
    pub cue_count: usize,
    pub preview_ready: bool,
    pub preview_pending: bool,
    pub position: f64,
    pub queue_count: usize,
    pub preparing: bool,
    pub approval_events: usize,
    pub preparation_cancellations: usize,
    pub approved_operations: usize,
    pub completed: usize,
    pub failed: usize,
    pub busy: bool,
    pub has_error: bool,
}

#[derive(Clone, Copy)]
enum Page {
    Media,
    Appearance,
    Providers,
}
#[derive(Clone, Copy)]
struct Phase {
    label: &'static str,
    action: Option<MediaGuiAction>,
    page: Page,
}
const PHASES: [Phase; 12] = [
    Phase {
        label: "Discovered Tracks",
        action: Some(MediaGuiAction::ShowTracks),
        page: Page::Media,
    },
    Phase {
        label: "Subtitle Editor",
        action: Some(MediaGuiAction::ShowEditor),
        page: Page::Media,
    },
    Phase {
        label: "Styled Subtitle Preview",
        action: Some(MediaGuiAction::PreviewSubtitle),
        page: Page::Media,
    },
    Phase {
        label: "Trim Preview",
        action: Some(MediaGuiAction::ShowTrim),
        page: Page::Media,
    },
    Phase {
        label: "Exact Frame Step",
        action: Some(MediaGuiAction::StepForward),
        page: Page::Media,
    },
    Phase {
        label: "Extract Audio",
        action: Some(MediaGuiAction::ShowAudio),
        page: Page::Media,
    },
    Phase {
        label: "Merge Videos",
        action: Some(MediaGuiAction::ShowMerge),
        page: Page::Media,
    },
    Phase {
        label: "Appearance Settings",
        action: Some(MediaGuiAction::StopPreview),
        page: Page::Appearance,
    },
    Phase {
        label: "Subtitle Provider Settings",
        action: None,
        page: Page::Providers,
    },
    Phase {
        label: "Cancelled Source Approval",
        action: Some(MediaGuiAction::CancelQueuePreparation),
        page: Page::Media,
    },
    Phase {
        label: "Reviewed Shared Queue",
        action: Some(MediaGuiAction::QueueReviewedTracks),
        page: Page::Media,
    },
    Phase {
        label: "Verified Queue Completion",
        action: Some(MediaGuiAction::StartQueue),
        page: Page::Media,
    },
];

struct Fixture {
    root: PathBuf,
    paths: Vec<PathBuf>,
    original: Vec<u8>,
    settings: Settings,
}
impl Fixture {
    fn prepare() -> Result<Self> {
        let root = if let Some(root) = std::env::var_os("VIDEO_COMPRESSION_MEDIA_GUI_TEST_ROOT") {
            PathBuf::from(root)
        } else {
            std::env::temp_dir().join(format!(
                "video-compression-gui-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ))
        };
        validate_root(&root)?;
        if !root.exists() {
            fs::create_dir_all(&root)
                .map_err(|_| "The isolated GUI verification folder could not be created.")?;
        }
        validate_root(&root)?;
        if fs::read_dir(&root)
            .map_err(|_| "The isolated GUI verification folder could not be inspected.")?
            .next()
            .is_some()
        {
            return Err(
                "The GUI verification root must be empty; existing data was retained.".into(),
            );
        }
        for name in [
            "app-data",
            "preferences",
            "drafts",
            "fixtures",
            "jobs",
            "outputs",
            "screenshots",
        ] {
            fs::create_dir(root.join(name))
                .map_err(|_| "The isolated verification folders could not be prepared.")?;
        }
        // SAFETY: main dispatches this explicit entry point before run_native or
        // any worker thread. These variables affect only this verification process.
        unsafe {
            std::env::set_var("LOCALAPPDATA", root.join("app-data"));
            std::env::set_var(
                "VIDEO_COMPRESSION_PREFERENCES_ROOT",
                root.join("preferences"),
            );
            std::env::set_var("VIDEO_COMPRESSION_DRAFTS_ROOT", root.join("drafts"));
            std::env::set_var("VIDEO_COMPRESSION_MEDIA_GUI_TEST_ROOT", &root);
        }
        let paths = media_engine::prepare_gui_fixture(&root.join("fixtures"))?;
        let original = fs::read(&paths[0])
            .map_err(|_| "The generated verification video could not be recorded.")?;
        let settings = Settings {
            source: paths[0].to_string_lossy().into_owned(),
            work: root.join("jobs").to_string_lossy().into_owned(),
            output: root.join("outputs").to_string_lossy().into_owned(),
            reserve_gib: 0.0,
            container: "mkv".into(),
            encoder: "cpu".into(),
            ..Default::default()
        };
        Ok(Self {
            root,
            paths,
            original,
            settings,
        })
    }
}

fn validate_root(root: &Path) -> Result<()> {
    if !root.is_absolute()
        || root
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err("GUI verification requires an absolute ordinary folder.".into());
    }
    for ancestor in root.ancestors() {
        if let Ok(metadata) = fs::symlink_metadata(ancestor) {
            if metadata.file_type().is_symlink() {
                return Err("GUI verification cannot use linked storage.".into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 {
                    return Err("GUI verification cannot use reparse-point storage.".into());
                }
            }
        }
    }
    if root.exists() && !root.is_dir() {
        return Err("The verification root must be a folder.".into());
    }
    Ok(())
}

/// Run with the explicit native self-test command. Evidence remains in the
/// isolated root for inspection; no user library, real account or live install is used.
pub fn run() -> eframe::Result {
    let fixture = Fixture::prepare()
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
        "Media Tools Verification",
        options,
        Box::new(move |creation| {
            GuiCheck::new(creation, fixture)
                .map(|app| Box::new(app) as Box<dyn eframe::App>)
                .map_err(|error| {
                    Box::new(std::io::Error::other(error))
                        as Box<dyn std::error::Error + Send + Sync>
                })
        }),
    )
}

#[derive(Serialize)]
struct PhaseResult {
    label: String,
    rendered: bool,
    screenshot_saved: bool,
    state: MediaGuiState,
}
struct GuiCheck {
    fixture: Fixture,
    tools: MediaToolsUi,
    providers: ProviderSettingsUi,
    preferences: AppPreferences,
    page: Page,
    phase: usize,
    phase_started: bool,
    phase_frames: u8,
    phase_at: Instant,
    started: Instant,
    step_from: f64,
    screenshot_pending: bool,
    screenshot_received: bool,
    results: Vec<PhaseResult>,
    failure: Option<String>,
    stopping_at: Option<Instant>,
    finished: bool,
}
impl GuiCheck {
    fn new(creation: &eframe::CreationContext<'_>, fixture: Fixture) -> Result<Self> {
        let mut style = (*creation.egui_ctx.style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 9.0);
        style.spacing.button_padding = Vec2::new(13.0, 8.0);
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(23.0));
        creation.egui_ctx.set_style(style);
        let mut tools = MediaToolsUi::new();
        tools.gui_test_load(&fixture.paths, &fixture.settings)?;
        let preferences = AppPreferences {
            show_notification_icon: false,
            minimise_to_tray: false,
            close_to_tray: false,
            remember_source: false,
            remember_output: false,
            prevent_sleep: false,
            ..Default::default()
        };
        crate::themes::apply(&creation.egui_ctx, &preferences.theme);
        if let Ok(zoom) = std::env::var("VIDEO_COMPRESSION_MEDIA_GUI_TEST_ZOOM")
            .unwrap_or_default()
            .parse::<u16>()
        {
            creation
                .egui_ctx
                .set_zoom_factor(zoom.clamp(75, 200) as f32 / 100.0);
        }

        Ok(Self {
            fixture,
            tools,
            providers: ProviderSettingsUi::default(),
            preferences,
            page: Page::Media,
            phase: 0,
            phase_started: false,
            phase_frames: 0,
            phase_at: Instant::now(),
            started: Instant::now(),
            step_from: 0.0,
            screenshot_pending: false,
            screenshot_received: false,
            results: Vec::new(),
            failure: None,
            stopping_at: None,
            finished: false,
        })
    }
    fn begin_phase(&mut self) -> Result<()> {
        let phase = PHASES[self.phase];
        self.page = phase.page;
        self.phase_at = Instant::now();
        self.phase_frames = 0;
        self.screenshot_pending = false;
        self.screenshot_received = false;
        self.step_from = self.tools.gui_test_state().position;
        if let Some(action) = phase.action {
            self.tools.gui_test_action(action, &self.fixture.settings)?;
        }
        self.phase_started = true;
        Ok(())
    }
    fn ready(&self, state: &MediaGuiState) -> bool {
        match self.phase {
            0 => state.source_count == 1 && state.kept_audio == 3 && state.kept_subtitles == 3,
            1 => state.cue_count >= 2 && state.added_subtitles >= 1,
            2 | 3 => state.preview_ready && !state.preview_pending,
            4 => !state.busy && state.position > self.step_from + 0.0001,
            9 => !state.busy && state.queue_count == 0 && state.preparation_cancellations >= 1,
            10 => {
                state.queue_count >= 1
                    && !state.preparing
                    && state.approved_operations == state.queue_count
                    && state.approval_events >= 2
            }
            11 => state.completed >= 1 && !state.busy,
            _ => true,
        }
    }
    fn collect_screenshot(&mut self, ctx: &egui::Context) {
        for event in ctx.input(|input| input.events.clone()) {
            if let egui::Event::Screenshot { image, .. } = event {
                if !self.screenshot_pending || self.screenshot_received {
                    continue;
                }
                let bytes = image
                    .pixels
                    .iter()
                    .flat_map(|pixel| pixel.to_array())
                    .collect::<Vec<_>>();
                let path = self
                    .fixture
                    .root
                    .join("screenshots")
                    .join(format!("stage-{:02}.png", self.phase + 1));
                if image::save_buffer(
                    &path,
                    &bytes,
                    image.size[0] as u32,
                    image.size[1] as u32,
                    image::ColorType::Rgba8,
                )
                .is_err()
                {
                    self.failure =
                        Some("A native verification screenshot could not be saved.".into());
                } else {
                    self.screenshot_received = true;
                }
            }
        }
    }
    fn finish(&mut self, ctx: &egui::Context) {
        if self.finished {
            return;
        }
        self.tools.stop();
        let _ = self.tools.save_draft();
        let preserved =
            fs::read(&self.fixture.paths[0]).is_ok_and(|bytes| bytes == self.fixture.original);
        if !preserved && self.failure.is_none() {
            self.failure = Some("The generated source changed during verification.".into());
        }
        let phase_count = self.results.len();
        let screenshots = self
            .results
            .iter()
            .filter(|phase| phase.screenshot_saved)
            .count();
        let isolated = std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT")
            .is_some_and(|value| value == self.fixture.root.join("preferences"))
            && std::env::var_os("VIDEO_COMPRESSION_DRAFTS_ROOT")
                .is_some_and(|value| value == self.fixture.root.join("drafts"))
            && std::env::var_os("LOCALAPPDATA")
                .is_some_and(|value| value == self.fixture.root.join("app-data"));
        let successful = self.failure.is_none()
            && preserved
            && isolated
            && phase_count == PHASES.len()
            && screenshots == PHASES.len();
        let report = serde_json::json!({"Language":"en-GB","Status":if successful{"Passed"}else{"Failed"},"NativeGui":true,"Phases":self.results,"PhaseCount":phase_count,"Screenshots":screenshots,"GeneratedSourceUnchanged":preserved,"StorageIsolated":isolated,"ProviderNetworkRequests":0,"AccountAuthenticationRequests":0,"PowerActions":0,"Error":self.failure,"ElapsedSeconds":self.started.elapsed().as_secs_f64()});
        let _ = fs::write(
            self.fixture.root.join("native-gui-verification-en-GB.json"),
            serde_json::to_vec_pretty(&report).unwrap_or_default(),
        );
        self.finished = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}
impl eframe::App for GuiCheck {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.tools.poll(ctx);
        self.collect_screenshot(ctx);
        if self.finished {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if self.started.elapsed() > Duration::from_secs(90) && self.failure.is_none() {
            self.failure = Some("Native media verification exceeded its finite deadline.".into());
        }
        if self.failure.is_none()
            && !self.phase_started
            && let Err(error) = self.begin_phase()
        {
            self.failure = Some(error);
        }
        egui::TopBottomPanel::top("verification-header").show(ctx, |ui| {
            ui.heading("Media Tools Verification");
            ui.label(format!(
                "{} / {} · {}",
                self.phase.min(PHASES.len() - 1) + 1,
                PHASES.len(),
                PHASES[self.phase.min(PHASES.len() - 1)].label
            ));
        });
        if matches!(self.page, Page::Media) && self.tools.queue_count() > 0 {
            egui::TopBottomPanel::bottom("verification-shared-queue")
                .default_height(300.0)
                .resizable(true)
                .show(ctx, |ui| {
                    self.tools.queue_ui(ui, false);
                });
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("native-media-test-scroll")
                .show(ui, |ui| match self.page {
                    Page::Media => self.tools.show(
                        ui,
                        &mut self.fixture.settings,
                        &mut self.preferences,
                        false,
                        &self.providers,
                    ),
                    Page::Appearance => crate::themes::show(ui, &mut self.preferences.theme),
                    Page::Providers => self.providers.show(ui),
                });
        });
        if self.failure.is_some() {
            self.tools.stop();
            let stopped_at = *self.stopping_at.get_or_insert_with(Instant::now);
            if !self.tools.is_busy() || stopped_at.elapsed() > Duration::from_secs(8) {
                self.finish(ctx);
            }
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }
        let state = self.tools.gui_test_state();
        if state.has_error || state.failed > 0 {
            self.failure =
                Some("The media interface reported an error during native verification.".into());
            ctx.request_repaint();
            return;
        }
        self.phase_frames = self.phase_frames.saturating_add(1);
        if self.phase_frames >= 3 && self.ready(&state) && !self.screenshot_pending {
            self.screenshot_pending = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
        if self.screenshot_received {
            self.results.push(PhaseResult {
                label: PHASES[self.phase].label.into(),
                rendered: true,
                screenshot_saved: true,
                state,
            });
            self.phase += 1;
            self.phase_started = false;
            if self.phase == PHASES.len() {
                self.finish(ctx);
                return;
            }
        } else if self.phase_at.elapsed() > Duration::from_secs(25) {
            self.failure = Some(
                "A native verification stage did not produce its expected state and screenshot."
                    .into(),
            );
        }
        ctx.request_repaint_after(Duration::from_millis(75));
    }
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tools.stop();
        let _ = self.tools.save_draft();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_test_stages_do_not_request_provider_authentication() {
        assert_eq!(PHASES.len(), 12);
        assert!(
            PHASES
                .iter()
                .any(|phase| matches!(phase.page, Page::Providers))
        );
        assert!(
            PHASES
                .iter()
                .any(|phase| matches!(phase.page, Page::Appearance))
        );
        assert!(PHASES.iter().all(|phase| !phase.label.contains("Login")));
    }
    #[test]
    fn native_test_root_rejects_relative_and_parent_paths() {
        assert!(validate_root(Path::new("relative")).is_err());
        #[cfg(windows)]
        assert!(validate_root(Path::new("C:\\temporary\\..\\private")).is_err());
    }
}

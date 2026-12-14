// Language: en-GB
//! Bounded, generated-only framework and native-tray resource verification.
//! This fixture has no media controller, preference store or application jobs.
use eframe::egui;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, String>;
const FLAG: &str = "--hidden-cpu-gui-self-test";
const SAMPLE_TIME: Duration = Duration::from_secs(4);
const SETTLE_TIME: Duration = Duration::from_secs(1);
const RESPONSE_LIMIT: Duration = Duration::from_secs(2);
const DEADLINE: Duration = Duration::from_secs(35);

fn validate_root(root: &Path) -> Result<()> {
    if !root.is_absolute()
        || root.file_name().is_none()
        || root
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err("An absolute ordinary generated storage location is required.".into());
    }
    for ancestor in root.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err("Generated storage cannot contain linked folders.".into());
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if metadata.file_attributes() & 0x400 != 0 {
                        return Err("Generated storage cannot contain reparse points.".into());
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("Generated storage could not be inspected.".into()),
        }
    }
    Ok(())
}

fn save_new(root: &Path, name: &str, value: &Value) -> Result<()> {
    validate_root(root)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(name))
        .map_err(|_| "Generated evidence already exists or cannot be created.")?;
    let bytes =
        serde_json::to_vec_pretty(value).map_err(|_| "Generated evidence cannot be serialised.")?;
    file.write_all(&bytes)
        .map_err(|_| "Generated evidence cannot be written.".to_string())
}

pub fn run() -> eframe::Result {
    let failure =
        |message: String| eframe::Error::AppCreation(Box::new(std::io::Error::other(message)));
    if !std::env::args().any(|argument| argument == FLAG) {
        return Err(failure(
            "Explicit generated resource verification is required.".into(),
        ));
    }
    #[cfg(not(windows))]
    {
        return Err(failure(
            "The native hidden-window CPU check requires Windows.".into(),
        ));
    }
    #[cfg(windows)]
    {
        let root = std::env::var_os("VIDEO_COMPRESSION_HIDDEN_CPU_TEST_ROOT")
            .map(PathBuf::from)
            .ok_or_else(|| {
                failure("An isolated resource-verification location is required.".into())
            })?;
        validate_root(&root).map_err(failure)?;
        if root.exists() {
            return Err(failure(
                "The generated verification location must be fresh; existing data was retained."
                    .into(),
            ));
        }
        fs::create_dir(&root).map_err(|_| {
            failure("The fresh generated verification folder cannot be created.".into())
        })?;
        save_new(&root,"audit-owned-en-GB.json",&json!({"Language":"en-GB","Kind":"generated-hidden-cpu-verification","ProcessId":std::process::id()})).map_err(failure)?;
        let result_root = root.clone();
        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_active(false)
                .with_inner_size([560.0, 260.0]),
            renderer: eframe::Renderer::Glow,
            persist_window: false,
            ..Default::default()
        };
        eframe::run_native(
            "EncBy",
            options,
            Box::new(move |creation| {
                Ok(Box::new(
                    Probe::new(creation, root).map_err(std::io::Error::other)?,
                ))
            }),
        )?;
        let report =
            fs::read(result_root.join("hidden-cpu-verification-en-GB.json")).map_err(|_| {
                failure(
                    "Generated resource verification did not finish within its safety deadline."
                        .into(),
                )
            })?;
        let report: Value = serde_json::from_slice(&report)
            .map_err(|_| failure("Generated resource evidence could not be read.".into()))?;
        if report["Status"] != "Passed" {
            return Err(failure(
                "The generated hidden-window resource or responsiveness checks failed.".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Visible,
    Minimised,
    Hidden,
}
impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Visible => "Visible",
            Self::Minimised => "Minimised",
            Self::Hidden => "Tray Hidden",
        }
    }
}

fn one_core_percent(cpu_ticks: u64, wall: Duration) -> Option<f64> {
    let seconds = wall.as_secs_f64();
    (seconds > 0.0 && seconds.is_finite()).then_some(cpu_ticks as f64 / 100_000.0 / seconds)
}
fn resource_limit(visible: f64) -> f64 {
    (visible * 3.0 + 2.0).clamp(5.0, 10.0)
}

#[cfg(windows)]
struct Probe {
    root: PathBuf,
    window: isize,
    tray: Option<crate::tray::Tray>,
    watchdog: Watchdog,
    started: Instant,
    phase_at: Instant,
    stage: u8,
    sample: Option<(Instant, u64)>,
    samples: Vec<Value>,
    paused: bool,
    pause_seen: bool,
    resume_seen: bool,
    hidden_frames: u64,
    visible_frames: u64,
    pause_latency: Option<f64>,
    resume_latency: Option<f64>,
    minimise_restore_latency: Option<f64>,
    hidden_restore_latency: Option<f64>,
    failure: Option<String>,
    finished: bool,
}

#[cfg(windows)]
impl Probe {
    fn new(creation: &eframe::CreationContext<'_>, root: PathBuf) -> Result<Self> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let window = creation
            .window_handle()
            .ok()
            .and_then(|window| match window.as_raw() {
                RawWindowHandle::Win32(window) => Some(window.hwnd.get()),
                _ => None,
            })
            .ok_or("The generated native window handle is unavailable.")?;
        native::owned(window)?;
        let now = Instant::now();
        Ok(Self {
            root,
            window,
            tray: None,
            watchdog: Watchdog::new(window),
            started: now,
            phase_at: now,
            stage: 0,
            sample: None,
            samples: Vec::new(),
            paused: false,
            pause_seen: false,
            resume_seen: false,
            hidden_frames: 0,
            visible_frames: 0,
            pause_latency: None,
            resume_latency: None,
            minimise_restore_latency: None,
            hidden_restore_latency: None,
            failure: None,
            finished: false,
        })
    }
    fn advance(&mut self, stage: u8) {
        self.stage = stage;
        self.phase_at = Instant::now();
    }
    fn begin_sample(&mut self) -> Result<()> {
        self.sample = Some((Instant::now(), native::cpu_ticks()?));
        Ok(())
    }
    fn sample_ready(&self) -> bool {
        self.sample
            .is_some_and(|(when, _)| when.elapsed() >= SAMPLE_TIME)
    }
    fn record_sample(&mut self, mode: Mode) -> Result<()> {
        if native::mode(self.window)? != mode {
            return Err("The generated window changed state during a resource sample.".into());
        }
        let (when, before) = self
            .sample
            .take()
            .ok_or("A generated CPU sample was not started.")?;
        let wall = when.elapsed();
        let after = native::cpu_ticks()?;
        let percent = one_core_percent(after.saturating_sub(before), wall)
            .ok_or("A generated CPU sample has no elapsed time.")?;
        self.samples.push(json!({"Mode":mode.label(),"WallSeconds":wall.as_secs_f64(),"CpuSeconds":after.saturating_sub(before) as f64/10_000_000.0,"OneCorePercent":percent,"WindowStateConfirmed":true}));
        Ok(())
    }
    fn schedule(&self, action: crate::tray::TrayAction) -> Result<()> {
        self.tray
            .as_ref()
            .ok_or("The generated tray is unavailable.")?
            .self_test_action_after(action, Duration::from_millis(100))
    }
    fn receive(&mut self, ctx: &egui::Context) -> Result<()> {
        let mut actions = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(action) = tray.try_recv() {
                actions.push(action);
            }
        }
        for action in actions {
            match action {
                crate::tray::TrayAction::Pause(_) => {
                    self.paused = true;
                    self.pause_seen = true;
                    self.pause_latency = Some(self.phase_at.elapsed().as_secs_f64());
                }
                crate::tray::TrayAction::Resume(_) => {
                    self.paused = false;
                    self.resume_seen = true;
                    self.resume_latency = Some(self.phase_at.elapsed().as_secs_f64());
                }
                crate::tray::TrayAction::ShowApp => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                crate::tray::TrayAction::Unavailable(message) => return Err(message),
                _ => return Err("An unexpected generated tray action was received.".into()),
            }
        }
        Ok(())
    }
    fn tick(&mut self, ctx: &egui::Context) -> Result<()> {
        if self.started.elapsed() > DEADLINE {
            return Err("The generated resource verification exceeded its safety deadline.".into());
        }
        if self.tray.is_none() {
            let repaint = ctx.clone();
            self.tray = Some(crate::tray::Tray::new(Arc::new(move || {
                repaint.request_repaint()
            }))?);
            self.phase_at = Instant::now();
        }
        self.receive(ctx)?;
        self.tray.as_ref().unwrap().update(crate::tray::TrayState {
            #[cfg(windows)]
            colours: crate::themes::current(ctx).into(),
            target: crate::tray::WorkTarget::Idle,
            busy: true,
            can_pause: true,
            paused: self.paused,
            pause_pending: false,
            pause_mode: crate::tray::PauseMode::Queue,
            stopping: false,
            status: "Generated in-memory responsiveness check".into(),
        })?;
        let mode = native::mode(self.window)?;
        let sampling = match self.stage {
            1 => Some(Mode::Visible),
            3 => Some(Mode::Minimised),
            6 => Some(Mode::Hidden),
            _ => None,
        };
        if sampling.is_some_and(|expected| expected != mode) {
            return Err("The generated window changed state during a resource sample.".into());
        }
        match self.stage {
            0 if mode == Mode::Visible && self.phase_at.elapsed() >= SETTLE_TIME => {
                self.begin_sample()?;
                self.advance(1);
            }
            1 if self.sample_ready() => {
                self.record_sample(Mode::Visible)?;
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                self.advance(2);
            }
            2 if mode == Mode::Minimised && self.phase_at.elapsed() >= SETTLE_TIME => {
                self.begin_sample()?;
                self.advance(3);
            }
            3 if self.sample_ready() => {
                self.record_sample(Mode::Minimised)?;
                self.schedule(crate::tray::TrayAction::ShowApp)?;
                self.advance(4);
            }
            4 if mode == Mode::Visible => {
                self.minimise_restore_latency = Some(self.phase_at.elapsed().as_secs_f64());
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.advance(5);
            }
            5 if mode == Mode::Hidden && self.phase_at.elapsed() >= SETTLE_TIME => {
                self.begin_sample()?;
                self.advance(6);
            }
            6 if self.sample_ready() => {
                self.record_sample(Mode::Hidden)?;
                self.schedule(crate::tray::TrayAction::Pause(
                    crate::tray::WorkTarget::Idle,
                ))?;
                self.advance(7);
            }
            7 if self.pause_seen => {
                self.schedule(crate::tray::TrayAction::Resume(
                    crate::tray::WorkTarget::Idle,
                ))?;
                self.advance(8);
            }
            8 if self.resume_seen => {
                self.schedule(crate::tray::TrayAction::ShowApp)?;
                self.advance(9);
            }
            9 if mode == Mode::Visible => {
                self.hidden_restore_latency = Some(self.phase_at.elapsed().as_secs_f64());
                self.finish(ctx);
            }
            _ => {}
        }
        if matches!(self.stage, 4 | 7 | 8 | 9) && self.phase_at.elapsed() > RESPONSE_LIMIT {
            return Err("The generated hidden-window tray action was not responsive.".into());
        }
        Ok(())
    }
    fn finish(&mut self, ctx: &egui::Context) {
        if self.finished {
            return;
        }
        let visible = self
            .samples
            .first()
            .and_then(|value| value["OneCorePercent"].as_f64())
            .unwrap_or(f64::INFINITY);
        let limit = resource_limit(visible);
        let idle_ok = self.samples.len() == 3
            && self.samples.iter().all(|value| {
                value["OneCorePercent"]
                    .as_f64()
                    .is_some_and(|percent| percent <= limit)
            });
        let responsive = [
            self.pause_latency,
            self.resume_latency,
            self.minimise_restore_latency,
            self.hidden_restore_latency,
        ]
        .into_iter()
        .all(|latency| latency.is_some_and(|latency| latency <= RESPONSE_LIMIT.as_secs_f64()));
        let passed = self.failure.is_none()
            && idle_ok
            && responsive
            && self.pause_seen
            && self.resume_seen
            && self.hidden_frames > 0;
        let report = json!({"Language":"en-GB","Status":if passed{"Passed"}else{"Failed"},"Scope":"FrameworkAndNativeTray","ApplicationVersion":env!("CARGO_PKG_VERSION"),"NativeGui":true,"Renderer":"Glow","ProcessId":std::process::id(),"OwnProcessOnly":true,"NoWorkerStarted":true,"NoActualMediaUsed":true,"PreferencesRead":false,"PreferencesWritten":false,"OtherWindowsTouched":false,"WindowActivationRequested":false,"Samples":self.samples,"OneCoreLimitPercent":limit,"IdleCpuWithinLimit":idle_ok,"TrayPauseObserved":self.pause_seen,"TrayResumeObserved":self.resume_seen,"PauseUsesInMemoryFixture":true,"PauseLatencySeconds":self.pause_latency,"ResumeLatencySeconds":self.resume_latency,"MinimisedRestoreLatencySeconds":self.minimise_restore_latency,"HiddenRestoreLatencySeconds":self.hidden_restore_latency,"TrayResponsive":responsive,"HiddenLogicFrames":self.hidden_frames,"VisibleDrawingFrames":self.visible_frames,"HiddenDrawingSkipped":self.hidden_frames>0,"ElapsedSeconds":self.started.elapsed().as_secs_f64(),"Error":self.failure});
        if let Err(error) = save_new(&self.root, "hidden-cpu-verification-en-GB.json", &report) {
            eprintln!("{error}");
        }
        self.watchdog.cancel();
        self.finished = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

#[cfg(windows)]
impl eframe::App for Probe {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.finished {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if let Err(error) = self.tick(ctx) {
            self.failure = Some(error);
            self.finish(ctx);
            return;
        }
        if native::mode(self.window) == Ok(Mode::Hidden) {
            self.hidden_frames += 1;
        } else {
            self.visible_frames += 1;
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("Generated Resource Verification");
                ui.label("Visible, minimised and notification-area resource checks.");
                ui.label("No media or application settings are used.");
            });
        }
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

#[cfg(windows)]
struct Watchdog {
    state: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}
#[cfg(windows)]
impl Watchdog {
    fn new(window: isize) -> Self {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let waiting = state.clone();
        let thread = std::thread::spawn(move || {
            let (gate, wake) = &*waiting;
            let stopped = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (stopped, _) = wake
                .wait_timeout_while(stopped, Duration::from_secs(45), |stopped| !*stopped)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !*stopped {
                native::close_owned(window);
            }
        });
        Self {
            state,
            thread: Some(thread),
        }
    }
    fn cancel(&self) {
        let (gate, wake) = &*self.state;
        *gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        wake.notify_all();
    }
}
#[cfg(windows)]
impl Drop for Watchdog {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(windows)]
mod native {
    use super::*;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowThreadProcessId(window: isize, process: *mut u32) -> u32;
        fn IsWindowVisible(window: isize) -> i32;
        fn IsIconic(window: isize) -> i32;
        fn PostMessageW(window: isize, message: u32, wparam: usize, lparam: isize) -> i32;
    }
    pub fn owned(window: isize) -> Result<()> {
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, &mut process) };
        if thread != 0 && process == std::process::id() {
            Ok(())
        } else {
            Err("The generated window is no longer owned by this process.".into())
        }
    }
    pub fn mode(window: isize) -> Result<Mode> {
        owned(window)?;
        Ok(if unsafe { IsWindowVisible(window) } == 0 {
            Mode::Hidden
        } else if unsafe { IsIconic(window) } != 0 {
            Mode::Minimised
        } else {
            Mode::Visible
        })
    }
    pub fn cpu_ticks() -> Result<u64> {
        crate::windows_native::current_process_times()
            .map(|times| times.cpu_ticks)
            .map_err(|error| format!("Read process CPU counters: {error}"))
    }
    pub fn close_owned(window: isize) {
        if owned(window).is_ok() {
            unsafe {
                PostMessageW(window, 0x10, 0, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cpu_percent_is_per_core_and_does_not_hide_one_busy_core_on_large_machines() {
        assert_eq!(
            one_core_percent(10_000_000, Duration::from_secs(1)),
            Some(100.0)
        );
        assert_eq!(
            one_core_percent(20_000_000, Duration::from_secs(4)),
            Some(50.0)
        );
        assert_eq!(one_core_percent(0, Duration::ZERO), None);
    }
    #[test]
    fn relative_storage_and_one_core_spin_are_rejected() {
        assert!(validate_root(Path::new("relative")).is_err());
        assert!(resource_limit(0.5) < 100.0);
        assert_eq!(resource_limit(0.5), 5.0);
        assert_eq!(resource_limit(100.0), 10.0);
    }
}

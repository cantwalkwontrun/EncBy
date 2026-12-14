// Language: en-GB
use crate::themes::Checkbox;
use crate::{
    media_engine::{self as engine, MediaEvent},
    model::Settings,
    watch_folders::{
        PendingItem, PendingState, ScriptKind, WatchMode, WatchProfile, WatchScanner, WatchStore,
    },
};
use eframe::egui::{self, RichText};
use std::{
    collections::{HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchTab {
    Profiles,
    Queue,
    Scripts,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueFilter {
    Pending,
    Finished,
    All,
}

impl QueueFilter {
    fn includes(self, state: PendingState) -> bool {
        let finished = matches!(state, PendingState::Complete | PendingState::Skipped);
        match self {
            Self::Pending => !finished,
            Self::Finished => finished,
            Self::All => true,
        }
    }

    fn selected_actions(
        self,
        pending: &[PendingItem],
        checked: &HashSet<String>,
    ) -> (Vec<String>, Vec<String>) {
        let mut actionable = Vec::new();
        let mut failed = Vec::new();
        for item in pending {
            if self.includes(item.state) && can_select(item.state) && checked.contains(&item.id) {
                actionable.push(item.id.clone());
                if item.state == PendingState::Failed {
                    failed.push(item.id.clone());
                }
            }
        }
        (actionable, failed)
    }
}

fn can_select(state: PendingState) -> bool {
    matches!(
        state,
        PendingState::Review | PendingState::Ready | PendingState::Failed
    )
}
enum PreparationEvent {
    Progress { bytes: u64, total: u64 },
    Finished(String, bool, Result<Box<engine::JobSpec>, String>),
}
fn finish_preparation(
    id: String,
    automatic: bool,
    sender: mpsc::SyncSender<PreparationEvent>,
    done: Arc<AtomicBool>,
    prepare: impl FnOnce(&mpsc::SyncSender<PreparationEvent>) -> Result<engine::JobSpec, String>,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(&sender)))
        .unwrap_or_else(|_| {
            Err(
                "Watched-video preparation stopped unexpectedly. Review this item before retrying."
                    .into(),
            )
        });
    done.store(true, Ordering::Release);
    let _ = sender.send(PreparationEvent::Finished(
        id,
        automatic,
        result.map(Box::new),
    ));
}

struct ApprovalTask {
    receiver: Receiver<Vec<crate::watch_folders::ApprovalCheck>>,
    cancelled: Arc<AtomicBool>,
}

// Only one worker may publish a watch-store update at a time. The UI keeps
// reading the previous snapshot until the worker acknowledges the write.
type Commit = Box<dyn FnOnce(&mut WatchFoldersUi) + Send>;
type Write = Box<dyn FnOnce(Arc<WatchStore>) -> Commit + Send>;

// A Weak key does not hold the snapshot alive. Replacing it or editing via
// Arc::make_mut invalidates the key even when the row count stays unchanged.
struct WatchOrder {
    snapshot: std::sync::Weak<WatchStore>,
    sort: Option<(usize, bool)>,
    filter: QueueFilter,
    selected: HashSet<String>,
    indices: Vec<usize>,
}

pub struct WatchFoldersUi {
    loading: Option<Receiver<Result<WatchStore, String>>>,
    store: Arc<WatchStore>,
    writer: Option<Receiver<Commit>>,
    writes: VecDeque<Write>,
    writing_queue: bool,
    prepared: Option<(String, bool, engine::JobSpec)>,
    work_generation: u64,
    persistence: bool,
    tab: WatchTab,
    selected_profile: Option<String>,
    draft: WatchProfile,
    draft_dirty: bool,
    save_failed: bool,
    suspend_scans: bool,
    selected_items: HashSet<String>,
    queue_filter: QueueFilter,
    order: Option<WatchOrder>,
    queue_table: crate::ui_table::TableState,
    inspected_item: Option<String>,
    scanner: WatchScanner,
    next_scan: Instant,
    monitoring_paused: bool,
    controller: engine::Controller,
    approvals: Option<ApprovalTask>,
    open_output: crate::open_actions::OpenTask,
    preparation: Option<Receiver<PreparationEvent>>,
    preparation_cancel: Option<Arc<AtomicBool>>,
    preparation_done: Option<Arc<AtomicBool>>,
    preparation_item: Option<(String, bool)>,
    active: Option<String>,
    active_automatic: bool,
    manual_queue: VecDeque<String>,
    paused: bool,
    stopped: bool,
    fraction: f32,
    measured: bool,
    eta: Option<f64>,
    stage: String,
    completion: Option<bool>,
    run_completed: usize,
    run_failed: usize,
    error: Option<String>,
    notice: Option<String>,
    export_task: Option<Receiver<Result<(ScriptKind, PathBuf), String>>>,
    exported: Option<(ScriptKind, PathBuf)>,
    script_profile: Option<String>,
    delete_profile: bool,
    reset_history: Option<String>,
}

impl WatchFoldersUi {
    pub fn new(allow_persistence: bool) -> Self {
        let mut loading = None;
        let mut error = None;
        if allow_persistence {
            let (tx, rx) = mpsc::sync_channel(1);
            match std::thread::Builder::new()
                .name("watch-initial-load".into())
                .spawn(move || {
                    let _ = tx.send(WatchStore::load_gui_default());
                }) {
                Ok(_) => loading = Some(rx),
                Err(err) => error = Some(format!("Could not load watch folders. {err}")),
            }
        }
        Self {
            loading,
            store: Arc::new(WatchStore::default()),
            writer: None,
            writes: VecDeque::new(),
            writing_queue: false,
            prepared: None,
            work_generation: 0,
            persistence: false,
            tab: WatchTab::Profiles,
            selected_profile: None,
            draft: WatchProfile::default(),
            draft_dirty: false,
            save_failed: false,
            suspend_scans: false,
            selected_items: HashSet::new(),
            queue_filter: QueueFilter::Pending,
            order: None,
            queue_table: Default::default(),
            inspected_item: None,
            scanner: WatchScanner::default(),
            next_scan: Instant::now(),
            monitoring_paused: false,
            controller: engine::Controller::default(),
            approvals: None,
            open_output: Default::default(),
            preparation: None,
            preparation_cancel: None,
            preparation_done: None,
            preparation_item: None,
            active: None,
            active_automatic: false,
            manual_queue: VecDeque::new(),
            paused: false,
            stopped: false,
            fraction: 0.0,
            measured: false,
            eta: None,
            stage: String::new(),
            completion: None,
            run_completed: 0,
            run_failed: 0,
            error,
            notice: None,
            export_task: None,
            exported: None,
            script_profile: None,
            delete_profile: false,
            reset_history: None,
        }
    }

    pub(crate) fn work_generation(&self) -> u64 {
        self.work_generation
    }

    pub(crate) fn saving(&self) -> bool {
        self.writer.is_some() || !self.writes.is_empty()
    }

    fn write<T: Send + 'static>(
        &mut self,
        edit: impl FnOnce(&mut WatchStore) -> Result<T, String> + Send + 'static,
        finish: impl FnOnce(&mut Self, Result<T, String>) + Send + 'static,
    ) {
        self.writes.push_back(Box::new(move |mut store| {
            let result = edit(Arc::make_mut(&mut store));
            Box::new(move |ui| {
                if result.is_err() {
                    ui.save_failed = true;
                }
                if result.is_ok() {
                    ui.store = store;
                }
                finish(ui, result);
            })
        }));
        self.start_writer();
    }

    fn start_writer(&mut self) {
        if self.writer.is_some() {
            return;
        }
        let Some(write) = self.writes.pop_front() else {
            return;
        };
        let snapshot = self.store.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        match std::thread::Builder::new()
            .name("watch-store".into())
            .spawn(move || {
                let _ = tx.send(write(snapshot));
            }) {
            Ok(_) => self.writer = Some(rx),
            Err(error) => {
                self.writer_error(format!("Could not start the watch folder writer. {error}"))
            }
        }
    }

    fn writer_error(&mut self, message: String) {
        self.save_failed = true;
        self.writing_queue = false;
        self.writes.clear();
        // The worker could have stopped after publishing the new state.
        // Never overwrite it with the previous in-memory snapshot.
        self.persistence = false;
        self.manual_queue.clear();
        self.prepared = None;
        self.preparation_item = None;
        self.stop();
        self.scanner.invalidate();
        self.approvals = None;
        self.preparation = None;
        self.preparation_cancel = None;
        self.preparation_done = None;
        self.active = None;
        self.error = Some(message);
    }

    fn poll_writer(&mut self) {
        let Some(rx) = &self.writer else {
            return;
        };
        match rx.try_recv() {
            Ok(commit) => {
                self.writer = None;
                commit(self);
                self.start_writer();
                if !self.saving() {
                    self.writing_queue = false;
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.writer = None;
                self.writer_error("The watch folder writer stopped unexpectedly. Reopen the app to reload the queue.".into());
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    pub fn is_busy(&self) -> bool {
        self.queue_active() || self.scanner.is_busy() || self.saving() || self.export_task.is_some()
    }
    pub fn modal_pending(&self) -> bool {
        self.reset_history.is_some()
    }
    pub fn queue_active(&self) -> bool {
        self.controller.is_busy()
            || self.writing_queue
            || self.prepared.is_some()
            || self.preparation.is_some()
            || self.approvals.is_some()
            || !self.manual_queue.is_empty()
    }
    pub fn keep_awake(&self) -> bool {
        (self.controller.is_busy() && !self.paused)
            || (self.preparation.is_some()
                && !self
                    .preparation_done
                    .as_ref()
                    .is_some_and(|done| done.load(Ordering::Acquire)))
    }
    pub fn queue_paused(&self) -> bool {
        self.paused
    }
    pub fn status(&self) -> String {
        self.stage.clone()
    }
    pub fn queue_status(&self) -> String {
        self.status()
    }
    pub fn take_completion(&mut self) -> Option<bool> {
        self.completion.take()
    }
    #[cfg(test)]
    pub fn subtab_index(&self) -> usize {
        match self.tab {
            WatchTab::Profiles => 0,
            WatchTab::Queue => 1,
            WatchTab::Scripts => 2,
        }
    }
    pub fn select_subtab(&mut self, index: usize) {
        self.tab = match index {
            0 => WatchTab::Profiles,
            1 => WatchTab::Queue,
            2 => WatchTab::Scripts,
            _ => return,
        };
    }
    pub(crate) fn gui_test_load(&mut self, root: &Path) {
        self.stop();
        self.persistence = false;
        self.loading = None;
        self.store = Arc::new(WatchStore::open_at(root).unwrap_or_default());
        if self.store.profiles.is_empty() {
            let profile = WatchProfile {
                name: "Completed Downloads".into(),
                source: root.join("source"),
                output: root.join("output"),
                work_root: root.join("storage"),
                ..Default::default()
            };
            Arc::make_mut(&mut self.store).profiles.push(profile);
        }
        for profile in &mut Arc::make_mut(&mut self.store).profiles {
            profile.enabled = false;
        }
        self.draft = self.store.profiles[0].clone();
        self.selected_profile = Some(self.draft.id.clone());
        self.script_profile = self.selected_profile.clone();
        self.draft_dirty = false;
    }
    pub fn pause_queue(&mut self) {
        self.controller.pause();
        self.paused = true;
        self.scanner.stop();
    }
    pub fn resume_queue(&mut self) {
        self.controller.resume();
        self.paused = false;
        self.stopped = false;
        self.next_scan = Instant::now();
    }
    fn reset_progress(&mut self) {
        self.fraction = 0.0;
        self.eta = None;
        self.measured = false;
    }
    pub fn stop(&mut self) {
        self.reset_progress();
        if let Some(task) = &self.approvals {
            task.cancelled.store(true, Ordering::Release);
        }
        if let Some(cancel) = &self.preparation_cancel {
            cancel.store(true, Ordering::Release);
        }
        self.monitoring_paused = true;
        self.stopped = true;
        self.scanner.stop();
        self.controller.stop();
        if let Some((id, false)) = &self.preparation_item {
            self.manual_queue.push_back(id.clone());
        }
        self.hold_waiting();
        if let Some((id, _, _)) = self.prepared.take() {
            self.record(move |store| store.mark_stopped(&id));
        }
        self.paused = false;
        self.run_completed = 0;
        self.run_failed = 0;
        self.completion = None;
    }

    fn check_selected(&mut self, ids: Vec<String>) {
        self.reset_progress();
        let store = self.store.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancelled.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("watched-approval".into())
            .spawn(move || {
                let _ = sender.send(store.check_approvals(&ids, &worker_cancel));
            });
        match worker {
            Ok(_) => {
                self.work_generation = self.work_generation.wrapping_add(1);
                self.stopped = false;
                self.approvals = Some(ApprovalTask {
                    receiver,
                    cancelled,
                });
                self.stage = "Checking selected videos".into();
            }
            Err(error) => self.error = Some(format!("Could not start source checks: {error}")),
        }
    }

    fn record(
        &mut self,
        edit: impl FnOnce(&mut WatchStore) -> Result<(), String> + Send + 'static,
    ) {
        self.writing_queue = true;
        self.write(edit, |ui, result| {
            if let Err(error) = result {
                ui.storage_error(error);
            }
        });
    }

    fn hold_waiting(&mut self) {
        if !self.manual_queue.is_empty() {
            let ids: Vec<_> = self.manual_queue.drain(..).collect();
            self.record(move |store| store.hold_waiting_approvals(&ids));
        }
    }

    fn queue_failed(&mut self, message: String) {
        self.monitoring_paused = true;
        self.stopped = true;
        self.hold_waiting();
        self.run_completed = 0;
        self.run_failed = 0;
        self.error = Some(message);
    }

    fn poll_export(&mut self, ctx: &egui::Context) {
        let Some(task) = &self.export_task else {
            return;
        };
        match task.try_recv() {
            Ok(Ok(result)) => {
                self.exported = Some(result);
                self.notice = Some("Script exported".into());
            }
            Ok(Err(error)) => {
                self.error = Some(error);
                self.notice = None;
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(TryRecvError::Disconnected) => {
                self.error = Some("Script export was interrupted.".into());
                self.notice = None;
            }
        }
        self.export_task = None;
    }
    pub fn poll(&mut self, ctx: &egui::Context, _settings: &Settings, externally_blocked: bool) {
        self.poll_export(ctx);
        if let Some(rx) = &self.loading {
            match rx.try_recv() {
                Ok(Ok(store)) => {
                    self.store = Arc::new(store);
                    self.persistence = true;
                }
                Ok(Err(err)) => self.error = Some(err),
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    self.error = Some(
                        "Watch folder checks were interrupted. Automatic processing is disabled."
                            .into(),
                    )
                }
            }
            self.loading = None;
        }
        self.poll_writer();
        if self.saving() {
            ctx.request_repaint_after(Duration::from_millis(30));
            return;
        }
        if !self.persistence && self.controller.is_busy() {
            // A writer failure cancels the controller. Drain its terminal
            // events even when new work and saving have been disabled.
            let _ = self.controller.poll();
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if let Some(result) = self.open_output.poll()
            && let Err(error) = result
        {
            self.error = Some(error);
        }
        if self.open_output.is_pending() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if let Some(task) = &self.approvals {
            match task.receiver.try_recv() {
                Ok(checks) => {
                    let task = self.approvals.take().expect("active approval");
                    if task.cancelled.load(Ordering::Acquire) {
                        self.stage = "Source checks stopped".into();
                    } else {
                        self.writing_queue = true;
                        self.write(move |store| store.apply_approvals(checks), |ui, result| {
                            match result {
                                Ok((approved, rejected)) => {
                                    ui.manual_queue = approved.into();
                                    if ui.stopped {
                                        ui.hold_waiting();
                                        return;
                                    }
                                    ui.run_completed = 0;
                                    ui.run_failed = rejected;
                                    if rejected > 0 {
                                        ui.error = Some(format!("{rejected} items require attention. Check their queue messages."));
                                    }
                                }
                                Err(error) => ui.storage_error(error),
                            }
                        });
                    }
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(100)),
                Err(TryRecvError::Disconnected) => {
                    self.approvals = None;
                    self.error = Some("Source checks ended without a result.".into());
                }
            }
        }
        if !self.persistence {
            return;
        }
        if self.paused && self.preparation.is_some() && !self.stopped {
            self.stage = if self
                .preparation_done
                .as_ref()
                .is_some_and(|done| done.load(Ordering::Acquire))
            {
                "Paused Before Processing"
            } else {
                "Pause Requested; Finishing Source Check"
            }
            .into();
        }
        if let Some(result) = self.scanner.poll() {
            match result {
                Ok(report) => self.write(move |store| {
                    let before = store.handled_count(None);
                    store.apply_scan(report)?;
                    Ok(before.saturating_sub(store.handled_count(None)))
                }, |ui, result| match result {
                    Ok(retired) if retired > 0 => ui.notice = Some(format!(
                        "{retired} absent or changed handled-source records retired after complete readable profile checks. Unchanged current sources remain protected."
                    )),
                    Ok(_) => {}
                    Err(error) => ui.error = Some(error),
                }),
                Err(error) => self.error = Some(error),
            }
            self.next_scan = Instant::now() + Duration::from_secs(10);
        }
        if !self.saving()
            && !self.paused
            && !externally_blocked
            && let Some((id, automatic, job)) = self.prepared.take()
        {
            if self.stopped || (automatic && !self.store.automatic_is_prepared(&id)) {
                self.record(move |store| store.mark_stopped(&id));
            } else {
                match self.controller.start(vec![job]) {
                    Ok(()) => {
                        self.active = Some(id);
                        self.active_automatic = automatic;
                        self.completion = None;
                    }
                    Err(error) => self.fail_item(&id, error, automatic),
                }
            }
        }
        if !self.saving()
            && self.preparation.is_some()
            && (self.stopped || (!self.paused && !externally_blocked))
        {
            let received = self.preparation.as_ref().unwrap().try_recv();
            match received {
                Ok(PreparationEvent::Progress { bytes, total }) => {
                    self.measured = total > 0;
                    self.fraction = if total > 0 {
                        (bytes as f64 / total as f64).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    self.eta = None;
                    self.stage = format!("Checking Source Content · {bytes} / {total} Bytes");
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                Ok(PreparationEvent::Finished(id, automatic, result)) => {
                    self.preparation = None;
                    self.preparation_cancel = None;
                    self.preparation_done = None;
                    self.preparation_item = None;
                    if self.stopped {
                        self.record(move |store| store.mark_stopped(&id));
                    } else if !self
                        .store
                        .pending
                        .iter()
                        .any(|item| item.id == id && item.state == PendingState::Ready)
                        || (automatic && !self.store.automatic_is_ready(&id))
                    {
                        self.record(move |store| store.mark_stopped(&id));
                        self.notice = Some("The monitoring profile changed during preparation. The video retains its original saved processing settings and requires review.".into());
                        if !automatic {
                            self.run_failed += 1;
                        }
                    } else {
                        match result {
                            Ok(job) => {
                                self.stage = "Saving watched queue before processing".into();
                                let item = id.clone();
                                self.writing_queue = true;
                                self.write(
                                    move |store| store.mark_started(&item),
                                    move |ui, result| match result {
                                        Ok(()) if ui.stopped => {
                                            ui.record(move |store| store.mark_stopped(&id))
                                        }
                                        Ok(()) => ui.prepared = Some((id, automatic, *job)),
                                        Err(error) => ui.fail_item(&id, error, automatic),
                                    },
                                );
                            }
                            Err(error) => self.fail_item(&id, error, automatic),
                        }
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.preparation = None;
                    self.preparation_cancel = None;
                    self.preparation_done = None;
                    if let Some((id, automatic)) = self.preparation_item.take() {
                        if self.stopped {
                            self.record(move |store| store.mark_stopped(&id));
                        } else {
                            self.fail_item(&id, "Watched-video preparation stopped unexpectedly. Review this item before retrying.".into(), automatic);
                        }
                    } else if !self.stopped {
                        self.error = Some("Watched-video preparation stopped unexpectedly. Review the queue before retrying.".into());
                    }
                }
            }
        }
        for event in self.controller.poll() {
            match event {
                MediaEvent::TrackCopyVerified { .. } => {}
                MediaEvent::JobStarted { .. } => {
                    self.reset_progress();
                    self.stage = "Processing Watched Video".into();
                }
                MediaEvent::Progress {
                    fraction,
                    eta_seconds,
                    stage,
                    source_check,
                    ..
                } => {
                    if let Some(check) = source_check {
                        self.measured = check.total_bytes > 0;
                        self.fraction = if check.total_bytes > 0 {
                            (check.completed_bytes as f64 / check.total_bytes as f64)
                                .clamp(0.0, 1.0) as f32
                        } else {
                            0.0
                        };
                        self.eta = None;
                        self.stage = format!(
                            "Verifying Source Content · {} / {} Bytes",
                            check.completed_bytes, check.total_bytes
                        );
                    } else {
                        self.measured = fraction.is_finite();
                        self.fraction = fraction;
                        self.eta = eta_seconds;
                        self.stage = stage;
                    }
                }
                MediaEvent::JobComplete { bytes, .. } => {
                    if let Some(id) = self.active.take() {
                        self.record(move |store| store.mark_complete(&id, bytes));
                        if !self.active_automatic && !self.stopped {
                            self.run_completed += 1;
                        }
                    }
                }
                MediaEvent::JobFailed { message, .. } => {
                    if let Some(id) = self.active.take() {
                        self.record(move |store| store.mark_failed(&id, &message));
                        if !self.active_automatic && !self.stopped {
                            self.run_failed += 1;
                        }
                    }
                }
                MediaEvent::QueueFailed { message } => self.queue_failed(message),
                MediaEvent::Finished { stopped, .. } => {
                    if let Some(id) = self.active.take() {
                        self.record(move |store| {
                            if stopped {
                                store.mark_stopped(&id)
                            } else {
                                store
                                    .mark_failed(&id, "Processing ended without a verified result.")
                            }
                        });
                    }
                    self.finish_queue_item(stopped);
                }
            }
        }
        if self.saving() {
            ctx.request_repaint_after(Duration::from_millis(30));
            return;
        }
        // Approval can finish with no eligible items while paused. Do not
        // strand the next selection behind a Resume control that vanished.
        if self.paused && !self.queue_active() {
            self.paused = false;
        }
        if self.reset_history.is_none()
            && !self.suspend_scans
            && !self.monitoring_paused
            && !self.paused
            && !self.scanner.is_busy()
            && Instant::now() >= self.next_scan
        {
            if self.store.profiles.iter().any(|profile| profile.enabled) {
                if let Err(error) = self.scanner.start_shared(&self.store) {
                    self.error = Some(error);
                    self.next_scan = Instant::now() + Duration::from_secs(30);
                }
            } else {
                self.next_scan = Instant::now() + Duration::from_secs(10);
            }
        }
        if !self.controller.is_busy()
            && self.preparation.is_none()
            && self.prepared.is_none()
            && self.active.is_none()
            && self.approvals.is_none()
            && !externally_blocked
            && !self.paused
            && !self.stopped
            && self.reset_history.is_none()
        {
            if let Some(id) = self.manual_queue.pop_front() {
                self.start_item(id, false);
            } else if self.run_completed + self.run_failed > 0 {
                self.completion = Some(self.run_failed == 0);
                self.run_completed = 0;
                self.run_failed = 0;
            } else if !self.monitoring_paused
                && let Some(id) = self.store.next_automatic_id()
            {
                self.start_item(id, true);
            }
        }
        if self.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        } else if !self.monitoring_paused
            && self.store.profiles.iter().any(|profile| profile.enabled)
        {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn finish_queue_item(&mut self, stopped: bool) {
        // Each watched video runs its own controller. Its final event can
        // arrive just after Pause while other manual jobs are still waiting.
        if self.paused && self.manual_queue.is_empty() {
            if self.active_automatic {
                self.monitoring_paused = true;
            }
            self.paused = false;
        }
        self.stage = if stopped {
            "Stopped"
        } else if self.paused {
            "Paused before next video"
        } else {
            "Ready"
        }
        .into();
        self.reset_progress();
    }

    fn start_item(&mut self, id: String, automatic: bool) {
        self.start_item_with_spawn(id, automatic, |work| {
            std::thread::Builder::new()
                .name("watched-video-preparation".into())
                .spawn(work)
        });
    }
    fn start_item_with_spawn(
        &mut self,
        id: String,
        automatic: bool,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) {
        self.reset_progress();
        self.work_generation = self.work_generation.wrapping_add(1);
        let snapshot = self.store.clone();
        let (sender, receiver) = mpsc::sync_channel(8);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = done.clone();
        let worker_id = id.clone();
        if let Err(error) = spawn(Box::new(move || {
            finish_preparation(
                worker_id.clone(),
                automatic,
                sender,
                worker_done,
                |sender| {
                    snapshot.prepare_job_cancellable(&worker_id, &worker_cancel, |bytes, total| {
                        let _ = sender.try_send(PreparationEvent::Progress { bytes, total });
                    })
                },
            );
        })) {
            self.preparation = None;
            self.preparation_cancel = None;
            self.preparation_done = None;
            self.preparation_item = None;
            self.stage = "Watched Video Could Not Start".into();
            self.fail_item(
                &id,
                format!("The watched-video preparation worker could not be started: {error}"),
                automatic,
            );
            return;
        }
        self.preparation = Some(receiver);
        self.preparation_cancel = Some(cancel);
        self.preparation_done = Some(done);
        self.preparation_item = Some((id, automatic));
        self.stage = "Checking Watched Video".into();
    }
    fn fail_item(&mut self, id: &str, error: String, automatic: bool) {
        self.reset_progress();
        let item = id.to_owned();
        self.error = Some(error.clone());
        self.record(move |store| store.mark_failed(&item, &error));
        if !automatic && !self.stopped {
            self.run_failed += 1;
        }
    }
    fn storage_error(&mut self, error: String) {
        self.queue_failed(error);
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        settings: &Settings,
        externally_blocked: bool,
        accessibility: &crate::accessibility::AccessibilityPreferences,
    ) {
        if self.loading.is_some() {
            ui.label("Checking watch folders… Automatic processing will wait for these checks.");
            return;
        }
        ui.horizontal_wrapped(|ui| {
            for (index, tab, label) in [
                (0, WatchTab::Profiles, "Profiles"),
                (1, WatchTab::Queue, "Review Queue"),
                (2, WatchTab::Scripts, "Scripts & Hooks"),
            ] {
                ui.selectable_value(
                    &mut self.tab,
                    tab,
                    crate::accessibility::navigation_label(
                        ui.style(),
                        accessibility,
                        crate::accessibility::Action::SubTab(index),
                        label,
                    ),
                );
            }
        });
        ui.separator();
        if let Some(warning) = &self.store.warning {
            ui.colored_label(ui.visuals().warn_fg_color, warning);
        }
        if let Some(error) = self.error.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(ui.visuals().error_fg_color, error);
                if ui.small_button("Dismiss").clicked() {
                    self.error = None;
                    self.save_failed = false;
                }
            });
        }
        if let Some(notice) = &self.notice {
            ui.weak(notice);
        }
        if !self.persistence {
            ui.weak("Monitoring and saving are unavailable. Check access to the settings folder and restart EncBy.");
        }
        ui.add_enabled_ui(!self.saving(), |ui| match self.tab {
            WatchTab::Profiles => {
                self.profiles_ui(ui, settings);
                self.history_ui(ui);
            }
            WatchTab::Queue => self.queue_ui(ui, externally_blocked),
            WatchTab::Scripts => self.scripts_ui(ui),
        });
        if let Some(id) = self.reset_history.clone() {
            egui::Modal::new(egui::Id::new("reset-watch-handled-history")).show(ui.ctx(),|ui|{
                ui.set_max_width(480.0);ui.strong("Reset Handled Source History?");
                ui.label(if id.is_empty(){"Previously handled sources can be discovered again. All profiles switch to Queue For Review; waiting approvals return to review. Queue entries, media and outputs are retained. Existing destinations remain protected from overwriting."}else{"Previously handled sources can be discovered again. This profile switches to Queue For Review; waiting approvals return to review. Queue entries, media and outputs are retained. Existing destinations remain protected from overwriting."});
                if ui.add_enabled(!self.queue_active()&&!self.scanner.is_busy(),egui::Button::new("Reset History For Review")).clicked(){self.confirm_history_reset(&id);}
                if ui.button("Cancel").clicked(){self.reset_history=None;}
            });
        }
    }

    fn history_ui(&mut self, ui: &mut egui::Ui) {
        group(ui, "Handled Source History", false, |ui| {
            ui.label(format!(
                "{} / {} Stored Identities",
                self.store.handled_count(None),
                self.store.handled_capacity()
            ));
            ui.weak("Unchanged sources remain remembered even after Clear Finished Queue. A fully readable scan retires records only when the source is absent or changed. Offline, unreadable and partial scans keep their protection. Returning absent sources are discovered again after the stable period; existing outputs are never overwritten.");
            if let Some(id) = self.selected_profile.clone() {
                ui.label(format!(
                    "Selected Profile: {} Handled Sources",
                    self.store.handled_count(Some(&id))
                ));
                if ui.add_enabled(self.persistence&&!self.queue_active()&&!self.scanner.is_busy()&&!self.draft_dirty,egui::Button::new("Reset Profile History…")).on_hover_text("Requires confirmation and switches the profile to review mode. Save or discard profile edits first.").clicked(){self.reset_history=Some(id);}
            } else {
                ui.weak("Select a saved profile to review or reset its handled history.");
            }
            if ui.add_enabled(self.persistence&&!self.queue_active()&&!self.scanner.is_busy()&&!self.draft_dirty&&self.store.handled_count(None)>0,egui::Button::new("Reset All Handled History…")).on_hover_text("Includes retained records for removed profiles. Requires confirmation; all current profiles switch to review mode.").clicked(){self.reset_history=Some(String::new());}
        });
    }
    fn confirm_history_reset(&mut self, id: &str) {
        if self.reset_history.as_deref() != Some(id)
            || self.queue_active()
            || self.scanner.is_busy()
        {
            return;
        }
        let scope = id.to_owned();
        self.write(move |store| if scope.is_empty() {
            store.reset_all_handled_history(true)
        } else {
            store.reset_handled_history(&scope, true)
        }, |ui, result| match result {
            Ok(count) => {
                ui.reset_history = None;
                ui.scanner.invalidate();
                ui.next_scan = Instant::now();
                ui.notice = Some(format!(
                    "{count} handled identities reset. Affected profiles now queue discoveries for review. Existing queue entries and outputs are retained."
                ));
                if let Some(profile) = ui.store.profiles.iter().find(|p| Some(&p.id) == ui.selected_profile.as_ref()) {
                    ui.draft = profile.clone();
                    ui.draft_dirty = false;
                }
            }
            Err(error) => ui.error = Some(error),
        });
    }

    fn monitor_status(&self) -> &'static str {
        if !self.persistence {
            "Monitoring unavailable"
        } else if self.monitoring_paused {
            "Monitoring paused"
        } else if !self.store.profiles.iter().any(|p| p.enabled) {
            "No enabled profiles"
        } else if self.suspend_scans {
            "Waiting to resume monitoring"
        } else {
            "Monitoring enabled profiles"
        }
    }
    pub(crate) fn suspend_scans(&mut self, value: bool) {
        self.suspend_scans = value;
    }
    pub(crate) fn shutdown_pending(&self) -> bool {
        self.saving() || (self.persistence && self.scanner.is_busy())
    }
    pub(crate) fn shutdown_blocked(&self) -> bool {
        // Give a pending profile save a chance to clear the dirty flag.
        !self.saving() && (self.draft_dirty || self.save_failed)
    }
    pub(crate) fn save_failed(&self) -> bool {
        self.save_failed
    }
    pub(crate) fn dirty_profile(&self) -> bool {
        self.draft_dirty
    }
    pub(crate) fn can_save_profile(&self) -> bool {
        self.persistence && !self.saving()
    }
    pub(crate) fn discard_profile(&mut self) {
        self.draft = self
            .selected_profile
            .as_ref()
            .and_then(|id| self.store.profiles.iter().find(|p| &p.id == id))
            .cloned()
            .unwrap_or_default();
        self.draft_dirty = false;
    }
    fn profiles_ui(&mut self, ui: &mut egui::Ui, settings: &Settings) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.persistence && !self.draft_dirty,
                    egui::Button::new("Add Profile"),
                )
                .clicked()
            {
                self.selected_profile = None;
                self.draft = WatchProfile::default();
                snapshot(&mut self.draft, settings);
                self.draft_dirty = true;
                self.exported = None;
            }
            if self.draft_dirty {
                ui.weak("Save or discard changes before changing profiles.");
            }
            let label = if self.monitoring_paused {
                "Resume Monitoring"
            } else {
                "Pause Monitoring"
            };
            if ui
                .add_enabled(
                    self.persistence
                        && (self.monitoring_paused
                            || self.store.profiles.iter().any(|p| p.enabled)),
                    egui::Button::new(label),
                )
                .clicked()
            {
                self.monitoring_paused = !self.monitoring_paused;
                if self.monitoring_paused {
                    self.scanner.stop();
                } else {
                    self.stopped = false;
                    self.next_scan = Instant::now();
                }
            }
            ui.weak(self.monitor_status());
        });
        let profiles = self.store.profiles.clone();
        if profiles.is_empty() {
            ui.weak("No Watch Folder Profiles");
        }
        egui::ScrollArea::vertical()
            .id_salt("watch-profile-list")
            .max_height(180.0)
            .show(ui, |ui| {
                for (index, profile) in profiles.into_iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        let mut enabled = profile.enabled;
                        let reason = if !self.persistence {
                            "Monitoring and saving are unavailable in this session."
                        } else if self.draft_dirty {
                            "Save or discard your profile edits before changing monitoring."
                        } else {
                            "Wait for the current watch folder changes to be saved."
                        };
                        let label = monitoring_label(&profile, index);
                        let response = ui
                            .add_enabled(
                                self.persistence && !self.draft_dirty && !self.saving(),
                                Checkbox::without_text(&mut enabled),
                            )
                            .on_hover_text(&label)
                            .on_disabled_hover_text(reason);
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                response.enabled(),
                                enabled,
                                &label,
                            )
                        });
                        if response.changed() {
                            self.set_enabled(&profile.id, enabled);
                        }
                        if ui
                            .add_enabled(
                                !self.draft_dirty,
                                egui::Button::selectable(
                                    self.selected_profile.as_deref() == Some(&profile.id),
                                    &profile.name,
                                ),
                            )
                            .clicked()
                        {
                            self.selected_profile = Some(profile.id.clone());
                            self.draft = profile.clone();
                            self.exported = None;
                            self.delete_profile = false;
                        }
                        ui.weak(match profile.mode {
                            WatchMode::QueueForReview => "Review Before Processing",
                            WatchMode::AutoProcessCopies => "Automatic Copies",
                        });
                    });
                }
            });
        if self.selected_profile.is_none() && !self.draft_dirty {
            return;
        }
        ui.separator();
        ui.horizontal(|ui| {
            let label = ui.label("Name");
            self.draft_dirty |= ui
                .text_edit_singleline(&mut self.draft.name)
                .labelled_by(label.id)
                .changed();
        });
        group(ui, "Locations", true, |ui| {
            self.draft_dirty |= folder_field(ui, "Source Folder", &mut self.draft.source);
            self.draft_dirty |= folder_field(ui, "Output Folder", &mut self.draft.output);
            if self.draft.output_scope == "source-root" {
                ui.weak("The source folder and its subfolders are kept beneath the selected output.")
                    .on_hover_text("For a source named Library and an output named Results, copies go beneath Results / Library. Folders are created when processing needs them; existing outputs are protected.");
            } else {
                ui.weak("This saved profile retains its original output layout.")
                    .on_hover_text("Existing queued items keep their saved destinations. New profiles group copies beneath the source folder name.");
            }
            self.draft_dirty |= ui
                .add(Checkbox::new(
                    &mut self.draft.recursive,
                    "Include Subfolders",
                ))
                .changed();
        });
        group(ui, "Readiness & Processing", false, |ui| {
            ui.horizontal_wrapped(|ui| {
                crate::ui_help::label(ui,"watch-stability-help","Stable Period","A file must keep the same size and modification time for this interval before it is considered ready. This does not prove a download is complete. Completion hooks also use this check.");
                self.draft_dirty |= ui
                    .add(
                        egui::DragValue::new(&mut self.draft.settle_seconds)
                            .range(10..=86400)
                            .suffix(" seconds"),
                    )
                    .changed();
            });
            let mut automatic = self.draft.mode == WatchMode::AutoProcessCopies;
            if ui
                .add(Checkbox::new(
                    &mut automatic,
                    "Automatically Process Copies",
                ))
                .changed()
            {
                self.draft.mode = if automatic {
                    WatchMode::AutoProcessCopies
                } else {
                    WatchMode::QueueForReview
                };
                self.draft_dirty = true;
            }
            crate::ui_help::info(
                ui,
                "watch-mode-help",
                if automatic {
                    "Eligible videos are processed automatically while the app is open and monitoring is enabled."
                } else {
                    "Eligible videos wait for approval in the review queue."
                },
            );
            self.draft_dirty |= ui
                .add(Checkbox::new(
                    &mut self.draft.enabled,
                    "Enable Profile After Saving",
                ))
                .changed();
        });
        group(ui, "Processing Snapshot", false, |ui| {
            ui.label(snapshot_label(&self.draft));
            self.draft_dirty |= ui.add(Checkbox::new(
                &mut self.draft.omit_auxiliary_data_tracks, "Omit Auxiliary Data Tracks",
            )).on_hover_text("Omit data tracks from new copies. Video, sound, subtitles and attachments remain selected. Unknown tracks still require review.").changed();
            ui.horizontal_wrapped(|ui| {
                ui.label("Container");
                for (value, label) in [("mkv", "MKV"), ("mp4", "MP4")] {
                    self.draft_dirty |= ui
                        .selectable_value(&mut self.draft.container, value.into(), label)
                        .changed();
                }
            });
            crate::ui_help::info(
                ui,
                "watch-snapshot-help",
                "Each profile retains its saved processing settings. Changes elsewhere do not alter existing profiles.",
            );
            if ui.button("Use Current Compression Settings").clicked() {
                snapshot(&mut self.draft, settings);
                self.draft_dirty = true;
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.persistence && self.draft_dirty,
                    egui::Button::new("Save Profile"),
                )
                .clicked()
            {
                self.save_profile();
            }
            if ui
                .add_enabled(self.draft_dirty, egui::Button::new("Discard Changes"))
                .clicked()
            {
                self.discard_profile();
            }
            if ui
                .add_enabled(
                    self.persistence && self.selected_profile.is_some() && !self.draft_dirty,
                    egui::Button::new("Remove Profile"),
                )
                .clicked()
            {
                self.delete_profile = true;
            }
        });
        if self.delete_profile {
            ui.horizontal_wrapped(|ui| {
                ui.weak("Remove the saved profile? Media is preserved.");
                if ui.button("Confirm Removal").clicked() {
                    self.remove_profile();
                }
                if ui.button("Cancel").clicked() {
                    self.delete_profile = false;
                }
            });
        }
    }

    fn set_enabled(&mut self, id: &str, enabled: bool) {
        if let Some(mut profile) = self.store.profiles.iter().find(|p| p.id == id).cloned() {
            profile.enabled = enabled;
            self.commit_profile(profile, false);
        }
    }

    pub(crate) fn save_profile(&mut self) {
        self.commit_profile(self.draft.clone(), true);
    }

    fn commit_profile(&mut self, profile: WatchProfile, select: bool) {
        self.scanner.invalidate();
        let id = profile.id.clone();
        self.write(move |store| store.upsert_profile(profile), move |ui, result| {
            ui.next_scan = Instant::now();
            match result {
                Ok(returned) => {
                    let ready: HashSet<_> = ui.store.pending.iter()
                        .filter(|item| item.state == PendingState::Ready)
                        .map(|item| item.id.as_str()).collect();
                    let before = ui.manual_queue.len();
                    ui.manual_queue.retain(|id| ready.contains(id.as_str()));
                    ui.run_failed += before - ui.manual_queue.len();
                    if select {
                        ui.save_failed=false;
                        ui.error=None;
                        ui.selected_profile = Some(id.clone());
                        ui.draft_dirty = false;
                    }
                    if ui.selected_profile.as_ref() == Some(&id)
                        && let Some(profile) = ui.store.profiles.iter().find(|p| p.id == id) {
                        ui.draft = profile.clone();
                    }
                    ui.notice = Some(if returned == 0 {
                        "Profile Saved".into()
                    } else {
                        format!("Profile Saved. {returned} waiting items retain their original saved settings and require review.")
                    });
                }
                Err(error) => ui.error = Some(error),
            }
        });
    }

    fn remove_profile(&mut self) {
        let Some(id) = self.selected_profile.clone() else {
            return;
        };
        if self.queue_active() {
            self.error = Some("Stop active processing before removing the profile.".into());
            return;
        }
        self.scanner.invalidate();
        self.write(
            move |store| {
                store.profiles.retain(|p| p.id != id);
                store.save()
            },
            |ui, result| match result {
                Ok(()) => {
                    ui.selected_profile = None;
                    ui.draft = WatchProfile::default();
                    ui.delete_profile = false;
                    ui.exported = None;
                    ui.next_scan = Instant::now();
                }
                Err(error) => ui.error = Some(error),
            },
        );
    }

    fn queue_ui(&mut self, ui: &mut egui::Ui, externally_blocked: bool) {
        let busy = self.queue_active();
        if !self.store.pending.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for (filter, label) in [
                    (QueueFilter::Pending, "Pending"),
                    (QueueFilter::Finished, "Finished"),
                    (QueueFilter::All, "All"),
                ] {
                    ui.selectable_value(&mut self.queue_filter, filter, label);
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.persistence && !self.scanner.is_busy(),
                    egui::Button::new("Check Now"),
                )
                .clicked()
            {
                match self.scanner.start_shared(&self.store) {
                    Ok(()) => {}
                    Err(error) => self.error = Some(error),
                }
            }
            if self.scanner.is_busy() {
                crate::pixel_activity::show(ui);
                ui.weak("Checking Watch Folders");
            }
            let has_review = self.queue_filter.includes(PendingState::Review)
                && self
                    .store
                    .pending
                    .iter()
                    .any(|item| item.state == PendingState::Review);
            if ui
                .add_enabled(has_review, egui::Button::new("Select Awaiting Review"))
                .clicked()
            {
                self.selected_items = self
                    .store
                    .pending
                    .iter()
                    .filter(|p| p.state == PendingState::Review)
                    .map(|p| p.id.clone())
                    .collect();
            }
            if ui.button("Clear Selection").clicked() {
                self.selected_items.clear();
            }
        });
        ui.horizontal_wrapped(|ui| {
            let (selected, failed) = self.queue_filter.selected_actions(&self.store.pending, &self.selected_items);
            let failed_ids: HashSet<_> = failed.iter().collect();
            if !selected.is_empty(){ui.weak("Skipping excludes unchanged files from future scans, even after clearing Finished.");}
            if self.queue_filter.includes(PendingState::Skipped){
                let undo:Vec<_>=self.store.pending.iter().filter(|p|p.state==PendingState::Skipped && self.selected_items.contains(&p.id)).map(|p|p.id.clone()).collect();
                if ui.add_enabled(self.persistence && !busy && !externally_blocked && !self.scanner.is_busy() && !undo.is_empty(),egui::Button::new(format!("Undo skip ({})",undo.len()))).on_hover_text("Return checked skips to Pending for manual review. Clearing Finished removes this option.").clicked(){
                    self.write(move |store|store.undo_skips(&undo),|ui,result|match result{
                        Ok(())=>{ui.selected_items.clear();ui.queue_filter=QueueFilter::Pending;ui.notice=Some("Skip undone. Check the returned videos before starting.".into());}
                        Err(error)=>ui.error=Some(error)
                    });
                }
            }
            let startable: Vec<_> = selected.iter().filter(|id| !failed_ids.contains(id)).cloned().collect();
            if ui
                .add_enabled(
                    self.persistence && !busy && !externally_blocked && !startable.is_empty(),
                    egui::Button::new("Start Selected"),
                )
                .clicked()
            {
                self.check_selected(startable);
            }
            if ui
                .add_enabled(
                    self.persistence && !busy && !selected.is_empty(),
                    egui::Button::new(format!("Skip and remember ({})",selected.len())),
                )
                .on_hover_text("Unchanged files stay skipped across scans. Undo in Finished before clearing the queue.")
                .clicked()
            {
                self.write(move |store| store.skip(&selected), |ui, result| match result {
                    Ok(()) => {ui.selected_items.clear();ui.notice=Some("Skipped files stay excluded. Use Finished > Undo skip to return them to review.".into());},
                    Err(error) => ui.error = Some(error),
                });
            }
            if !failed.is_empty() {
                if ui.add_enabled(self.persistence && !busy && !externally_blocked, egui::Button::new("Retry Now"))
                    .on_hover_text("Recheck these failed jobs, then start those that are ready.").clicked()
                {
                    self.check_selected(failed.clone());
                }
                if ui.add_enabled(self.persistence && !busy && self.approvals.is_none(), egui::Button::new("Return to Queue"))
                    .on_hover_text("Keep failed jobs for manual review. They wait for Start Selected.").clicked()
                {
                    let count = failed.len();
                    self.write(move |store| store.return_failed_to_queue(&failed), move |ui, result| match result {
                        Ok(()) => ui.notice = Some(format!("{count} job(s) returned to the queue for review. They wait for Start Selected.")),
                        Err(error) => ui.storage_error(error),
                    });
                }
            }
            if ui
                .add_enabled(
                    self.persistence
                        && !busy
                        && self.store.pending.iter().any(|item| {
                            matches!(item.state, PendingState::Complete | PendingState::Skipped)
                        }),
                    egui::Button::new("Clear Finished Queue"),
                )
                .clicked()
            {
                self.write(WatchStore::clear_finished_queue, |ui, result| match result {
                    Ok(_) => {
                        ui.notice=Some("Finished queue entries cleared. Handled-source protection remains stored. Unchanged originals will not be processed again.".into());
                        let retained: HashSet<_> = ui.store.pending.iter().map(|item| item.id.as_str()).collect();
                        ui.selected_items.retain(|id| retained.contains(id.as_str()));
                    }
                    Err(error) => ui.error = Some(error),
                });
            }
        });
        if externally_blocked {
            ui.weak("Another operation is active. Review remains available; processing waits until it finishes.");
        }
        if busy {
            ui.label(&self.stage);
            if !self.measured {
                ui.weak("Measuring progress…");
            } else {
                let progress = self.fraction.clamp(0.0, 1.0);
                ui.add(
                    egui::ProgressBar::new(progress)
                        .fill(crate::themes::current(ui.ctx()).progress),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("{}%", (progress * 100.0) as u32));
                    ui.weak(
                        self.eta
                            .map(|seconds| format!("Current Step ETA · {}", seconds_label(seconds)))
                            .unwrap_or_else(|| "ETA Calculating".into()),
                    );
                });
            }
        }
        if self.store.pending.is_empty() {
            ui.weak("No Videos Queued");
            return;
        }
        let sort = self.queue_table.sort;
        let snapshot = Arc::downgrade(&self.store);
        let by_selection = matches!(sort, Some((0, _)));
        if self.order.as_ref().is_none_or(|o| {
            !o.snapshot.ptr_eq(&snapshot)
                || o.sort != sort
                || o.filter != self.queue_filter
                || (by_selection && o.selected != self.selected_items)
        }) {
            let mut indices = self
                .store
                .pending
                .iter()
                .enumerate()
                .filter_map(|(i, p)| self.queue_filter.includes(p.state).then_some(i))
                .collect::<Vec<_>>();
            if let Some((column, ascending)) = self.queue_table.sort {
                indices.sort_by(|&i, &j| {
                    let a = &self.store.pending[i];
                    let b = &self.store.pending[j];
                    let order = match column {
                        0 => self
                            .selected_items
                            .contains(&a.id)
                            .cmp(&self.selected_items.contains(&b.id)),
                        2 => a
                            .profile_snapshot()
                            .name
                            .to_lowercase()
                            .cmp(&b.profile_snapshot().name.to_lowercase()),
                        3 => a.fingerprint.bytes.cmp(&b.fingerprint.bytes),
                        4 => state_label(&a.state).cmp(state_label(&b.state)),
                        5 => a.message.to_lowercase().cmp(&b.message.to_lowercase()),
                        _ => display_path(&a.input)
                            .to_lowercase()
                            .cmp(&display_path(&b.input).to_lowercase()),
                    };
                    if ascending { order } else { order.reverse() }
                });
            }
            self.order = Some(WatchOrder {
                snapshot,
                sort,
                filter: self.queue_filter,
                selected: if by_selection {
                    self.selected_items.clone()
                } else {
                    HashSet::new()
                },
                indices,
            });
        }
        let Some(order) = &self.order else {
            return;
        };
        let items = &order.indices;
        ui.weak(format!(
            "{} Items. Select a video to inspect its paths and saved processing settings.",
            items.len()
        ));
        if let Some(item) = self.inspected_item.as_ref().and_then(|id| {
            items
                .iter()
                .map(|&i| &self.store.pending[i])
                .find(|item| &item.id == id)
        }) {
            group(ui, "Selected Item Details", true, |ui| {
                ui.label(format!("Source: {}", item.input.display()));
                ui.label(format!("Output: {}", item.output.display()));
                ui.weak(format!(
                    "{} · {}",
                    item.profile_snapshot().container.to_ascii_uppercase(),
                    snapshot_label(item.profile_snapshot())
                ));
                if !item.message.is_empty() {
                    ui.weak(&item.message);
                }
            });
        }
        use crate::ui_table::{self, Column};
        let columns = [
            Column::new("Select", 65.0, 55.0, 0.0),
            Column::new("Video", 260.0, 100.0, 2.0),
            Column::new("Profile", 150.0, 90.0, 0.0),
            Column::new("Source Size", 110.0, 85.0, 0.0),
            Column::new("Status", 180.0, 100.0, 0.0),
            Column::new("Details", 260.0, 110.0, 1.0),
            Column::new("Open", 110.0, 90.0, 0.0),
        ];
        let selected_items = &mut self.selected_items;
        let inspected = self.inspected_item.as_deref();
        let mut inspect = None;
        // The page itself scrolls; keep this table's viewport bounded so its
        // headers and vertical scrollbar stay attached to the visible list.
        let table_height =
            (ui.ctx().content_rect().bottom() - ui.cursor().top() - 24.0).clamp(140.0, 1600.0);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), table_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui_table::show(
                    ui,
                    "watch-review-table",
                    &columns,
                    &mut self.queue_table,
                    items.len(),
                    |ui, column| {
                        items
                            .iter()
                            .map(|&i| {
                                let item = &self.store.pending[i];
                                let text = match column {
                                    0 => String::new(),
                                    1 => display_path(&item.input),
                                    2 => item.profile_snapshot().name.clone(),
                                    3 => format!(
                                        "{:.2} GiB",
                                        item.fingerprint.bytes as f64 / 1_073_741_824.0
                                    ),
                                    4 => state_label(&item.state).into(),
                                    5 => item.message.clone(),
                                    _ => "Open Output".into(),
                                };
                                ui_table::text_width(ui, &text)
                            })
                            .fold(0.0_f32, f32::max)
                    },
                    |ui, index, column| {
                        let item = &self.store.pending[items[index]];
                        match column {
                            0 => {
                                let mut selected = (can_select(item.state)
                                    || item.state == PendingState::Skipped)
                                    && selected_items.contains(&item.id);
                                let selection = ui
                                    .add_enabled(
                                        can_select(item.state)
                                            || item.state == PendingState::Skipped,
                                        Checkbox::without_text(&mut selected),
                                    )
                                    .on_hover_text("Select for queue actions");
                                selection.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::Checkbox,
                                        selection.enabled(),
                                        selected,
                                        format!("Select Video {}", display_path(&item.input)),
                                    )
                                });
                                if selection.changed() {
                                    if selected {
                                        selected_items.insert(item.id.clone());
                                    } else {
                                        selected_items.remove(&item.id);
                                    }
                                }
                            }
                            1 => {
                                if crate::ui_table::selectable_cell(
                                    ui,
                                    inspected == Some(item.id.as_str()),
                                    display_path(&item.input),
                                )
                                .on_hover_text(item.input.display().to_string())
                                .clicked()
                                {
                                    inspect = Some(item.id.clone());
                                }
                            }
                            2 => {
                                ui.label(&item.profile_snapshot().name)
                                    .on_hover_text(snapshot_label(item.profile_snapshot()));
                            }
                            3 => {
                                ui.label(format!(
                                    "{:.2} GiB",
                                    item.fingerprint.bytes as f64 / 1_073_741_824.0
                                ));
                            }
                            4 => {
                                ui.label(state_label(&item.state));
                            }
                            5 => {
                                ui.label(&item.message).on_hover_text(&item.message);
                            }
                            _ => {
                                if ui
                                    .add_enabled(
                                        item.state == PendingState::Complete,
                                        egui::Button::new("Open Output"),
                                    )
                                    .on_hover_text(item.output.display().to_string())
                                    .clicked()
                                    && let Err(error) = self.open_output.start(item.output.clone())
                                {
                                    self.error = Some(error);
                                }
                            }
                        }
                    },
                );
            },
        );
        if let Some(id) = inspect {
            self.inspected_item = Some(id);
        }
    }

    fn scripts_ui(&mut self, ui: &mut egui::Ui) {
        let profiles = self.store.profiles.clone();
        if profiles.is_empty() {
            ui.weak("Save a profile before exporting a watcher or completion hook.");
            return;
        }
        ui.weak("Exports enqueue paths on this Windows PC. The app must be open to process them.");
        if self.script_profile.is_none() {
            self.script_profile = self.selected_profile.clone();
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Profile");
            egui::ComboBox::from_id_salt("watch-script-profile")
                .selected_text(
                    self.script_profile
                        .as_ref()
                        .and_then(|id| profiles.iter().find(|p| &p.id == id))
                        .map(|p| p.name.as_str())
                        .unwrap_or("Select Profile"),
                )
                .show_ui(ui, |ui| {
                    for profile in &profiles {
                        if ui
                            .selectable_label(
                                self.script_profile.as_ref() == Some(&profile.id),
                                &profile.name,
                            )
                            .clicked()
                        {
                            self.script_profile = Some(profile.id.clone());
                            self.exported = None;
                        }
                    }
                });
        });
        group(ui, "Folder Watcher", true, |ui| {
            ui.label(
                "Export a script that checks the selected profile while the script is running.",
            );
            ui.weak("No scheduled task, service or startup entry is installed. Stable periods still apply.");
            if ui
                .add_enabled(
                    self.persistence && self.export_task.is_none() && self.script_profile.is_some(),
                    egui::Button::new("Export Watcher Script"),
                )
                .clicked()
            {
                self.export_script(ScriptKind::WatchFolder);
            }
        });
        group(ui, "Download Completion Hook", true, |ui| {
            ui.label("Export a hook for a download client's completion action. Completed paths enter the configured profile queue.");
            ui.weak("The hook validates source containment and never executes supplied media paths as commands. Client settings are changed manually.");
            if ui
                .add_enabled(
                    self.persistence && self.export_task.is_none() && self.script_profile.is_some(),
                    egui::Button::new("Export Completion Hook"),
                )
                .clicked()
            {
                self.export_script(ScriptKind::CompletionHook);
            }
            if let Some((kind, path)) = &self.exported
                && matches!(kind, ScriptKind::CompletionHook)
            {
                ui.label("qBittorrent · Run External Program On Torrent Finished");
                let mut command = format!(
                    "powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{}\" -InputPath \"%F\"",
                    path.display()
                );
                ui.add(
                    egui::TextEdit::multiline(&mut command)
                        .desired_rows(2)
                        .interactive(false),
                );
                if ui.button("Copy Command").clicked() {
                    ui.ctx().copy_text(command);
                }
                ui.weak("Use the completion action rather than the added action. The completed content must be beneath the profile source folder.");
                ui.weak("The download client must run on this Windows PC. For clients on another device, use built-in folder monitoring.");
            }
        });
        group(ui, "Operation & Safety", false, |ui| {
            ui.label("Built-in monitoring runs while the app is open. Closing the app stops built-in monitoring.");
            ui.label("Review mode is the default. Automatic processing must be explicitly enabled per profile.");
            ui.label("Each item is rechecked immediately before processing. Changed inputs return for review, verified results are recorded, and failures affect only the current item.");
            ui.label("Existing outputs are preserved. A failed or stopped item can be reviewed and retried.");
            ui.label("Scripts submit work through the configured app profile. They contain configuration references rather than subtitle-provider credentials.");
        });
    }

    fn export_script(&mut self, kind: ScriptKind) {
        let Some(id) = self.script_profile.clone() else {
            return;
        };
        let Some(path) = rfd::FileDialog::new()
            .add_filter("PowerShell Script", &["ps1"])
            .save_file()
        else {
            return;
        };
        let store = Arc::clone(&self.store);
        let (tx, rx) = std::sync::mpsc::channel();
        match std::thread::Builder::new()
            .name("watch-export".into())
            .spawn(move || {
                let result = store.export_script(&id, &path, kind).map(|()| (kind, path));
                let _ = tx.send(result);
            }) {
            Ok(_) => {
                self.export_task = Some(rx);
                self.notice = Some("Exporting script…".into());
                self.exported = None;
            }
            Err(error) => self.error = Some(format!("Could not start export: {error}")),
        }
    }
}

impl Drop for WatchFoldersUi {
    fn drop(&mut self) {
        self.stop();
    }
}

fn group(ui: &mut egui::Ui, heading: &str, open: bool, body: impl FnOnce(&mut egui::Ui)) {
    let palette = crate::themes::current(ui.ctx());
    egui::Frame::new()
        .fill(palette.card)
        .corner_radius(8.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 4.0).max(0.0));
            egui::CollapsingHeader::new(RichText::new(heading).strong())
                .default_open(open)
                .show(ui, body);
        });
    ui.add_space(7.0);
}

fn folder_field(ui: &mut egui::Ui, label: &str, path: &mut PathBuf) -> bool {
    let mut changed = false;
    let field_label = ui.label(label);
    let mut value = path.to_string_lossy().into_owned();
    let browse_width = crate::ui_table::text_width(ui, "Browse").max(75.0);
    ui.horizontal_wrapped(|ui| {
        let field_width =
            (ui.available_width() - browse_width - ui.spacing().item_spacing.x).max(80.0);
        if ui
            .add_sized(
                [field_width, ui.spacing().interact_size.y],
                egui::TextEdit::singleline(&mut value),
            )
            .labelled_by(field_label.id)
            .changed()
        {
            *path = PathBuf::from(&value);
            changed = true;
        }
        if ui
            .add_sized(
                [browse_width, ui.spacing().interact_size.y],
                egui::Button::new("Browse"),
            )
            .clicked()
            && let Some(value) = rfd::FileDialog::new().pick_folder()
        {
            *path = value;
            changed = true;
        }
    });
    changed
}

fn monitoring_label(profile: &WatchProfile, index: usize) -> String {
    format!("Monitor {} (profile {})", profile.name, index + 1)
}

fn snapshot(profile: &mut WatchProfile, settings: &Settings) {
    profile.omit_auxiliary_data_tracks = settings.omit_auxiliary_data_tracks;
    profile.encode = engine::EncodeConfig {
        encoder: settings.encoder_name().into(),
        quality: if settings.encoder != "cpu" {
            settings.gpu_quality
        } else {
            settings.crf
        },
        preset: if settings.encoder == "nvidia" {
            settings.gpu_preset.clone()
        } else {
            settings.preset.clone()
        },
        max_height: (settings.max_height > 0).then_some(settings.max_height),
        max_frame_rate: (settings.max_frame_rate != "original")
            .then(|| settings.max_frame_rate.clone()),
        advanced: settings.advanced_encoding.clone(),
    };
    profile.container = if settings.container == "mp4" {
        "mp4"
    } else {
        "mkv"
    }
    .into();
    profile.work_root = PathBuf::from(&settings.work);
    profile.reserve_bytes = if settings.reserve_gib.is_finite() && settings.reserve_gib > 0.0 {
        (settings.reserve_gib * 1_073_741_824.0).min(u64::MAX as f64) as u64
    } else {
        0
    };
}

fn snapshot_label(profile: &WatchProfile) -> String {
    let hardware = !["libx264", "libx265", "libaom-av1"].contains(&profile.encode.encoder.as_str());
    let codec = match profile.encode.advanced.video_codec.as_str() {
        "h264" => "H.264",
        "av1" => "AV1",
        _ => "HEVC",
    };
    let processor = if profile.encode.encoder.ends_with("_nvenc") {
        "NVIDIA"
    } else if profile.encode.encoder.ends_with("_qsv") {
        "Intel"
    } else if profile.encode.encoder.ends_with("_amf") {
        "AMD"
    } else {
        "CPU"
    };
    let quality = if profile.encode.advanced.rate_control == "bitrate" {
        format!("{} kbit/s", profile.encode.advanced.video_bitrate_kbps)
    } else {
        format!(
            "{} {}",
            if hardware { "Quality" } else { "CRF" },
            profile.encode.quality
        )
    };
    let speed = if processor == "CPU" || processor == "NVIDIA" {
        format!("Preset {}", profile.encode.preset)
    } else {
        "Speed Automatic".into()
    };
    format!(
        "{processor} {codec} · {quality} · {speed} · {} · {} · Reserve {:.1} GiB",
        profile
            .encode
            .max_height
            .map(|height| format!("{height}p Maximum"))
            .unwrap_or_else(|| "Original Resolution".into()),
        crate::model::frame_rate_label(
            profile
                .encode
                .max_frame_rate
                .as_deref()
                .unwrap_or("original")
        ),
        profile.reserve_bytes as f64 / 1_073_741_824.0
    )
}
fn state_label(state: &PendingState) -> &'static str {
    match state {
        PendingState::Review => "Awaiting Review",
        PendingState::Ready => "Ready",
        PendingState::Processing => "Processing",
        PendingState::Complete => "Complete & Verified",
        PendingState::Failed => "Failed",
        PendingState::Skipped => "Skipped",
    }
}
fn display_path(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn seconds_label(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds.round().min(u64::MAX as f64) as u64
    } else {
        0
    };
    format!(
        "{}:{:02}:{:02}",
        total / 3600,
        (total / 60) % 60,
        total % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delayed_route_validation_holds_dispatch_without_blocking_the_ui() {
        let mut ui = WatchFoldersUi::new(false);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        ui.loading = Some(rx);
        let ctx = egui::Context::default();
        ui.poll(&ctx, &Settings::default(), false);
        assert!(ui.loading.is_some() && !ui.persistence && ui.prepared.is_none());
        tx.send(Err("Test route unavailable".into())).unwrap();
        ui.poll(&ctx, &Settings::default(), false);
        assert!(ui.loading.is_none() && !ui.persistence && ui.error.is_some());
    }
    struct QueueFixture(PathBuf);
    fn finish_writes(ui: &mut WatchFoldersUi) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.saving() {
            assert!(Instant::now() < deadline, "watch write timed out");
            ui.poll_writer();
            std::thread::yield_now();
        }
    }
    impl QueueFixture {
        fn new() -> (Self, WatchFoldersUi, String) {
            let root = std::env::temp_dir().join(format!(
                "watch-ui-state-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let source = root.join("source");
            std::fs::create_dir_all(&source).unwrap();
            let input = source.join("generated.mkv");
            std::fs::write(&input, b"generated fixture").unwrap();
            let profile = WatchProfile {
                source,
                output: root.join("output"),
                work_root: root.join("storage"),
                ..Default::default()
            };
            let id = "generated-queue-item".to_owned();
            let item = serde_json::from_value(serde_json::json!({
                "id":id,"profile_id":profile.id,"input":input,
                "output":profile.output.join("generated.mkv"),
                "fingerprint":{"bytes":17,"modified_ns":0},
                "state":"Ready","message":"","output_bytes":null,"profile":profile
            }))
            .unwrap();
            let mut ui = WatchFoldersUi::new(false);
            let mut store = WatchStore::open_at(&root.join("settings")).unwrap();
            store.profiles.push(profile.clone());
            store.pending.push(item);
            ui.store = Arc::new(store);
            ui.draft = profile;
            ui.selected_profile = Some(ui.draft.id.clone());
            ui.monitoring_paused = true;
            ui.persistence = true;
            (Self(root), ui, id)
        }
    }
    impl Drop for QueueFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn queue_actions_only_target_visible_eligible_watched_videos() {
        let (_fixture, ui, _) = QueueFixture::new();
        let states = [
            PendingState::Ready,
            PendingState::Review,
            PendingState::Failed,
            PendingState::Processing,
            PendingState::Complete,
            PendingState::Skipped,
        ];
        let rows: Vec<_> = states
            .into_iter()
            .enumerate()
            .map(|(i, state)| {
                let mut row = ui.store.pending[0].clone();
                row.id = i.to_string();
                row.state = state;
                row
            })
            .collect();
        let mut checked: HashSet<_> = rows.iter().map(|row| row.id.clone()).collect();
        for filter in [QueueFilter::Pending, QueueFilter::All] {
            let (actionable, failed) = filter.selected_actions(&rows, &checked);
            assert_eq!(actionable, ["0", "1", "2"]);
            assert_eq!(failed, ["2"]);
        }
        assert_eq!(
            QueueFilter::Finished.selected_actions(&rows, &checked),
            (vec![], vec![])
        );
        checked.remove("2");
        assert!(
            QueueFilter::Pending
                .selected_actions(&rows, &checked)
                .1
                .is_empty()
        );
    }

    #[test]
    fn watch_approval_fault_holds_waiting_automatic_jobs_after_restart() {
        let (fixture, mut ui, _) = QueueFixture::new();
        let store = Arc::make_mut(&mut ui.store);
        let profile = &mut store.profiles[0];
        profile.enabled = true;
        profile.mode = WatchMode::AutoProcessCopies;
        let mut row = serde_json::to_value(&store.pending[0]).unwrap();
        row["profile"] = serde_json::to_value(profile).unwrap();
        store.pending.clear();
        for id in ["one", "two"] {
            row["id"] = id.into();
            store
                .pending
                .push(serde_json::from_value(row.clone()).unwrap());
            ui.manual_queue.push_back(id.into());
        }
        store.save().unwrap();
        assert!(store.next_automatic_id().is_some());
        ui.queue_failed("Simulated worker disconnect".into());
        finish_writes(&mut ui);
        let reopened = WatchStore::open_at(&fixture.0.join("settings")).unwrap();
        assert_eq!(reopened.pending.len(), 2);
        assert!(
            reopened
                .pending
                .iter()
                .all(|item| item.state == PendingState::Review)
        );
        assert!(reopened.next_automatic_id().is_none());
    }

    #[test]
    fn slow_watch_writes_are_ordered_and_do_not_block_frames() {
        let (_fixture, mut ui, _) = QueueFixture::new();
        let (tx, rx) = mpsc::channel();
        ui.write(
            move |store| {
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
                store.profiles[0].name = "First".into();
                store.save()
            },
            |_, result| result.unwrap(),
        );
        ui.write(
            |store| {
                assert_eq!(store.profiles[0].name, "First");
                store.profiles[0].name = "Second".into();
                store.save()
            },
            |_, result| result.unwrap(),
        );
        let now = Instant::now();
        let ctx = egui::Context::default();
        for _ in 0..10 {
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                ui.poll(ctx, &Settings::default(), false);
                egui::CentralPanel::default()
                    .show(ctx, |panel| ui.profiles_ui(panel, &Settings::default()));
            });
            assert!(ui.saving());
            assert!(!ui.queue_active());
            assert!(!ui.controller.is_busy());
        }
        eprintln!(
            "10 watch UI frames while writer blocked: {:?}",
            now.elapsed()
        );
        tx.send(()).unwrap();
        finish_writes(&mut ui);
        assert_eq!(ui.store.profiles[0].name, "Second");
    }

    #[test]
    fn watch_writer_disconnect_cancels_preparation_and_clears_busy_state() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        let (sender, receiver) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        ui.preparation = Some(receiver);
        ui.preparation_item = Some((id, false));
        ui.preparation_cancel = Some(cancelled.clone());
        let (tx, rx) = mpsc::channel();
        ui.writer = Some(rx);
        ui.writing_queue = true;
        drop(tx);
        ui.poll(&egui::Context::default(), &Settings::default(), false);
        assert!(cancelled.load(Ordering::Acquire));
        assert!(!ui.queue_active());
        assert!(!ui.persistence);
        assert!(!ui.saving());
        assert!(ui.error.as_deref().unwrap().contains("writer"));
        assert!(
            sender
                .send(PreparationEvent::Progress { bytes: 1, total: 1 })
                .is_err()
        );
    }

    #[test]
    fn watch_failed_commit_never_starts_work_or_leaves_queue_active() {
        let (_fixture, mut ui, _) = QueueFixture::new();
        ui.record(|store| {
            store.pending[0].state = PendingState::Processing;
            Err("injected write failure".into())
        });
        assert!(ui.queue_active());
        finish_writes(&mut ui);
        assert_eq!(ui.store.pending[0].state, PendingState::Ready);
        assert!(!ui.queue_active());
        assert!(ui.monitoring_paused);
        assert!(ui.stopped);
        assert_eq!(ui.error.as_deref(), Some("injected write failure"));
    }

    #[test]
    fn watch_monitor_checkboxes_expose_distinct_profile_labels() {
        let (_fixture, mut ui, _) = QueueFixture::new();
        let mut second = ui.draft.clone();
        second.id = "second".into();
        Arc::make_mut(&mut ui.store).profiles.push(second);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default()
                .show(ctx, |panel| ui.profiles_ui(panel, &Settings::default()));
        });
        let tree = output.platform_output.accesskit_update.unwrap();
        for (i, profile) in ui.store.profiles.iter().enumerate() {
            let label = monitoring_label(profile, i);
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some(label.as_str())),
                "{label}"
            );
        }
    }

    #[test]
    fn preparation_spawn_failure_marks_the_exact_item_failed_without_leaving_busy_state() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        ui.run_completed = 2;
        ui.start_item_with_spawn(id.clone(), false, |work| {
            drop(work);
            Err(std::io::Error::other("injected thread spawn failure"))
        });
        finish_writes(&mut ui);
        assert_eq!(
            ui.store
                .pending
                .iter()
                .find(|item| item.id == id)
                .unwrap()
                .state,
            PendingState::Failed
        );
        assert!(!ui.is_busy());
        assert!(
            ui.preparation_cancel.is_none()
                && ui.preparation_done.is_none()
                && ui.preparation_item.is_none()
        );
        assert!(ui.error.as_ref().unwrap().contains("could not be started"));
        assert_eq!((ui.run_completed, ui.run_failed), (2, 1));
    }
    #[test]
    fn pause_survives_item_completion_and_resume_respects_manual_monitoring_pause() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        ui.manual_queue.push_back(id.clone());
        ui.pause_queue();
        ui.finish_queue_item(false);
        ui.poll(&egui::Context::default(), &Settings::default(), false);
        assert!(ui.queue_paused());
        assert!(ui.preparation.is_none());
        assert_eq!(ui.manual_queue.front(), Some(&id));
        ui.resume_queue();
        assert!(!ui.queue_paused());
        assert!(ui.monitoring_paused);
        ui.manual_queue.clear();
    }
    #[test]
    fn final_item_pause_does_not_strand_manual_work_or_start_another_automatic_job() {
        for automatic in [false, true] {
            let (_fixture, mut ui, _) = QueueFixture::new();
            ui.monitoring_paused = false;
            ui.active_automatic = automatic;
            ui.pause_queue();
            ui.finish_queue_item(false);
            assert!(!ui.queue_paused());
            assert_eq!(ui.monitoring_paused, automatic);
        }
    }
    #[test]
    fn completed_manual_checks_do_not_resume_paused_watch_work() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        let entry = &mut Arc::make_mut(&mut ui.store).pending[0];
        entry.output = ui.draft.output.join("source/generated.mkv");
        let metadata = std::fs::metadata(&entry.input).unwrap();
        entry.fingerprint.bytes = metadata.len();
        entry.fingerprint.modified_ns = metadata
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let cancelled = Arc::new(AtomicBool::new(false));
        let checks = ui
            .store
            .check_approvals(std::slice::from_ref(&id), &cancelled);
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(checks).unwrap();
        ui.approvals = Some(ApprovalTask {
            receiver,
            cancelled,
        });
        ui.pause_queue();

        ui.poll(&egui::Context::default(), &Settings::default(), false);
        finish_writes(&mut ui);

        assert!(ui.queue_paused());
        assert_eq!(ui.manual_queue.pop_front(), Some(id));
        assert!(ui.preparation.is_none());
        assert!(!ui.controller.is_busy());
    }

    #[test]
    fn preparation_panic_produces_a_terminal_error_for_its_original_item() {
        let (sender, receiver) = mpsc::sync_channel(8);
        let done = Arc::new(AtomicBool::new(false));
        finish_preparation("generated-item".into(), false, sender, done.clone(), |_| {
            panic!("injected preparation panic")
        });
        assert!(done.load(Ordering::Acquire));
        assert!(
            matches!(receiver.try_recv(), Ok(PreparationEvent::Finished(id, false, Err(message)))
            if id == "generated-item" && message.contains("stopped unexpectedly"))
        );
    }
    #[test]
    fn preparation_disconnect_marks_its_saved_item_failed_and_finishes_manual_run_unsuccessfully() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        let (sender, receiver) = mpsc::sync_channel(8);
        ui.preparation = Some(receiver);
        ui.preparation_item = Some((id.clone(), false));
        ui.run_completed = 2;
        drop(sender);
        ui.poll(&egui::Context::default(), &Settings::default(), false);
        finish_writes(&mut ui);
        ui.poll(&egui::Context::default(), &Settings::default(), false);
        assert_eq!(
            ui.store
                .pending
                .iter()
                .find(|item| item.id == id)
                .unwrap()
                .state,
            PendingState::Failed
        );
        assert!(ui.error.as_ref().unwrap().contains("stopped unexpectedly"));
        assert!(!ui.is_busy());
        assert_eq!(ui.take_completion(), Some(false));
    }
    #[test]
    fn snapshot_preserves_cpu_and_gpu_quality_meanings() {
        let mut profile = WatchProfile::default();
        let mut settings = Settings {
            encoder: "nvidia".into(),
            gpu_quality: 28,
            gpu_preset: "p5".into(),
            max_height: 720,
            max_frame_rate: "25".into(),
            ..Default::default()
        };
        snapshot(&mut profile, &settings);
        assert_eq!(profile.encode.encoder, "hevc_nvenc");
        assert_eq!(profile.encode.quality, 28);
        assert_eq!(profile.encode.max_height, Some(720));
        assert_eq!(profile.encode.max_frame_rate.as_deref(), Some("25"));
        assert!(snapshot_label(&profile).contains("25 fps Maximum"));
        assert_eq!(profile.container, "mkv");
        settings.encoder = "cpu".into();
        settings.crf = 21;
        settings.max_height = 0;
        settings.max_frame_rate = "original".into();
        snapshot(&mut profile, &settings);
        assert_eq!(profile.encode.encoder, "libx265");
        assert_eq!(profile.encode.quality, 21);
        assert_eq!(profile.encode.max_height, None);
        assert_eq!(profile.encode.max_frame_rate, None);
    }
    #[test]
    fn watch_encoding_snapshot_retains_advanced_choices_and_existing_output_scope() {
        let mut profile = WatchProfile {
            output_scope: "legacy".into(),
            ..Default::default()
        };
        let mut settings = Settings {
            encoder: "intel".into(),
            ..Default::default()
        };
        settings.advanced_encoding.video_codec = "h264".into();
        settings.advanced_encoding.rate_control = "bitrate".into();
        settings.advanced_encoding.video_bitrate_kbps = 3400;
        settings.advanced_encoding.audio_mode = "aac".into();
        settings.advanced_encoding.audio_channels = "stereo".into();
        settings.advanced_encoding.crop_left = 2;
        settings.omit_auxiliary_data_tracks = true;
        snapshot(&mut profile, &settings);
        assert!(profile.omit_auxiliary_data_tracks);
        assert_eq!(profile.encode.encoder, "h264_qsv");
        assert_eq!(profile.encode.advanced, settings.advanced_encoding);
        assert_eq!(profile.output_scope, "legacy");
        let label = snapshot_label(&profile);
        assert!(label.contains("Intel H.264"));
        assert!(label.contains("3400 kbit/s"));
        assert!(label.contains("Speed Automatic"));
        assert!(!label.contains("CRF"));
    }
    #[test]
    fn watch_guard_keeps_invalid_edits_and_reports_real_availability() {
        let mut offline = WatchFoldersUi::new(false);
        assert_eq!(offline.monitor_status(), "Monitoring unavailable");
        offline.persistence = true;
        assert_eq!(offline.monitor_status(), "No enabled profiles");
        let (_fixture, mut state, _) = QueueFixture::new();
        state.draft.name.clear();
        state.draft.enabled = true;
        state.draft_dirty = true;
        state.save_profile();
        assert!(state.shutdown_pending());
        assert!(!state.shutdown_blocked());
        finish_writes(&mut state);
        assert!(state.shutdown_blocked());
        assert!(state.save_failed() && state.dirty_profile());
        state.discard_profile();
        assert!(!state.dirty_profile());
        state.measured = true;
        state.fraction = 0.76;
        state.eta = Some(56.0);
        state.stop();
        assert!(!state.measured && state.fraction == 0.0 && state.eta.is_none());
    }
    #[test]
    fn verification_does_not_enable_real_monitoring() {
        let ui = WatchFoldersUi::new(false);
        assert!(!ui.persistence);
        assert!(!ui.is_busy());
        assert!(ui.store.profiles.is_empty());
    }
    #[test]
    fn navigation_has_three_stable_sections() {
        let mut ui = WatchFoldersUi::new(false);
        for index in 0..3 {
            ui.select_subtab(index);
            assert_eq!(ui.subtab_index(), index);
        }
    }
    #[test]
    fn profile_edits_remove_waiting_manual_items_and_prevent_successful_completion() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        ui.manual_queue.push_back(id);
        ui.run_completed = 1;
        ui.draft.name = "Changed Profile Name".into();
        ui.draft_dirty = true;
        ui.save_profile();
        finish_writes(&mut ui);
        assert!(ui.error.is_none());
        assert!(ui.manual_queue.is_empty());
        assert_eq!(ui.store.pending[0].state, PendingState::Review);
        assert_eq!(ui.run_failed, 1);
        ui.poll(&egui::Context::default(), &Settings::default(), false);
        assert_eq!(ui.take_completion(), Some(false));
        assert!(!ui.controller.is_busy());
    }
    #[test]
    fn a_prepared_manual_item_returned_to_review_is_never_dispatched() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        Arc::make_mut(&mut ui.store).pending[0].state = PendingState::Review;
        let (sender, receiver) = mpsc::channel();
        ui.preparation = Some(receiver);
        sender
            .send(PreparationEvent::Finished(
                id,
                false,
                Err("Preparation was superseded.".into()),
            ))
            .unwrap();
        ui.poll(&egui::Context::default(), &Settings::default(), false);
        finish_writes(&mut ui);
        ui.poll(&egui::Context::default(), &Settings::default(), false);
        assert!(ui.preparation.is_none());
        assert_eq!(ui.store.pending[0].state, PendingState::Review);
        assert!(!ui.controller.is_busy());
        assert_eq!(ui.take_completion(), Some(false));
    }
    #[test]
    fn history_reset_requires_confirmation_and_waits_for_active_work() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        let profile = ui.selected_profile.clone().unwrap();
        Arc::make_mut(&mut ui.store).profiles[0].mode = WatchMode::AutoProcessCopies;
        ui.confirm_history_reset(&profile);
        assert_eq!(ui.store.profiles[0].mode, WatchMode::AutoProcessCopies);
        ui.reset_history = Some(profile.clone());
        ui.manual_queue.push_back(id.clone());
        ui.confirm_history_reset(&profile);
        assert!(ui.modal_pending());
        assert_eq!(ui.store.pending[0].state, PendingState::Ready);
        ui.manual_queue.clear();
        ui.confirm_history_reset(&profile);
        finish_writes(&mut ui);
        assert!(!ui.modal_pending());
        assert_eq!(ui.store.profiles[0].mode, WatchMode::QueueForReview);
        assert_eq!(ui.store.pending[0].id, id);
        assert_eq!(ui.store.pending[0].state, PendingState::Review);
        assert!(!ui.controller.is_busy());
    }
    #[test]
    fn stopping_watched_source_checks_cancels_preparation_and_returns_approval_to_review() {
        let (_fixture, mut ui, id) = QueueFixture::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::sync_channel(8);
        ui.preparation = Some(receiver);
        ui.preparation_cancel = Some(cancel.clone());
        ui.preparation_done = Some(done.clone());
        assert!(ui.keep_awake());
        ui.paused = true;
        assert!(ui.keep_awake());
        done.store(true, Ordering::Release);
        assert!(!ui.keep_awake());
        sender
            .send(PreparationEvent::Progress {
                bytes: 5,
                total: 10,
            })
            .unwrap();
        sender
            .send(PreparationEvent::Finished(
                id.clone(),
                false,
                Err("Generated cancellation".into()),
            ))
            .unwrap();
        ui.stop();
        assert!(cancel.load(Ordering::Acquire));
        for _ in 0..2 {
            ui.poll(&egui::Context::default(), &Settings::default(), false);
        }
        finish_writes(&mut ui);
        assert!(ui.preparation.is_none());
        assert!(ui.preparation_cancel.is_none());
        assert_eq!(ui.store.pending[0].id, id);
        assert_eq!(ui.store.pending[0].state, PendingState::Review);
        assert!(!ui.controller.is_busy());
        assert!(!ui.keep_awake());
    }
}

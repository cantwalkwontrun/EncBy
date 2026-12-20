// Language: en-GB
//! A notification-area icon with its own native Windows message loop.
//! No worker operation is started here: every menu choice returns to the UI.
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

#[cfg(windows)]
#[path = "tray_menu.rs"]
mod menu;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PauseMode {
    #[default]
    Queue,
    CurrentVideo,
    ActiveVideos,
    CurrentTitle,
}

// A native popup can stay open through multiple queue transitions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkTarget {
    #[default]
    Idle,
    Controller(u64),
    MediaTools((u64, u64)),
    WatchFolders(u64),
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TrayState {
    pub target: WorkTarget,
    #[cfg(windows)]
    pub colours: menu::Colours,
    pub busy: bool,
    pub can_pause: bool,
    pub paused: bool,
    pub pause_pending: bool,
    pub pause_mode: PauseMode,
    pub stopping: bool,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayAction {
    ShowApp,
    ToggleApp,
    Settings,
    Pause(WorkTarget),
    Resume(WorkTarget),
    Stop(WorkTarget),
    OpenReports,
    Exit,
    Unavailable(String),
}

enum Command {
    Update(TrayState),
    TestActionAfter(TrayAction, std::time::Duration),
}

/// Query the actual main window on its owning UI thread. This does not show,
/// focus or minimise any window.
pub fn ui_window_visible() -> Option<bool> {
    #[cfg(windows)]
    {
        native::capture_ui_window().map(|window| window.visible())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Restore only this process's validated main window, including a stranded
/// minimised placement. This can run before egui resumes painting.
pub fn restore_ui_window() {
    #[cfg(windows)]
    if let Some(window) = native::capture_ui_window() {
        window.restore();
    }
}

/// Hide only the validated root window, synchronously on its owning thread.
pub fn hide_ui_window() -> bool {
    #[cfg(windows)]
    {
        native::capture_ui_window().is_some_and(|window| window.hide())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn request_display_off() -> Result<(), String> {
    #[cfg(windows)]
    {
        native::capture_ui_window()
            .ok_or_else(|| {
                "The app window is unavailable; displays were left unchanged.".to_string()
            })?
            .turn_off_displays()
    }
    #[cfg(not(windows))]
    {
        Err("Display sleep requires Windows.".into())
    }
}

pub fn ui_window_minimized() -> Option<bool> {
    #[cfg(windows)]
    {
        native::capture_ui_window().map(|window| window.minimized())
    }
    #[cfg(not(windows))]
    {
        None
    }
}
pub fn foreground_window_needs_restore() -> bool {
    #[cfg(windows)]
    {
        native::capture_ui_window().is_some_and(|window| window.foreground_needs_restore())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub struct Tray {
    window: isize,
    commands: mpsc::Sender<Command>,
    actions: mpsc::Receiver<TrayAction>,
    last_state: Mutex<Option<TrayState>>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    /// Returns only after the icon has been added successfully. On failure the
    /// caller must keep the application window visible.
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        // Capture on the GUI thread, before creating the native icon thread.
        // Windows may suppress ordinary redraw requests while its window is
        // hidden. A posted paint lets egui drain the action queue and restore it.
        let main_window = native::capture_ui_window();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake();
            if let Some(window) = &main_window {
                window.wake();
            }
        });
        let (commands, command_receiver) = mpsc::channel();
        let (action_sender, actions) = mpsc::channel();
        // The native thread may enter its message loop only after the UI accepts
        // its window. A buffered handshake can race the startup timeout and
        // leave a notification icon running without an owning Tray.
        let (ready_sender, ready) = mpsc::sync_channel(0);
        let thread = thread::Builder::new()
            .name("notification-area".into())
            .spawn(move || {
                native::run(
                    command_receiver,
                    action_sender,
                    wake,
                    main_window,
                    ready_sender,
                );
            })
            .map_err(|error| format!("Cannot start the notification-area icon: {error}"))?;
        match ready.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok(window)) => Ok(Self {
                window,
                commands,
                actions,
                last_state: Mutex::new(None),
                thread: Some(thread),
            }),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Do not block the UI indefinitely if Explorer is unresponsive.
                // Dropping `ready` makes the thread remove its icon and close its
                // private window if the shell call subsequently completes.
                drop(thread);
                Err(
                    "The notification-area icon did not respond. The app window will remain open."
                        .into(),
                )
            }
            result => {
                let _ = thread.join();
                Err(match result {
                    Ok(Err(message)) => message,
                    _ => "The notification-area thread stopped before it was ready.".into(),
                })
            }
        }
    }

    /// Identical states are coalesced, so calling this on each UI frame does not
    /// flood the native message queue.
    pub fn update(&self, state: TrayState) -> Result<(), String> {
        let mut previous = self
            .last_state
            .lock()
            .map_err(|_| "The notification-area state is unavailable.".to_string())?;
        if previous.as_ref() == Some(&state) {
            return Ok(());
        }
        self.commands
            .send(Command::Update(state.clone()))
            .map_err(|_| "The notification-area icon has stopped.".to_string())?;
        native::post(self.window, native::WM_UPDATE, 0, 0)?;
        *previous = Some(state);
        Ok(())
    }

    pub fn try_recv(&self) -> Option<TrayAction> {
        self.actions.try_recv().ok()
    }

    /// Integration-test bridge: exercise the real native message loop without
    /// opening a menu or sending input to another application's window.
    pub fn self_test_action(&self, action: TrayAction) -> Result<(), String> {
        if !std::env::args().any(|argument| {
            argument == "--tray-gui-self-test" || argument == "--hidden-cpu-gui-self-test"
        }) {
            return Err("Notification-area test actions require --tray-gui-self-test.".into());
        }
        native::post_action(self.window, action)
    }

    /// Schedule an action on the private native window. Its timer keeps running
    /// while egui is hidden and is cancelled automatically if the window closes.
    pub fn self_test_action_after(
        &self,
        action: TrayAction,
        delay: std::time::Duration,
    ) -> Result<(), String> {
        if !std::env::args().any(|argument| {
            argument == "--tray-gui-self-test" || argument == "--hidden-cpu-gui-self-test"
        }) {
            return Err("Notification-area test actions require --tray-gui-self-test.".into());
        }
        self.commands
            .send(Command::TestActionAfter(action, delay))
            .map_err(|_| "The notification-area icon has stopped.".to_string())?;
        native::post(self.window, native::WM_UPDATE, 0, 0)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            if !thread.is_finished() {
                let _ = native::post(self.window, native::WM_CLOSE, 0, 0);
            }
            // Normal shutdown joins immediately. An unresponsive shell must not
            // prevent the main UI from closing or disabling the icon.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
            while !thread.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(2));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

/// Exercises only the application's own native window, icon and menu; it never
/// sends input or messages to another application's window.
pub fn self_test() -> Result<Vec<&'static str>, String> {
    native::self_test()
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::{ffi::c_void, mem, ptr};

    pub(super) const WM_CLOSE: u32 = 0x0010;
    pub(super) const WM_UPDATE: u32 = 0x8001;
    const WM_TRAY: u32 = 0x8002;
    const WM_COMMAND: u32 = 0x0111;
    const WM_TIMER: u32 = 0x0113;
    const HEARTBEAT_TIMER: usize = 0x7fff_ffff;
    const WM_NCCREATE: u32 = 0x0081;
    const WM_NCDESTROY: u32 = 0x0082;
    const WM_DESTROY: u32 = 0x0002;
    const WM_CONTEXTMENU: u32 = 0x007b;
    const WM_LBUTTONUP: u32 = 0x0202;
    const WM_RBUTTONUP: u32 = 0x0205;
    const NIN_SELECT: u32 = 0x0400;
    const NIN_KEYSELECT: u32 = 0x0401;
    const GWLP_USERDATA: i32 = -21;
    const NIM_ADD: u32 = 0;
    const NIM_MODIFY: u32 = 1;
    const NIM_DELETE: u32 = 2;
    const NIM_SETVERSION: u32 = 4;
    const NIF_MESSAGE: u32 = 1;
    const NIF_ICON: u32 = 2;
    const NIF_TIP: u32 = 4;
    const NIF_SHOWTIP: u32 = 0x80;
    pub(super) const SHOW: usize = 1001;
    pub(super) const SETTINGS: usize = 1002;
    pub(super) const PAUSE: usize = 1003;
    pub(super) const RESUME: usize = 1004;
    pub(super) const STOP: usize = 1005;
    pub(super) const REPORTS: usize = 1006;
    pub(super) const EXIT: usize = 1007;
    static NEXT_CLASS: AtomicU32 = AtomicU32::new(1);

    type Handle = isize;
    #[cfg(test)]
    use crate::windows_native::take_message;
    use crate::windows_native::{Message, Point};
    #[repr(C)]
    struct WindowClass {
        size: u32,
        style: u32,
        procedure: Option<unsafe extern "system" fn(Handle, u32, usize, isize) -> isize>,
        class_extra: i32,
        window_extra: i32,
        instance: Handle,
        icon: Handle,
        cursor: Handle,
        background: Handle,
        menu: *const u16,
        class_name: *const u16,
        small_icon: Handle,
    }
    #[repr(C)]
    struct CreateData {
        parameter: *mut c_void,
        instance: Handle,
        menu: Handle,
        parent: Handle,
        height: i32,
        width: i32,
        y: i32,
        x: i32,
        style: i32,
        name: *const u16,
        class: *const u16,
        extended_style: u32,
    }
    #[repr(C)]
    struct Guid {
        first: u32,
        second: u16,
        third: u16,
        tail: [u8; 8],
    }
    #[repr(C)]
    struct NotifyIcon {
        size: u32,
        window: Handle,
        id: u32,
        flags: u32,
        callback: u32,
        icon: Handle,
        tip: [u16; 128],
        state: u32,
        state_mask: u32,
        information: [u16; 256],
        version: u32,
        information_title: [u16; 64],
        information_flags: u32,
        guid: Guid,
        balloon_icon: Handle,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(class: *const WindowClass) -> u16;
        fn UnregisterClassW(class_name: *const u16, instance: Handle) -> i32;
        fn CreateWindowExW(
            extended_style: u32,
            class: *const u16,
            name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Handle,
            menu: Handle,
            instance: Handle,
            parameter: *mut c_void,
        ) -> Handle;
        fn DefWindowProcW(window: Handle, message: u32, wparam: usize, lparam: isize) -> isize;
        fn SetWindowLongPtrW(window: Handle, index: i32, value: isize) -> isize;
        fn GetWindowLongPtrW(window: Handle, index: i32) -> isize;
        fn GetMessageW(message: *mut Message, window: Handle, minimum: u32, maximum: u32) -> i32;
        fn TranslateMessage(message: *const Message) -> i32;
        fn DispatchMessageW(message: *const Message) -> isize;
        fn PostMessageW(window: Handle, message: u32, wparam: usize, lparam: isize) -> i32;
        fn PostQuitMessage(exit_code: i32);
        fn DestroyWindow(window: Handle) -> i32;
        fn LoadIconW(instance: Handle, resource: *const u16) -> Handle;
        fn GetSystemMetrics(index: i32) -> i32;
        fn LoadImageW(
            instance: Handle,
            name: *const u16,
            kind: u32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> Handle;
        fn DestroyIcon(icon: Handle) -> i32;
        fn RegisterWindowMessageW(message: *const u16) -> u32;
        fn CreatePopupMenu() -> Handle;
        fn AppendMenuW(menu: Handle, flags: u32, item: usize, text: *const u16) -> i32;
        #[cfg(test)]
        fn GetMenuStringW(
            menu: Handle,
            item: u32,
            text: *mut u16,
            capacity: i32,
            flags: u32,
        ) -> i32;
        fn DestroyMenu(menu: Handle) -> i32;
        fn TrackPopupMenu(
            menu: Handle,
            flags: u32,
            x: i32,
            y: i32,
            reserved: i32,
            window: Handle,
            rectangle: *const c_void,
        ) -> i32;
        fn SetForegroundWindow(window: Handle) -> i32;
        fn GetForegroundWindow() -> Handle;
        fn GetCursorPos(point: *mut Point) -> i32;
        fn EnumThreadWindows(
            thread: u32,
            callback: Option<unsafe extern "system" fn(Handle, isize) -> i32>,
            parameter: isize,
        ) -> i32;
        fn GetWindow(window: Handle, command: u32) -> Handle;
        fn SendMessageTimeoutW(
            window: Handle,
            message: u32,
            wparam: usize,
            lparam: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
        fn GetWindowThreadProcessId(window: Handle, process: *mut u32) -> u32;
        fn SetTimer(
            window: Handle,
            event: usize,
            interval: u32,
            callback: Option<unsafe extern "system" fn(Handle, u32, usize, u32)>,
        ) -> usize;
        fn KillTimer(window: Handle, event: usize) -> i32;
        fn GetMenuState(menu: Handle, item: u32, flags: u32) -> u32;
        fn IsWindow(window: Handle) -> i32;
        fn IsWindowVisible(window: Handle) -> i32;
        fn ShowWindow(window: Handle, command: i32) -> i32;
        fn IsIconic(window: Handle) -> i32;

    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(message: u32, data: *const NotifyIcon) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(module: *const u16) -> Handle;
        fn GetCurrentThreadId() -> u32;
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
    fn error(operation: &str) -> String {
        format!("{operation}: {}", std::io::Error::last_os_error())
    }

    #[derive(Clone, Copy)]
    pub(super) struct UiWindowWake {
        window: Handle,
        process: u32,
        thread: u32,
    }

    impl UiWindowWake {
        fn matches(&self, window: Handle) -> bool {
            if unsafe { IsWindow(window) } == 0 {
                return false;
            }
            let mut process = 0;
            let thread = unsafe { GetWindowThreadProcessId(window, &mut process) };
            if process != self.process
                || thread != self.thread
                || unsafe { GetWindow(window, 4) } != 0
            {
                return false;
            }
            let mut title = [0u16; 64];
            let mut length = 0usize;
            // The tray runs on another thread. Never block its activation loop
            // indefinitely while querying a rendering thread's window title.
            if unsafe {
                SendMessageTimeoutW(
                    window,
                    0x000d,
                    title.len(),
                    title.as_mut_ptr() as isize,
                    0x22,
                    100,
                    &mut length,
                )
            } == 0
            {
                return false;
            }
            let length = length.min(title.len() - 1) as i32;
            length > 0
                && title[..length as usize]
                    .iter()
                    .copied()
                    .eq(crate::APP_NAME.encode_utf16())
        }

        pub(super) fn restore(&self) -> bool {
            if !self.matches(self.window) {
                return false;
            }
            crate::instance::restore_window(self.window);
            true
        }

        pub(super) fn hide(&self) -> bool {
            if !self.matches(self.window) {
                return false;
            }
            unsafe {
                ShowWindow(self.window, 0);
            }
            unsafe { IsWindowVisible(self.window) == 0 }
        }

        pub(super) fn minimized(&self) -> bool {
            self.matches(self.window) && unsafe { IsIconic(self.window) } != 0
        }
        pub(super) fn foreground_needs_restore(&self) -> bool {
            // A deliberate SW_HIDE can briefly leave a stale foreground
            // association. Repair stranded placements, not hidden windows.
            self.matches(self.window)
                && unsafe { GetForegroundWindow() } == self.window
                && unsafe { IsWindowVisible(self.window) != 0 && IsIconic(self.window) == 0 }
                && !crate::instance::window_is_usable(self.window)
        }

        pub(super) fn turn_off_displays(&self) -> Result<(), String> {
            self.display_off_with(|window, message, wparam, lparam| unsafe {
                PostMessageW(window, message, wparam, lparam)
            })
        }
        fn display_off_with(
            &self,
            post: impl FnOnce(Handle, u32, usize, isize) -> i32,
        ) -> Result<(), String> {
            if !self.matches(self.window) {
                return Err("The app window is unavailable; displays were left unchanged.".into());
            }
            // WM_SYSCOMMAND / SC_MONITORPOWER / power-off, sent only to the
            // validated main window. DefWindowProc performs normal display sleep.
            if post(self.window, 0x0112, 0xf170, 2) == 0 {
                return Err(error("Windows could not request display sleep"));
            }
            Ok(())
        }

        pub(super) fn wake(&self) -> bool {
            self.matches(self.window) && post(self.window, 0x000f, 0, 0).is_ok()
        }

        pub(super) fn visible(&self) -> bool {
            self.matches(self.window)
                && unsafe { IsWindowVisible(self.window) } != 0
                && unsafe { IsIconic(self.window) } == 0
                && crate::instance::window_is_usable(self.window)
        }

        fn hidden(&self) -> bool {
            self.matches(self.window)
                && (unsafe { IsWindowVisible(self.window) } == 0
                    || unsafe { IsIconic(self.window) } != 0
                    || !crate::instance::window_is_usable(self.window))
        }
    }

    pub(super) fn capture_ui_window() -> Option<UiWindowWake> {
        struct Capture {
            candidate: UiWindowWake,
            found: bool,
        }
        unsafe extern "system" fn inspect(window: Handle, parameter: isize) -> i32 {
            let capture = unsafe { &mut *(parameter as *mut Capture) };
            if capture.candidate.matches(window) {
                capture.candidate.window = window;
                capture.found = true;
                0
            } else {
                1
            }
        }
        let mut capture = Capture {
            candidate: UiWindowWake {
                window: 0,
                process: std::process::id(),
                thread: unsafe { GetCurrentThreadId() },
            },
            found: false,
        };
        unsafe {
            EnumThreadWindows(
                capture.candidate.thread,
                Some(inspect),
                (&mut capture as *mut Capture) as isize,
            );
        }
        capture.found.then_some(capture.candidate)
    }

    pub(super) fn post(
        window: Handle,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> Result<(), String> {
        if unsafe { PostMessageW(window, message, wparam, lparam) } != 0 {
            Ok(())
        } else {
            Err(error("Cannot contact the notification-area icon"))
        }
    }

    pub(super) fn post_action(window: Handle, action: TrayAction) -> Result<(), String> {
        let id = match action {
            TrayAction::ShowApp => SHOW,
            TrayAction::ToggleApp => return Err("Toggle is not a menu action.".into()),
            TrayAction::Settings => SETTINGS,
            TrayAction::Pause(_) => PAUSE,
            TrayAction::Resume(_) => RESUME,
            TrayAction::Stop(_) => STOP,
            TrayAction::OpenReports => REPORTS,
            TrayAction::Exit => EXIT,
            TrayAction::Unavailable(_) => return Err("Icon failure is not a menu action.".into()),
        };
        post(window, WM_COMMAND, id, 0)
    }

    struct WindowState {
        commands: mpsc::Receiver<Command>,
        actions: mpsc::Sender<TrayAction>,
        wake: Arc<dyn Fn() + Send + Sync>,
        state: TrayState,
        icon: NotifyIcon,
        added: bool,
        version_four: bool,
        taskbar_created: u32,
        test_actions: Vec<(usize, TrayAction)>,
        next_test_timer: usize,
        ui_window: Option<UiWindowWake>,
        heartbeat_timer: usize,
    }

    fn icon_activated(event: u32, version_four: bool) -> bool {
        match event {
            NIN_KEYSELECT | NIN_SELECT => true,
            WM_LBUTTONUP => !version_four,
            _ => false,
        }
    }

    impl WindowState {
        fn wake_ui(&self) {
            // A UI wake callback must never unwind across the Win32 ABI.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.wake)()));
        }

        fn emit(&self, action: TrayAction) {
            let restore = matches!(action, TrayAction::ShowApp | TrayAction::Settings);
            if self.actions.send(action).is_ok() {
                if restore && let Some(window) = self.ui_window {
                    window.restore();
                }
                self.wake_ui();
            }
        }

        fn add_icon(&mut self) -> Result<(), String> {
            self.icon.flags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            if unsafe { Shell_NotifyIconW(NIM_ADD, &self.icon) } == 0 {
                self.added = false;
                return Err(error("Cannot add the notification-area icon"));
            }
            self.added = true;
            self.icon.version = 4;
            self.version_four = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &self.icon) } != 0;
            Ok(())
        }

        fn remove_icon(&mut self) {
            if self.added {
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &self.icon);
                }
                self.added = false;
            }
        }

        fn update(&mut self, state: TrayState) {
            self.state = state;
            self.icon.tip = tooltip(&self.state.status);
            if !self.added {
                if let Err(message) = self.add_icon() {
                    self.emit(TrayAction::Unavailable(message));
                }
            } else if unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.icon) } == 0 {
                self.remove_icon();
                if let Err(message) = self.add_icon() {
                    self.emit(TrayAction::Unavailable(message));
                }
            }
        }

        fn choose(&self, id: usize) {
            if let Some(action) = menu_action(id, &self.state) {
                self.emit(action);
            }
        }

        fn schedule_test_action(
            &mut self,
            window: Handle,
            action: TrayAction,
            delay: std::time::Duration,
        ) {
            let timer = self.next_test_timer;
            self.next_test_timer = self.next_test_timer.wrapping_add(1).max(1);
            let interval = delay.as_millis().clamp(1, 0x7fff_ffff) as u32;
            let assigned = unsafe { SetTimer(window, timer, interval, None) };
            if assigned == 0 {
                self.emit(TrayAction::Unavailable(error(
                    "Cannot schedule the notification-area test action",
                )));
            } else {
                self.test_actions.push((assigned, action));
            }
        }

        fn stop_timers(&mut self) {
            if self.heartbeat_timer != 0 {
                unsafe {
                    KillTimer(self.icon.window, self.heartbeat_timer);
                }
                self.heartbeat_timer = 0;
            }
            for (timer, _) in self.test_actions.drain(..) {
                unsafe {
                    KillTimer(self.icon.window, timer);
                }
            }
        }
    }

    fn context_menu(
        window: Handle,
        state: &TrayState,
        position: Option<Point>,
    ) -> Result<Option<usize>, String> {
        let mut point = position.unwrap_or(Point { x: -1, y: -1 });
        if point.x == -1 && point.y == -1 && unsafe { GetCursorPos(&mut point) } == 0 {
            return Err(error("Cannot position the notification-area menu"));
        }
        let placement = menu::Placement::at(point.x, point.y);
        let mut menu = create_menu(state)?;
        if let Some(paint) = menu::Paint::new(state.colours, placement.dpi, entries(state)) {
            if paint.attach(menu.0) {
                menu.1 = Some(paint);
            } else {
                // A partial setup must never leave undrawable rows in a popup.
                menu = create_menu(state)?;
            }
        }
        placement.limit_height(menu.0);
        let (x, y) = placement.origin(menu.1.is_some());
        unsafe {
            SetForegroundWindow(window);
        }
        // The temporary menu is owned here and destroyed on every path. This
        // nested message loop uses a snapshot: no WindowState reference is held
        // while Windows may call our window procedure again.
        let selected = menu::during_popup(menu.1.clone(), || unsafe {
            TrackPopupMenu(
                menu.0,
                0x100 | 0x80 | 0x02 | placement.flags,
                x,
                y,
                0,
                window,
                ptr::null(),
            )
        });
        let _ = post(window, 0, 0, 0);
        Ok((selected != 0).then_some(selected as usize))
    }

    fn tooltip(status: &str) -> [u16; 128] {
        let mut output = [0; 128];
        let label = if status.trim().is_empty() {
            crate::APP_NAME.into()
        } else {
            format!("{}\n{}", crate::APP_NAME, status.replace(['\0', '\r'], ""))
        };
        let mut length = 0;
        for character in label.chars() {
            let mut units = [0; 2];
            let encoded = character.encode_utf16(&mut units);
            if length + encoded.len() >= output.len() {
                break;
            }
            output[length..length + encoded.len()].copy_from_slice(encoded);
            length += encoded.len();
        }
        output
    }

    struct Menu(Handle, Option<std::rc::Rc<menu::Paint>>);
    impl Drop for Menu {
        fn drop(&mut self) {
            unsafe {
                DestroyMenu(self.0);
            }
        }
    }

    pub(super) fn entries(state: &TrayState) -> [(usize, &'static str); 10] {
        let (pause_label, stop_label) = match (state.pause_mode, state.pause_pending) {
            (PauseMode::Queue, _) => ("Pause Queue", "Stop Queue"),
            (PauseMode::CurrentVideo, false) => ("Stop After Current Video", "Stop && Restore"),
            (PauseMode::CurrentVideo, true) => ("Stopping After Current Video", "Stop && Restore"),
            (PauseMode::ActiveVideos, false) => ("Stop After Active Videos", "Stop && Restore"),
            (PauseMode::ActiveVideos, true) => ("Stopping After Active Videos", "Stop && Restore"),
            (PauseMode::CurrentTitle, false) => ("Stop After Current Title", "Stop Disc Task"),
            (PauseMode::CurrentTitle, true) => ("Stopping After Current Title", "Stop Disc Task"),
        };
        let resume_label = if state.pause_mode == PauseMode::CurrentTitle && state.pause_pending {
            "Cancel Stop After Title"
        } else {
            "Resume"
        };
        [
            (SHOW, "Show EncBy"),
            (SETTINGS, "App Settings"),
            (0, ""),
            (PAUSE, pause_label),
            (RESUME, resume_label),
            (STOP, stop_label),
            (0, ""),
            (REPORTS, "Open Job Reports"),
            (0, ""),
            (EXIT, "Exit"),
        ]
    }

    fn create_menu(state: &TrayState) -> Result<Menu, String> {
        let handle = unsafe { CreatePopupMenu() };
        if handle == 0 {
            return Err(error("Cannot create the notification-area menu"));
        }
        let menu = Menu(handle, None);
        for (id, label) in entries(state) {
            let flags = if id == 0 {
                0x800
            } else if menu_action(id, state).is_none() {
                1
            } else {
                0
            };
            if unsafe { AppendMenuW(handle, flags, id, wide(label).as_ptr()) } == 0 {
                return Err(error("Cannot populate the notification-area menu"));
            }
        }
        Ok(menu)
    }

    pub(super) fn menu_action(id: usize, state: &TrayState) -> Option<TrayAction> {
        match id {
            SHOW => Some(TrayAction::ShowApp),
            SETTINGS => Some(TrayAction::Settings),
            PAUSE
                if state.busy
                    && state.can_pause
                    && !state.paused
                    && !state.pause_pending
                    && !state.stopping =>
            {
                Some(TrayAction::Pause(state.target))
            }
            RESUME
                if state.busy
                    && state.can_pause
                    && (state.paused
                        || state.pause_mode == PauseMode::CurrentTitle && state.pause_pending)
                    && !state.stopping =>
            {
                Some(TrayAction::Resume(state.target))
            }
            STOP if state.busy && !state.stopping => Some(TrayAction::Stop(state.target)),
            REPORTS => Some(TrayAction::OpenReports),
            EXIT => Some(TrayAction::Exit),
            _ => None,
        }
    }

    pub(super) fn on_tray_thread(window: Handle) -> bool {
        // SAFETY: Both queries return thread IDs without retaining the handle.
        unsafe { GetWindowThreadProcessId(window, ptr::null_mut()) == GetCurrentThreadId() }
    }

    unsafe extern "system" fn window_procedure(
        window: Handle,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if unsafe { menu::handle_message(message, wparam, lparam) } {
            return 1;
        }
        if message == WM_NCCREATE {
            let creation = unsafe { &*(lparam as *const CreateData) };
            unsafe {
                SetWindowLongPtrW(window, GWLP_USERDATA, creation.parameter as isize);
            }
        }
        let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut WindowState;
        if !pointer.is_null() {
            let state = unsafe { &mut *pointer };
            if message == state.taskbar_created {
                state.added = false;
                if let Err(message) = state.add_icon() {
                    state.emit(TrayAction::Unavailable(message));
                }
                return 0;
            }
            match message {
                WM_UPDATE => {
                    // Coalesce queued updates as well as identical UI frames.
                    let mut latest = None;
                    while let Ok(command) = state.commands.try_recv() {
                        match command {
                            Command::Update(update) => latest = Some(update),
                            Command::TestActionAfter(action, delay) => {
                                state.schedule_test_action(window, action, delay)
                            }
                        }
                    }
                    if let Some(update) = latest {
                        state.update(update);
                    }
                    return 0;
                }
                WM_TIMER => {
                    if state.heartbeat_timer != 0 && wparam == state.heartbeat_timer {
                        if state.ui_window.is_some_and(|window| window.hidden()) {
                            state.wake_ui();
                        }
                        return 0;
                    }
                    if let Some(index) = state
                        .test_actions
                        .iter()
                        .position(|(timer, _)| *timer == wparam)
                    {
                        unsafe {
                            KillTimer(window, wparam);
                        }
                        let (_, action) = state.test_actions.remove(index);
                        if let Err(message) = post_action(window, action) {
                            state.emit(TrayAction::Unavailable(message));
                        }
                        return 0;
                    }
                }
                WM_TRAY => {
                    let event = if state.version_four {
                        lparam as u32 & 0xffff
                    } else {
                        lparam as u32
                    };
                    if icon_activated(event, state.version_four) {
                        // Only a confirmed hidden window needs a native wake. A title
                        // query can time out while the UI thread is processing events.
                        let action = if state.ui_window.is_some_and(|window| window.hidden()) {
                            TrayAction::ShowApp
                        } else {
                            TrayAction::ToggleApp
                        };
                        state.emit(action);
                        return 0;
                    }
                    match event {
                        WM_CONTEXTMENU | WM_RBUTTONUP => {
                            let point = state.version_four.then_some(Point {
                                x: (wparam as u16 as i16) as i32,
                                y: ((wparam >> 16) as u16 as i16) as i32,
                            });
                            let snapshot = state.state.clone();
                            let selection = context_menu(window, &snapshot, point);
                            let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) }
                                as *mut WindowState;
                            if !pointer.is_null() {
                                let state = unsafe { &*pointer };
                                match selection {
                                    Ok(Some(id)) => {
                                        if let Some(action) = menu_action(id, &snapshot) {
                                            state.emit(action);
                                        }
                                    }
                                    Err(message) => state.emit(TrayAction::Unavailable(message)),
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                    return 0;
                }
                WM_COMMAND => {
                    state.choose(wparam & 0xffff);
                    return 0;
                }
                WM_CLOSE => {
                    unsafe {
                        DestroyWindow(window);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    state.stop_timers();
                    state.remove_icon();
                    unsafe {
                        PostQuitMessage(0);
                    }
                    return 0;
                }
                WM_NCDESTROY => unsafe {
                    SetWindowLongPtrW(window, GWLP_USERDATA, 0);
                },
                _ => {}
            }
        }
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    struct TrayIcon(Handle);

    impl TrayIcon {
        fn load(instance: Handle, size: i32) -> Option<Self> {
            const IMAGE_ICON: u32 = 1;
            // Load the pixel art at the notification area's size. LoadIconW
            // otherwise picks the large resource and Explorer shrinks it.
            let handle =
                unsafe { LoadImageW(instance, 101usize as *const u16, IMAGE_ICON, size, size, 0) };
            (handle != 0).then(|| Self(handle))
        }
    }

    impl Drop for TrayIcon {
        fn drop(&mut self) {
            // Only the non-shared LoadImageW result belongs to this thread.
            unsafe {
                DestroyIcon(self.0);
            }
        }
    }

    pub(super) fn run(
        commands: mpsc::Receiver<Command>,
        actions: mpsc::Sender<TrayAction>,
        wake: Arc<dyn Fn() + Send + Sync>,
        ui_window: Option<UiWindowWake>,
        ready: mpsc::SyncSender<Result<Handle, String>>,
    ) {
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        let class_name = wide(&format!(
            "VideoCompression.NotificationArea.{}.{}",
            std::process::id(),
            NEXT_CLASS.fetch_add(1, Ordering::Relaxed)
        ));
        let class = WindowClass {
            size: mem::size_of::<WindowClass>() as u32,
            style: 0,
            procedure: Some(window_procedure),
            class_extra: 0,
            window_extra: 0,
            instance,
            icon: 0,
            cursor: 0,
            background: 0,
            menu: ptr::null(),
            class_name: class_name.as_ptr(),
            small_icon: 0,
        };
        if unsafe { RegisterClassExW(&class) } == 0 {
            let _ = ready.send(Err(error("Cannot register the notification-area window")));
            return;
        }
        let outcome = (|| -> Result<(), String> {
            let taskbar_created =
                unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
            if taskbar_created == 0 {
                return Err(error("Cannot subscribe to notification-area recovery"));
            }
            const SM_CXSMICON: i32 = 49;
            let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
            let tray_icon = TrayIcon::load(instance, size);
            let mut icon = tray_icon.as_ref().map_or_else(
                || unsafe { LoadIconW(instance, 101usize as *const u16) },
                |owned| owned.0,
            );
            if icon == 0 {
                icon = unsafe { LoadIconW(0, 32512usize as *const u16) };
            }
            if icon == 0 {
                return Err(error("Cannot load the notification-area icon"));
            }
            let mut data: NotifyIcon = unsafe { mem::zeroed() };
            data.size = mem::size_of::<NotifyIcon>() as u32;
            data.id = 1;
            data.icon = icon;
            data.callback = WM_TRAY;
            data.tip = tooltip("");
            let mut state = Box::new(WindowState {
                commands,
                actions,
                wake,
                state: TrayState::default(),
                icon: data,
                added: false,
                version_four: false,
                taskbar_created,
                test_actions: Vec::new(),
                next_test_timer: 1,
                ui_window,
                heartbeat_timer: 0,
            });
            // This is an ordinary invisible top-level window, not a message-only
            // window, so Explorer's TaskbarCreated broadcast reaches it.
            let window = unsafe {
                CreateWindowExW(
                    0x80,
                    class_name.as_ptr(),
                    wide("EncBy Notification Area").as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    instance,
                    (&mut *state as *mut WindowState).cast(),
                )
            };
            if window == 0 {
                return Err(error("Cannot create the notification-area window"));
            }
            state.icon.window = window;
            if let Err(message) = state.add_icon() {
                unsafe {
                    DestroyWindow(window);
                }
                return Err(message);
            }
            state.heartbeat_timer = unsafe { SetTimer(window, HEARTBEAT_TIMER, 1000, None) };
            if state.heartbeat_timer == 0 {
                let message = error("Cannot start the notification-area refresh timer");
                unsafe {
                    DestroyWindow(window);
                }
                return Err(message);
            }
            if ready.send(Ok(window)).is_err() {
                state.remove_icon();
                unsafe {
                    DestroyWindow(window);
                }
                return Ok(());
            }
            let mut message: Message = unsafe { mem::zeroed() };
            loop {
                let result = unsafe { GetMessageW(&mut message, 0, 0, 0) };
                if result == 0 {
                    break;
                }
                if result == -1 {
                    state.emit(TrayAction::Unavailable(error(
                        "The notification-area message loop stopped",
                    )));
                    break;
                }
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            state.stop_timers();
            state.remove_icon();
            unsafe {
                DestroyWindow(window);
            }
            Ok(())
        })();
        if let Err(message) = outcome {
            let _ = ready.send(Err(message));
        }
        unsafe {
            UnregisterClassW(class_name.as_ptr(), instance);
        }
    }

    pub(super) fn self_test() -> Result<Vec<&'static str>, String> {
        fn require(condition: bool, message: &str) -> Result<(), String> {
            if condition {
                Ok(())
            } else {
                Err(message.into())
            }
        }
        let state = TrayState {
            busy: true,
            can_pause: true,
            ..Default::default()
        };
        let menu = create_menu(&state)?;
        require(
            unsafe { GetMenuState(menu.0, PAUSE as u32, 0) } & 3 == 0,
            "Pause should be enabled during processing.",
        )?;
        require(
            unsafe { GetMenuState(menu.0, RESUME as u32, 0) } & 3 != 0,
            "Resume should be disabled before pausing.",
        )?;
        drop(menu);
        let tray = Tray::new(Arc::new(|| {}))?;
        let window = tray.window;
        require(
            unsafe { IsWindow(window) } != 0,
            "The notification-area window was not created.",
        )?;
        let check_action = |id, expected| -> Result<(), String> {
            post(window, WM_COMMAND, id, 0)?;
            let actual = tray
                .actions
                .recv_timeout(std::time::Duration::from_secs(3))
                .map_err(|error| format!("Notification-area action timed out: {error}"))?;
            require(
                actual == expected,
                "The notification-area action did not match the selected menu item.",
            )
        };
        // Simulate Explorer losing this icon, then deliver the broadcast only
        // to our own hidden window. Explorer and other applications are untouched.
        let mut icon: NotifyIcon = unsafe { mem::zeroed() };
        icon.size = mem::size_of::<NotifyIcon>() as u32;
        icon.window = window;
        icon.id = 1;
        require(
            unsafe { Shell_NotifyIconW(NIM_DELETE, &icon) } != 0,
            "Cannot remove the test icon before recovery.",
        )?;
        let taskbar_created = unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) };
        post(window, taskbar_created, 0, 0)?;
        check_action(SHOW, TrayAction::ShowApp)?;
        tray.update(state)?;
        check_action(PAUSE, TrayAction::Pause(WorkTarget::Idle))?;
        tray.update(TrayState {
            busy: true,
            can_pause: true,
            paused: true,
            ..Default::default()
        })?;
        check_action(RESUME, TrayAction::Resume(WorkTarget::Idle))?;
        check_action(STOP, TrayAction::Stop(WorkTarget::Idle))?;
        check_action(SETTINGS, TrayAction::Settings)?;
        tray.commands
            .send(Command::TestActionAfter(
                TrayAction::Settings,
                std::time::Duration::from_millis(30),
            ))
            .map_err(|error| error.to_string())?;
        post(window, WM_UPDATE, 0, 0)?;
        require(
            tray.actions
                .recv_timeout(std::time::Duration::from_secs(3))
                .ok()
                == Some(TrayAction::Settings),
            "The delayed Settings action did not fire independently of GUI frames.",
        )?;
        check_action(REPORTS, TrayAction::OpenReports)?;
        post(window, WM_TRAY, 0, NIN_SELECT as isize)?;
        require(
            tray.actions
                .recv_timeout(std::time::Duration::from_secs(3))
                .ok()
                == Some(TrayAction::ToggleApp),
            "Activating the icon did not request a window toggle.",
        )?;
        check_action(EXIT, TrayAction::Exit)?;
        require(
            unsafe { IsWindow(window) } != 0,
            "Exit must request UI shutdown rather than terminate the process.",
        )?;
        drop(tray);
        require(
            unsafe { IsWindow(window) } == 0,
            "The notification-area window was not destroyed on shutdown.",
        )?;
        Ok(vec![
            "Native Menu State",
            "Icon And Window Creation",
            "Explorer Icon Recovery",
            "Pause And Resume Routing",
            "Stop Routing",
            "Settings Routing",
            "Delayed Settings Routing",
            "Open Reports Routing",
            "Single-Click Window Toggle",
            "Exit Requests UI Shutdown",
            "Icon And Window Cleanup",
        ])
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn tooltip_is_terminated_and_does_not_split_surrogates() {
            let tip = tooltip(&"🟣".repeat(100));
            let end = tip.iter().position(|unit| *unit == 0).unwrap();
            assert!(end <= 127);
            assert!(String::from_utf16(&tip[..end]).is_ok());
            let cleaned = tooltip("ready\0hidden\r");
            let end = cleaned.iter().position(|unit| *unit == 0).unwrap();
            assert_eq!(
                String::from_utf16(&cleaned[..end]).unwrap(),
                "EncBy\nreadyhidden"
            );
        }

        #[test]
        fn embedded_film_reel_loads_at_notification_sizes() {
            let instance = unsafe { GetModuleHandleW(ptr::null()) };
            for size in [16, 20, 24, 32] {
                assert!(TrayIcon::load(instance, size).is_some(), "icon at {size}px");
            }
        }

        #[test]
        fn icon_activation_ignores_duplicate_mouse_notifications() {
            assert!(icon_activated(NIN_SELECT, true));
            assert!(icon_activated(NIN_KEYSELECT, true));
            assert!(icon_activated(WM_LBUTTONUP, false));
            assert!(!icon_activated(WM_LBUTTONUP, true));
            assert!(!icon_activated(0x0203, true));
            assert!(!icon_activated(WM_CONTEXTMENU, true));
        }

        #[test]
        fn menu_only_enables_valid_worker_controls() {
            let mut state = TrayState::default();
            assert_eq!(menu_action(STOP, &state), None);
            assert_eq!(menu_action(PAUSE, &state), None);
            assert_eq!(menu_action(RESUME, &state), None);
            state.busy = true;
            assert_eq!(
                menu_action(STOP, &state),
                Some(TrayAction::Stop(state.target))
            );
            assert_eq!(menu_action(PAUSE, &state), None);
            state.can_pause = true;
            assert_eq!(
                menu_action(PAUSE, &state),
                Some(TrayAction::Pause(state.target))
            );
            state.paused = true;
            assert_eq!(
                menu_action(RESUME, &state),
                Some(TrayAction::Resume(state.target))
            );
            assert_eq!(menu_action(PAUSE, &state), None);
            state.stopping = true;
            assert_eq!(menu_action(RESUME, &state), None);
            assert_eq!(menu_action(STOP, &state), None);
            assert_eq!(menu_action(EXIT, &state), Some(TrayAction::Exit));
        }

        #[test]
        fn native_pause_caption_reflects_the_active_operation() {
            for (mode, expected) in [
                (PauseMode::Queue, "Pause Queue"),
                (PauseMode::CurrentVideo, "Stop After Current Video"),
                (PauseMode::ActiveVideos, "Stop After Active Videos"),
                (PauseMode::CurrentTitle, "Stop After Current Title"),
            ] {
                let state = TrayState {
                    busy: true,
                    can_pause: true,
                    pause_mode: mode,
                    ..Default::default()
                };
                let menu = create_menu(&state).unwrap();
                let mut label = [0u16; 64];
                let size = unsafe {
                    GetMenuStringW(
                        menu.0,
                        PAUSE as u32,
                        label.as_mut_ptr(),
                        label.len() as i32,
                        0,
                    )
                };
                assert_eq!(String::from_utf16_lossy(&label[..size as usize]), expected);
            }
        }

        #[test]
        fn themed_menu_preserves_native_names_states_and_measurement() {
            use windows_sys::Win32::UI::{
                Controls::{MEASUREITEMSTRUCT, ODT_MENU},
                WindowsAndMessaging::{GetMenuItemInfoW, MENUITEMINFOW, MIIM_DATA, WM_MEASUREITEM},
            };
            let state = TrayState {
                pause_mode: PauseMode::ActiveVideos,
                pause_pending: true,
                ..Default::default()
            };
            let mut previous = 0;
            for dpi in [96, 144, 192] {
                let mut popup = create_menu(&state).unwrap();
                let paint = std::rc::Rc::new(
                    menu::Paint::for_dpi(state.colours, dpi, entries(&state)).unwrap(),
                );
                assert!(paint.attach(popup.0));
                popup.1 = Some(paint);
                let mut label = [0u16; 80];
                let show_len =
                    unsafe { GetMenuStringW(popup.0, SHOW as u32, label.as_mut_ptr(), 80, 0) };
                assert_eq!(
                    String::from_utf16_lossy(&label[..show_len as usize]),
                    "Show EncBy"
                );
                let len =
                    unsafe { GetMenuStringW(popup.0, PAUSE as u32, label.as_mut_ptr(), 80, 0) };
                assert_eq!(
                    String::from_utf16_lossy(&label[..len as usize]),
                    "Stopping After Active Videos"
                );
                assert_ne!(unsafe { GetMenuState(popup.0, PAUSE as u32, 0) } & 3, 0);
                let mut native = MENUITEMINFOW {
                    cbSize: size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_DATA,
                    ..Default::default()
                };
                assert_ne!(
                    unsafe { GetMenuItemInfoW(popup.0 as _, PAUSE as u32, 0, &mut native) },
                    0
                );
                let mut size = MEASUREITEMSTRUCT {
                    CtlType: ODT_MENU,
                    itemData: native.dwItemData,
                    ..Default::default()
                };
                let data = ptr::from_mut(&mut size) as isize;
                menu::during_popup(popup.1.clone(), || {
                    assert!(unsafe { menu::handle_message(WM_MEASUREITEM, 0, data) });
                });
                assert!(!unsafe { menu::handle_message(WM_MEASUREITEM, 0, data) });
                assert!(size.itemWidth > previous && size.itemHeight >= 30 * dpi / 96);
                previous = size.itemWidth;
            }
        }

        #[test]
        fn popup_actions_retain_the_opening_queue_identity() {
            let opened = TrayState {
                busy: true,
                can_pause: true,
                target: WorkTarget::Controller(4),
                ..Default::default()
            };
            for target in [
                WorkTarget::Controller(5),
                WorkTarget::WatchFolders(4),
                WorkTarget::MediaTools((4, 0)),
            ] {
                let next = TrayState {
                    target,
                    ..opened.clone()
                };
                for id in [PAUSE, STOP] {
                    assert_ne!(menu_action(id, &opened), menu_action(id, &next));
                }
                assert_eq!(menu_action(SETTINGS, &opened), menu_action(SETTINGS, &next));
                assert_ne!(
                    menu_action(
                        RESUME,
                        &TrayState {
                            paused: true,
                            ..opened.clone()
                        }
                    ),
                    menu_action(
                        RESUME,
                        &TrayState {
                            paused: true,
                            ..next
                        }
                    )
                );
            }
        }

        #[test]
        fn native_menu_flags_match_worker_state() {
            let state = TrayState {
                busy: true,
                can_pause: true,
                ..Default::default()
            };
            let menu = create_menu(&state).unwrap();
            unsafe {
                assert_eq!(GetMenuState(menu.0, PAUSE as u32, 0) & 3, 0);
                assert_ne!(GetMenuState(menu.0, RESUME as u32, 0) & 3, 0);
                assert_eq!(GetMenuState(menu.0, STOP as u32, 0) & 3, 0);
            }
        }

        #[test]
        fn pending_title_stop_exposes_native_cancel_without_claiming_paused() {
            let state = TrayState {
                busy: true,
                can_pause: true,
                pause_pending: true,
                pause_mode: PauseMode::CurrentTitle,
                ..Default::default()
            };
            assert!(!state.paused);
            assert_eq!(menu_action(PAUSE, &state), None);
            assert_eq!(
                menu_action(RESUME, &state),
                Some(TrayAction::Resume(state.target))
            );
            let menu = create_menu(&state).unwrap();
            let mut label = [0u16; 128];
            unsafe {
                assert_ne!(GetMenuState(menu.0, PAUSE as u32, 0) & 3, 0);
                assert_eq!(GetMenuState(menu.0, RESUME as u32, 0) & 3, 0);
                let size = GetMenuStringW(
                    menu.0,
                    RESUME as u32,
                    label.as_mut_ptr(),
                    label.len() as i32,
                    0,
                );
                assert_eq!(
                    String::from_utf16_lossy(&label[..size as usize]),
                    "Cancel Stop After Title"
                );
            }
            let video_pending = TrayState {
                pause_mode: PauseMode::ActiveVideos,
                ..state
            };
            assert_eq!(
                menu_action(RESUME, &video_pending),
                None,
                "A video drain does not offer unsupported cancellation"
            );
        }

        #[test]
        fn native_window_routes_actions_and_destroys_on_drop() {
            let tray = Tray::new(Arc::new(|| {})).unwrap();
            let window = tray.window;
            assert_ne!(unsafe { IsWindow(window) }, 0);
            tray.update(TrayState {
                busy: true,
                can_pause: true,
                ..Default::default()
            })
            .unwrap();
            post(window, WM_COMMAND, PAUSE, 0).unwrap();
            assert_eq!(
                tray.actions
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap(),
                TrayAction::Pause(WorkTarget::Idle)
            );
            tray.update(TrayState {
                busy: true,
                can_pause: true,
                paused: true,
                ..Default::default()
            })
            .unwrap();
            post(window, WM_COMMAND, RESUME, 0).unwrap();
            assert_eq!(
                tray.actions
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap(),
                TrayAction::Resume(WorkTarget::Idle)
            );
            tray.update(TrayState {
                busy: true,
                can_pause: true,
                pause_pending: true,
                pause_mode: PauseMode::CurrentTitle,
                ..Default::default()
            })
            .unwrap();
            post(window, WM_COMMAND, RESUME, 0).unwrap();
            assert_eq!(
                tray.actions
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap(),
                TrayAction::Resume(WorkTarget::Idle),
                "The native cancel command must reach the existing UI"
            );
            post(window, WM_COMMAND, SETTINGS, 0).unwrap();
            assert_eq!(
                tray.actions
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap(),
                TrayAction::Settings
            );
            post(window, WM_TRAY, 0, NIN_SELECT as isize).unwrap();
            assert_eq!(
                tray.actions
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap(),
                TrayAction::ToggleApp
            );
            post(window, WM_COMMAND, EXIT, 0).unwrap();
            assert_eq!(
                tray.actions
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap(),
                TrayAction::Exit
            );
            assert_ne!(
                unsafe { IsWindow(window) },
                0,
                "Exit only requests UI shutdown"
            );
            drop(tray);
            assert_eq!(unsafe { IsWindow(window) }, 0);
        }

        #[test]
        fn native_self_test_includes_explorer_icon_recovery() {
            assert!(self_test().unwrap().contains(&"Explorer Icon Recovery"));
        }

        #[test]
        fn hidden_own_root_window_accepts_native_wake() {
            unsafe extern "system" fn synthetic_procedure(
                window: Handle,
                message: u32,
                wparam: usize,
                lparam: isize,
            ) -> isize {
                unsafe { DefWindowProcW(window, message, wparam, lparam) }
            }
            let instance = unsafe { GetModuleHandleW(ptr::null()) };
            let class_name = wide(&format!(
                "VideoCompression.NativeWakeTest.{}",
                NEXT_CLASS.fetch_add(1, Ordering::Relaxed)
            ));
            let class = WindowClass {
                size: mem::size_of::<WindowClass>() as u32,
                style: 0,
                procedure: Some(synthetic_procedure),
                class_extra: 0,
                window_extra: 0,
                instance,
                icon: 0,
                cursor: 0,
                background: 0,
                menu: ptr::null(),
                class_name: class_name.as_ptr(),
                small_icon: 0,
            };
            assert_ne!(unsafe { RegisterClassExW(&class) }, 0);
            let window = unsafe {
                CreateWindowExW(
                    0x80,
                    class_name.as_ptr(),
                    wide("EncBy").as_ptr(),
                    0,
                    0,
                    0,
                    400,
                    300,
                    0,
                    0,
                    instance,
                    ptr::null_mut(),
                )
            };
            assert_ne!(window, 0);
            let wake =
                capture_ui_window().expect("The synthetic root window belongs to this test thread");
            assert_eq!(wake.window, window);
            // Inspect the actual native message contract without posting a
            // monitor-power message, even to this generated test window.
            wake.display_off_with(|target, message, command, power| {
                assert_eq!(target, window);
                assert_eq!((message, command, power), (0x0112, 0xf170, 2));
                1
            })
            .unwrap();

            assert_eq!(crate::tray::ui_window_visible(), Some(false));
            // Restore only this generated, non-taskbar window, without focus.
            unsafe {
                ShowWindow(window, 4);
            }
            assert_eq!(crate::tray::ui_window_visible(), Some(true));
            assert!(crate::tray::hide_ui_window());
            assert_eq!(crate::tray::ui_window_visible(), Some(false));
            assert!(
                !wake.foreground_needs_restore(),
                "Intentional hiding must not trigger placement recovery"
            );

            assert!(wake.wake());
            let mut message = Message::default();
            assert!(
                take_message(&mut message, window, 0x000f, 0x000f),
                "Explicit paints must reach the hidden root window"
            );
            assert_eq!(message.hwnd, window);
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let callback_calls = calls.clone();
            let tray = Tray::new(Arc::new(move || {
                callback_calls.fetch_add(1, Ordering::Relaxed);
            }))
            .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut heartbeat_paint = false;
            while !heartbeat_paint && std::time::Instant::now() < deadline {
                // Pump only this test's own GUI window, including its sent
                // WM_GETTEXT queries, while waiting for the native heartbeat.
                while take_message(&mut message, window, 0, 0) {
                    if message.message == 0x000f && calls.load(Ordering::Relaxed) > 0 {
                        heartbeat_paint = true;
                    }
                    unsafe {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(
                heartbeat_paint,
                "The hidden root must receive a heartbeat without a tray action"
            );
            // Tray activation must restore natively before the renderer drains
            // its action queue. Exercise hidden, minimised and stranded states.
            for state in 0..3 {
                match state {
                    0 => unsafe {
                        ShowWindow(window, 0);
                    },
                    1 => unsafe {
                        ShowWindow(window, 6);
                    },
                    _ => crate::instance::strand_test_window(window),
                }
                assert!(!wake.visible(), "Generated state must need restoration");
                if state == 1 {
                    assert!(
                        !wake.foreground_needs_restore(),
                        "Genuine minimisation must remain a hide request"
                    );
                }
                post(tray.window, WM_COMMAND, SHOW, 0).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while !wake.visible() && std::time::Instant::now() < deadline {
                    while take_message(&mut message, window, 0, 0) {
                        unsafe {
                            TranslateMessage(&message);
                            DispatchMessageW(&message);
                        }
                    }
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                assert!(
                    wake.visible(),
                    "Tray Show must restore generated state {state} before UI consumption"
                );
                assert!(crate::instance::window_is_usable(window));
            }

            drop(tray);
            unsafe {
                DestroyWindow(window);
            }
            assert!(!wake.wake(), "A destroyed window must not receive a wake");
            assert!(
                wake.display_off_with(|_, _, _, _| panic!(
                    "A destroyed window must not receive display commands"
                ))
                .is_err()
            );

            unsafe {
                UnregisterClassW(class_name.as_ptr(), instance);
            }
        }
    }
}

#[cfg(not(windows))]
mod native {
    use super::*;
    pub(super) const WM_CLOSE: u32 = 0;
    pub(super) const WM_UPDATE: u32 = 0;
    #[derive(Clone, Copy)]
    pub(super) struct UiWindowWake;
    impl UiWindowWake {
        pub(super) fn wake(&self) -> bool {
            false
        }
    }
    pub(super) fn capture_ui_window() -> Option<UiWindowWake> {
        None
    }
    pub(super) fn post(_: isize, _: u32, _: usize, _: isize) -> Result<(), String> {
        Err("The notification-area icon requires Windows.".into())
    }
    pub(super) fn post_action(_: isize, _: TrayAction) -> Result<(), String> {
        Err("The notification-area icon requires Windows.".into())
    }
    pub(super) fn run(
        _: mpsc::Receiver<Command>,
        _: mpsc::Sender<TrayAction>,
        _: Arc<dyn Fn() + Send + Sync>,
        _: Option<UiWindowWake>,
        ready: mpsc::SyncSender<Result<isize, String>>,
    ) {
        let _ = ready.send(Err("The notification-area icon requires Windows.".into()));
    }
    pub(super) fn self_test() -> Result<Vec<&'static str>, String> {
        Err("The notification-area icon requires Windows.".into())
    }
}

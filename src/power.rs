// Language: en-GB
//! UI-thread power management and a cancellable, session-only shutdown timer.
use std::os::windows::process::CommandExt;
use std::{
    marker::PhantomData,
    path::PathBuf,
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

const ES_CONTINUOUS: u32 = 0x8000_0000;
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
const NO_WINDOW: u32 = 0x0800_0000;
type Result<T> = std::result::Result<T, String>;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadExecutionState(flags: u32) -> u32;
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
}

fn test_invocation() -> bool {
    cfg!(test)
        || std::env::args_os().any(|argument| argument.to_string_lossy().contains("self-test"))
        || std::env::var_os("VIDEO_COMPRESSION_SMOKE_JSON").is_some()
}

fn execution_state(flags: u32) -> u32 {
    // Explicit fixtures must never alter the host's sleep behaviour.
    if test_invocation() {
        return flags;
    }
    unsafe { SetThreadExecutionState(flags) }
}

/// Keep this guard on the UI thread: Windows execution requirements belong to
/// the calling thread. Display sleep remains available; user actions override
/// this request. Constructing the guard does not change any power setting.
pub struct PowerGuard {
    required: bool,
    api: Box<dyn FnMut(u32) -> u32>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl PowerGuard {
    pub fn new() -> Self {
        Self {
            required: false,
            api: Box::new(execution_state),
            _thread_bound: PhantomData,
        }
    }

    #[cfg(test)]
    pub fn is_required(&self) -> bool {
        self.required
    }

    pub fn set_required(&mut self, required: bool) -> Result<()> {
        if self.required == required {
            return Ok(());
        }
        let flags = ES_CONTINUOUS | if required { ES_SYSTEM_REQUIRED } else { 0 };
        if (self.api)(flags) == 0 {
            return Err(if required {
                "Windows could not enable sleep prevention."
            } else {
                "Windows could not release sleep prevention."
            }
            .into());
        }
        self.required = required;
        Ok(())
    }

    #[cfg(test)]
    fn with_api(api: impl FnMut(u32) -> u32 + 'static) -> Self {
        Self {
            required: false,
            api: Box::new(api),
            _thread_bound: PhantomData,
        }
    }
}

impl Default for PowerGuard {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for PowerGuard {
    fn drop(&mut self) {
        let _ = self.set_required(false);
    }
}

/// A one-shot delay lets the initiating mouse click finish before display sleep.
/// It does not pause workers or change the system sleep-prevention requirement.
#[derive(Default)]
pub struct DisplayOffRequest {
    deadline: Option<Instant>,
}
impl DisplayOffRequest {
    pub fn is_pending(&self) -> bool {
        self.deadline.is_some()
    }
    pub fn remaining_seconds(&self, now: Instant) -> Option<u64> {
        self.deadline.and_then(|deadline| {
            let remaining = deadline.saturating_duration_since(now);
            (!remaining.is_zero())
                .then(|| remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0))
        })
    }
    pub fn arm(&mut self, now: Instant) -> Result<()> {
        self.deadline = Some(
            now.checked_add(Duration::from_secs(2))
                .ok_or("The display-off delay is unavailable.")?,
        );
        Ok(())
    }
    pub fn cancel(&mut self) {
        self.deadline = None;
    }
    pub fn take_due(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|due| now >= due) {
            self.deadline = None;
            true
        } else {
            false
        }
    }
}

/// Mirrors the existing monitor utility: post a display-sleep command to the
/// owned main window. No display configuration or power-plan setting changes.
pub fn request_display_off() -> Result<()> {
    if test_invocation() {
        return Err("Turning off displays is disabled during test runs.".into());
    }
    crate::tray::request_display_off()
}

/// No external action is attached to this state. The caller must explicitly
/// request shutdown after take_due succeeds, and cancel on new work or errors.
#[derive(Default)]
pub struct ShutdownCountdown {
    deadline: Option<Instant>,
}

impl ShutdownCountdown {
    pub fn arm(&mut self, now: Instant, delay: Duration) -> Result<()> {
        self.cancel();
        if delay.is_zero() {
            return Err("The shutdown countdown must allow time to cancel.".into());
        }
        self.deadline = Some(
            now.checked_add(delay)
                .ok_or("The shutdown countdown is too long.")?,
        );
        Ok(())
    }

    pub fn is_armed(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn remaining_seconds(&self, now: Instant) -> Option<u64> {
        self.deadline.map(|deadline| {
            let remaining = deadline.saturating_duration_since(now);
            remaining
                .as_secs()
                .saturating_add(u64::from(remaining.subsec_nanos() != 0))
        })
    }

    pub fn cancel(&mut self) -> bool {
        self.deadline.take().is_some()
    }

    pub fn take_due(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            true
        } else {
            false
        }
    }
}

/// Called only after an explicitly enabled completion countdown. No forced
/// application closure is requested, so Windows can honour unsaved-work blocks.
pub fn request_shutdown() -> Result<()> {
    if test_invocation() {
        return Err("Automatic shutdown is disabled during test runs.".into());
    }
    let mut directory = vec![0_u16; 32_768];
    let length =
        unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    if length == 0 || length >= directory.len() {
        return Err("The Windows shutdown command is unavailable.".into());
    }
    let executable = PathBuf::from(
        String::from_utf16(&directory[..length])
            .map_err(|_| "The Windows system folder is invalid.")?,
    )
    .join("shutdown.exe");
    let result = Command::new(executable)
        .creation_flags(NO_WINDOW)
        .args(["/s", "/t", "0"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|_| "The Windows shutdown command could not be started.".to_owned())?;
    if result.status.success() {
        return Ok(());
    }
    let detail = format!(
        "{} {}",
        String::from_utf8_lossy(&result.stdout).trim(),
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Err(format!(
        "Windows did not accept the shutdown request ({}). {}",
        result.status,
        detail.chars().take(1_000).collect::<String>()
    )
    .trim()
    .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn display_off_waits_for_the_click_to_finish_and_runs_once() {
        let now = Instant::now();
        let mut request = DisplayOffRequest::default();
        request.arm(now).unwrap();
        assert!(!request.take_due(now + Duration::from_millis(1999)));
        assert!(request.is_pending());
        assert!(request.take_due(now + Duration::from_secs(2)));
        assert!(!request.is_pending());
        assert!(!request.take_due(now + Duration::from_secs(20)));
    }
    #[test]
    fn display_off_cancellation_and_rearming_never_reuse_an_old_deadline() {
        let now = Instant::now();
        let mut request = DisplayOffRequest::default();
        request.arm(now).unwrap();
        request.cancel();
        assert!(!request.take_due(now + Duration::from_secs(3)));
        request.arm(now + Duration::from_secs(4)).unwrap();
        assert!(!request.take_due(now + Duration::from_secs(5)));
        assert!(request.take_due(now + Duration::from_secs(6)));
    }
    #[test]
    fn tests_cannot_turn_off_host_displays() {
        assert!(request_display_off().is_err());
    }

    #[test]
    fn sleep_requirement_is_coalesced_and_released_without_display_requirement() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = calls.clone();
        let mut guard = PowerGuard::with_api(move |flags| {
            recorded.borrow_mut().push(flags);
            1
        });
        guard.set_required(true).unwrap();
        guard.set_required(true).unwrap();
        assert!(guard.is_required());
        guard.set_required(false).unwrap();
        assert!(!guard.is_required());
        drop(guard);
        assert_eq!(
            *calls.borrow(),
            [ES_CONTINUOUS | ES_SYSTEM_REQUIRED, ES_CONTINUOUS]
        );
    }

    #[test]
    fn drop_releases_an_active_sleep_requirement() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let recorded = calls.clone();
        {
            let mut guard = PowerGuard::with_api(move |flags| {
                recorded.borrow_mut().push(flags);
                1
            });
            guard.set_required(true).unwrap();
        }
        assert_eq!(
            *calls.borrow(),
            [ES_CONTINUOUS | ES_SYSTEM_REQUIRED, ES_CONTINUOUS]
        );
    }

    #[test]
    fn failed_power_updates_retain_state_for_retry() {
        let fail = Rc::new(RefCell::new(true));
        let state = fail.clone();
        let mut guard = PowerGuard::with_api(move |_| u32::from(!*state.borrow()));
        assert!(guard.set_required(true).is_err());
        assert!(!guard.is_required());
        *fail.borrow_mut() = false;
        guard.set_required(true).unwrap();
        *fail.borrow_mut() = true;
        assert!(guard.set_required(false).is_err());
        assert!(guard.is_required());
        *fail.borrow_mut() = false;
        guard.set_required(false).unwrap();
    }

    #[test]
    fn countdown_rounds_up_and_fires_once_at_its_deadline() {
        let now = Instant::now();
        let mut countdown = ShutdownCountdown::default();
        assert!(!countdown.is_armed());
        countdown.arm(now, Duration::from_secs(60)).unwrap();
        assert_eq!(
            countdown.remaining_seconds(now + Duration::from_millis(1)),
            Some(60)
        );
        assert_eq!(
            countdown.remaining_seconds(now + Duration::from_millis(59_001)),
            Some(1)
        );
        assert!(!countdown.take_due(now + Duration::from_millis(59_999)));
        assert!(countdown.take_due(now + Duration::from_secs(60)));
        assert!(!countdown.take_due(now + Duration::from_secs(61)));
        assert_eq!(countdown.remaining_seconds(now), None);
    }

    #[test]
    fn cancellation_and_invalid_rearming_cannot_leave_shutdown_pending() {
        let now = Instant::now();
        let mut countdown = ShutdownCountdown::default();
        countdown.arm(now, Duration::from_secs(60)).unwrap();
        assert!(countdown.cancel());
        assert!(!countdown.take_due(now + Duration::from_secs(120)));
        countdown.arm(now, Duration::from_secs(60)).unwrap();
        assert!(countdown.arm(now, Duration::ZERO).is_err());
        assert!(!countdown.is_armed());
    }

    #[test]
    fn tests_cannot_request_host_shutdown() {
        assert!(request_shutdown().is_err());
    }
}

#[cfg(test)]
mod display_countdown_tests {
    #[test]
    fn display_countdown_changes_only_at_whole_seconds_and_cancels() {
        use super::*;
        let now = Instant::now();
        let mut r = DisplayOffRequest::default();
        assert_eq!(r.remaining_seconds(now), None);
        r.arm(now).unwrap();
        for (ms, expected) in [
            (0, Some(2)),
            (999, Some(2)),
            (1000, Some(1)),
            (1999, Some(1)),
            (2000, None),
        ] {
            assert_eq!(
                r.remaining_seconds(now + Duration::from_millis(ms)),
                expected
            );
        }
        assert!(!r.take_due(now + Duration::from_millis(1999)));
        r.cancel();
        assert_eq!(r.remaining_seconds(now), None);
        assert!(!r.take_due(now + Duration::from_secs(2)));
    }
}

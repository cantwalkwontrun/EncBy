// Language: en-GB
//! Shared Windows message and process-time ABI used by the UI and worker launcher.
#![deny(clippy::undocumented_unsafe_blocks)]

use std::io;

#[repr(C)]
#[derive(Default)]
pub(crate) struct Point {
    pub(crate) x: i32,
    pub(crate) y: i32,
}

// WinUser.h defines the extra lPrivate field only for _MAC.
#[repr(C)]
#[derive(Default)]
pub(crate) struct Message {
    pub(crate) hwnd: isize,
    pub(crate) message: u32,
    pub(crate) wparam: usize,
    pub(crate) lparam: isize,
    time: u32,
    point: Point,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn PeekMessageW(message: *mut Message, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
}

pub(crate) fn take_message(message: &mut Message, window: isize, first: u32, last: u32) -> bool {
    const PM_REMOVE: u32 = 1;
    // SAFETY: message is a writable MSG with the SDK layout, and the call
    // has exclusive access to it for the duration of the message lookup.
    unsafe { PeekMessageW(message, window, first, last, PM_REMOVE) != 0 }
}

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn ticks(self) -> u64 {
        (u64::from(self.high) << 32) | u64::from(self.low)
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> isize;
    fn GetProcessTimes(
        process: isize,
        created: *mut FileTime,
        exited: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
}

pub(crate) struct ProcessTimes {
    pub(crate) created: u64,
    pub(crate) cpu_ticks: u64,
}

pub(crate) fn current_process_times() -> io::Result<ProcessTimes> {
    let mut created = FileTime::default();
    let mut exited = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    // SAFETY: The current process pseudo-handle needs no close. Each result
    // points to a distinct writable FILETIME for this call.
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(ProcessTimes {
        created: created.ticks(),
        cpu_ticks: kernel.ticks().saturating_add(user.ticks()),
    })
}

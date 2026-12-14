// Language: en-GB
//! A suspended child assigned to a private kill-on-close job before it runs.
#![deny(clippy::undocumented_unsafe_blocks)]

use std::{
    ffi::c_void,
    io,
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::CommandExt,
    },
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus},
};

const EXTENDED_LIMIT_INFORMATION: u32 = 9;
const KILL_ON_JOB_CLOSE: u32 = 0x2000;
const CREATE_SUSPENDED: u32 = 0x4;
const SNAPSHOT_THREADS: u32 = 0x4;
const SUSPEND_RESUME: u32 = 0x2;

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    minimum: usize,
    maximum: usize,
    active: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}
#[repr(C)]
#[derive(Default)]
struct Limits {
    basic: BasicLimits,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process: usize,
    peak_job: usize,
}
#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    id: u32,
    owner: u32,
    priority: i32,
    delta: i32,
    flags: u32,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> isize;
    fn SetInformationJobObject(
        job: isize,
        class: u32,
        information: *const c_void,
        length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
    fn TerminateJobObject(job: isize, exit: u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> isize;
    fn Thread32First(snapshot: isize, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: isize, entry: *mut ThreadEntry) -> i32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn ResumeThread(thread: isize) -> u32;
}
fn error(context: &str) -> String {
    format!("{context}: {}", std::io::Error::last_os_error())
}

pub(crate) struct OwnedProcess {
    child: Child,
    job: Option<OwnedHandle>,
}
impl OwnedProcess {
    /// Flags replace Command's previous creation flags; supply all desired flags.
    ///
    /// # Errors
    ///
    /// Returns the failing step and OS error when the private job or suspended
    /// process cannot be prepared. An existing child is stopped on failure.
    pub(crate) fn spawn(command: &mut Command, flags: u32) -> Result<Self, String> {
        // SAFETY: Null arguments request a new unnamed job with default security.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle == 0 {
            return Err(error("Create media process job"));
        }
        // SAFETY: The successful call transferred a job handle we own.
        let job = unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) };
        let limits = Limits {
            basic: BasicLimits {
                flags: KILL_ON_JOB_CLOSE,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: The job is live and the repr(C) limits match the selected
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION layout and supplied size.
        let configured = unsafe {
            SetInformationJobObject(
                handle,
                EXTENDED_LIMIT_INFORMATION,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of::<Limits>() as u32,
            )
        };
        if configured == 0 {
            return Err(error("Configure media process job"));
        }
        command.creation_flags(flags | CREATE_SUSPENDED);
        let child = command
            .spawn()
            .map_err(|error| format!("Start media tool: {error}"))?;
        // SAFETY: Both owners retain live handles for the call. The child is
        // suspended so it cannot start work ahead of assignment.
        let assigned = unsafe { AssignProcessToJobObject(handle, child.as_raw_handle() as isize) };
        let owned = Self {
            child,
            job: Some(job),
        };
        if assigned == 0 {
            return Err(error("Assign media process job"));
        }
        resume_suspended_thread(owned.child.id())?;
        Ok(owned)
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    #[cfg(test)]
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn terminate_tree(&mut self) {
        if let Some(job) = self.job.take() {
            // SAFETY: This is our private live job handle. Close it after
            // termination so kill-on-close remains available as a fallback.
            unsafe {
                TerminateJobObject(job.as_raw_handle() as isize, 1);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        self.terminate_tree();
    }
}

fn resume_suspended_thread(process_id: u32) -> Result<(), String> {
    // SAFETY: These arguments request a thread-only snapshot with no pointers.
    let snapshot = unsafe { CreateToolhelp32Snapshot(SNAPSHOT_THREADS, 0) };
    if snapshot == -1 {
        return Err(error("Inspect suspended media thread"));
    }
    // SAFETY: The result is a new snapshot handle transferred to this caller.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot as RawHandle) };
    let entry_size = std::mem::size_of::<ThreadEntry>() as u32;
    let mut entry = ThreadEntry {
        size: entry_size,
        usage: 0,
        id: 0,
        owner: 0,
        priority: 0,
        delta: 0,
        flags: 0,
    };
    // SAFETY: The snapshot is live and entry has the required layout and size.
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle() as isize, &mut entry) };
    while found != 0 {
        if entry.owner == process_id {
            // SAFETY: The thread ID came from the snapshot. Request only resume
            // access and decline handle inheritance.
            let thread = unsafe { OpenThread(SUSPEND_RESUME, 0, entry.id) };
            if thread == 0 {
                return Err(error("Open suspended media thread"));
            }
            // SAFETY: OpenThread returned a new handle with ownership.
            let thread = unsafe { OwnedHandle::from_raw_handle(thread as RawHandle) };
            // SAFETY: The live handle was opened with suspend/resume access.
            if unsafe { ResumeThread(thread.as_raw_handle() as isize) } == u32::MAX {
                return Err(error("Resume media thread"));
            }
            return Ok(());
        }
        entry.size = entry_size;
        // SAFETY: The snapshot and output buffer remain live. Restore dwSize
        // because the previous call may have changed it.
        found = unsafe { Thread32Next(snapshot.as_raw_handle() as isize, &mut entry) };
    }
    Err("The suspended media tool's primary thread could not be found.".into())
}

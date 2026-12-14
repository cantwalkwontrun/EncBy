// Language: en-GB
//! One CPU allowance shared by processing children. The GUI is never assigned.
//! The budget job deliberately has no termination limits. In particular, closing
//! its handle must not interrupt the authoritative runner's recovery work.
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

pub const MIN_LIMIT: u8 = 10;
pub const MAX_LIMIT: u8 = 100;
type Result<T> = std::result::Result<T, String>;
const BACKGROUND_FLAG: u8 = 0x80;
// Keep percentage and mode in a single snapshot for worker threads.
static POLICY: AtomicU8 = AtomicU8::new(MAX_LIMIT);
static REVISION: AtomicU64 = AtomicU64::new(0);

pub fn limit() -> u8 {
    POLICY.load(Ordering::Acquire) & !BACKGROUND_FLAG
}
pub fn background_enabled() -> bool {
    POLICY.load(Ordering::Acquire) & BACKGROUND_FLAG != 0
}
pub(crate) fn background_encoder_threads() -> Option<usize> {
    let policy = POLICY.load(Ordering::Acquire);
    if policy & BACKGROUND_FLAG == 0 {
        return None;
    }
    let logical_cpus = std::thread::available_parallelism().map_or(1, |cpus| cpus.get());
    Some(encoder_threads_for_limit(
        logical_cpus,
        policy & !BACKGROUND_FLAG,
    ))
}

fn encoder_threads_for_limit(logical_cpus: usize, percent: u8) -> usize {
    logical_cpus
        .saturating_mul(usize::from(percent))
        .div_ceil(100)
        .clamp(1, 8)
}

pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}
pub fn supported() -> bool {
    #[cfg(windows)]
    {
        native::with_job(|_| Ok(())).is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}
pub fn set_policy(percent: u8, background: bool) -> Result<()> {
    if !(MIN_LIMIT..=MAX_LIMIT).contains(&percent) {
        return Err("Choose a CPU limit from 10% to 100%.".into());
    }
    let requested = percent | if background { BACKGROUND_FLAG } else { 0 };
    if POLICY.load(Ordering::Acquire) == requested {
        return Ok(());
    }
    #[cfg(windows)]
    {
        native::with_job(|job| {
            let previous = POLICY.load(Ordering::Acquire);
            if previous == requested {
                return Ok(());
            }
            let previous_limit = previous & !BACKGROUND_FLAG;
            let mode_changed = (previous ^ requested) & BACKGROUND_FLAG != 0;
            if mode_changed && let Some(error) = &job.priority_error {
                return Err(error.clone());
            }
            if previous_limit != percent {
                job.set_limit(percent)?;
            }
            if mode_changed && let Err(priority_error) = job.set_priority(background) {
                if previous_limit != percent
                    && let Err(rollback_error) = job.set_limit(previous_limit)
                {
                    // The last successful rate remains effective. Publish it so retry
                    // and UI readback can reconcile the actual policy.
                    POLICY.store(percent | (previous & BACKGROUND_FLAG), Ordering::Release);
                    REVISION.fetch_add(1, Ordering::Release);
                    return Err(format!(
                        "{priority_error}. The CPU limit is {percent}% because restoring {previous_limit}% failed: {rollback_error}"
                    ));
                }
                return Err(priority_error);
            }
            POLICY.store(requested, Ordering::Release);
            REVISION.fetch_add(1, Ordering::Release);
            Ok(())
        })
    }
    #[cfg(not(windows))]
    {
        Err("Live CPU scheduling requires Windows CPU rate control.".into())
    }
}

/// Only call for a newly created, suspended child owned by this application.
/// Assignment must precede its private kill-on-close safety job and execution.
#[cfg(windows)]
pub(crate) fn assign(child: &std::process::Child) -> Result<()> {
    native::assign_owned(child)
}

/// The recovery runner intentionally has no kill-on-close process guard. Its
/// existing owner/control protocol remains responsible for stopping/restoring.
#[cfg(windows)]
pub(crate) fn spawn_recovery_runner(
    command: &mut std::process::Command,
) -> Result<std::process::Child> {
    let mut child = native::spawn_suspended(command)?;
    if let Err(error) = assign(&child).and_then(|_| native::resume(&child)) {
        // This child has never executed, so there is no recovery state to lose.
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{
        ffi::c_void,
        mem::size_of,
        os::windows::{io::AsRawHandle, process::CommandExt},
        process::{Child, Command},
        sync::{Mutex, OnceLock},
    };
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub(super) struct CpuRate {
        pub flags: u32,
        pub rate: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    pub(super) struct Accounting {
        pub user: i64,
        pub kernel: i64,
        period_user: i64,
        period_kernel: i64,
        faults: u32,
        total: u32,
        pub active: u32,
        terminated: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> isize;
        fn SetInformationJobObject(
            job: isize,
            class: u32,
            information: *const c_void,
            size: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
        fn CloseHandle(handle: isize) -> i32;
        fn QueryInformationJobObject(
            job: isize,
            class: u32,
            information: *mut c_void,
            size: u32,
            returned: *mut u32,
        ) -> i32;
        fn IsProcessInJob(process: isize, job: isize, result: *mut i32) -> i32;
        fn GetCurrentProcess() -> isize;
        fn GetPriorityClass(process: isize) -> u32;
        fn OpenProcess(access: u32, inherit: i32, id: u32) -> isize;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: *mut c_void) -> i32;
    }
    fn error(context: &str) -> String {
        format!("{context}: {}", std::io::Error::last_os_error())
    }
    const JOB_OBJECT_LIMIT_PRIORITY_CLASS: u32 = 0x20;
    pub(super) const IDLE_PRIORITY_CLASS: u32 = 0x40;
    pub(super) const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        process_time: i64,
        job_time: i64,
        flags: u32,
        minimum_working_set: usize,
        maximum_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority: u32,
        scheduling_class: u32,
    }
    pub(super) struct BudgetJob {
        handle: isize,
        pub(super) priority_error: Option<String>,
    }
    impl Drop for BudgetJob {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
    impl BudgetJob {
        pub(super) fn new() -> Result<Self> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle == 0 {
                return Err(error("Create shared CPU budget"));
            }
            let mut job = Self {
                handle,
                priority_error: None,
            };
            // Check actual rate-control support without attaching or changing
            // any existing process. 100 means disabled, rather than a hard cap.
            job.set_limit(MIN_LIMIT)?;
            job.set_limit(MAX_LIMIT)?;
            // If priority control is unavailable, preserve the existing foreground
            // rate cap. A subsequent mode change reports the exact setup error.
            job.priority_error = job.set_priority(false).err();
            Ok(job)
        }
        pub(super) fn set_priority(&self, background: bool) -> Result<()> {
            // Clearing this limit leaves existing workers at their last priority.
            // Explicit BelowNormal matches the library encoder in foreground.
            let basic = BasicLimits {
                flags: JOB_OBJECT_LIMIT_PRIORITY_CLASS,
                priority: if background {
                    IDLE_PRIORITY_CLASS
                } else {
                    BELOW_NORMAL_PRIORITY_CLASS
                },
                ..BasicLimits::default()
            };
            if unsafe {
                SetInformationJobObject(
                    self.handle,
                    2,
                    (&basic as *const BasicLimits).cast(),
                    size_of::<BasicLimits>() as u32,
                )
            } == 0
            {
                return Err(error("Change processing worker priority"));
            }
            Ok(())
        }
        pub(super) fn set_limit(&self, percent: u8) -> Result<()> {
            let rate = CpuRate {
                flags: if percent == MAX_LIMIT { 0 } else { 0x1 | 0x4 },
                rate: percent as u32 * 100,
            };
            if unsafe {
                SetInformationJobObject(
                    self.handle,
                    15,
                    (&rate as *const CpuRate).cast(),
                    size_of::<CpuRate>() as u32,
                )
            } == 0
            {
                return Err(error("Change shared CPU budget"));
            }
            Ok(())
        }
        pub(super) fn assign(&self, child: &Child) -> Result<()> {
            if unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle() as isize) } == 0
            {
                return Err(error("Attach owned processing child to shared CPU budget"));
            }
            Ok(())
        }
        pub(super) fn rate(&self) -> Result<CpuRate> {
            let mut rate = CpuRate::default();
            if unsafe {
                QueryInformationJobObject(
                    self.handle,
                    15,
                    (&mut rate as *mut CpuRate).cast(),
                    size_of::<CpuRate>() as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(error("Read shared CPU budget"));
            }
            Ok(rate)
        }
        pub(super) fn accounting(&self) -> Result<Accounting> {
            let mut accounting = Accounting::default();
            if unsafe {
                QueryInformationJobObject(
                    self.handle,
                    1,
                    (&mut accounting as *mut Accounting).cast(),
                    size_of::<Accounting>() as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(error("Read aggregate CPU accounting"));
            }
            Ok(accounting)
        }
        pub(super) fn contains(&self, child: Option<&Child>) -> Result<bool> {
            let process = child
                .map(|child| child.as_raw_handle() as isize)
                .unwrap_or_else(|| unsafe { GetCurrentProcess() });
            let mut member = 0;
            if unsafe { IsProcessInJob(process, self.handle, &mut member) } == 0 {
                return Err(error("Read CPU budget membership"));
            }
            Ok(member != 0)
        }
        pub(super) fn process_ids(&self) -> Result<std::collections::HashSet<usize>> {
            #[repr(C)]
            struct ProcessIds {
                assigned: u32,
                listed: u32,
                ids: [usize; 64],
            }
            let mut processes = ProcessIds {
                assigned: 0,
                listed: 0,
                ids: [0; 64],
            };
            if unsafe {
                QueryInformationJobObject(
                    self.handle,
                    3,
                    (&mut processes as *mut ProcessIds).cast(),
                    size_of::<ProcessIds>() as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(error("Read generated CPU worker membership"));
            }
            if processes.listed > 64 || processes.assigned > 64 {
                return Err("Generated CPU membership exceeded the verification bound.".into());
            }
            Ok(processes.ids[..processes.listed as usize]
                .iter()
                .copied()
                .collect())
        }
    }
    static JOB: OnceLock<Mutex<Result<BudgetJob>>> = OnceLock::new();
    pub(super) fn assign_owned(child: &Child) -> Result<()> {
        let state = JOB
            .get_or_init(|| Mutex::new(BudgetJob::new()))
            .lock()
            .map_err(|_| "CPU budget state is unavailable.".to_string())?;
        match state.as_ref() {
            Ok(job) => job.assign(child),
            // Unsupported rate control must not disable ordinary unlimited
            // processing. The cached initialisation error also prevents a
            // later cap being reported as applied to these unbound workers.
            Err(_) if limit() == MAX_LIMIT => Ok(()),
            Err(error) => Err(error.clone()),
        }
    }
    pub(super) fn with_job<T>(action: impl FnOnce(&mut BudgetJob) -> Result<T>) -> Result<T> {
        let mut state = JOB
            .get_or_init(|| Mutex::new(BudgetJob::new()))
            .lock()
            .map_err(|_| "CPU budget state is unavailable.".to_string())?;
        match state.as_mut() {
            Ok(job) => action(job),
            Err(error) => Err(error.clone()),
        }
    }
    pub(super) fn fixture_priority(handle: isize) -> Result<u32> {
        let priority = unsafe { GetPriorityClass(handle) };
        if priority == 0 {
            Err(error("Read generated worker priority"))
        } else {
            Ok(priority)
        }
    }
    pub(super) fn fixture_descendant(id: u32) -> Result<std::os::windows::io::OwnedHandle> {
        use std::os::windows::io::FromRawHandle;
        let handle = unsafe { OpenProcess(0x1000, 0, id) };
        if handle == 0 {
            return Err(error("Open generated descendant for priority checks"));
        }
        Ok(unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as _) })
    }
    pub(super) fn spawn_suspended(command: &mut Command) -> Result<Child> {
        command.creation_flags(0x08000000 | 0x4);
        command
            .spawn()
            .map_err(|error| format!("Start owned processing child: {error}"))
    }
    pub(super) fn resume(child: &Child) -> Result<()> {
        if unsafe { NtResumeProcess(child.as_raw_handle()) } < 0 {
            return Err("The owned processing child could not be resumed.".into());
        }
        Ok(())
    }
}

/// Bounded, synthetic native worker for the explicit verification entry point.
/// It never opens media, preferences or the application's real control files.
pub fn test_worker() -> Result<()> {
    let mode = std::env::var("VIDEO_COMPRESSION_CPU_BUDGET_FIXTURE");
    // This child is deliberately idle. It stays alive until the synthetic
    // parent's pipe closes, so the proof can inspect its inherited priority.
    if mode.as_deref() == Ok("descendant") {
        let mut end = String::new();
        return std::io::stdin()
            .read_line(&mut end)
            .map(|_| ())
            .map_err(|error| error.to_string());
    }
    if mode.as_deref() != Ok("worker") {
        return Err("The generated CPU worker requires its verification environment.".into());
    }
    use std::{
        io::{BufRead, Write},
        sync::{Arc, atomic::AtomicBool},
        time::{Duration, Instant},
    };
    #[cfg(windows)]
    let mut descendant = if std::env::var_os("VIDEO_COMPRESSION_CPU_SPAWN_DESCENDANT").is_some() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        Some(
            Command::new(std::env::current_exe().map_err(|error| error.to_string())?)
                .args(std::env::args_os().skip(1))
                .env("VIDEO_COMPRESSION_CPU_BUDGET_FIXTURE", "descendant")
                .env_remove("VIDEO_COMPRESSION_CPU_SPAWN_DESCENDANT")
                .creation_flags(0x08000000)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("Start generated CPU descendant: {error}"))?,
        )
    } else {
        None
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let worker = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut value = 1u64;
        while !stopped.load(Ordering::Acquire) && Instant::now() < deadline {
            for _ in 0..1024 {
                value =
                    std::hint::black_box(value.wrapping_mul(6364136223846793005).wrapping_add(1));
            }
        }
    });
    println!("CPU_BUDGET_READY");
    #[cfg(windows)]
    if let Some(child) = &descendant {
        println!("CPU_BUDGET_DESCENDANT_{}", child.id());
    }
    let _ = std::io::stdout().flush();
    // The proof owns the pipe. A controller exit closes it, allowing the
    // synthetic recovery worker to complete even without a stop message.
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut line = String::new();
        let result = std::io::stdin().lock().read_line(&mut line).map(|_| line);
        let _ = tx.send(result);
    });
    let request = rx.recv_timeout(Duration::from_secs(8));
    stop.store(true, Ordering::Release);
    let joined = worker.join();
    #[cfg(windows)]
    if let Some(child) = &mut descendant {
        drop(child.stdin.take());
        child
            .wait()
            .map_err(|error| format!("Wait for generated descendant: {error}"))?;
    }
    let line = request
        .map_err(|_| "The generated worker control request timed out.")?
        .map_err(|_| "The generated worker control pipe failed.")?;
    joined.map_err(|_| "The generated CPU worker failed.")?;
    if line.trim() == "restore" {
        println!("CPU_BUDGET_RESTORED");
        let _ = std::io::stdout().flush();
    }
    Ok(())
}

pub fn self_test() -> Result<serde_json::Value> {
    #[cfg(windows)]
    {
        proof::run(|| {
            let mut command = std::process::Command::new(
                std::env::current_exe()
                    .map_err(|_| "The verification executable is unavailable.")?,
            );
            command.arg("--cpu-budget-worker");
            Ok(command)
        })
    }
    #[cfg(not(windows))]
    {
        Err("The native CPU budget verification requires Windows.".into())
    }
}

#[cfg(windows)]
mod proof {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Child, Command, Stdio},
        sync::mpsc::{self, Receiver},
        thread,
        time::{Duration, Instant},
    };
    struct Worker {
        child: Child,
        guard: Option<crate::media_engine::ProcessGuard>,
        notices: Receiver<String>,
        reader: Option<thread::JoinHandle<()>>,
    }
    impl Worker {
        fn start(
            mut command: Command,
            managed: bool,
            job: Option<&native::BudgetJob>,
        ) -> Result<Self> {
            command
                .env("VIDEO_COMPRESSION_CPU_BUDGET_FIXTURE", "worker")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let (child, guard) = if managed {
                let (child, guard) = crate::media_engine::spawn_managed(&mut command)?;
                (child, Some(guard))
            } else {
                let mut child = native::spawn_suspended(&mut command)?;
                if let Err(error) = job
                    .ok_or_else(|| "The generated private budget is unavailable.".to_string())
                    .and_then(|job| job.assign(&child))
                    .and_then(|_| native::resume(&child))
                {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
                (child, None)
            };
            let (mut child, guard) = (child, guard);
            let output = child
                .stdout
                .take()
                .ok_or("Generated worker output is unavailable.")?;
            let (tx, notices) = mpsc::sync_channel(8);
            let reader = thread::spawn(move || {
                for line in BufReader::new(output)
                    .lines()
                    .map_while(std::result::Result::ok)
                {
                    if let Some(marker) = line.find("CPU_BUDGET_") {
                        let _ = tx.try_send(line[marker..].to_owned());
                    }
                }
            });
            let worker = Self {
                child,
                guard,
                notices,
                reader: Some(reader),
            };
            worker.notice("CPU_BUDGET_READY")?;
            Ok(worker)
        }
        fn notice(&self, expected: &str) -> Result<()> {
            if self
                .notices
                .recv_timeout(Duration::from_secs(4))
                .map_err(|_| "The generated worker did not respond in time.")?
                != expected
            {
                return Err("The generated worker returned an unexpected response.".into());
            }
            Ok(())
        }
        fn alive(&mut self) -> Result<bool> {
            self.child
                .try_wait()
                .map(|status| status.is_none())
                .map_err(|_| "The generated worker status is unavailable.".into())
        }
        fn restore(&mut self) -> Result<()> {
            self.child
                .stdin
                .as_mut()
                .ok_or("The generated control pipe is unavailable.")?
                .write_all(b"restore\n")
                .map_err(|_| "The generated stop request failed.")?;
            self.notice("CPU_BUDGET_RESTORED")?;
            let started = Instant::now();
            loop {
                if let Some(status) = self
                    .child
                    .try_wait()
                    .map_err(|_| "The generated worker could not be reaped.")?
                {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err("The generated recovery worker failed.".into())
                    };
                }
                if started.elapsed() > Duration::from_secs(4) {
                    return Err("The generated recovery worker did not finish in time.".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    impl Drop for Worker {
        fn drop(&mut self) {
            if let Some(guard) = &self.guard {
                guard.terminate();
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
        }
    }
    struct RestoreLimit;
    impl Drop for RestoreLimit {
        fn drop(&mut self) {
            let _ = set_policy(MAX_LIMIT, false);
        }
    }
    fn require(value: bool, message: &str) -> Result<()> {
        if value { Ok(()) } else { Err(message.into()) }
    }
    pub(super) fn run(mut command: impl FnMut() -> Result<Command>) -> Result<serde_json::Value> {
        require(
            limit() == MAX_LIMIT,
            "The CPU verification requires a fresh isolated process.",
        )?;
        let _restore = RestoreLimit;
        require(supported(), "Windows CPU rate control is unavailable.")?;
        use std::os::windows::io::AsRawHandle;
        let controller = -1; // Windows current-process pseudo handle.
        let original_controller_priority = native::fixture_priority(controller)?;
        let mut first_command = command()?;
        first_command.env("VIDEO_COMPRESSION_CPU_SPAWN_DESCENDANT", "1");
        let mut first = Worker::start(first_command, true, None)?;
        let message = first
            .notices
            .recv_timeout(Duration::from_secs(4))
            .map_err(|_| "The generated descendant did not register.")?;
        let descendant_id = message
            .strip_prefix("CPU_BUDGET_DESCENDANT_")
            .and_then(|value| value.parse().ok())
            .ok_or("Invalid generated descendant identity.")?;
        let descendant = native::fixture_descendant(descendant_id)?;
        let first_handle = first.child.as_raw_handle() as isize;
        let descendant_handle = descendant.as_raw_handle() as isize;
        let active = native::BELOW_NORMAL_PRIORITY_CLASS;
        let background = native::IDLE_PRIORITY_CLASS;
        require(
            native::fixture_priority(first_handle)? == active
                && native::fixture_priority(descendant_handle)? == active,
            "The initial processing worker or its descendant did not receive foreground processing priority.",
        )?;
        let previous_revision = revision();
        set_policy(MAX_LIMIT, true)?;
        set_policy(MAX_LIMIT, true)?;
        let mut second = Worker::start(command()?, true, None)?;
        let handles = [
            first_handle,
            descendant_handle,
            second.child.as_raw_handle() as isize,
        ];
        require(
            background_enabled() && limit() == MAX_LIMIT && revision() == previous_revision + 1,
            "A background toggle at the same CPU limit did not update exactly once.",
        )?;
        for handle in handles {
            require(
                native::fixture_priority(handle)? == background,
                "An existing, inherited or new worker missed background priority.",
            )?;
        }
        set_policy(MAX_LIMIT, false)?;
        require(
            !background_enabled() && revision() == previous_revision + 2,
            "Restoring active processing at the same limit did not revise the policy.",
        )?;
        for handle in handles {
            require(
                native::fixture_priority(handle)? == active,
                "A live worker did not regain foreground processing priority.",
            )?;
        }
        require(
            native::fixture_priority(controller)? == original_controller_priority,
            "The CPU scheduler changed the controller's priority.",
        )?;
        native::with_job(|job| {
            let first_member = job.contains(Some(&first.child))?;
            let second_member = job.contains(Some(&second.child))?;
            let controller_member = job.contains(None)?;
            let accounting = job.accounting()?;
            let processes = job.process_ids()?;
            // Windows also associates each hidden console host with this job.
            // Verify the two held worker identities rather than treating every
            // native process/accounting entry as an application worker.
            if !first_member
                || !second_member
                || controller_member
                || accounting.active < 2
                || !processes.contains(&(first.child.id() as usize))
                || !processes.contains(&(second.child.id() as usize))
                || processes.contains(&(std::process::id() as usize))
            {
                return Err(format!(
                    "Generated CPU membership mismatch: first={first_member}, second={second_member}, controller={controller_member}, active={}, unique_processes={}",
                    accounting.active,
                    processes.len()
                ));
            }
            Ok(())
        })?;
        let mut snapshots = Vec::new();
        let initial_revision = revision();
        let initial_cpu_time = native::with_job(|job| {
            let accounting = job.accounting()?;
            Ok(accounting.user.saturating_add(accounting.kernel))
        })?;
        for percent in [MAX_LIMIT, MIN_LIMIT, 40, MAX_LIMIT] {
            let identities = (first.child.id(), second.child.id());
            let prior_revision = revision();
            let prior_limit = limit();
            set_policy(percent, false)?;
            require(
                revision() == prior_revision + u64::from(prior_limit != percent),
                "The CPU budget revision changed incorrectly.",
            )?;
            let (rate, before) = native::with_job(|job| Ok((job.rate()?, job.accounting()?)))?;
            require(
                if percent == MAX_LIMIT {
                    rate.flags == 0
                } else {
                    rate.flags == 5 && rate.rate == percent as u32 * 100
                },
                "Windows did not retain the requested aggregate CPU limit.",
            )?;
            thread::sleep(Duration::from_millis(150));
            let after = native::with_job(|job| job.accounting())?;
            require(
                first.alive()?
                    && second.alive()?
                    && identities == (first.child.id(), second.child.id()),
                "A live CPU change restarted or stopped an owned worker.",
            )?;
            require(
                after.user.saturating_add(after.kernel)
                    >= before.user.saturating_add(before.kernel),
                "Aggregate CPU accounting moved backwards.",
            )?;
            native::with_job(|job| {
                require(
                    job.contains(Some(&first.child))?
                        && job.contains(Some(&second.child))?
                        && !job.contains(None)?,
                    "CPU budget membership changed during a live adjustment.",
                )
            })?;
            snapshots.push(serde_json::json!({"limit_percent":percent,"native_flags":rate.flags,"native_rate":rate.rate,"active_workers":2,"native_job_processes":after.active,"cpu_time_100ns":after.user.saturating_add(after.kernel)}));
        }
        let valid_revision = revision();
        let valid_limit = limit();
        native::with_job(|job| {
            let accounting = job.accounting()?;
            require(
                accounting.user.saturating_add(accounting.kernel) > initial_cpu_time,
                "Generated CPU work did not advance during the live changes.",
            )
        })?;
        for invalid in [0, 9, 101, 255] {
            require(
                set_policy(invalid, true).is_err(),
                "An invalid CPU limit was accepted.",
            )?;
        }
        require(
            limit() == valid_limit
                && revision() == valid_revision
                && revision() == initial_revision + 3
                && first.alive()?
                && second.alive()?,
            "A rejected CPU change altered the active budget or stopped a worker.",
        )?;
        first
            .guard
            .as_ref()
            .ok_or("The generated safety guard is unavailable.")?
            .terminate();
        let started = Instant::now();
        while first.alive()? && started.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(10));
        }
        require(
            !first.alive()? && second.alive()?,
            "One worker's safety guard affected an unrelated worker.",
        )?;
        second.restore()?;
        let private = native::BudgetJob::new()?;
        private.set_limit(MIN_LIMIT)?;
        let mut recovery = Worker::start(command()?, false, Some(&private))?;
        drop(private);
        require(
            recovery.alive()?,
            "Closing a CPU budget terminated the authoritative recovery worker.",
        )?;
        recovery.restore()?;
        Ok(
            serde_json::json!({"language":"en-GB","status":"Passed","generated_workers_only":true,"controller_excluded":true,"single_shared_budget":true,"live_worker_and_descendant_priority_verified":true,"aggregate_worker_count":2,"live_changes_without_restart":true,"invalid_changes_preserve_state":true,"private_safety_guards_preserved":true,"budget_drop_preserves_recovery":true,"max_generated_cpu_threads":2,"snapshots":snapshots}),
        )
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn background_encode_parallelism_rounds_up_and_leaves_large_hosts_bounded() {
        assert_eq!(super::encoder_threads_for_limit(1, 10), 1);
        assert_eq!(super::encoder_threads_for_limit(6, 35), 3);
        assert_eq!(super::encoder_threads_for_limit(12, 50), 6);
        assert_eq!(super::encoder_threads_for_limit(64, 100), 8);
    }

    use super::*;
    const FIXTURE: &str = "cpu_budget::tests::isolated_cpu_budget_fixture";
    const WORKER: &str = "cpu_budget::tests::isolated_cpu_budget_worker";
    #[test]
    fn live_cpu_limits_share_one_budget_and_preserve_owned_process_safety() {
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
            time::{Duration, Instant},
        };
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .creation_flags(0x08000000)
            .args(["--ignored", "--exact", FIXTURE, "--nocapture"])
            .env("VIDEO_COMPRESSION_CPU_BUDGET_FIXTURE", "proof")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, guard) = crate::media_engine::spawn_unbudgeted(&mut command).unwrap();
        let started = Instant::now();
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if started.elapsed() > Duration::from_secs(20) {
                guard.terminate();
                let _ = child.kill();
                let _ = child.wait();
                panic!("Generated CPU verification timed out.");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    #[ignore = "Invoked only by the bounded isolated native CPU regression."]
    fn isolated_cpu_budget_fixture() {
        assert_eq!(
            std::env::var("VIDEO_COMPRESSION_CPU_BUDGET_FIXTURE").as_deref(),
            Ok("proof")
        );
        let report = proof::run(|| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(["--ignored", "--exact", WORKER, "--nocapture"]);
            Ok(command)
        })
        .unwrap();
        assert_eq!(report["status"], "Passed");
        assert_eq!(report["budget_drop_preserves_recovery"], true);
    }
    #[test]
    #[ignore = "Invoked only as a generated child of the native CPU regression."]
    fn isolated_cpu_budget_worker() {
        test_worker().unwrap();
    }
}

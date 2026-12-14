// Language: en-GB
//! Per-installation ownership and a payload-free activation signal. No queue,
//! media are opened by a forwarded launch. Only saved launch preferences are read.
use std::os::windows::ffi::OsStringExt;
use std::path::Path;

pub enum Launch {
    Primary(Primary),
    Forwarded,
}
pub struct Primary {
    mutex: OwnedHandle,
    event: OwnedHandle,
    _peer_marker: Option<OwnedHandle>,
    _owner_marker: Option<OwnedHandle>,
    owning_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}
struct OwnedHandle(isize);
unsafe impl Send for OwnedHandle {}
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
impl Drop for Primary {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.mutex.0);
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateMutexW(security: *const std::ffi::c_void, owner: i32, name: *const u16) -> isize;
    fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> isize;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> isize;
    fn CreateEventW(
        security: *const std::ffi::c_void,
        manual: i32,
        initial: i32,
        name: *const u16,
    ) -> isize;
    fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
    fn SetEvent(handle: isize) -> i32;
    fn ReleaseMutex(handle: isize) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn OpenProcess(access: u32, inherit: i32, process: u32) -> isize;
    fn QueryFullProcessImageNameW(
        process: isize,
        flags: u32,
        buffer: *mut u16,
        size: *mut u32,
    ) -> i32;
}
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}
fn failed(context: &str) -> String {
    format!("{context}: {}", std::io::Error::last_os_error())
}
fn installation_key(path: &Path) -> String {
    // Stable across releases, case-insensitive on Windows, and independent of
    // working directory. Separate installations and isolated candidates coexist.
    let mut hash = 0xcbf29ce484222325u64;
    for byte in path.to_string_lossy().to_lowercase().as_bytes() {
        hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
    }
    format!("Local\\MediaFoundry.Primary.{hash:016x}")
}
pub fn claim() -> Result<Launch, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("Cannot identify this installation: {e}"))?;
    let allow_multiple = crate::preferences::load()
        .preferences
        .application
        .allow_multiple_instances;
    let launch = claim_named_policy(&installation_key(&exe), allow_multiple)?;
    if !allow_multiple && matches!(launch, Launch::Primary(_)) && restore_existing(&exe, false) {
        return Ok(Launch::Forwarded);
    }
    if matches!(launch, Launch::Forwarded) {
        restore_existing(&exe, true);
    }
    Ok(launch)
}
fn claim_named(name: &str) -> Result<Launch, String> {
    claim_named_policy(name, false)
}
fn claim_named_policy(name: &str, allow_multiple: bool) -> Result<Launch, String> {
    // Open the event before claiming the mutex. A simultaneous secondary
    // cannot signal and destroy the event before the primary retains it.
    let event = unsafe {
        CreateEventW(
            std::ptr::null(),
            0,
            0,
            wide(&format!("{name}.Activate")).as_ptr(),
        )
    };
    if event == 0 {
        return Err(failed("Cannot open the application activation signal"));
    }
    let event = OwnedHandle(event);
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, wide(name).as_ptr()) };
    if mutex == 0 {
        return Err(failed("Cannot check the running application"));
    }
    let mutex = OwnedHandle(mutex);
    let wait = unsafe { WaitForSingleObject(mutex.0, 0) };
    let primary = match wait {
        0 | 0x80 => true,
        0x102 => false,
        _ => return Err(failed("Cannot acquire application ownership")),
    };
    if primary {
        Ok(Launch::Primary(Primary {
            mutex,
            event,
            _peer_marker: create_peer_marker(std::process::id()),
            _owner_marker: create_owner_marker(name),
            owning_thread: std::marker::PhantomData,
        }))
    } else if allow_multiple {
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let suffix = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        claim_named(&format!(
            "{name}.Independent.{}.{suffix}",
            std::process::id()
        ))
    } else {
        if unsafe { SetEvent(event.0) } == 0 {
            return Err(failed("Cannot request the existing application window"));
        }
        Ok(Launch::Forwarded)
    }
}
impl Primary {
    pub fn take_activation(&self) -> bool {
        unsafe { WaitForSingleObject(self.event.0, 0) == 0 }
    }
}

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}
#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}
#[repr(C)]
struct Placement {
    length: u32,
    flags: u32,
    show: u32,
    min: Point,
    max: Point,
    normal: Rect,
}
#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}
#[link(name = "user32")]
unsafe extern "system" {
    fn EnumWindows(
        callback: Option<unsafe extern "system" fn(isize, isize) -> i32>,
        parameter: isize,
    ) -> i32;
    fn GetWindowThreadProcessId(window: isize, process: *mut u32) -> u32;
    fn GetWindowTextW(window: isize, text: *mut u16, capacity: i32) -> i32;
    fn GetWindow(window: isize, command: u32) -> isize;
    fn ShowWindowAsync(window: isize, command: i32) -> i32;
    fn IsWindowVisible(window: isize) -> i32;
    fn IsIconic(window: isize) -> i32;
    fn IsZoomed(window: isize) -> i32;
    fn GetWindowRect(window: isize, rect: *mut Rect) -> i32;
    fn GetWindowPlacement(window: isize, placement: *mut Placement) -> i32;
    fn MonitorFromRect(rect: *const Rect, flags: u32) -> isize;
    fn MonitorFromWindow(window: isize, flags: u32) -> isize;
    fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    fn SetWindowPos(
        window: isize,
        after: isize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> i32;
    fn SetForegroundWindow(window: isize) -> i32;
    fn PostMessageW(window: isize, message: u32, wparam: usize, lparam: isize) -> i32;
}
fn process_path(pid: u32) -> Option<std::path::PathBuf> {
    let handle = unsafe { OpenProcess(0x1000, 0, pid) };
    if handle == 0 {
        return None;
    }
    let handle = OwnedHandle(handle);
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    (unsafe { QueryFullProcessImageNameW(handle.0, 0, path.as_mut_ptr(), &mut size) } != 0)
        .then(|| std::path::PathBuf::from(std::ffi::OsString::from_wide(&path[..size as usize])))
}
fn process_matches(pid: u32, exe: &Path) -> bool {
    process_path(pid).is_some_and(|path| path.as_os_str().eq_ignore_ascii_case(exe.as_os_str()))
}
fn peer_marker_name(pid: u32) -> Vec<u16> {
    wide(&format!("Local\\MediaFoundry.Running.{pid}"))
}
fn create_peer_marker(pid: u32) -> Option<OwnedHandle> {
    let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, peer_marker_name(pid).as_ptr()) };
    (handle != 0).then_some(handle).map(OwnedHandle)
}
fn has_peer_identity(pid: u32, exe: &Path) -> bool {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let marker = unsafe { OpenEventW(SYNCHRONIZE, 0, peer_marker_name(pid).as_ptr()) };
    if marker != 0 {
        drop(OwnedHandle(marker));
        return true;
    }
    // Older releases hold installation-specific mutexes, even if the executable
    // was renamed. Their first independent launch in each process uses suffix 0.
    let key = installation_key(exe);
    for name in [&key, &format!("{key}.Independent.{pid}.0")] {
        let handle = unsafe { OpenMutexW(SYNCHRONIZE, 0, wide(name).as_ptr()) };
        if handle != 0 {
            drop(OwnedHandle(handle));
            return true;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(5) {
            return true;
        }
    }
    false
}
pub(crate) fn other_application_window() -> bool {
    unsafe extern "system" fn inspect(window: isize, data: isize) -> i32 {
        if unsafe { GetWindow(window, 4) } != 0 {
            return 1;
        }
        let mut title = [0u16; 64];
        let length = unsafe { GetWindowTextW(window, title.as_mut_ptr(), 64) };
        if length <= 0
            || ![crate::APP_NAME, "Media Foundry"].iter().any(|name| {
                title[..length as usize]
                    .iter()
                    .copied()
                    .eq(name.encode_utf16())
            })
        {
            return 1;
        }
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(window, &mut pid);
        }
        if pid == 0 || pid == std::process::id() {
            return 1;
        }
        if process_path(pid).is_some_and(|peer| !has_peer_identity(pid, &peer)) {
            return 1;
        }
        unsafe {
            *(data as *mut bool) = true;
        }
        0
    }

    // Hidden/minimised work windows are included. Treat any peer conservatively.
    let mut found = false;
    let complete = unsafe { EnumWindows(Some(inspect), (&mut found as *mut bool) as isize) };
    found || complete == 0
}

fn owner_marker_name(key: &str, pid: u32) -> Vec<u16> {
    wide(&format!("{key}.Owner.{pid}"))
}

fn create_owner_marker(key: &str) -> Option<OwnedHandle> {
    let name = owner_marker_name(key, std::process::id());
    // SAFETY: the name is nul terminated and the marker lives with its owner.
    let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    (handle != 0).then_some(handle).map(OwnedHandle)
}

fn is_signalled_owner(exe: &Path, pid: u32) -> bool {
    let name = owner_marker_name(&installation_key(exe), pid);
    // SAFETY: only query a marker for this installation and candidate process.
    let handle = unsafe { OpenEventW(0x0010_0000, 0, name.as_ptr()) };
    if handle == 0 {
        return false;
    }
    drop(OwnedHandle(handle));
    true
}

fn restore_existing(exe: &Path, wait: bool) -> bool {
    struct Search<'a> {
        exe: &'a Path,
        owner_only: bool,
        window: isize,
    }
    unsafe extern "system" fn inspect(window: isize, data: isize) -> i32 {
        let search = unsafe { &mut *(data as *mut Search<'_>) };
        if unsafe { GetWindow(window, 4) } != 0 {
            return 1;
        }
        let mut title = [0u16; 64];
        let length = unsafe { GetWindowTextW(window, title.as_mut_ptr(), 64) };
        if length <= 0
            || ![crate::APP_NAME, "Media Foundry"].iter().any(|name| {
                title[..length as usize]
                    .iter()
                    .copied()
                    .eq(name.encode_utf16())
            })
        {
            return 1;
        }
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(window, &mut pid);
        }
        if pid != std::process::id()
            && process_matches(pid, search.exe)
            && (!search.owner_only || is_signalled_owner(search.exe, pid))
        {
            search.window = window;
            0
        } else {
            1
        }
    }
    // A launch during initial startup still signals the event. Wait briefly for
    // its native window; the event is consumed on the first UI update regardless.
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(if wait { 2 } else { 0 });
    loop {
        let mut search = Search {
            exe,
            owner_only: wait,
            window: 0,
        };
        unsafe {
            EnumWindows(Some(inspect), (&mut search as *mut Search<'_>) as isize);
        }
        if search.window != 0 {
            restore_window(search.window);
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
fn usable_in_work_area(rect: &Rect, work: &Rect) -> bool {
    let width = rect
        .right
        .min(work.right)
        .saturating_sub(rect.left.max(work.left));
    let height = rect
        .bottom
        .min(work.bottom)
        .saturating_sub(rect.top.max(work.top));
    // Maximised Windows frames can extend a few pixels beyond the work area.
    width >= 200 && height >= 100 && rect.top.saturating_add(16) >= work.top
}
fn usable(rect: &Rect) -> bool {
    let monitor = unsafe { MonitorFromRect(rect, 0) };
    let mut info: MonitorInfo = unsafe { std::mem::zeroed() };
    info.size = std::mem::size_of::<MonitorInfo>() as u32;
    monitor != 0
        && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0
        && usable_in_work_area(rect, &info.work)
}
pub(crate) fn window_is_usable(window: isize) -> bool {
    let mut rect = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    (unsafe { GetWindowRect(window, &mut rect) }) != 0 && usable(&rect)
}
#[cfg(test)]
pub(crate) fn strand_test_window(window: isize) {
    unsafe {
        SetWindowPos(window, 0, -32000, -32000, 160, 28, 0x0004 | 0x0010);
    }
}

/// Only callers which validated a specific application-owned window use this.
/// Asynchronous native operations cannot block behind the rendering thread.
pub(crate) fn restore_window(window: isize) {
    let minimised = unsafe { IsIconic(window) } != 0;
    let mut current = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // An iconic window's current rectangle can be off-screen by design.
    // SW_RESTORE uses Windows' saved normal/maximised placement in that case.
    let stranded =
        !minimised && unsafe { GetWindowRect(window, &mut current) } != 0 && !usable(&current);
    if minimised || stranded || unsafe { IsWindowVisible(window) } == 0 {
        let command = if unsafe { IsZoomed(window) } != 0 {
            3
        } else {
            9
        };
        unsafe {
            ShowWindowAsync(window, command);
        }
    }
    if stranded {
        let mut placement: Placement = unsafe { std::mem::zeroed() };
        placement.length = std::mem::size_of::<Placement>() as u32;
        let normal =
            unsafe { GetWindowPlacement(window, &mut placement) } != 0 && usable(&placement.normal);
        let mut info: MonitorInfo = unsafe { std::mem::zeroed() };
        info.size = std::mem::size_of::<MonitorInfo>() as u32;
        let monitor = unsafe { MonitorFromWindow(window, 2) };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            let work = &info.work;
            let area_width = (work.right - work.left).max(1);
            let area_height = (work.bottom - work.top).max(1);
            let width = if normal {
                placement.normal.right - placement.normal.left
            } else {
                1240
            }
            .clamp(1, area_width);
            let height = if normal {
                placement.normal.bottom - placement.normal.top
            } else {
                880
            }
            .clamp(1, area_height);
            let x = if normal {
                placement.normal.left
            } else {
                work.left + (area_width - width) / 2
            }
            .clamp(work.left, work.right - width);
            let y = if normal {
                placement.normal.top
            } else {
                work.top + (area_height - height) / 2
            }
            .clamp(work.top, work.bottom - height);
            unsafe {
                SetWindowPos(window, 0, x, y, width, height, 0x4000 | 0x0004 | 0x0010);
            }
        }
    }
    unsafe {
        SetForegroundWindow(window);
        PostMessageW(window, 0x000f, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peer_identity_excludes_other_apps_with_the_same_window_caption() {
        let synthetic_pid = std::process::id() ^ 0x8000_0000;
        let explorer = Path::new(r"C:\Windows\explorer.exe");
        let exe = std::env::temp_dir().join(format!("{}-renamed-portable.exe", std::process::id()));
        assert!(!has_peer_identity(synthetic_pid, explorer));
        let marker = create_peer_marker(synthetic_pid).unwrap();
        assert!(has_peer_identity(synthetic_pid, &exe));
        drop(marker);
        assert!(!has_peer_identity(synthetic_pid, &exe));
        let key = installation_key(&exe);
        let _legacy = claim_named(&key).unwrap();
        assert!(has_peer_identity(synthetic_pid, &exe));
        assert!(!has_peer_identity(synthetic_pid, explorer));
    }
    #[test]
    fn partially_stranded_windows_require_a_visible_title_and_controls() {
        let work = Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let rect = |left, top| Rect {
            left,
            top,
            right: left + 1200,
            bottom: top + 800,
        };
        assert!(!usable_in_work_area(&rect(-1195, -790), &work));
        assert!(!usable_in_work_area(&rect(0, -270), &work));
        assert!(usable_in_work_area(&rect(-8, -8), &work));
        assert!(usable_in_work_area(&rect(-75, 20), &work));
    }
    #[test]
    fn installation_identity_is_case_insensitive_and_separate() {
        assert_eq!(
            installation_key(Path::new(r"C:\Apps\Tool.exe")),
            installation_key(Path::new(r"c:\apps\tool.EXE"))
        );
        assert_ne!(
            installation_key(Path::new(r"C:\Apps\Tool.exe")),
            installation_key(Path::new(r"D:\Apps\Tool.exe"))
        );
    }
    #[test]
    fn duplicate_launch_signals_primary_without_taking_ownership() {
        let name = format!("Local\\EncBy.SelfTest.{}.activation", std::process::id());
        let Launch::Primary(primary) = claim_named(&name).unwrap() else {
            panic!("Expected primary")
        };
        assert!(!primary.take_activation());
        let other = name.clone();
        std::thread::spawn(move || {
            assert!(matches!(claim_named(&other).unwrap(), Launch::Forwarded))
        })
        .join()
        .unwrap();
        assert!(primary.take_activation());
        assert!(!primary.take_activation());
        drop(primary);
        assert!(matches!(claim_named(&name).unwrap(), Launch::Primary(_)));
    }
    #[test]
    fn abandoned_owner_can_be_replaced() {
        let name = format!("Local\\EncBy.SelfTest.{}.abandoned", std::process::id());
        let other = name.clone();
        let retained = std::thread::spawn(move || {
            let handle = unsafe { CreateMutexW(std::ptr::null(), 1, wide(&other).as_ptr()) };
            assert_ne!(handle, 0);
            OwnedHandle(handle)
        })
        .join()
        .unwrap();
        assert!(matches!(claim_named(&name).unwrap(), Launch::Primary(_)));
        drop(retained);
    }
}

#[cfg(test)]
mod multiple_launch_tests {
    #[test]
    fn independent_owner_cannot_claim_primary_window_activation() {
        use super::*;
        let exe = std::env::temp_dir().join(format!("test-owner-{}.exe", std::process::id()));
        let key = installation_key(&exe);
        let _independent = create_owner_marker(&format!("{key}.Independent")).unwrap();
        assert!(!is_signalled_owner(&exe, std::process::id()));
        let _main = create_owner_marker(&key).unwrap();
        assert!(is_signalled_owner(&exe, std::process::id()));
    }
    #[test]
    fn enabled_launch_retains_both_owners_without_signalling_original() {
        use super::*;
        let name = format!("Local\\EncBy.MultiTest.{}", std::process::id());
        let Launch::Primary(first) = claim_named(&name).unwrap() else {
            panic!("owner")
        };
        let thread = std::thread::spawn(move || {
            let Launch::Primary(second) = claim_named_policy(&name, true).unwrap() else {
                panic!("independent owner")
            };
            assert!(!second.take_activation());
        });
        thread.join().unwrap();
        assert!(!first.take_activation());
    }
}

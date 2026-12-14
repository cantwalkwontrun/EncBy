// Language: en-GB
//! Scheduling hints for protected bulk-media handles. Metadata commits keep
//! their usual priority and continue to use the original file handles.
#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;

const FILE_IO_PRIORITY_HINT_INFO: u32 = 12;
const VERY_LOW: u32 = 0;
const NORMAL: u32 = 2;

#[repr(C, align(8))]
struct AlignedHint(u32);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetFileInformationByHandle(
        handle: isize,
        class: u32,
        info: *const std::ffi::c_void,
        size: u32,
    ) -> i32;
}

fn set_hint(file: &File, value: u32) -> bool {
    let hint = AlignedHint(value);
    // SAFETY: The borrowed file keeps the handle live. The Win32 structure
    // is a four-byte enum with the required eight-byte buffer alignment.
    unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            FILE_IO_PRIORITY_HINT_INFO,
            (&hint.0 as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) != 0
    }
}

/// Borrow a privately opened, normal-priority file for a bulk read or copy.
/// A driver may decline the hint. An unsuccessful hint never changes the
/// outcome of a read, write or flush, or causes us to reopen a protected path.
pub(crate) struct BulkFile<'a> {
    file: &'a mut File,
    requested: bool,
    lowered: bool,
}

impl<'a> BulkFile<'a> {
    pub(crate) fn new(file: &'a mut File) -> Self {
        Self {
            file,
            requested: false,
            lowered: false,
        }
    }

    fn update(&mut self, background: bool) {
        if self.requested == background {
            return;
        }
        self.requested = background;
        if self.lowered != background
            && set_hint(self.file, if background { VERY_LOW } else { NORMAL })
        {
            self.lowered = background;
        }
    }

    pub(crate) fn sync_all(&mut self) -> io::Result<()> {
        self.update(crate::cpu_budget::background_enabled());
        self.file.sync_all()
    }
}

impl Read for BulkFile<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.update(crate::cpu_budget::background_enabled());
        self.file.read(buffer)
    }
}

impl Write for BulkFile<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.update(crate::cpu_budget::background_enabled());
        self.file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.update(crate::cpu_budget::background_enabled());
        self.file.flush()
    }
}

impl Drop for BulkFile<'_> {
    fn drop(&mut self) {
        if self.lowered {
            let _ = set_hint(self.file, NORMAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn hints_change_only_the_borrowed_handle_and_restore_on_drop() {
        // Query the kernel's FILE_IO_PRIORITY_HINT_INFORMATION for this test.
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtQueryInformationFile(
                handle: isize,
                status: *mut usize,
                output: *mut u32,
                length: u32,
                class: u32,
            ) -> i32;
        }
        fn priority(file: &File) -> u32 {
            let mut status = [0usize; 2];
            let mut hint = AlignedHint(u32::MAX);
            // SAFETY: The file is live. The pointer-sized status fields and
            // aligned four-byte hint provide writable storage for this query.
            let result = unsafe {
                NtQueryInformationFile(
                    file.as_raw_handle() as isize,
                    status.as_mut_ptr(),
                    &mut hint.0,
                    4,
                    43,
                )
            };
            assert_eq!(result, 0);
            hint.0
        }
        let path = std::env::temp_dir().join(format!(
            "encby-bulk-io-{}-{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut file = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .share_mode(7)
            .custom_flags(0x0400_0000)
            .open(&path)
            .unwrap();
        let other = File::options()
            .read(true)
            .share_mode(7)
            .open(&path)
            .unwrap();
        let mut bulk = BulkFile::new(&mut file);
        assert_eq!(priority(bulk.file), NORMAL);
        bulk.update(true);
        assert_eq!(priority(bulk.file), VERY_LOW);
        assert_eq!(priority(&other), NORMAL);
        bulk.update(false);
        assert_eq!(priority(bulk.file), NORMAL);
        bulk.update(true);
        drop(bulk);
        assert_eq!(priority(&file), NORMAL);
    }
}

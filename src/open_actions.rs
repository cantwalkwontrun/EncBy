// Language: en-GB
//! Opening a slow or offline location must never block a UI repaint.
use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
};

#[derive(Default)]
pub struct OpenTask {
    receiver: Option<Receiver<Result<(), String>>>,
}

impl OpenTask {
    pub fn is_pending(&self) -> bool {
        self.receiver.is_some()
    }

    pub fn start(&mut self, path: PathBuf) -> Result<(), String> {
        if !path.is_absolute() {
            return Err("Choose an absolute location to open.".into());
        }
        self.start_with(move || {
            // ShellExecute can invoke COM shell extensions. Each fresh worker
            // has its own STA, balanced even when a location cannot be opened.
            let _apartment = Apartment::new()?;
            crate::backend::open_path(&path)
        })
    }

    fn start_with(
        &mut self,
        operation: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.is_pending() {
            return Err(
                "A location is already being opened. Wait for that request to finish.".into(),
            );
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("open-location".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation))
                    .unwrap_or_else(|_| Err("The location could not be opened.".into()));
                let _ = sender.send(result);
            })
            .map_err(|error| format!("Could not start the open request: {error}"))?;
        self.receiver = Some(receiver);
        Ok(())
    }

    pub fn poll(&mut self) -> Option<Result<(), String>> {
        let result = match self.receiver.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                Err("The open request ended without a result.".into())
            }
        };
        self.receiver = None;
        Some(result)
    }
}

struct Apartment;
impl Apartment {
    fn new() -> Result<Self, String> {
        let result = unsafe { CoInitializeEx(std::ptr::null_mut(), 0x2 | 0x4) };
        if result < 0 {
            Err(format!(
                "Windows could not prepare the open request (code {result})."
            ))
        } else {
            Ok(Self)
        }
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut std::ffi::c_void, options: u32) -> i32;
    fn CoUninitialize();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    #[test]
    fn a_slow_open_does_not_block_polling_or_admit_unbounded_requests() {
        let mut task = OpenTask::default();
        let (release, wait) = mpsc::sync_channel(1);
        task.start_with(move || {
            wait.recv().unwrap();
            Err("Generated unavailable location".into())
        })
        .unwrap();
        assert!(task.is_pending());
        assert!(task.poll().is_none());
        assert!(task.start_with(|| Ok(())).is_err());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let result = loop {
            if let Some(result) = task.poll() {
                break result;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        };
        assert_eq!(result, Err("Generated unavailable location".into()));
        assert!(!task.is_pending());
    }
    #[test]
    fn a_worker_panic_releases_the_request_and_can_be_followed_by_another() {
        let mut task = OpenTask::default();
        task.start_with(|| panic!("Generated worker failure"))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while task.is_pending() {
            if let Some(result) = task.poll() {
                assert!(result.is_err());
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(task.start_with(|| Ok(())).is_ok());
    }
}

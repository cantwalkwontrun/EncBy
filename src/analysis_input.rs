// Language: en-GB
//! A single video chosen for analysis has a separate lifetime from a batch.
use crate::{backend, model::MediaItem};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
};

type ProbeResult = Result<MediaItem, String>;

struct Probe {
    cancelled: Arc<AtomicBool>,
    result: Receiver<ProbeResult>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(crate) struct AnalysisInput {
    pub(crate) item: Option<MediaItem>,
    pub(crate) error: Option<String>,
    active: Option<Probe>,
    next: Option<PathBuf>,
}

impl AnalysisInput {
    pub(crate) fn clear(&mut self) {
        if let Some(active) = &self.active {
            active.cancelled.store(true, Ordering::Release);
        }
        self.next = None;
        self.item = None;
        self.error = None;
    }

    pub(crate) fn select_item(&mut self, item: MediaItem) {
        self.clear();
        self.item = Some(item);
    }

    pub(crate) fn select_path(&mut self, path: PathBuf) {
        self.clear();
        self.next = Some(path);
        self.poll();
    }

    pub(crate) fn pending(&self) -> bool {
        self.active.is_some() || self.next.is_some()
    }

    pub(crate) fn poll(&mut self) {
        if let Some(active) = &self.active {
            let result = match active.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    Err("File analysis stopped before the metadata was available.".into())
                }
            };
            if !active.cancelled.load(Ordering::Acquire) {
                match result {
                    Ok(item) => self.item = Some(item),
                    Err(error) => self.error = Some(error),
                }
            }
            self.active = None;
        }

        // A newer choice replaces the queued path while the previous reader
        // releases its process. Repeated clicks never start concurrent probes.
        if let Some(path) = self.next.take() {
            let cancelled = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancelled);
            let (sender, result) = mpsc::channel();
            match thread::Builder::new()
                .name("analysis-file-probe".into())
                .spawn(move || {
                    let inspected = backend::inspect_analysis_file(path, &worker_cancel);
                    let _ = sender.send(inspected);
                }) {
                Ok(_) => self.active = Some(Probe { cancelled, result }),
                Err(error) => self.error = Some(format!("Could not start file analysis. {error}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_analysis_reads_a_generated_video_without_batch_locations() {
        use std::{
            fs,
            io::Write,
            time::{Duration, Instant, SystemTime, UNIX_EPOCH},
        };
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("analysis-input-{}-{nonce}.y4m", std::process::id()));
        let mut source = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _fixture = Fixture(path.clone());
        source
            .write_all(b"YUV4MPEG2 W16 H8 F25:1 Ip A1:1 C420jpeg\nFRAME\n")
            .unwrap();
        source.write_all(&[128; 192]).unwrap();
        let bytes = source.metadata().unwrap().len();
        drop(source);
        let mut input = AnalysisInput::default();
        input.select_path(path.clone());
        let until = Instant::now() + Duration::from_secs(30);
        while input.pending() {
            assert!(Instant::now() < until, "File probe timed out");
            input.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(input.error.is_none(), "{:?}", input.error);
        let item = input.item.unwrap();
        assert_eq!(item.path, path);
        assert_eq!((item.width, item.height, item.size_bytes), (16, 8, bytes));
        assert_eq!(item.fps, 25.0);
    }

    fn video(name: &str) -> MediaItem {
        MediaItem {
            path: PathBuf::from(name),
            ..Default::default()
        }
    }

    fn waiting() -> (AnalysisInput, mpsc::Sender<ProbeResult>, Arc<AtomicBool>) {
        let (sender, result) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let active = Some(Probe {
            cancelled: Arc::clone(&cancelled),
            result,
        });
        (
            AnalysisInput {
                active,
                ..Default::default()
            },
            sender,
            cancelled,
        )
    }

    #[test]
    fn a_cached_queue_selection_supersedes_a_late_direct_probe() {
        let (mut input, sender, cancelled) = waiting();
        sender.send(Ok(video("old-direct.mp4"))).unwrap();
        input.select_item(video("cached.mkv"));
        assert!(cancelled.load(Ordering::Acquire));
        input.poll();
        assert_eq!(input.item.unwrap().path, PathBuf::from("cached.mkv"));
        assert!(input.error.is_none());
    }

    #[test]
    fn rapid_reselection_keeps_only_the_latest_request_and_clear_discards_late_errors() {
        let (mut input, sender, _) = waiting();
        input.select_path("second.mkv".into());
        input.select_path("third.mp4".into());
        assert_eq!(
            input.next.as_deref(),
            Some(std::path::Path::new("third.mp4"))
        );
        assert!(input.pending());
        input.clear();
        sender.send(Err("old result".into())).unwrap();
        input.poll();
        assert!(input.item.is_none() && input.error.is_none() && !input.pending());
    }

    #[test]
    fn a_failed_worker_allows_the_next_choice_and_drop_cancels_an_active_reader() {
        let (mut input, sender, _) = waiting();
        drop(sender);
        input.poll();
        assert!(input.error.is_some() && !input.pending());
        input.select_item(video("cached.mkv"));
        assert!(input.error.is_none());
        let (input, _sender, cancelled) = waiting();
        drop(input);
        assert!(cancelled.load(Ordering::Acquire));
    }
}

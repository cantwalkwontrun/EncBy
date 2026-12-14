// Language: en-GB
use super::{
    AnalysisWorkspace, Quality, analysis_queue_matches, analysis_queue_picker, settings_signature,
};
use crate::{
    backend::{Controller, executable},
    comparison::{AudioSide, ComparisonEvent, ComparisonPlayer, ComparisonSource, PreviewOptions},
    model::{ComparisonPreview, Event, MediaItem, Settings},
};
use serde_json::Value;
use std::{
    fs,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "encby-analysis-flow-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn video(&self) -> PathBuf {
        let path = self.0.join("independent video.mkv");
        let output = Command::new(executable("ffmpeg"))
            .creation_flags(0x0800_0000)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-n",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x72:rate=12",
                "-t",
                "2",
                "-an",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-preset",
                "ultrafast",
                "-crf",
                "12",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Only the directory successfully reserved by create_dir belongs to the test.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn check_silent_preview(preview: ComparisonPreview) {
    let expected_width = if preview.is_original() { 64 } else { 128 };
    let source = ComparisonSource {
        original: preview.original.clone(),
        compressed: preview.compressed.clone(),
        source_start: preview.source_offset_seconds,
        duration: preview.duration_seconds,
        preview_lease: Some(preview),
    };
    let options = PreviewOptions {
        panel_width: 64,
        panel_height: 36,
        fps: 4,
        muted: true,
        audio: AudioSide::Off,
        ..Default::default()
    };
    let mut player = ComparisonPlayer::new();
    let generation = player.request(source, 0.0, true, options);
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut frames = 0;
    loop {
        assert!(Instant::now() < deadline, "Silent playback timed out");
        match player.try_recv() {
            Some(ComparisonEvent::Frame(frame)) => {
                assert_eq!(frame.generation, generation);
                assert_eq!((frame.width, frame.height), (expected_width, 36));
                assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
                frames += 1;
            }
            Some(ComparisonEvent::Finished {
                generation: finished,
            }) => {
                assert_eq!(finished, generation);
                break;
            }
            Some(ComparisonEvent::Failed { message, .. }) => {
                panic!("Silent playback failed: {message}")
            }
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(frames > 1, "The player must deliver moving pictures");
    while !player.is_idle() {
        assert!(
            Instant::now() < deadline,
            "The player retained its excerpt after finishing"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn estimate(
    controller: &mut Controller,
    settings: &Settings,
    item: &MediaItem,
) -> (Value, ComparisonPreview) {
    controller
        .start_estimate(settings.clone(), item.clone())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut result = None;
    while controller.is_busy() {
        for event in controller.poll() {
            match event {
                Event::EstimateReady { report, preview } => {
                    assert!(
                        result.replace((report, preview)).is_none(),
                        "A single trial produced two estimates"
                    );
                }
                Event::Progress(_) | Event::State(_) | Event::Log(_) => {}
                other => panic!("Unexpected event from an analysis-only trial: {other:?}"),
            }
        }
        assert!(Instant::now() < deadline, "Trial encode timed out");
        thread::sleep(Duration::from_millis(10));
    }
    result.expect("The trial must produce a result")
}

#[test]
fn direct_video_preview_and_two_estimates_apply_only_the_chosen_saving_settings() {
    let fixture = Fixture::new();
    let path = fixture.video();
    let video_bytes = fs::read(&path).unwrap();
    let work = fixture.0.join("job storage");
    let output = fixture.0.join("compression outputs");
    let library = fixture.0.join("selected folders");
    let jobs = work.join("jobs");
    fs::create_dir_all(&jobs).unwrap();
    fs::create_dir(&output).unwrap();
    fs::create_dir(&library).unwrap();
    let checkpoint = jobs.join("saved-batch.json");
    fs::write(&checkpoint, br#"{"completed":17,"remaining":3}"#).unwrap();
    let existing_output = output.join("prior-output.mkv");
    fs::write(&existing_output, b"existing output").unwrap();

    let mut compression = Settings {
        source: library.display().to_string(),
        work: work.display().to_string(),
        output: output.display().to_string(),
        output_scope: "selected-folders".into(),
        container: "mkv".into(),
        crf: 20,
        preset: "veryfast".into(),
        reserve_gib: 0.0,
        min_saving_percent: 10.0,
        move_originals: true,
        replace_originals: true,
        ..Default::default()
    };
    compression.advanced_encoding.video_codec = "h264".into();
    let before = compression.clone();
    let mut analysis = AnalysisWorkspace {
        external: true,
        ..Default::default()
    };
    analysis.input.select_path(path.clone());
    let deadline = Instant::now() + Duration::from_secs(30);
    while analysis.input.pending() {
        analysis.input.poll();
        assert!(Instant::now() < deadline, "Direct video scan timed out");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(analysis.input.error.is_none(), "{:?}", analysis.input.error);
    let item = analysis
        .input
        .item
        .clone()
        .expect("The file chooser must produce one video");
    assert_eq!(item.path, path);
    assert_eq!((item.width, item.height), (128, 72));
    assert!((item.duration_seconds - 2.0).abs() < 0.1);
    check_silent_preview(ComparisonPreview::original(
        path.clone(),
        item.duration_seconds,
        settings_signature(&analysis.settings(&compression)),
    ));

    let trial_folder = fixture.0.join("full samples");
    analysis.sample_folder = Some(trial_folder.display().to_string());
    analysis.minimum = Some(15.0);
    let mut controller = Controller::new();
    for crf in [18, 27] {
        analysis.quality = Some(Quality::Crf(crf));
        let settings = analysis.settings(&compression).into_owned();
        assert_eq!(settings.source, path.display().to_string());
        assert_eq!(settings.output_scope, "source-root");
        assert_eq!(settings.output, trial_folder.display().to_string());
        assert_eq!((settings.crf, settings.min_saving_percent), (crf, 15.0));
        let (report, excerpt) = estimate(&mut controller, &settings, &item);
        assert_eq!(report["SourcePath"], serde_json::to_value(&path).unwrap());
        assert_eq!(report["SettingsSignature"], settings_signature(&settings));
        assert_eq!(report["OriginalBytes"], video_bytes.len() as u64);
        assert!(report["EstimatedOutputBytes"].as_u64().unwrap() > 0);
        assert!(excerpt.compressed.is_file());
        let temporary_clip = excerpt.compressed.clone();
        analysis.remember(&settings, &report);
        if crf == 18 {
            check_silent_preview(excerpt);
        } else {
            drop(excerpt);
        }
        assert!(
            !temporary_clip.exists(),
            "The test retained an obsolete excerpt"
        );
    }
    let qualities: Vec<_> = analysis
        .history
        .iter()
        .map(|(quality, _)| *quality)
        .collect();
    assert_eq!(qualities, [Quality::Crf(27), Quality::Crf(18)]);
    assert_eq!(
        settings_signature(&compression),
        settings_signature(&before)
    );
    analysis.quality = Some(analysis.history[1].0);
    analysis.apply(&mut compression);
    let expected = Settings {
        crf: 18,
        min_saving_percent: 15.0,
        ..before
    };
    assert_eq!(
        serde_json::to_value(&compression).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_eq!(fs::read(&path).unwrap(), video_bytes);
    assert_eq!(
        fs::read(checkpoint).unwrap(),
        br#"{"completed":17,"remaining":3}"#
    );
    assert_eq!(fs::read(existing_output).unwrap(), b"existing output");
    assert_eq!(fs::read_dir(&jobs).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&library).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&output).unwrap().count(), 1);
    assert_eq!(fs::read_dir(work.join("app-estimates")).unwrap().count(), 0);
    assert!(!trial_folder.exists());
    assert!(!work.join("app-runs").exists());
}

#[test]
fn mouse_can_focus_queue_search_and_submit_the_matching_video() {
    use eframe::egui;
    let ctx = egui::Context::default();
    let mut search = String::new();
    let queue = [
        MediaItem {
            path: r"C:\generated\daily.mkv".into(),
            ..Default::default()
        },
        MediaItem {
            path: r"C:\generated\archive.mkv".into(),
            ..Default::default()
        },
    ];
    let mut frame = |events| {
        let mut response = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(940.0, 620.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    response = Some(analysis_queue_picker(
                        ui,
                        &queue,
                        None,
                        &mut search,
                        &mut Default::default(),
                        1,
                    ));
                });
            },
        );
        response.unwrap()
    };
    let pointer = |pos, pressed| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };

    let opener = frame(vec![]).response.rect.center();
    frame(pointer(opener, true));
    frame(pointer(opener, false));
    assert!(frame(vec![]).inner.is_some());
    let search_id = egui::Id::new("analysis-queue-search");
    let input = ctx.read_response(search_id).unwrap().rect.center();
    frame(pointer(input, true));
    frame(pointer(input, false));
    assert!(
        frame(vec![egui::Event::Text("archive".into())])
            .inner
            .is_some()
    );
    assert!(ctx.read_response(search_id).unwrap().has_focus());
    let result = frame(vec![egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }]);
    assert_eq!(result.inner, Some(Some(1)));
    assert_eq!(search, "archive");
}

#[test]
fn analysis_queue_search_preserves_original_indices_and_matches_folder_terms() {
    let queue = [
        r"C:\Library\Series A\Episode 1.mp4",
        r"C:\Library\Series B\Episode 1.mp4",
        r"C:\Library\Series A\Episode 2.mkv",
    ]
    .into_iter()
    .map(|path| MediaItem {
        path: path.into(),
        ..Default::default()
    })
    .collect::<Vec<_>>();
    assert_eq!(analysis_queue_matches(&queue, "series b episode"), vec![1]);
    assert_eq!(analysis_queue_matches(&queue, "SERIES A mkv"), vec![2]);
    assert_eq!(analysis_queue_matches(&queue, ""), vec![0, 1, 2]);
    assert!(analysis_queue_matches(&queue, "episode avi").is_empty());
}

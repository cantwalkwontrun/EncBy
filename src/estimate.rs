// Language: en-GB
//! Short, read-only source excerpts provide a planning estimate, never approval.
use crate::{
    backend::executable,
    health,
    model::{ComparisonPreview, Event, MediaItem, Settings, VideoProcessing},
};
use serde_json::{Value, json};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    process::CommandExt,
};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, String>;
const REPARSE: u32 = 0x400;
const NO_WINDOW: u32 = 0x08000000;
const GIB: u64 = 1_073_741_824;
const MARGIN: u64 = 64 * 1024 * 1024;
const DIAGNOSTIC_LIMIT: usize = 16 * 1024;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        path: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
    fn GetDriveTypeW(path: *const u16) -> u32;
}
fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}
fn error(context: &str, e: impl std::fmt::Display) -> String {
    format!("{context}: {e}")
}
fn check_cancel(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::SeqCst) {
        Err("Estimate stopped; the original was not changed.".into())
    } else {
        Ok(())
    }
}
fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
}
fn ordinary(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|p| matches!(p, Component::CurDir | Component::ParentDir))
    {
        return Err("Choose an absolute ordinary path without parent-directory components.".into());
    }
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(m) if m.file_attributes() & REPARSE != 0 => {
                return Err(
                    "Estimate paths must not contain links, junctions or other reparse points."
                        .into(),
                );
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(error("Inspect estimate path", e)),
        }
    }
    Ok(())
}
fn volume_root(path: &Path) -> PathBuf {
    let mut root = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Prefix(_) | Component::RootDir => root.push(part.as_os_str()),
            _ => break,
        }
    }
    root
}
fn free_bytes(path: &Path) -> Result<u64> {
    let (mut available, mut total, mut free) = (0, 0, 0);
    if unsafe {
        GetDiskFreeSpaceExW(
            wide(path.as_os_str()).as_ptr(),
            &mut available,
            &mut total,
            &mut free,
        )
    } == 0
    {
        Err(error(
            "Read estimate working-drive space",
            std::io::Error::last_os_error(),
        ))
    } else {
        Ok(available)
    }
}
fn reserve(settings: &Settings) -> Result<u64> {
    if !settings.reserve_gib.is_finite()
        || settings.reserve_gib < 0.0
        || settings.reserve_gib > (u64::MAX as f64 / GIB as f64)
    {
        return Err("The working-drive reserve must be a finite non-negative size.".into());
    }
    Ok((settings.reserve_gib * GIB as f64).ceil() as u64)
}
struct TemporaryRun {
    folder: PathBuf,
    clips: Vec<PathBuf>,
}
impl Drop for TemporaryRun {
    fn drop(&mut self) {
        // Delete only the known files created in this unique run; never recurse.
        for clip in &self.clips {
            let _ = fs::remove_file(clip);
        }
        let _ = fs::remove_dir(&self.folder);
    }
}
fn working_run(settings: &Settings) -> Result<TemporaryRun> {
    let work = PathBuf::from(settings.work.trim());
    ordinary(&work)?;
    if unsafe { GetDriveTypeW(wide(volume_root(&work).as_os_str()).as_ptr()) } != 3 {
        return Err("Estimates require an absolute working folder on a local fixed drive.".into());
    }
    fs::create_dir_all(&work).map_err(|e| error("Create estimate working folder", e))?;
    ordinary(&work)?;
    let parent = work.join("app-estimates");
    ordinary(&parent)?;
    fs::create_dir_all(&parent).map_err(|e| error("Create estimate folder", e))?;
    ordinary(&parent)?;
    let name = format!(
        "{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id()
    );
    let folder = parent.join(name);
    fs::create_dir(&folder).map_err(|e| error("Create unique estimate run", e))?;
    ordinary(&folder)?;
    Ok(TemporaryRun {
        folder,
        clips: Vec::new(),
    })
}
fn excerpts(duration: f64) -> Vec<(f64, f64)> {
    if duration <= 24.0 {
        vec![(0.0, duration)]
    } else {
        [0.10, 0.50, 0.80]
            .iter()
            .map(|fraction| ((duration * fraction - 4.0).clamp(0.0, duration - 8.0), 8.0))
            .collect()
    }
}
fn preserve_guard(probe: &Value, path: &Path, settings: &Settings) -> Result<VideoProcessing> {
    let streams = probe["streams"]
        .as_array()
        .ok_or("No source streams were reported")?;
    let videos = streams
        .iter()
        .filter(|s| s["codec_type"] == "video")
        .collect::<Vec<_>>();
    if videos.len() != 1 || videos[0]["disposition"]["attached_pic"] == 1 {
        return Err("Multiple or attached-picture video streams require individual review.".into());
    }
    let video = videos[0];
    let pixel = video["pix_fmt"]
        .as_str()
        .unwrap_or("")
        .replace("yuvj", "yuv");
    if ![
        "yuv420p",
        "yuv422p",
        "yuv444p",
        "yuv420p10le",
        "yuv422p10le",
        "yuv444p10le",
        "yuv420p12le",
        "yuv422p12le",
        "yuv444p12le",
        "gray",
        "gray10le",
        "gray12le",
    ]
    .contains(&pixel.as_str())
        || video["tags"]["alpha_mode"]
            .as_str()
            .is_some_and(|s| s != "0")
    {
        return Err("Alpha/RGB/unsupported pixel formats require individual review.".into());
    }
    let mut progressive = video.clone();
    if settings.advanced_encoding.deinterlace {
        progressive["field_order"] = json!("progressive");
    }
    let frame_reduction =
        crate::model::frame_rate_filter(&progressive, &settings.max_frame_rate)?.is_some();
    let mp4 = crate::model::is_mp4_input(
        path,
        probe["format"]["format_name"].as_str().unwrap_or_default(),
    );
    let processing = settings.video_processing(
        video["codec_name"].as_str().unwrap_or(""),
        mp4,
        video["height"].as_u64().unwrap_or(0),
        frame_reduction,
    );
    if processing == VideoProcessing::SkipEfficient {
        return Err(
            "Enable Re-encode HEVC / AV1 before estimating this existing efficient-codec video."
                .into(),
        );
    }
    if video["closed_captions"] == 1
        || (!settings.advanced_encoding.deinterlace
            && ["tt", "bb", "tb", "bt"].contains(&video["field_order"].as_str().unwrap_or("")))
    {
        return Err("Closed captions or interlaced video require individual review.".into());
    }
    if ["smpte2084", "arib-std-b67"].contains(&video["color_transfer"].as_str().unwrap_or(""))
        || video["color_primaries"] == "bt2020"
    {
        return Err("HDR/wide-gamut video requires a separate preservation workflow.".into());
    }
    if number(&video["tags"]["rotate"]) != 0.0 {
        return Err("Rotated video requires individual review.".into());
    }
    if let Some(sides) = video["side_data_list"].as_array() {
        for side in sides {
            let kind = side["side_data_type"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase();
            if [
                "dovi",
                "dolby",
                "mastering display",
                "content light",
                "hdr",
                "a53",
                "closed caption",
            ]
            .iter()
            .any(|s| kind.contains(s))
                || number(&side["rotation"]) != 0.0
            {
                return Err(
                    "HDR, rotation or closed-caption metadata requires individual review.".into(),
                );
            }
        }
    }
    if streams.iter().any(|s| {
        !["video", "audio", "subtitle", "attachment"]
            .contains(&s["codec_type"].as_str().unwrap_or(""))
            && !(settings.omit_auxiliary_data_tracks && s["codec_type"] == "data")
    }) {
        return Err("Data or unknown streams require individual review.".into());
    }
    Ok(processing)
}
fn stderr_tail(mut pipe: impl Read) -> String {
    let mut tail = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > DIAGNOSTIC_LIMIT {
                    tail.drain(..tail.len() - DIAGNOSTIC_LIMIT);
                }
            }
        }
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}
fn progress_reader(mut pipe: impl Read, seconds: Arc<AtomicU64>) {
    let mut line = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let count = match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &byte in &chunk[..count] {
            if byte == b'\n' {
                if let Ok(line) = std::str::from_utf8(&line)
                    && let Some(value) = line
                        .trim()
                        .strip_prefix("out_time_us=")
                        .and_then(|v| v.parse::<u64>().ok())
                {
                    seconds.fetch_max(value, Ordering::Relaxed);
                }
                line.clear();
            } else if line.len() < 4096 {
                line.push(byte);
            }
        }
    }
}
struct ClipProgress<'a> {
    phase: &'a str,
    tx: &'a Sender<Event>,
    source: &'a Path,
    index: usize,
    count: usize,
    completed: f64,
    total: f64,
    expected: f64,
    started: Instant,
    eta: &'a std::cell::RefCell<crate::eta::Estimator>,
}
impl ClipProgress<'_> {
    fn remaining(
        &self,
        file_eta: &mut crate::eta::Estimator,
        done: f64,
        file_elapsed: f64,
        run_elapsed: f64,
        context: u64,
    ) -> (Option<crate::eta::Estimate>, Option<crate::eta::Estimate>) {
        let completed = self.completed + done.min(self.expected);
        let mut estimate =
            self.eta
                .borrow_mut()
                .update_for_context(context, run_elapsed, completed, self.total);
        let current = file_eta.update_for_context(context, file_elapsed, done, self.expected);
        if let (Some(batch), Some(file)) = (&mut estimate, current) {
            let remaining = self.expected - done.min(self.expected);
            if remaining > 0.0 {
                let ratio = (self.total - completed).max(0.0) / remaining;
                batch.seconds = batch.seconds.max(file.seconds * ratio);
                batch.upper_seconds = batch.upper_seconds.max(file.upper_seconds * ratio);
                batch.lower_seconds = batch.lower_seconds.min(file.lower_seconds * ratio);
            }
        }
        (estimate, current)
    }
}
fn encode(
    mut cmd: Command,
    cancelled: &AtomicBool,
    p: &ClipProgress<'_>,
    output: &Path,
    reserve: u64,
    cap: u64,
) -> Result<f64> {
    check_cancel(cancelled)?;
    cmd.creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, process_guard) = crate::media_engine::spawn_managed(&mut cmd)?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Estimate encoder has no progress output")?;
    let stderr = child
        .stderr
        .take()
        .ok_or("Estimate encoder has no diagnostic output")?;
    let seconds = Arc::new(AtomicU64::new(0));
    let out_seconds = Arc::clone(&seconds);
    let out_reader = thread::spawn(move || progress_reader(stdout, out_seconds));
    let err_reader = thread::spawn(move || stderr_tail(stderr));
    let mut last_emit = Instant::now();
    let mut failure = None;
    let started = Instant::now();
    let mut file_eta = crate::eta::Estimator::default();
    let mut parent_status = None;
    let status = loop {
        if cancelled.load(Ordering::SeqCst) {
            failure = Some("Estimate stopped; the original was not changed.".to_owned());
            process_guard.terminate();
            let _ = child.kill();
            break child.wait();
        }
        if last_emit.elapsed() >= Duration::from_millis(200) {
            let done = seconds.load(Ordering::Relaxed) as f64 / 1_000_000.0;
            let completed = p.completed + done.min(p.expected);
            let (estimate, current) = p.remaining(
                &mut file_eta,
                done,
                started.elapsed().as_secs_f64(),
                p.started.elapsed().as_secs_f64(),
                crate::cpu_budget::revision(),
            );
            let _=p.tx.send(Event::Progress(json!({"Event":"EstimateProgress","Operation":p.phase,"File":p.source,
                "Percent":(done/p.expected*100.0).clamp(0.0,99.9),"BatchPercent":(completed/p.total*100.0).clamp(0.0,99.9),
                "FileSecondsRemaining":current.map(|value|value.seconds.ceil() as i64),
                "FileEtaLowerSeconds":current.map(|value|value.lower_seconds),"FileEtaUpperSeconds":current.map(|value|value.upper_seconds),
                "BatchSecondsRemaining":estimate.map(|value|value.seconds.ceil() as i64),
                "BatchEtaLowerSeconds":estimate.map(|value|value.lower_seconds),"BatchEtaUpperSeconds":estimate.map(|value|value.upper_seconds),
                "EtaConfidence":estimate.map(|value|value.confidence),"FileIndex":p.index+1,"FileCount":p.count,"ExpectedUnits":p.total,"CompletedUnits":completed})));
            let space = free_bytes(output.parent().ok_or("Estimate output has no parent")?);
            let length = fs::metadata(output).map(|m| m.len()).unwrap_or(0);
            if space.is_err()
                || space.unwrap_or(0) < reserve.saturating_add(16 * 1024 * 1024)
                || length >= cap
            {
                failure=Some("Estimate stopped at its temporary-size or working-drive reserve limit; choose more free working space or a lower resolution.".into());
                process_guard.terminate();
                let _ = child.kill();
                break child.wait();
            }
            last_emit = Instant::now();
        }
        if parent_status.is_none() {
            match child.try_wait() {
                Ok(status) => parent_status = status,
                Err(e) => {
                    process_guard.terminate();
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(e);
                }
            }
        }
        if let Some(status) = parent_status {
            if !status.success() {
                process_guard.terminate();
                break Ok(status);
            }
            // The launcher can finish before its encoder closes inherited pipes.
            // Keep cancellation, ETA and drive-reserve checks active throughout.
            if out_reader.is_finished() && err_reader.is_finished() {
                break Ok(status);
            }
        }
        thread::sleep(Duration::from_millis(50));
    };
    let _ = out_reader.join();
    let diagnostics = err_reader
        .join()
        .map_err(|_| "Estimate diagnostic reader failed".to_owned())?;
    if let Some(failure) = failure {
        return Err(failure);
    }
    let status = status.map_err(|e| error("Wait for estimate encode", e))?;
    if !status.success() {
        return Err(format!(
            "Estimate encode failed ({status}); no tracks were deliberately dropped. {diagnostics}"
        ));
    }
    if !diagnostics.is_empty() {
        let _ = p.tx.send(Event::Log(format!(
            "Estimate encoder diagnostics: {diagnostics}"
        )));
    }
    let covered = seconds.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    if covered + 0.5 < p.expected {
        return Err(
            "The estimate excerpt ended too early; check this video for damage or incomplete data."
                .into(),
        );
    }
    Ok(covered)
}
fn unchanged(guard: &File, before: &fs::Metadata) -> Result<()> {
    let after = guard
        .metadata()
        .map_err(|e| error("Recheck estimate source", e))?;
    if before.len() != after.len() || before.last_write_time() != after.last_write_time() {
        Err("The source changed during estimation; discard this estimate and pause its writer before retrying.".into())
    } else {
        Ok(())
    }
}
#[cfg(test)]
#[test]
fn estimate_counts_font_once() {
    let payload = 1_049_504 - 1_045_956;
    let (mean, low, high) =
        estimate_range(&[payload as f64 / 8.; 3], 24., payload * 3, 120., 1_045_956);
    assert_eq!(mean, 1_099_176.);
    assert!(low > 1_045_956. && high < 1_120_000.);
}

fn estimate_range(
    rates: &[f64],
    tested: f64,
    bytes: u64,
    duration: f64,
    fixed: u64,
) -> (f64, f64, f64) {
    let estimate = bytes as f64 / tested * duration;
    let low = rates.iter().copied().fold(f64::INFINITY, f64::min) * duration * 0.8;
    let high = rates.iter().copied().fold(0.0, f64::max) * duration * 1.2;
    let fixed = fixed as f64;
    (
        estimate + fixed,
        low.min(estimate).max(0.0) + fixed,
        high.max(estimate) + fixed,
    )
}

pub struct EstimateResult {
    pub report: Value,
    pub preview: ComparisonPreview,
}

pub fn run(
    settings: Settings,
    item: MediaItem,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<EstimateResult> {
    check_cancel(cancelled)?;
    crate::backend::validate_processing_settings(&settings)?;
    if ![0, 2160, 1440, 1080, 720, 480].contains(&settings.max_height) {
        return Err("Choose a supported resolution setting before estimating.".into());
    }
    ordinary(&item.path)?;
    let guard = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&item.path)
        .map_err(|e| {
            error(
                "Cannot hold source read-only; pause any torrent/download writer before estimating",
                e,
            )
        })?;
    let before = guard
        .metadata()
        .map_err(|e| error("Read estimate source", e))?;
    if !before.is_file() || before.len() == 0 {
        return Err("Choose a non-empty ordinary video file.".into());
    }
    let (probe, diagnostics) = health::inspect(&item.path, cancelled)?;
    if !diagnostics.is_empty() {
        return Err(format!(
            "Source metadata reported errors; run Integrity & Repair first. {diagnostics}"
        ));
    }
    let processing = preserve_guard(&probe, &item.path, &settings)?;
    let duration = number(&probe["format"]["duration"]);
    if duration <= 0.0 {
        return Err("A positive video duration is required for a space-saving estimate.".into());
    }
    let video = probe["streams"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["codec_type"] == "video"))
        .ok_or("No source video stream")?;
    let signature =
        serde_json::to_string(&settings).map_err(|e| error("Record estimate settings", e))?;
    if processing == VideoProcessing::CopyToMatroska {
        unchanged(&guard, &before)?;
        let report = json!({"Language":"en-GB","SourcePath":item.path,"OriginalBytes":before.len(),"DurationSeconds":duration,
            "ContainerCopy":true,"SettingsSignature":signature});
        let preview = ComparisonPreview::original(item.path, duration, signature);
        return Ok(EstimateResult { report, preview });
    }
    let retained: Vec<_> = probe["streams"]
        .as_array()
        .ok_or("Missing source streams")?
        .iter()
        .filter(|stream| !settings.omit_auxiliary_data_tracks || stream["codec_type"] != "data")
        .collect();
    let pixel_format = video["pix_fmt"].as_str().unwrap_or("");
    let background_threads = crate::cpu_budget::background_encoder_threads();
    let encoder_arguments =
        crate::backend::video_encoder_arguments(&settings, pixel_format, background_threads)?;
    let audio_arguments = crate::backend::audio_encoder_arguments(&settings.advanced_encoding)?;
    let filters = crate::backend::advanced_video_filters(
        &settings.advanced_encoding,
        video,
        settings.max_height,
        &settings.max_frame_rate,
    )?;
    crate::media_engine::verify_encoder_configuration(
        &encoder_arguments,
        &audio_arguments,
        background_threads,
        cancelled,
    )?;
    let width = video["width"].as_u64().unwrap_or(0);
    let height = video["height"].as_u64().unwrap_or(0);
    if width == 0 || height == 0 {
        return Err("The source has no usable video dimensions.".into());
    }
    let extension = match settings.container.as_str() {
        "mp4" => "mp4".to_owned(),
        "mkv" => "mkv".to_owned(),
        "original" => item
            .path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default(),
        _ => return Err("Choose a supported output container before estimating.".into()),
    };
    if !["mp4", "m4v", "mov", "mkv"].contains(&extension.as_str()) {
        return Err("Choose MP4 or MKV for this source container before estimating.".into());
    }
    let mut temporary = working_run(&settings)?;
    let reserve = reserve(&settings)?;
    let clips = excerpts(duration);
    let total = clips.iter().map(|(_, seconds)| *seconds).sum::<f64>()
        * if settings.advanced_encoding.multipass {
            2.0
        } else {
            1.0
        };
    let started = Instant::now();
    let eta = std::cell::RefCell::new(crate::eta::Estimator::default());
    // Keep the centre excerpt for a representative, synchronised comparison.
    // It remains owned by TemporaryRun until every estimate check has passed.
    let preview_index = clips.len() / 2;
    let mut retained_clip = None;
    let mut rates = Vec::new();
    let mut fixed_bytes = None;
    let (mut tested, mut bytes) = (0.0, 0u64);
    let (mut out_width, mut out_height) = (0u64, 0u64);
    let _ = tx.send(Event::State(format!(
        "Estimating selected video from {} excerpt(s)",
        clips.len()
    )));
    for (index, (position, seconds)) in clips.iter().copied().enumerate() {
        check_cancel(cancelled)?;
        ordinary(&temporary.folder)?;
        let free = free_bytes(&temporary.folder)?;
        let cap = free
            .saturating_sub(reserve.saturating_add(MARGIN))
            .min(2 * GIB);
        if cap < 8 * 1024 * 1024 {
            return Err("Insufficient local space for an estimate after retaining the working-drive reserve.".into());
        }
        let output = temporary
            .folder
            .join(format!("excerpt-{index}.{extension}"));
        temporary.clips.push(output.clone());
        // Pick up live policy changes at the next excerpt boundary. Keep both passes together.
        let background_threads = crate::cpu_budget::background_encoder_threads();
        let encoder_arguments =
            crate::backend::video_encoder_arguments(&settings, pixel_format, background_threads)?;
        let mut cmd = Command::new(executable("ffmpeg"));
        crate::backend::sample_input_thread_arguments(&mut cmd, background_threads);
        cmd.args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "warning",
            "-xerror",
            "-noautorotate",
            "-protocol_whitelist",
            "file,pipe",
            "-ss",
            &format!("{position:.6}"),
            "-i",
        ])
        .arg(&item.path)
        .args(["-t", &format!("{seconds:.6}"), "-map", "0"]);
        if settings.omit_auxiliary_data_tracks {
            cmd.args(["-map", "-0:d?"]);
        }
        // An excerpt is a partial timeline. Full samples carry and verify the source chapters.
        cmd.args(["-map_metadata", "0", "-map_chapters", "-1", "-c", "copy"])
            .args(&encoder_arguments)
            .args(&audio_arguments)
            .args([
                "-fps_mode:v:0",
                "passthrough",
                "-max_muxing_queue_size",
                "4096",
                "-progress",
                "pipe:1",
                "-fs",
                &cap.to_string(),
            ]);
        for (field, option) in [
            ("color_space", "-colorspace:v:0"),
            ("color_primaries", "-color_primaries:v:0"),
            ("color_transfer", "-color_trc:v:0"),
            ("color_range", "-color_range:v:0"),
        ] {
            if let Some(value) = video[field]
                .as_str()
                .filter(|s| !matches!(*s, "" | "unknown" | "unspecified" | "reserved"))
            {
                cmd.args([option, value]);
            }
        }
        if !filters.is_empty() {
            cmd.args(["-filter:v:0", &filters.join(",")]);
        }
        if extension == "mkv" {
            cmd.args(["-f", "matroska"]);
        } else {
            if settings.advanced_encoding.audio_mode == "opus" {
                return Err("Choose Matroska output for Opus audio compatibility.".into());
            }
            cmd.args([
                "-f",
                if extension == "mov" { "mov" } else { "mp4" },
                "-movflags",
                "+faststart",
            ]);
            if settings.omit_auxiliary_data_tracks {
                cmd.args(["-write_tmcd", "0"]);
            }
            if settings.advanced_encoding.video_codec == "hevc" {
                cmd.args(["-tag:v:0", "hvc1"]);
            }
        }
        for (stream_index, stream) in retained.iter().enumerate() {
            if extension == "mkv"
                && stream["codec_type"] == "subtitle"
                && stream["codec_name"] == "mov_text"
            {
                cmd.args([format!("-c:{stream_index}"), "subrip".into()]);
            }
            let flags = stream["disposition"]
                .as_object()
                .map(|flags| {
                    flags
                        .iter()
                        .filter(|(_, value)| value.as_i64() == Some(1))
                        .map(|(flag, _)| flag.as_str())
                        .collect::<Vec<_>>()
                        .join("+")
                })
                .unwrap_or_default();
            cmd.args([
                format!("-disposition:{stream_index}"),
                if flags.is_empty() { "0".into() } else { flags },
            ]);
        }
        let mut progress_done = if settings.advanced_encoding.multipass {
            tested * 2.0
        } else {
            tested
        };
        if settings.advanced_encoding.multipass {
            let pass = crate::backend::verbatim_codec_path(
                &temporary.folder.join(format!("estimate-pass-{index}")),
            )?;
            temporary.clips.push(
                temporary
                    .folder
                    .join(format!("estimate-pass-{index}-0.log")),
            );
            temporary.clips.push(
                temporary
                    .folder
                    .join(format!("estimate-pass-{index}-0.log.mbtree")),
            );
            let mut first = Command::new(executable("ffmpeg"));
            crate::backend::sample_input_thread_arguments(&mut first, background_threads);
            first
                .args([
                    "-hide_banner",
                    "-nostdin",
                    "-v",
                    "error",
                    "-noautorotate",
                    "-ss",
                    &format!("{position:.6}"),
                    "-i",
                ])
                .arg(&item.path)
                .args(["-t", &format!("{seconds:.6}"), "-map", "0:v:0"])
                .args(&encoder_arguments);
            if !filters.is_empty() {
                first.args(["-filter:v:0", &filters.join(",")]);
            }
            first
                .args(["-pass:v:0", "1", "-passlogfile:v:0"])
                .arg(&pass)
                .args([
                    "-an",
                    "-sn",
                    "-dn",
                    "-progress",
                    "pipe:1",
                    "-f",
                    "null",
                    "-",
                ]);
            let analysis = ClipProgress {
                phase: "Analysing Estimate Pass",
                tx,
                source: &item.path,
                index,
                count: clips.len(),
                completed: progress_done,
                total,
                expected: seconds,
                started,
                eta: &eta,
            };
            encode(first, cancelled, &analysis, &output, reserve, cap)?;
            progress_done += seconds;
            cmd.args(["-pass:v:0", "2", "-passlogfile:v:0"]).arg(pass);
        }
        cmd.arg("-n").arg(&output);
        let p = ClipProgress {
            phase: "Encoding Estimate Excerpt",
            tx,
            source: &item.path,
            index,
            count: clips.len(),
            completed: progress_done,
            total,
            expected: seconds,
            started,
            eta: &eta,
        };
        let covered = encode(cmd, cancelled, &p, &output, reserve, cap)?;
        check_cancel(cancelled)?;
        let length = fs::metadata(&output)
            .map_err(|e| error("Read estimate excerpt size", e))?
            .len();
        if length == 0 || length >= cap {
            return Err("The estimate excerpt was empty or hit its temporary-size limit; no reliable estimate is available.".into());
        }
        let (out_probe, out_diagnostics) = health::inspect(&output, cancelled)?;
        if !out_diagnostics.is_empty() {
            return Err(format!(
                "Estimate excerpt could not be inspected cleanly. {out_diagnostics}"
            ));
        }
        let output_streams = out_probe["streams"]
            .as_array()
            .ok_or("Missing estimate streams")?;
        if output_streams.len() != retained.len()
            || retained.iter().zip(output_streams).any(|(a, b)| {
                let converted_text = extension == "mkv"
                    && a["codec_type"] == "subtitle"
                    && a["codec_name"] == "mov_text"
                    && b["codec_name"] == "subrip";
                a["codec_type"] != b["codec_type"]
                    || (a["codec_type"] != "video"
                        && !(a["codec_type"] == "audio"
                            && settings.advanced_encoding.audio_mode != "copy")
                        && !converted_text
                        && a["codec_name"] != b["codec_name"])
            })
        {
            return Err("The estimate excerpt changed or lost a retained track.".into());
        }
        let out_video = output_streams
            .iter()
            .find(|s| s["codec_type"] == "video")
            .ok_or("Estimate excerpt has no video")?;
        if out_video["codec_name"] != settings.advanced_encoding.video_codec {
            return Err("The estimate excerpt did not contain the requested video codec.".into());
        }
        for stream in output_streams
            .iter()
            .filter(|stream| stream["codec_type"] == "audio")
        {
            if settings.advanced_encoding.audio_mode != "copy"
                && stream["codec_name"] != settings.advanced_encoding.audio_mode
            {
                return Err("The estimate audio codec differs from the selected setting.".into());
            }
            let expected_channels = match settings.advanced_encoding.audio_channels.as_str() {
                "mono" => Some(1),
                "stereo" => Some(2),
                _ => None,
            };
            if expected_channels.is_some_and(|count| stream["channels"].as_u64() != Some(count)) {
                return Err("The estimate audio channels differ from the selected setting.".into());
            }
        }
        let mut progressive = video.clone();
        if settings.advanced_encoding.deinterlace {
            progressive["field_order"] = json!("progressive");
        }
        crate::model::validate_frame_rate_output(
            &progressive,
            out_video,
            &settings.max_frame_rate,
        )?;
        let normal_pixel = |stream: &Value| {
            stream["pix_fmt"]
                .as_str()
                .unwrap_or("")
                .replace("yuvj", "yuv")
        };
        if normal_pixel(out_video) != normal_pixel(video) {
            return Err("The estimate changed chroma or bit depth; no reliable preservation estimate is available.".into());
        }
        for field in [
            "color_range",
            "color_space",
            "color_transfer",
            "color_primaries",
        ] {
            if let Some(value) = video[field]
                .as_str()
                .filter(|value| !matches!(*value, "" | "unknown" | "unspecified" | "reserved"))
                && out_video[field].as_str() != Some(value)
            {
                return Err("The estimate changed colour metadata. Select another encoder or inspect this input separately.".into());
            }
        }
        out_width = out_video["width"].as_u64().unwrap_or(0);
        out_height = out_video["height"].as_u64().unwrap_or(0);
        let measured = number(&out_probe["format"]["duration"]);
        if measured <= 0.0 || measured + 0.5 < seconds || covered + 0.5 < seconds {
            return Err("An estimate excerpt did not cover its expected duration; run an integrity check first.".into());
        }
        let used = measured.min(seconds + 0.5);
        // Font attachments occur once per file, irrespective of playback length.
        let fixed = output_streams
            .iter()
            .filter(|t| t["codec_type"] == "attachment")
            .try_fold(0u64, |sum, t| {
                sum.checked_add(t["extradata_size"].as_u64()?)
            })
            .ok_or("Cannot measure the size of a retained attachment.")?;
        if fixed_bytes
            .replace(fixed)
            .is_some_and(|previous| previous != fixed)
        {
            return Err("Retained attachments changed between estimate excerpts.".into());
        }
        let length = length
            .checked_sub(fixed)
            .ok_or("Invalid estimate attachment size.")?;
        rates.push(length as f64 / used);
        tested += used;
        bytes = bytes.saturating_add(length);
        if index == preview_index {
            retained_clip = Some((output, position, seconds.min(measured)));
        } else {
            fs::remove_file(&output).map_err(|e| error("Remove temporary estimate excerpt", e))?;
        }
        unchanged(&guard, &before)?;
    }
    check_cancel(cancelled)?;
    unchanged(&guard, &before)?;
    let (estimated, low, high) = estimate_range(
        &rates,
        tested,
        bytes,
        duration,
        fixed_bytes.unwrap_or_default(),
    );
    let original = before.len() as f64;
    let (preview_path, preview_position, preview_duration) =
        retained_clip.ok_or("No representative estimate excerpt was available for comparison")?;
    let note = "Planning estimate for this selected video only, based on encoded excerpts. The range uses excerpt variation plus a 20% margin; it is not a statistical confidence interval or a guaranteed bound. Motion, grain, copied audio, subtitles, attachments and container overhead can make the complete result differ. No integrity or visual-quality approval was performed. Create and review the full-file sample for the actual saving. The original was retained unchanged; one temporary excerpt is retained for picture comparison until it is replaced or the app closes.";
    let result = json!({"Language":"en-GB","SourcePath":item.path,"OriginalBytes":before.len(),"DurationSeconds":duration,
        "TestedSeconds":tested,"ClipCount":clips.len(),"EstimatedOutputBytes":estimated.round() as u64,"EstimatedOutputLowBytes":low.round() as u64,"EstimatedOutputHighBytes":high.round() as u64,
        "EstimatedOutputBytesLow":low.round() as u64,"EstimatedOutputBytesHigh":high.round() as u64,
        "SavingPercent":100.0*(1.0-estimated/original),"SavingPercentLow":100.0*(1.0-high/original),"SavingPercentHigh":100.0*(1.0-low/original),
        "OriginalWidth":width,"OriginalHeight":height,"OutputWidth":out_width,"OutputHeight":out_height,"Note":note,
        "ComparisonSourceOffsetSeconds":preview_position,"ComparisonDurationSeconds":preview_duration,
        "SettingsSignature":signature});
    let _=tx.send(Event::Progress(json!({"Event":"EstimateProgress","Operation":"Estimate complete","File":item.path,"Percent":100.0,"BatchPercent":100.0,"BatchSecondsRemaining":0})));
    temporary.clips.retain(|path| path != &preview_path);
    let preview = ComparisonPreview::temporary(
        item.path,
        preview_path,
        preview_position,
        preview_duration,
        signature,
    );
    Ok(EstimateResult {
        report: result,
        preview,
    })
}

/// Creates and processes synthetic media only below an explicitly supplied local
/// test directory. No configured source library is consulted.
pub fn self_test() -> Result<Value> {
    let root = PathBuf::from(
        std::env::var_os("VIDEO_COMPRESSION_ESTIMATE_TEST_ROOT").ok_or(
            "Set VIDEO_COMPRESSION_ESTIMATE_TEST_ROOT to a dedicated absolute local test folder",
        )?,
    );
    ordinary(&root)?;
    if unsafe { GetDriveTypeW(wide(volume_root(&root).as_os_str()).as_ptr()) } != 3 {
        return Err("The estimate test directory must be local fixed storage.".into());
    }
    fs::create_dir_all(&root).map_err(|e| error("Create estimate test root", e))?;
    let fixtures = root.join(format!(
        "fixtures-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir(&fixtures).map_err(|e| error("Create estimate fixtures", e))?;
    let cancelled = AtomicBool::new(false);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut checks = Vec::new();
    let mut check = |name: &str, passed: bool| -> Result<()> {
        checks.push(json!({"Check":name,"Passed":passed}));
        if passed {
            Ok(())
        } else {
            Err(format!("Estimate self-test failed: {name}"))
        }
    };
    let mut settings = Settings {
        source: fixtures.to_string_lossy().into_owned(),
        work: root.join("work").to_string_lossy().into_owned(),
        container: "mkv".into(),
        preset: "veryfast".into(),
        reserve_gib: 0.0,
        ..Default::default()
    };
    for (name, shape, seconds, cap, count, source_rate, frame_cap) in [
        ("short", "960x540", "3", 480, 1, "12", "original"),
        ("long", "160x90", "28", 0, 3, "12", "original"),
        ("frame-cap", "320x180", "3", 0, 1, "50", "25"),
    ] {
        let source = fixtures.join(format!("{name}.mkv"));
        let mut generator = Command::new(executable("ffmpeg"));
        generator
            .creation_flags(NO_WINDOW)
            .stdin(Stdio::null())
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-n",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size={shape}:rate={source_rate}"),
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                seconds,
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "18",
                "-c:a",
                "flac",
                "-f",
                "matroska",
            ])
            .arg(&source);
        let generated = generator
            .output()
            .map_err(|e| error("Generate estimate fixture", e))?;
        if !generated.status.success() {
            return Err(format!(
                "Generate synthetic estimate fixture: {}",
                String::from_utf8_lossy(&generated.stderr)
            ));
        }
        let before = fs::read(&source).map_err(|e| error("Snapshot estimate fixture", e))?;
        settings.max_height = cap;
        settings.max_frame_rate = frame_cap.into();
        let estimate = run(
            settings.clone(),
            MediaItem {
                path: source.clone(),
                ..Default::default()
            },
            &tx,
            &cancelled,
        )?;
        let result = estimate.report;
        let preview = estimate.preview;
        check(
            &format!("{name}: excerpt count and estimate range"),
            result["ClipCount"] == count
                && result["EstimatedOutputBytesLow"]
                    .as_u64()
                    .zip(result["EstimatedOutputBytes"].as_u64())
                    .is_some_and(|(low, mean)| low <= mean)
                && result["EstimatedOutputBytesHigh"]
                    .as_u64()
                    .zip(result["EstimatedOutputBytes"].as_u64())
                    .is_some_and(|(high, mean)| high >= mean),
        )?;
        check(
            &format!("{name}: original source bytes retained"),
            fs::read(&source).is_ok_and(|after| after == before),
        )?;
        check(
            &format!("{name}: output dimensions honour maximum without upscaling"),
            if cap == 480 {
                result["OutputHeight"] == 480 && result["OutputWidth"] == 854
            } else if name == "frame-cap" {
                result["OutputHeight"] == 180 && result["OutputWidth"] == 320
            } else {
                result["OutputHeight"] == 90 && result["OutputWidth"] == 160
            },
        )?;
        if name == "frame-cap" {
            let metadata = health::inspect(&preview.compressed, &cancelled)?.0;
            check(
                "Estimate excerpts apply the progressive frame-rate cap",
                crate::model::source_frame_rate(&metadata["streams"][0]) == Some((25, 1)),
            )?;
        }
        let estimate_root = PathBuf::from(&settings.work).join("app-estimates");
        let clip = preview.compressed.clone();
        let run_folder = clip
            .parent()
            .ok_or("Comparison test clip has no folder")?
            .to_path_buf();
        let remaining = fs::read_dir(&run_folder)
            .map_err(|e| error("Inspect retained estimate excerpt", e))?
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|e| error("Read retained estimate excerpt", e))?;
        check(
            &format!("{name}: only the representative comparison excerpt is retained"),
            clip.is_file() && remaining.len() == 1 && remaining[0].path() == clip,
        )?;
        let expected = excerpts(
            seconds
                .parse()
                .map_err(|e| error("Parse fixture duration", e))?,
        );
        let expected = expected[expected.len() / 2];
        check(
            &format!("{name}: comparison matches the encoded source position and settings"),
            preview.original == source
                && (preview.source_offset_seconds - expected.0).abs() < 0.000_001
                && (preview.duration_seconds - expected.1).abs() < 0.000_001
                && result["ComparisonSourceOffsetSeconds"] == preview.source_offset_seconds
                && result["SettingsSignature"] == preview.settings_signature
                && preview.settings_signature
                    == serde_json::to_string(&settings)
                        .map_err(|e| error("Check comparison settings", e))?,
        )?;
        let viewer_lease = preview.clone();
        drop(preview);
        check(
            &format!("{name}: an active comparison worker retains its excerpt"),
            clip.is_file(),
        )?;
        drop(viewer_lease);
        check(
            &format!("{name}: comparison files are removed after the final viewer closes"),
            !clip.exists()
                && !run_folder.exists()
                && fs::read_dir(&estimate_root).is_ok_and(|mut entries| entries.next().is_none()),
        )?;
        if name == "short" {
            let mut writer = OpenOptions::new()
                .write(true)
                .open(&source)
                .map_err(|e| error("Open synthetic writer", e))?;
            check(
                "An active source writer is refused",
                run(
                    settings.clone(),
                    MediaItem {
                        path: source.clone(),
                        ..Default::default()
                    },
                    &tx,
                    &cancelled,
                )
                .is_err(),
            )?;
            use std::io::Write;
            writer
                .flush()
                .map_err(|e| error("Flush synthetic writer", e))?;
            drop(writer);
            let mut no_space = settings.clone();
            no_space.reserve_gib = free_bytes(&root)? as f64 / GIB as f64 + 1.0;
            check(
                "Working-drive reserve is retained",
                run(
                    no_space,
                    MediaItem {
                        path: source.clone(),
                        ..Default::default()
                    },
                    &tx,
                    &cancelled,
                )
                .is_err_and(|e| e.contains("Insufficient local space")),
            )?;
            cancelled.store(true, Ordering::SeqCst);
            check(
                "Cancellation stops before encoding",
                run(
                    settings.clone(),
                    MediaItem {
                        path: source.clone(),
                        ..Default::default()
                    },
                    &tx,
                    &cancelled,
                )
                .is_err_and(|e| e.contains("stopped")),
            )?;
            cancelled.store(false, Ordering::SeqCst);
        }
    }
    for (name, codec, height, timecode) in [
        ("direct-copy", "libx265", 180, false),
        ("resize-efficient", "libx265", 512, false),
        ("omit-auxiliary", "libx264", 180, true),
    ] {
        let source = fixtures.join(format!("{name}.mp4"));
        let mut generator = Command::new(executable("ffmpeg"));
        generator
            .creation_flags(NO_WINDOW)
            .stdin(Stdio::null())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-n",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=320x{height}:rate=24"),
                "-t",
                "1.5",
                "-c:v",
                codec,
                "-threads:v",
                "1",
                "-preset",
                "ultrafast",
            ]);
        if codec == "libx265" {
            generator.args(["-x265-params", "pools=1:frame-threads=1"]);
        }
        if timecode {
            generator.args(["-timecode", "00:00:00:00"]);
        }
        let generated = generator
            .arg(&source)
            .output()
            .map_err(|e| error("Generate estimate regression video", e))?;
        if !generated.status.success() {
            return Err(String::from_utf8_lossy(&generated.stderr).into_owned());
        }
        settings.max_height = 480;
        settings.max_frame_rate = "30000/1001".into();
        settings.omit_auxiliary_data_tracks = timecode;
        let item = crate::backend::inspect_analysis_file(source.clone(), &cancelled)?;
        let status = crate::backend::candidate_status(&item, &settings);
        let result = run(settings.clone(), item, &tx, &cancelled)?;
        if name == "direct-copy" {
            check(
                "Queue and estimate recognise a Matroska track copy without invoking an encoder",
                status.starts_with("Copy tracks")
                    && result.report["ContainerCopy"] == true
                    && result.preview.is_original(),
            )?;
        } else {
            check(
                &format!("{name}: queue and measured estimate both allow the selected conversion"),
                status.starts_with("Candidate")
                    && result.report["OutputHeight"] == height.min(480)
                    && result.preview.compressed.is_file(),
            )?;
            if timecode {
                let source_probe = health::inspect(&source, &cancelled)?.0;
                let output_probe = health::inspect(&result.preview.compressed, &cancelled)?.0;
                let has_data = |probe: &Value| {
                    probe["streams"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|s| s["codec_type"] == "data")
                };
                check(
                    "Source timecode remains and the measured excerpt omits auxiliary tracks",
                    has_data(&source_probe) && !has_data(&output_probe),
                )?;
            }
        }
    }
    Ok(json!({"Language":"en-GB","Passed":true,"Checks":checks,"TestRoot":root}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cpu_budget_revision_relearns_excerpt_and_remaining_estimate_rates() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let eta = Default::default();
        let p = ClipProgress {
            phase: "Generated Estimate",
            tx: &tx,
            source: Path::new("generated-input"),
            index: 0,
            count: 2,
            completed: 100.0,
            total: 1600.0,
            expected: 800.0,
            started: Instant::now(),
            eta: &eta,
        };
        let mut file = crate::eta::Estimator::default();
        for elapsed in 0..=30 {
            p.remaining(
                &mut file,
                elapsed as f64 * 4.0,
                elapsed as f64,
                elapsed as f64,
                0,
            );
        }
        assert!(p.remaining(&mut file, 120.0, 30.0, 30.0, 0).0.is_some());
        assert_eq!(p.remaining(&mut file, 121.0, 31.0, 31.0, 1), (None, None));
        for elapsed in 32..=45 {
            assert_eq!(
                p.remaining(
                    &mut file,
                    90.0 + elapsed as f64,
                    elapsed as f64,
                    elapsed as f64,
                    1
                ),
                (None, None)
            );
        }
        let (batch, file) = p.remaining(&mut file, 136.0, 46.0, 46.0, 1);
        assert!((file.unwrap().seconds - 664.0).abs() < 0.001);
        assert!((batch.unwrap().seconds - 1364.0).abs() < 0.001);
    }
    #[test]
    fn estimate_remains_cancellable_after_launcher_exit() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let request = cancelled.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1000));
            request.store(true, Ordering::SeqCst);
        });
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--ignored",
            "--exact",
            "health::tests::inherited_pipe_fixture",
            "--nocapture",
        ])
        .env("VIDEO_COMPRESSION_HEALTH_PIPE_FIXTURE", "launcher");
        let (tx, _rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let eta = Default::default();
        let output = std::env::temp_dir().join("generated-estimate-pipe-fixture.mkv");
        let p = ClipProgress {
            phase: "Generated Estimate",
            tx: &tx,
            source: Path::new("generated-input"),
            index: 0,
            count: 1,
            completed: 0.0,
            total: 30.0,
            expected: 30.0,
            started,
            eta: &eta,
        };
        let result = encode(cmd, &cancelled, &p, &output, 0, u64::MAX);
        canceller.join().unwrap();
        assert!(
            result.is_err_and(|error| error == "Estimate stopped; the original was not changed.")
        );
        assert!(started.elapsed() < Duration::from_secs(8));
    }
    #[test]
    fn excerpts_cover_short_files_without_running_past_the_end() {
        assert_eq!(excerpts(12.0), vec![(0.0, 12.0)]);
        let clips = excerpts(25.0);
        assert_eq!(clips.len(), 3);
        assert!(
            clips
                .iter()
                .all(|(start, length)| *start >= 0.0 && *length == 8.0 && start + length <= 25.0)
        );
        assert_eq!(excerpts(100.0), vec![(6.0, 8.0), (46.0, 8.0), (76.0, 8.0)]);
    }
    #[test]
    fn variable_excerpts_widen_the_planning_range() {
        let (mean, low, high) = estimate_range(&[100.0, 200.0, 300.0], 24.0, 4800, 100.0, 0);
        assert_eq!(mean, 20000.0);
        assert_eq!(low, 8000.0);
        assert_eq!(high, 36000.0);
        let (_, low, high) = estimate_range(&[100.0], 8.0, 800, 100.0, 0);
        assert_eq!(low, 8000.0);
        assert_eq!(high, 12000.0);
    }
}

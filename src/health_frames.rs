// Language: en-GB
//! Fill measured holes in a validated video timeline using local RIFE v4.6.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const MAX_MISSING: u32 = 3;
const MAX_GAPS_PER_COPY: usize = 8;
const MAX_PIXELS: u32 = 1920 * 1080;
const TIMESTAMP_TOLERANCE_US: i64 = 1_500;
const MAX_TIMESTAMP_US: i64 = 31 * 24 * 60 * 60 * 1_000_000;
pub(super) const OPERATION: &str = "Short video gap repair with generated frames";
const ENGINE: &[u8] = include_bytes!("../assets/frame-interpolation/rife-ncnn-vulkan.exe");
const MODEL_WEIGHTS: &[u8] = include_bytes!("../assets/frame-interpolation/flownet.bin");
const MODEL_GRAPH: &[u8] = include_bytes!("../assets/frame-interpolation/flownet.param");

pub(super) fn zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct GeneratedGap {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub frames: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct FrameRepair {
    pub before: PathBuf,
    pub gaps: Vec<GeneratedGap>,
    pub seconds_per_frame: f64,
    pub preview_duration: f64,
}

impl FrameRepair {
    pub(crate) fn generated_count(&self) -> u32 {
        self.gaps
            .iter()
            .map(|gap| gap.frames.min(MAX_MISSING))
            .sum()
    }
}

pub(super) struct PictureFormat {
    pub fps: f64,
    pub origin: f64,
    rate: String,
    width: u32,
    height: u32,
    matrix: &'static str,
    video_index: u64,
}

impl PictureFormat {
    pub(super) fn inspect(metadata: &Value) -> Option<Self> {
        let streams = metadata["streams"].as_array()?;
        let mut video = streams
            .iter()
            .filter(|stream| stream["codec_type"] == "video");
        let stream = video.next()?;
        if video.next().is_some()
            || stream["disposition"]["attached_pic"] == 1
            || stream["pix_fmt"] != "yuv420p"
            || !matches!(
                stream["field_order"].as_str(),
                None | Some("progressive" | "unknown")
            )
            || !matches!(
                stream["sample_aspect_ratio"].as_str(),
                None | Some("1:1" | "0:1" | "N/A")
            )
            || stream["side_data_list"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        {
            return None;
        }
        let width = u32::try_from(stream["width"].as_u64()?).ok()?;
        let height = u32::try_from(stream["height"].as_u64()?).ok()?;
        if width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
            || width.checked_mul(height)? > MAX_PIXELS
        {
            return None;
        }
        let fps = rate(&stream["r_frame_rate"]);
        let average = rate(&stream["avg_frame_rate"]);
        if !(12.0..=60.0).contains(&fps) || average > fps * 1.01 {
            return None;
        }
        if !matches!(
            stream["color_range"].as_str(),
            None | Some("tv" | "unknown")
        ) || matches!(
            stream["color_transfer"].as_str(),
            Some("smpte2084" | "arib-std-b67")
        ) {
            return None;
        }
        let matrix = match stream["color_space"].as_str() {
            Some("bt709") => "bt709",
            Some("smpte170m" | "bt470bg") => "bt601",
            None | Some("unknown") if height >= 720 => "bt709",
            None | Some("unknown") => "bt601",
            _ => return None,
        };
        let spec = stream["r_frame_rate"].as_str()?;
        // The graph and image demuxer take only bounded, numeric rates.
        if spec.len() > 24
            || !spec
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'/')
        {
            return None;
        }
        let origin = metadata["format"]["start_time"]
            .as_str()
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(0.0);
        if !(0.0..=MAX_TIMESTAMP_US as f64 / 1_000_000.0).contains(&origin) {
            return None;
        }
        Some(Self {
            fps,
            origin,
            rate: spec.into(),
            width,
            height,
            matrix,
            video_index: stream["index"].as_u64()?,
        })
    }

    fn same_picture(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && (self.fps - other.fps).abs() < 0.001
    }
}

#[derive(Clone, Copy, Debug)]
struct Gap {
    left_index: u64,
    left_us: i64,
    right_us: i64,
    missing: u32,
}

impl Gap {
    fn position(&self, offset: u32) -> i64 {
        let steps = i64::from(self.missing) + 1;
        self.left_us + ((self.right_us - self.left_us) * i64::from(offset) + steps / 2) / steps
    }
    fn short(&self) -> bool {
        self.missing <= MAX_MISSING
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Timeline {
    first_us: Option<i64>,
    last_us: Option<i64>,
    frames: u64,
    gaps: Vec<Gap>,
    invalid: bool,
}

impl Timeline {
    pub(super) fn read_frame(&mut self, line: &str, interval: f64) {
        // showinfo runs on the decoded frames after settb=AVTB. Integer PTS
        // avoids rounding away gaps in long videos.
        let field = |name: &str| line.split_once(name)?.1.split_whitespace().next();
        let Some(index) = field(" n:").and_then(|value| value.parse::<u64>().ok()) else {
            return;
        };
        let pts = field(" pts:").and_then(|value| value.parse::<i64>().ok());
        let duration = field(" duration:")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let progressive = field(" i:") == Some("P");
        let period = interval * 1_000_000.0;
        let Some(pts) = pts.filter(|pts| {
            progressive
                && index == self.frames
                && (0..=MAX_TIMESTAMP_US).contains(pts)
                && duration as f64 <= period + TIMESTAMP_TOLERANCE_US as f64
        }) else {
            self.invalid = true;
            return;
        };
        self.observe(pts, period);
    }

    fn observe(&mut self, pts: i64, interval_us: f64) {
        if let Some(last) = self.last_us {
            let difference = pts - last;
            let steps = (difference as f64 / interval_us).round();
            if !steps.is_finite()
                || steps < 1.0
                || (difference as f64 - steps * interval_us).abs() > TIMESTAMP_TOLERANCE_US as f64
            {
                self.invalid = true;
            } else if steps > 1.0 {
                if self.gaps.len() >= MAX_GAPS {
                    self.invalid = true;
                } else {
                    self.gaps.push(Gap {
                        left_index: self.frames - 1,
                        left_us: last,
                        right_us: pts,
                        missing: (steps - 1.0) as u32,
                    });
                }
            }
        }
        self.first_us.get_or_insert(pts);
        self.last_us = Some(pts);
        self.frames += 1;
    }

    fn usable(&self) -> bool {
        !self.invalid && self.frames >= 2
    }

    fn short_gaps(&self) -> impl Iterator<Item = &Gap> {
        self.gaps.iter().filter(|gap| self.usable() && gap.short())
    }

    fn matches_result(&self, result: &Self, repairs: &[Gap]) -> bool {
        let near = |a: i64, b: i64| (a - b).abs() <= TIMESTAMP_TOLERANCE_US;
        let Some((before_first, before_last)) = self.first_us.zip(self.last_us) else {
            return false;
        };
        let Some((after_first, after_last)) = result.first_us.zip(result.last_us) else {
            return false;
        };
        let filled: BTreeSet<_> = repairs.iter().map(|gap| gap.left_index).collect();
        let pending = self
            .gaps
            .iter()
            .filter(|gap| !filled.contains(&gap.left_index));
        result.usable()
            && near(before_first, after_first)
            && near(before_last, after_last)
            && result.frames
                == self.frames
                    + repairs
                        .iter()
                        .map(|gap| u64::from(gap.missing))
                        .sum::<u64>()
            && self.gaps.len() == result.gaps.len() + repairs.len()
            && pending.zip(&result.gaps).all(|(before, after)| {
                before.missing == after.missing
                    && near(before.left_us, after.left_us)
                    && near(before.right_us, after.right_us)
            })
    }
}

pub(super) fn candidate_count(decoded: &Capture) -> usize {
    if decoded.code != 0 || !decoded.diagnostics.is_empty() {
        return 0;
    }
    decoded.timeline.interpolation.short_gaps().count()
}

/// Pin the exact file created by us throughout an external writer's lifetime.
/// The read handle permits writes but prevents rename or replacement.
struct ReservedOutput {
    pin: File,
    cleanup: Temporary,
}

impl ReservedOutput {
    fn create(path: &Path) -> Result<Self> {
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(3)
            .open(path)
            .map_err(|problem| error("Reserve frame repair output", problem))?;
        let cleanup = Temporary::owned(path.to_owned(), &created)?;
        let pin = OpenOptions::new().read(true).share_mode(3).open(path);
        drop(created);
        Ok(Self {
            pin: pin.map_err(|problem| error("Hold frame repair output", problem))?,
            cleanup,
        })
    }
}

impl Drop for ReservedOutput {
    fn drop(&mut self) {
        if self.cleanup.identity.is_some() && self.cleanup.refresh(&self.pin).is_err() {
            self.cleanup.disarm();
        }
        // Fields drop in order: release the pin before removing the verified file.
    }
}

struct Files {
    root: PathBuf,
    owned: Vec<Temporary>,
    pictures: Vec<ReservedOutput>,
    model_dir: Option<PathBuf>,
    discard_root: bool,
}

impl Files {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            owned: Vec::new(),
            pictures: Vec::new(),
            model_dir: None,
            discard_root: false,
        }
    }
    fn reserve_picture(&mut self, path: &Path) -> Result<()> {
        self.pictures.push(ReservedOutput::create(path)?);
        Ok(())
    }
    fn write_asset(&mut self, path: &Path, bytes: &[u8]) -> Result<File> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|problem| error("Prepare local interpolation model", problem))?;
        let mut temporary = Temporary::owned(path.to_owned(), &file)?;
        let saved = file.write_all(bytes).and_then(|_| file.sync_all());
        temporary.refresh(&file)?;
        self.owned.push(temporary);
        saved.map_err(|problem| error("Write local interpolation model", problem))?;
        drop(file);
        let (mut readback, _) = source_guard(path)?;
        let mut verified = Vec::new();
        Read::by_ref(&mut readback)
            .take(bytes.len() as u64 + 1)
            .read_to_end(&mut verified)
            .map_err(|problem| error("Verify local interpolation model", problem))?;
        if verified != bytes {
            return Err("Local interpolation files failed their readback check.".into());
        }
        Ok(readback)
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        self.owned.clear();
        self.pictures.clear();
        if let Some(model) = &self.model_dir {
            let _ = fs::remove_dir(model);
        }
        if self.discard_root {
            let _ = fs::remove_dir(&self.root);
        }
    }
}

struct Rife {
    executable: PathBuf,
    model: PathBuf,
    system_directory: PathBuf,
    _assets: [File; 3],
    _model_pins: Vec<File>,
    _runtime: Files,
}
impl Rife {
    fn prepare() -> Result<Self> {
        let mut wide_dir = vec![0u16; 32768];
        let size =
            unsafe { GetSystemDirectoryW(wide_dir.as_mut_ptr(), wide_dir.len() as u32) } as usize;
        if size == 0 || size >= wide_dir.len() {
            return Err("Windows system media dependencies could not be located.".into());
        }
        let system_directory = PathBuf::from(std::ffi::OsString::from_wide(&wide_dir[..size]));
        if !system_directory.join("vulkan-1.dll").is_file()
            || !system_directory.join("vcomp140.dll").is_file()
        {
            return Err("AI frame repair needs a Vulkan graphics driver and the Microsoft Visual C++ x64 runtime.".into());
        }
        // The executable and native DLL search start in the per-user temporary
        // directory, independent of the user's chosen job/media location.
        let tmp = std::env::temp_dir();
        let _tmp_pins = pin_health_directories(&tmp, false)?;
        require_space(&tmp, 32 * 1024 * 1024)?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let runtime = tmp.join(format!("encby-rife-{nonce}-{}", std::process::id()));
        fs::create_dir(&runtime)
            .map_err(|problem| error("Create local frame generator folder", problem))?;
        let mut files = Files::new(&runtime);
        files.discard_root = true;
        let model = files.root.join("rife-v4.6");
        fs::create_dir(&model)
            .map_err(|problem| error("Prepare local model directory", problem))?;
        files.model_dir = Some(model.clone());
        let executable = files.root.join("rife-ncnn-vulkan.exe");
        let model_pins = pin_health_directories(&model, false)?;
        let assets = [
            files.write_asset(&executable, ENGINE)?,
            files.write_asset(&model.join("flownet.bin"), MODEL_WEIGHTS)?,
            files.write_asset(&model.join("flownet.param"), MODEL_GRAPH)?,
        ];
        Ok(Self {
            executable,
            model,
            system_directory,
            _assets: assets,
            _model_pins: model_pins,
            _runtime: files,
        })
    }

    fn fill(
        &self,
        left: &Path,
        right: &Path,
        output: &Path,
        fraction: f64,
        cancelled: &AtomicBool,
        disk: (&Path, u64),
    ) -> Result<()> {
        let mut cmd = Command::new(&self.executable);
        cmd.current_dir(&self.system_directory)
            .env("PATH", &self.system_directory);
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("VK_"))
            {
                cmd.env_remove(key);
            }
        }
        cmd.arg("-0")
            .arg(left)
            .arg("-1")
            .arg(right)
            .arg("-o")
            .arg(output)
            .arg("-m")
            .arg(&self.model)
            .args(["-j", "1:1:1", "-s", &format!("{fraction:.9}")]);
        let result = run_tool(cmd, cancelled, None, Some(disk), true)?;
        if result.code != 0 || !output.is_file() {
            return Err(format!(
                "RIFE could not generate the missing picture (exit {}). {}",
                result.code,
                brief_details(&result.diagnostics)
            ));
        }
        Ok(())
    }
}

fn read_picture(path: &Path, format: &PictureFormat) -> Result<image::RgbImage> {
    let (guard, metadata) = source_guard(path)?;
    if metadata.len() > u64::from(format.width) * u64::from(format.height) * 4 + 1024 * 1024 {
        return Err("The extracted picture is larger than expected.".into());
    }
    let mut reader =
        image::ImageReader::with_format(std::io::BufReader::new(guard), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(format.width);
    limits.max_image_height = Some(format.height);
    reader.limits(limits);
    let picture = reader
        .decode()
        .map_err(|problem| error("Read interpolation picture", problem))?
        .to_rgb8();
    if picture.dimensions() != (format.width, format.height) {
        return Err("A generated picture changed dimensions.".into());
    }
    Ok(picture)
}

fn similar_shot(left: &image::RgbImage, right: &image::RgbImage) -> bool {
    use image::imageops::{FilterType, resize};
    let left = resize(left, 24, 16, FilterType::Triangle);
    let right = resize(right, 24, 16, FilterType::Triangle);
    let differences = left.pixels().zip(right.pixels()).map(|(a, b)| {
        a.0.iter()
            .zip(b.0)
            .map(|(one, two)| u32::from(one.abs_diff(two)))
            .sum::<u32>()
    });
    // Refuse abrupt colour changes and large simultaneous changes across the shot.
    let (total, changed) = differences.fold((0_u32, 0_u32), |(total, changed), diff| {
        (total + diff, changed + u32::from(diff > 3 * 40))
    });
    total <= 24 * 16 * 3 * 23 && changed <= 24 * 16 / 4
}

fn extract_anchors(
    before: &Path,
    gaps: &[Gap],
    format: &PictureFormat,
    files: &mut Files,
    cancelled: &AtomicBool,
    disk_reserve: u64,
    progress: &Progress<'_>,
) -> Result<BTreeMap<u64, PathBuf>> {
    let indices: BTreeSet<_> = gaps
        .iter()
        .flat_map(|gap| [gap.left_index, gap.left_index + 1])
        .collect();
    let mut anchors = BTreeMap::new();
    for (i, &index) in indices.iter().enumerate() {
        let path = files.root.join(format!("anchor-{:03}.png", i + 1));
        files.reserve_picture(&path)?;
        anchors.insert(index, path);
    }
    let select = indices
        .iter()
        .map(|index| format!("eq(n,{index})"))
        .collect::<Vec<_>>()
        .join("+");
    let filter = format!(
        "select='{select}',scale=in_color_matrix={}:in_range=tv:out_range=pc,format=rgb24",
        format.matrix
    );
    let mut cmd = command("ffmpeg");
    cmd.current_dir(&files.root)
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-y",
            "-noautorotate",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(before)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            &filter,
            "-fps_mode:v",
            "passthrough",
            "-frames:v",
        ])
        .arg(indices.len().to_string())
        .args(["-threads:v", "1", "-f", "image2", "anchor-%03d.png"]);
    let result = run_tool(
        cmd,
        cancelled,
        Some(progress),
        Some((&files.root, disk_reserve)),
        false,
    )?;
    if result.code != 0
        || anchors
            .values()
            .any(|path| fs::metadata(path).map_or(true, |m| m.len() == 0))
    {
        return Err(format!(
            "Both sides of each gap could not be read. {}",
            brief_details(&result.diagnostics)
        ));
    }
    Ok(anchors)
}

struct FrameSource<'a> {
    metadata: &'a Value,
    format: &'a PictureFormat,
    timestamps: &'a [i64],
}
fn encode_copy(
    before: &Path,
    spec: FrameSource<'_>,
    output: &Path,
    progress: &Progress<'_>,
    cancelled: &AtomicBool,
    disk_reserve: u64,
) -> Result<()> {
    let FrameSource {
        metadata,
        format,
        timestamps,
    } = spec;
    let positions = timestamps
        .iter()
        .enumerate()
        .map(|(index, pts)| format!("eq(N,{index})*{pts}"))
        .collect::<Vec<_>>()
        .join("+");
    let graph = format!(
        "[0:v:0]settb=AVTB[base];[1:v:0]scale=out_color_matrix={}:out_range=tv,format=yuv420p,setsar=1,settb=AVTB,setpts='{positions}'[patch];[base][patch]interleave=nb_inputs=2:duration=longest[v]",
        format.matrix
    );
    let folder = output.parent().ok_or("Frame repair has no job folder.")?;
    let mut cmd = command("ffmpeg");
    cmd.current_dir(folder)
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-v",
            "error",
            "-xerror",
            "-y",
            "-copyts",
            "-noautorotate",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
        ])
        .arg(before)
        .args([
            "-framerate",
            &format.rate,
            "-start_number",
            "1",
            "-i",
            "patch-%03d.png",
            "-filter_complex_threads",
            "1",
            "-filter_complex",
            &graph,
        ]);
    for stream in metadata["streams"]
        .as_array()
        .ok_or("The repair source has no stream list.")?
    {
        let index = stream["index"]
            .as_u64()
            .ok_or("A track has no recorded index.")?;
        cmd.arg("-map").arg(if index == format.video_index {
            "[v]".into()
        } else {
            format!("0:{index}")
        });
    }
    let timestamps = timestamps
        .iter()
        .map(|pts| format!("{:.6}", *pts as f64 / 1_000_000.0))
        .collect::<Vec<_>>()
        .join(", ");
    cmd.args([
        "-map_metadata",
        "0",
        "-map_metadata:s:v:0",
        "0:s:v:0",
        "-map_chapters",
        "0",
        "-c",
        "copy",
        "-c:v",
        "libx264",
        "-preset",
        "medium",
        "-crf",
        "18",
        "-fps_mode:v",
        "passthrough",
        "-enc_time_base:v",
        "1:90000",
        "-avoid_negative_ts",
        "disabled",
        "-metadata:s:v:0",
    ])
    .arg(format!(
        "ENCBY_GENERATED_FRAMES=RIFE v4.6 at {timestamps} seconds"
    ))
    .args(["-progress", "pipe:1", "-f", "matroska"])
    .arg(output);
    let result = run_tool(
        cmd,
        cancelled,
        Some(progress),
        Some((folder, disk_reserve)),
        false,
    )?;
    if result.code != 0 || !result.diagnostics.is_empty() {
        return Err(format!(
            "The separate frame repair copy could not be written. {}",
            brief_details(&result.diagnostics)
        ));
    }
    Ok(())
}

fn baseline(
    row: &mut HealthRow,
    settings: &Settings,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<PathBuf> {
    check_cancel(cancelled)?;
    if row.approved_replacement.is_some() {
        return Err("This result already has a reviewed replacement. Scan the current source to check it for gaps.".into());
    }
    if row.status == CLEAN {
        return Ok(row.path.clone());
    }
    if row.concealed_ranges.is_empty()
        && row.frame_repair.is_none()
        && let Some(path) = row.output_path.as_ref().filter(|path| {
            row.recovery_pair
                .as_ref()
                .is_some_and(|pair| pair.original_path == row.path && pair.output_path == **path)
        })
    {
        return Ok(path.clone());
    }
    let mut plain = row.clone();
    plain.output_path = None;
    plain.recovery_pair = None;
    plain.concealed_ranges.clear();
    plain.frame_repair = None;
    if plain.container_repair.state != AttemptState::Failed {
        let _ = tx.send(Event::State(
            "Trying container repair before frame generation".into(),
        ));
        plain = super::repair(settings, vec![plain], tx, cancelled)?
            .rows
            .pop()
            .ok_or("Container repair did not report an outcome.")?;
    }
    if plain.output_path.is_none() && !stopped(cancelled) {
        let _ = tx.send(Event::State(
            "Salvaging readable picture and sound before frame generation".into(),
        ));
        plain = super::salvage(settings, vec![plain], false, tx, cancelled)?
            .rows
            .pop()
            .ok_or("Salvage did not report an outcome.")?;
    }
    if plain.output_path.is_none() && row.output_path.is_some() {
        row.container_repair = plain.container_repair;
        row.salvage = plain.salvage;
    } else {
        *row = plain;
    }
    check_cancel(cancelled)?;
    row.output_path.clone().filter(|_| row.concealed_ranges.is_empty())
        .ok_or_else(|| "Ordinary recovery could not produce a playable copy. Frame generation needs readable picture on both sides of a gap.".into())
}

fn fill_copy(
    row: &mut HealthRow,
    before: &Path,
    folder: &Path,
    reserve: u64,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<String> {
    let _source_pins = pin_health_directories(
        row.path
            .parent()
            .ok_or("The original has no parent folder.")?,
        false,
    )?;
    let (mut original, original_meta) = source_guard(&row.path)?;
    let _baseline_pins = pin_health_directories(
        before
            .parent()
            .ok_or("The recovery copy has no parent folder.")?,
        false,
    )?;
    let (mut baseline, baseline_meta) = source_guard(before)?;
    if before != row.path {
        let evidence = verified_recovery_pair(
            &row.path,
            before,
            &mut original,
            original_meta.len(),
            &mut baseline,
            baseline_meta.len(),
            cancelled,
        )?;
        if row.recovery_pair.as_ref() != Some(&evidence) {
            return Err("The original or the earlier recovery copy changed. Run an integrity scan on the current original before retrying.".into());
        }
    }
    let (metadata, warnings) = inspect(before, cancelled)?;
    let Some(format) = PictureFormat::inspect(&metadata) else {
        return Err("AI frame repair needs one progressive, square-pixel SDR video track up to 1080p with a reliable frame rate. Ordinary recovery remains available.".into());
    };
    if !warnings.is_empty() {
        return Err(
            "Readable stream metadata is required to preserve the existing tracks and timing."
                .into(),
        );
    }
    let origin_us = (format.origin * 1_000_000.0).round() as i64;
    let progress = Progress {
        tx,
        operation: "Checking decoded picture timestamps",
        path: &row.path,
        index: 0,
        count: 1,
        expected: duration(&metadata),
        batch: None,
        operation_only: true,
    };
    let audited = decode_with_frames(before, cancelled, &progress, Some(&format))?;
    let timeline = audited.timeline.interpolation;
    if audited.code != 0 || !audited.diagnostics.is_empty() || !timeline.usable() {
        return Err("A reliable decoded frame sequence could not be established. Ordinary recovery remains available.".into());
    }
    let count = timeline.short_gaps().count();
    row.short_gap_candidates = count;
    if count == 0 {
        return Ok(if timeline.gaps.is_empty() {
            "No missing internal picture frames were detected.".into()
        } else {
            "The measured gaps are longer than three frames. Ordinary recovery remains available."
                .into()
        });
    }
    let gaps = timeline
        .short_gaps()
        .take(MAX_GAPS_PER_COPY)
        .copied()
        .collect::<Vec<_>>();
    let frame_storage = u64::from(format.width) * u64::from(format.height) * 4 + 1024 * 1024;
    let space = reserve
        .saturating_add(baseline_meta.len().saturating_mul(2))
        .saturating_add(frame_storage * gaps.len() as u64 * (2 + u64::from(MAX_MISSING)))
        .saturating_add(ENGINE.len() as u64 + MODEL_WEIGHTS.len() as u64 + 64 * 1024 * 1024);
    require_space(folder, space)?;
    let mut files = Files::new(folder);
    let progress = Progress {
        operation: "Reading the frames on both sides of each gap",
        ..progress
    };
    let anchors = extract_anchors(
        before, &gaps, &format, &mut files, cancelled, reserve, &progress,
    )?;

    let mut repaired = Vec::new();
    let mut timestamps = Vec::new();
    let mut scene_changes = 0;
    let mut rife = None;
    for gap in gaps {
        check_cancel(cancelled)?;
        let left = anchors
            .get(&gap.left_index)
            .ok_or("The frame before the gap could not be read.")?;
        let right = anchors
            .get(&(gap.left_index + 1))
            .ok_or("The frame after the gap could not be read.")?;
        if !similar_shot(
            &read_picture(left, &format)?,
            &read_picture(right, &format)?,
        ) {
            scene_changes += 1;
            continue;
        }
        if rife.is_none() {
            rife = Some(Rife::prepare()?);
        }
        let engine = rife
            .as_ref()
            .ok_or("The local interpolation model is unavailable.")?;
        let _ = tx.send(Event::State(format!(
            "Generating {} picture frame(s) near {:.2}s",
            gap.missing,
            gap.position(1) as f64 / 1_000_000.0
        )));
        for offset in 1..=gap.missing {
            let path = folder.join(format!("patch-{:03}.png", timestamps.len() + 1));
            files.reserve_picture(&path)?;
            let fraction = f64::from(offset) / f64::from(gap.missing + 1);
            engine.fill(left, right, &path, fraction, cancelled, (folder, reserve))?;
            read_picture(&path, &format)?;
            timestamps.push(origin_us + gap.position(offset));
        }
        repaired.push(gap);
    }
    if repaired.is_empty() {
        return Ok("The frames around the short gaps showed large picture changes. No AI frames were added.".into());
    }

    let name = row
        .path
        .file_stem()
        .unwrap_or(OsStr::new("video"))
        .to_string_lossy();
    let output = folder.join(format!(
        "{} - AI frame repair.mkv",
        name.chars().take(90).collect::<String>()
    ));
    let progress = Progress {
        operation: "Writing the verified picture and generated frames",
        ..progress
    };
    let mut reserved = ReservedOutput::create(&output)?;
    encode_copy(
        before,
        FrameSource {
            metadata: &metadata,
            format: &format,
            timestamps: &timestamps,
        },
        &output,
        &progress,
        cancelled,
        reserve,
    )?;
    let (mut copy, copy_meta) = source_guard(&output)?;
    let (out_metadata, warnings) = inspect(&output, cancelled)?;
    let out_format = PictureFormat::inspect(&out_metadata)
        .ok_or("The frame repair copy lost its picture format.")?;
    let track_kinds = |probe: &Value| {
        stream_signature(probe)
            .into_iter()
            .map(|(kind, codec)| {
                if kind == "video" {
                    (kind, String::new())
                } else {
                    (kind, codec)
                }
            })
            .collect::<Vec<_>>()
    };
    if !warnings.is_empty()
        || !format.same_picture(&out_format)
        || (format.origin - out_format.origin).abs() > 0.0015
        || track_kinds(&metadata) != track_kinds(&out_metadata)
    {
        return Err("The frame repair copy changed its track layout or picture format. The existing media was kept.".into());
    }
    let unchanged_starts = metadata["streams"]
        .as_array()
        .zip(out_metadata["streams"].as_array())
        .is_some_and(|(before, after)| {
            before.iter().zip(after).all(|(a, b)| {
                a["codec_type"] == "video"
                    || (number(&a["start_time"]) - number(&b["start_time"])).abs() <= 0.0015
            })
        });
    if !unchanged_starts {
        return Err(
            "The repair copy shifted a retained track. The existing media was kept.".into(),
        );
    }
    let progress = Progress {
        operation: "Verifying repaired picture timing and retained tracks",
        path: &output,
        ..progress
    };
    let checked = decode_with_frames(&output, cancelled, &progress, Some(&out_format))?;
    if checked.code != 0
        || !checked.diagnostics.is_empty()
        || !timeline.matches_result(&checked.timeline.interpolation, &repaired)
    {
        return Err(
            "The new copy did not match the verified frame timeline. The existing media was kept."
                .into(),
        );
    }
    unchanged(&original, &original_meta)?;
    check_cancel(cancelled)?;
    let pair = verified_recovery_pair(
        &row.path,
        &output,
        &mut original,
        original_meta.len(),
        &mut copy,
        copy_meta.len(),
        cancelled,
    )?;
    let unfilled = timeline.gaps.len() - repaired.len();
    let note = format!(
        "{} AI-generated frame(s) in {} gap(s). {} other gap(s) left as they were, including {} with large picture changes.",
        timestamps.len(),
        repaired.len(),
        unfilled,
        scene_changes
    );
    let mut result = row.clone();
    result.set_verified_recovery_pair(pair);
    result.status = SALVAGED.into();
    result.output_path = Some(output);
    result.output_duration_seconds = duration(&out_metadata);
    result.output_stream_count = stream_count(&out_metadata);
    result.short_gap_candidates = 0;
    result.frame_repair = Some(FrameRepair {
        before: before.to_owned(),
        seconds_per_frame: 1.0 / format.fps,
        preview_duration: duration(&metadata).min(result.output_duration_seconds),
        gaps: repaired
            .iter()
            .map(|gap| GeneratedGap {
                start_seconds: gap.position(1) as f64 / 1_000_000.0,
                end_seconds: gap.right_us as f64 / 1_000_000.0,
                frames: gap.missing,
            })
            .collect(),
    });
    result.details = "The separate AI frame repair copy passed full decoding and frame-timing checks. Other tracks were copied. Generated pictures are estimates of missing motion.".into();
    result.frame_repair_note = Some(note.clone());
    save_recovery_record(&result)?;
    reserved.cleanup.disarm();
    *row = result;
    Ok(note)
}

pub(crate) fn repair(
    settings: &Settings,
    mut row: HealthRow,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<HealthReport> {
    let reserve = reserve(settings)?;
    // Ordinary recovery keeps its own artefacts and report. Publishing the
    // newer operation in its own run makes saved recovery ordering explicit.
    let before = if row.frame_repair.is_some() && still_verified(&row, cancelled) {
        Ok(None)
    } else {
        baseline(&mut row, settings, tx, cancelled).map(Some)
    };
    let folder = run_folder(settings)?;
    let mut report = report(&folder, OPERATION);
    save_report(&report, &settings.excluded_paths)?;
    let result = before.and_then(|before| match before {
        Some(before) => fill_copy(&mut row, &before, &folder, reserve, tx, cancelled),
        None => Ok("This verified copy already contains the recorded AI frame repair.".into()),
    });
    let note = if stopped(cancelled) {
        "Short-gap repair stopped. Existing media was kept.".into()
    } else {
        match result {
            Ok(note) | Err(note) => note,
        }
    };
    let _ = tx.send(Event::Log(format!(
        "Short-gap repair · {} · {note}",
        row.path.display()
    )));
    row.frame_repair_note = Some(note);
    row.remember_recovery_work(&folder, settings);
    report.rows.push(row);
    report.stopped = stopped(cancelled);
    report.completed = !report.stopped;
    save_report(&report, &settings.excluded_paths)?;
    Ok(report)
}

pub(crate) fn self_test() -> Result<Value> {
    let root = PathBuf::from(
        std::env::var_os("VIDEO_COMPRESSION_FRAME_TEST_ROOT")
            .ok_or("Set VIDEO_COMPRESSION_FRAME_TEST_ROOT to a fresh local test folder.")?,
    );
    ordinary_path(&root)?;
    if root.exists() || unsafe { GetDriveTypeW(wide(super::root(&root).as_os_str()).as_ptr()) } != 3
    {
        return Err("The frame repair test needs a fresh, local fixed-drive folder.".into());
    }
    fs::create_dir(&root)
        .map_err(|problem| error("Create generated frame test folder", problem))?;
    let cancelled = AtomicBool::new(false);
    let (tx, _rx) = std::sync::mpsc::channel();
    let make_fixture = |name: &str, arguments: &[&str]| -> Result<PathBuf> {
        let path = root.join(name);
        let mut ffmpeg = command("ffmpeg");
        ffmpeg
            .args([
                "-hide_banner",
                "-v",
                "error",
                "-nostdin",
                "-n",
                "-filter_threads",
                "1",
                "-filter_complex_threads",
                "1",
            ])
            .args(arguments)
            .args([
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-pix_fmt",
                "yuv420p",
                "-fps_mode:v",
                "passthrough",
                "-c:a",
                "flac",
            ])
            .arg(&path);
        let generated = run_tool(ffmpeg, &cancelled, None, None, true)?;
        if generated.code != 0 {
            return Err(format!(
                "Could not generate test media. {}",
                generated.diagnostics
            ));
        }
        Ok(path)
    };
    let damaged = make_fixture(
        "Generated café - two-frame gap.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=192x128:rate=30000/1001:duration=2",
            "-itsoffset",
            "0.1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=2",
            "-vf",
            r"select=not(between(n\,20\,21)+between(n\,35\,38))",
        ],
    )?;
    let cut = make_fixture(
        "Generated cut with missing frames.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=192x128:r=30:d=1",
            "-f",
            "lavfi",
            "-i",
            "color=c=white:s=192x128:r=30:d=1",
            "-filter_complex",
            r"[0:v][1:v]concat=n=2:v=1:a=0,select=not(between(n\,29\,30))",
        ],
    )?;
    let clean = make_fixture(
        "Generated uninterrupted video.mkv",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=192x128:rate=30:duration=1",
        ],
    )?;
    let settings = Settings {
        work: root.join("jobs").to_string_lossy().into_owned(),
        reserve_gib: 0.0,
        ..Default::default()
    };
    let initial =
        fs::read(&damaged).map_err(|problem| error("Read generated original", problem))?;
    let report = scan(
        &settings,
        [&damaged, &cut, &clean]
            .into_iter()
            .map(|path| MediaItem {
                path: path.clone(),
                ..Default::default()
            })
            .collect(),
        &tx,
        &cancelled,
    )?;
    if report
        .rows
        .iter()
        .map(|row| row.short_gap_candidates)
        .collect::<Vec<_>>()
        != [1, 1, 0]
    {
        return Err(format!(
            "Generated gap discovery failed. {}",
            report
                .rows
                .iter()
                .map(|row| format!(
                    "{}: {} ({})",
                    row.status, row.short_gap_candidates, row.details
                ))
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    let first = repair(&settings, report.rows[0].clone(), &tx, &cancelled)?;
    let row = &first.rows[0];
    let changed = fs::read(&damaged)
        .map_err(|problem| error("Recheck generated original", problem))?
        != initial;
    if changed
        || row
            .frame_repair
            .as_ref()
            .is_none_or(|note| note.generated_count() != 2 || note.gaps.len() != 1)
        || !still_verified(row, &cancelled)
    {
        return Err(format!(
            "Generated gap repair failed. {}",
            row.frame_repair_note
                .as_deref()
                .unwrap_or("No recorded result.")
        ));
    }
    let repeated = repair(&settings, row.clone(), &tx, &cancelled)?;
    if repeated.rows[0].output_path != row.output_path {
        return Err("An already generated repair was processed again.".into());
    }
    use crate::comparison::{
        AudioSide, ComparisonEvent, ComparisonPlayer, ComparisonSource, PreviewOptions,
    };
    let mut player = ComparisonPlayer::new();
    let generation = player.request(
        ComparisonSource {
            original: damaged.clone(),
            compressed: row
                .output_path
                .clone()
                .ok_or("Generated repair copy is missing.")?,
            source_start: 0.0,
            duration: 1.25,
            preview_lease: None,
        },
        0.3,
        true,
        PreviewOptions {
            panel_width: 192,
            panel_height: 108,
            fps: 30,
            audio: AudioSide::Off,
            ..Default::default()
        },
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut saw_repair = false;
    loop {
        match player.try_recv() {
            Some(ComparisonEvent::Frame(frame)) if frame.generation == generation => {
                if frame.width == 384
                    && frame.height == 108
                    && frame.position >= 0.65
                    && frame.position <= 0.8
                {
                    saw_repair = true;
                }
            }
            Some(ComparisonEvent::Finished {
                generation: finished,
            }) if finished == generation => break,
            Some(ComparisonEvent::Failed { message, .. }) => {
                return Err(format!("Generated repair preview failed. {message}"));
            }
            _ => thread::sleep(Duration::from_millis(10)),
        }
        if Instant::now() > deadline {
            return Err("The generated repair preview timed out.".into());
        }
    }
    if !saw_repair {
        return Err("The side-by-side preview skipped the repaired interval.".into());
    }
    let cut_result = repair(&settings, report.rows[1].clone(), &tx, &cancelled)?;
    if cut_result.rows[0].output_path.is_some()
        || !cut_result.rows[0]
            .frame_repair_note
            .as_deref()
            .unwrap_or("")
            .contains("large picture changes")
    {
        return Err(format!(
            "Frame repair after a scene cut was not refused. {:?}",
            cut_result.rows[0].frame_repair_note
        ));
    }
    let clean_result = repair(&settings, report.rows[2].clone(), &tx, &cancelled)?;
    if clean_result.rows[0].output_path.is_some() {
        return Err("An uninterrupted source received unwanted frame generation.".into());
    }
    let remux = repair(
        &settings,
        HealthRow {
            status: DAMAGED.into(),
            ..report.rows[0].clone()
        },
        &tx,
        &cancelled,
    )?;
    let remuxed = &remux.rows[0];
    if remuxed.container_repair.state != AttemptState::Succeeded
        || remuxed
            .frame_repair
            .as_ref()
            .is_none_or(|data| data.before == damaged || data.generated_count() != 2)
    {
        return Err(format!(
            "Joining normal recovery and frame repair failed. {:?}",
            remuxed.frame_repair_note
        ));
    }

    let reopened = load_recovery_records(&settings, &cancelled)?;
    if !reopened.rows.iter().any(|item| {
        item.path == damaged
            && item.output_path == remuxed.output_path
            && item
                .frame_repair
                .as_ref()
                .is_some_and(|repair| repair.generated_count() == 2)
    }) {
        return Err(
            "The generated frame evidence did not survive reloading saved recoveries.".into(),
        );
    }
    let marker = AtomicBool::new(true);
    let stopped_result = repair(&settings, report.rows[0].clone(), &tx, &marker)?;
    if !stopped_result.stopped || stopped_result.rows[0].output_path.is_some() {
        return Err("Cancellation published an unwanted frame repair.".into());
    }
    Ok(
        json!({"Language":"en-GB","Status":"Passed","Original":damaged,"Output":row.output_path,
        "RepairReport":first.report_path,"GeneratedFrames":2,"DetectedShortGap":true,"UnfilledLongGap":true,
        "SceneCutRefused":true,"UntouchedOriginal":true,"PreservedAfterRestart":true,"CancellationSafe":true,"SideBySidePreview":true}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_output_reservations_preserve_collisions_and_clean_partial_writes() {
        let path = std::env::temp_dir().join(format!(
            "mf-frame-reservation-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, b"existing video").unwrap();
        assert!(ReservedOutput::create(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"existing video");
        fs::remove_file(&path).unwrap();
        {
            let _reserved = ReservedOutput::create(&path).unwrap();
            fs::write(&path, b"partial frame output").unwrap();
            assert!(fs::remove_file(&path).is_err());
        }
        assert!(!path.exists());
        let mut accepted = ReservedOutput::create(&path).unwrap();
        fs::write(&path, b"approved").unwrap();
        accepted.cleanup.disarm();
        drop(accepted);
        assert_eq!(fs::read(&path).unwrap(), b"approved");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn frame_audit_preserves_exact_boundaries_and_refuses_irregular_cadence() {
        let make_timeline = |points: &[i64]| {
            let mut timeline = Timeline::default();
            for (index, point) in points.iter().enumerate() {
                timeline.read_frame(
                    &format!("[info] n: {index} pts: {point} duration: 40000 i:P"),
                    0.04,
                );
            }
            timeline
        };
        let start = 14_200_000_000;
        let held = make_timeline(&[
            start,
            start + 40_000,
            start + 160_000,
            start + 200_000,
            start + 400_000,
            start + 440_000,
        ]);
        let repaired = make_timeline(&[
            start,
            start + 40_000,
            start + 80_000,
            start + 120_000,
            start + 160_000,
            start + 200_000,
            start + 400_000,
            start + 440_000,
        ]);
        let selected = held.short_gaps().copied().collect::<Vec<_>>();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].position(1), start + 80_000);
        assert_eq!(selected[0].position(2), start + 120_000);
        assert!(held.matches_result(&repaired, &selected));
        assert!(!make_timeline(&[0, 40_000, 103_000, 150_000]).usable());
        assert!(!held.matches_result(
            &make_timeline(&[
                start,
                start + 40_000,
                start + 80_000,
                start + 120_000,
                start + 160_000,
                start + 200_000,
                start + 400_000
            ]),
            &selected
        ));

        let mut explicit_hold = make_timeline(&[0, 40_000]);
        explicit_hold.read_frame("[info] n: 2 pts: 80000 duration: 160000 i:P", 0.04);
        assert!(!explicit_hold.usable());
    }
}

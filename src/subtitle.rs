// Language: en-GB
//! Text subtitle editing, loss-aware import/export and recoverable local drafts.
//! Times are integer milliseconds. Imported documents are never written back
//! implicitly, and user exports publish a new file without replacing anything.

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub type SubtitleResult<T> = Result<T, String>;
const MAX_DOCUMENT_BYTES: u64 = 32 * 1024 * 1024;
const DRAFT_VERSION: u32 = 1;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubtitleFormat {
    Srt,
    Ass,
}
impl SubtitleFormat {
    pub fn from_extension(path: &Path) -> SubtitleResult<Self> {
        match path.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
            "srt" => Ok(Self::Srt), "ass" | "ssa" => Ok(Self::Ass),
            "sup" | "sub" | "idx" => Err("This is a bitmap subtitle format. OCR is required before its text can be edited; the existing track can still be kept, removed or retimed.".into()),
            _ => Err("Choose a supported text subtitle format: SRT or ASS.".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleColour {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}
impl SubtitleColour {
    pub const fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }
    pub fn ass(self) -> String {
        format!(
            "&H{:02X}{:02X}{:02X}{:02X}",
            255 - self.alpha,
            self.blue,
            self.green,
            self.red
        )
    }
}
impl Default for SubtitleColour {
    fn default() -> Self {
        Self::rgba(255, 223, 94, 255)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SubtitleStyle {
    pub font_family: String,
    /// Relative to a 1080-line script canvas; libass scales with the video.
    pub font_size: f32,
    pub text_colour: SubtitleColour,
    pub outline_colour: SubtitleColour,
    pub shadow_colour: SubtitleColour,
    pub outline: f32,
    pub shadow: f32,
    /// ASS alignment: 1..3 bottom, 4..6 centre, 7..9 top, left to right.
    pub alignment: u8,
    pub margin_left: u32,
    pub margin_right: u32,
    pub margin_vertical: u32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub letter_spacing: f32,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
}
impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            font_family: "Arial".into(),
            font_size: 48.0,
            text_colour: SubtitleColour::default(),
            outline_colour: SubtitleColour::rgba(0, 0, 0, 255),
            shadow_colour: SubtitleColour::rgba(0, 0, 0, 150),
            outline: 3.0,
            shadow: 1.5,
            alignment: 2,
            margin_left: 96,
            margin_right: 96,
            margin_vertical: 54,
            bold: true,
            italic: false,
            underline: false,
            letter_spacing: 0.0,
            fade_in_ms: 0,
            fade_out_ms: 0,
        }
    }
}
impl SubtitleStyle {
    pub fn validate(&self) -> SubtitleResult<()> {
        if self.font_family.trim().is_empty()
            || self
                .font_family
                .chars()
                .any(|c| c.is_control() || matches!(c, ',' | '{' | '}'))
            || self.font_family.len() > 256
        {
            return Err("Choose a valid font family without commas or control characters.".into());
        }
        if !self.font_size.is_finite() || !(4.0..=400.0).contains(&self.font_size) {
            return Err("Subtitle font size must be between 4 and 400.".into());
        }
        if !self.outline.is_finite()
            || !(0.0..=30.0).contains(&self.outline)
            || !self.shadow.is_finite()
            || !(0.0..=30.0).contains(&self.shadow)
        {
            return Err("Outline and shadow sizes must be between 0 and 30.".into());
        }
        if !self.letter_spacing.is_finite() || !(-20.0..=100.0).contains(&self.letter_spacing) {
            return Err("Letter spacing must be between -20 and 100.".into());
        }
        if !(1..=9).contains(&self.alignment) {
            return Err("Choose one of the nine subtitle positions.".into());
        }
        if [self.margin_left, self.margin_right, self.margin_vertical]
            .iter()
            .any(|x| *x > 10_000)
        {
            return Err("Subtitle margins exceed the supported script canvas.".into());
        }
        if self.fade_in_ms > 60_000 || self.fade_out_ms > 60_000 {
            return Err("Subtitle fades must be no longer than one minute.".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssCueData {
    /// Event fields other than Start, End and Text; the input order is retained.
    pub fields: BTreeMap<String, String>,
    pub raw_text: String,
    pub original_plain_text: String,
}

const TIMED_ASS_EDIT_ERROR: &str = "This cue contains animated ASS effects. Move both boundaries together without changing its duration, or enable Replace Imported Styling before splitting, merging or changing its duration. Imported effects have been retained.";

fn ass_override_has_relative_timing(text: &str) -> bool {
    // Only override blocks carry ASS tags. A literal mention in dialogue is not
    // an effect; nested tags inside a transform are covered by the same scan.
    text.split('{')
        .skip(1)
        .filter_map(|part| part.split_once('}').map(|(tags, _)| tags))
        .any(|tags| {
            tags.split('\\').skip(1).any(|tag| {
                let length = tag
                    .bytes()
                    .take_while(|byte| byte.is_ascii_alphabetic())
                    .count();
                matches!(
                    tag[..length].to_ascii_lowercase().as_str(),
                    "move" | "t" | "fad" | "fade" | "k" | "kf" | "ko" | "kt"
                )
            })
        })
}

pub(crate) fn ass_has_timed_effect(effect: &str, preserved_text: &str) -> bool {
    // The event Effect field includes scrolling, banners and third-party effects.
    // Inside dialogue, only actual ASS override blocks carry timing instructions.
    !effect.trim().is_empty() || ass_override_has_relative_timing(preserved_text)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cue {
    pub id: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    #[serde(default)]
    pub ass: Option<AssCueData>,
}
impl Cue {
    pub fn new(id: u64, start_ms: u64, end_ms: u64, text: impl Into<String>) -> Self {
        Self {
            id,
            start_ms,
            end_ms,
            text: text.into(),
            ass: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssSource {
    /// Original sections and styles through the Events header and Format line.
    pub header: String,
    pub event_format: Vec<String>,
    pub extra_events: Vec<String>,
    pub trailing_sections: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SubtitleDocument {
    pub cues: Vec<Cue>,
    pub style: SubtitleStyle,
    pub replace_imported_styles: bool,
    pub language: String,
    pub title: String,
    pub imported_ass: Option<AssSource>,
}
impl Default for SubtitleDocument {
    fn default() -> Self {
        Self {
            cues: Vec::new(),
            style: SubtitleStyle::default(),
            replace_imported_styles: false,
            language: "und".into(),
            title: String::new(),
            imported_ass: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubtitleWarningKind {
    Overlap,
    ReadingSpeed,
    ShortCue,
    LongCue,
    LongLine,
    TooManyLines,
    PrecisionLoss,
    StylingLoss,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleWarning {
    pub cue_id: Option<u64>,
    pub kind: SubtitleWarningKind,
    pub message: String,
}

impl SubtitleDocument {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn import_path(path: &Path) -> SubtitleResult<Self> {
        let format = SubtitleFormat::from_extension(path)?;
        let bytes = read_bounded_regular(path)?;
        let text = decode_text(&bytes)?;
        Self::import_text(&text, format)
    }
    pub fn import_text(text: &str, format: SubtitleFormat) -> SubtitleResult<Self> {
        if text.len() as u64 > MAX_DOCUMENT_BYTES {
            return Err("The subtitle document exceeds the 32 MiB limit.".into());
        }
        if text.contains('\0') {
            return Err("The subtitle document contains an unexpected NUL character.".into());
        }
        let normalised = text
            .trim_start_matches('\u{feff}')
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let doc = match format {
            SubtitleFormat::Srt => parse_srt(&normalised)?,
            SubtitleFormat::Ass => parse_ass(&normalised)?,
        };
        doc.validate()?;
        Ok(doc)
    }
    /// Fatal errors are returned; timing/readability advice remains non-blocking.
    pub fn validate(&self) -> SubtitleResult<Vec<SubtitleWarning>> {
        self.style.validate()?;
        if self.language.len() > 64
            || self.language.chars().any(char::is_control)
            || self.title.len() > 4096
            || self.title.chars().any(|c| c.is_control() && c != '\t')
        {
            return Err("The subtitle language or title contains invalid metadata.".into());
        }
        let mut ids = HashSet::new();
        let mut warnings = Vec::new();
        for cue in &self.cues {
            if !ids.insert(cue.id) {
                return Err("Subtitle cue identifiers must be unique.".into());
            }
            if cue.end_ms <= cue.start_ms {
                return Err(format!("Cue {} must end after it starts.", cue.id));
            }
            if cue.end_ms > i64::MAX as u64 {
                return Err(format!(
                    "Cue {} exceeds the supported timestamp range.",
                    cue.id
                ));
            }
            if cue.text.contains('\0') {
                return Err(format!(
                    "Cue {} contains an unexpected NUL character.",
                    cue.id
                ));
            }
            if let Some(raw) = &cue.ass
                && (raw
                    .raw_text
                    .chars()
                    .any(|c| matches!(c, '\0' | '\n' | '\r'))
                    || raw.fields.iter().any(|(key, value)| {
                        key.chars().any(char::is_control)
                            || value.chars().any(|c| matches!(c, '\0' | '\n' | '\r' | ','))
                    }))
            {
                return Err(format!(
                    "Cue {} contains invalid imported subtitle event data.",
                    cue.id
                ));
            }
            let duration = cue.end_ms - cue.start_ms;
            let mut add = |kind, message: &str| {
                warnings.push(SubtitleWarning {
                    cue_id: Some(cue.id),
                    kind,
                    message: message.into(),
                })
            };
            if duration < 700 {
                add(
                    SubtitleWarningKind::ShortCue,
                    "This cue is visible for less than 0.7 seconds.",
                );
            }
            if duration > 7000 {
                add(
                    SubtitleWarningKind::LongCue,
                    "This cue remains visible for more than seven seconds; review the pacing.",
                );
            }
            if cue.text.lines().count() > 2 {
                add(
                    SubtitleWarningKind::TooManyLines,
                    "More than two subtitle lines may cover too much of the picture.",
                );
            }
            if cue.text.lines().any(|line| line.chars().count() > 42) {
                add(
                    SubtitleWarningKind::LongLine,
                    "A subtitle line exceeds 42 characters; review the line break.",
                );
            }
            let count = cue.text.chars().filter(|c| !c.is_whitespace()).count() as f64;
            if count / (duration as f64 / 1000.0) > 20.0 {
                add(
                    SubtitleWarningKind::ReadingSpeed,
                    "This cue exceeds 20 non-space characters per second; allow more reading time.",
                );
            }
        }
        let mut chronological: Vec<_> = self.cues.iter().collect();
        chronological.sort_by_key(|cue| (cue.start_ms, cue.end_ms, cue.id));
        let mut latest_end = 0;
        for cue in chronological {
            if cue.start_ms < latest_end {
                warnings.push(SubtitleWarning {
                    cue_id: Some(cue.id),
                    kind: SubtitleWarningKind::Overlap,
                    message:
                        "This cue overlaps an earlier cue. Keep the overlap if it is intentional."
                            .into(),
                });
            }
            latest_end = latest_end.max(cue.end_ms);
        }
        Ok(warnings)
    }
    pub fn export_warnings(&self, format: SubtitleFormat) -> SubtitleResult<Vec<SubtitleWarning>> {
        let mut warnings = self.validate()?;
        if format == SubtitleFormat::Srt {
            warnings.push(SubtitleWarning {cue_id:None,kind:SubtitleWarningKind::StylingLoss,message:"SRT stores text and timing, but cannot reliably preserve fonts, positioning or ASS effects.".into()});
        } else if self
            .cues
            .iter()
            .any(|cue| cue.start_ms % 10 != 0 || cue.end_ms % 10 != 0)
        {
            warnings.push(SubtitleWarning {cue_id:None,kind:SubtitleWarningKind::PrecisionLoss,message:"ASS timestamps use centiseconds; exported boundaries are rounded to the nearest 10 milliseconds.".into()});
        }
        Ok(warnings)
    }
    pub fn export_text(&self, format: SubtitleFormat) -> SubtitleResult<String> {
        self.validate()?;
        match format {
            SubtitleFormat::Srt => Ok(self.render_srt()),
            SubtitleFormat::Ass => self.render_ass(),
        }
    }
    /// Refuses any existing destination, including imported source documents.
    pub fn export_new(&self, path: &Path, format: SubtitleFormat) -> SubtitleResult<()> {
        atomic_write_new(path, self.export_text(format)?.as_bytes())
    }
    pub fn next_id(&self) -> SubtitleResult<u64> {
        self.cues
            .iter()
            .map(|x| x.id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| "There are no unused subtitle cue identifiers.".into())
    }
    pub fn add_cue(
        &mut self,
        start_ms: u64,
        end_ms: u64,
        text: impl Into<String>,
    ) -> SubtitleResult<u64> {
        if end_ms <= start_ms || end_ms > i64::MAX as u64 {
            return Err("A cue must end after its start and use a supported timestamp.".into());
        }
        let text = text.into();
        if text.contains('\0') {
            return Err("Subtitle text cannot contain a NUL character.".into());
        }
        let id = self.next_id()?;
        self.cues.push(Cue::new(id, start_ms, end_ms, text));
        Ok(id)
    }
    pub fn delete_cues(&mut self, ids: &[u64]) {
        let ids: HashSet<_> = ids.iter().copied().collect();
        self.cues.retain(|cue| !ids.contains(&cue.id));
    }
    fn retains_timed_ass(&self, cue: &Cue) -> bool {
        self.imported_ass.is_some()
            && !self.replace_imported_styles
            && cue.ass.as_ref().is_some_and(|raw| {
                let effect = raw.fields.get("effect").map(String::as_str).unwrap_or("");
                let preserved_text = if raw.original_plain_text == cue.text {
                    &raw.raw_text
                } else {
                    ""
                };
                ass_has_timed_effect(effect, preserved_text)
            })
    }
    pub fn validate_cue_timing(&self, id: u64, start_ms: u64, end_ms: u64) -> SubtitleResult<()> {
        if end_ms <= start_ms || end_ms > i64::MAX as u64 {
            return Err("A cue must end after its start and use a supported timestamp.".into());
        }
        let cue = self
            .cues
            .iter()
            .find(|cue| cue.id == id)
            .ok_or("Select an existing subtitle cue.")?;
        if cue.end_ms.checked_sub(cue.start_ms) != Some(end_ms - start_ms)
            && self.retains_timed_ass(cue)
        {
            return Err(TIMED_ASS_EDIT_ERROR.into());
        }
        Ok(())
    }
    /// Constant translations are safe for cue-relative ASS effects. Duration
    /// changes must explicitly replace the imported styling instead.
    pub fn set_cue_timing(&mut self, id: u64, start_ms: u64, end_ms: u64) -> SubtitleResult<()> {
        self.validate_cue_timing(id, start_ms, end_ms)?;
        let cue = self
            .cues
            .iter_mut()
            .find(|cue| cue.id == id)
            .ok_or("Select an existing subtitle cue.")?;
        cue.start_ms = start_ms;
        cue.end_ms = end_ms;
        Ok(())
    }
    /// Both halves retain their ASS settings; text is deliberately duplicated so
    /// the editor can choose where a sentence breaks without discarding words.
    pub fn split_cue(&mut self, id: u64, at_ms: u64) -> SubtitleResult<u64> {
        let index = self
            .cues
            .iter()
            .position(|cue| cue.id == id)
            .ok_or("Select an existing subtitle cue.")?;
        let original = &self.cues[index];
        if at_ms <= original.start_ms || at_ms >= original.end_ms {
            return Err("Place the split strictly inside the selected cue.".into());
        }
        if self.retains_timed_ass(original) {
            return Err(TIMED_ASS_EDIT_ERROR.into());
        }
        let new_id = self.next_id()?;
        let mut second = original.clone();
        second.id = new_id;
        second.start_ms = at_ms;
        self.cues[index].end_ms = at_ms;
        self.cues.insert(index + 1, second);
        Ok(new_id)
    }
    /// Merging styled cues uses their readable text and the first cue's style;
    /// retaining arbitrary per-character effects across merged dialogue is unsafe.
    pub fn merge_cues(&mut self, ids: &[u64]) -> SubtitleResult<u64> {
        let wanted: HashSet<_> = ids.iter().copied().collect();
        if wanted.len() < 2 {
            return Err("Choose at least two cues to merge.".into());
        }
        let mut selected: Vec<_> = self
            .cues
            .iter()
            .filter(|c| wanted.contains(&c.id))
            .cloned()
            .collect();
        if selected.len() != wanted.len() {
            return Err("One of the selected subtitle cues no longer exists.".into());
        }
        if selected.iter().any(|cue| self.retains_timed_ass(cue)) {
            return Err(TIMED_ASS_EDIT_ERROR.into());
        }
        selected.sort_by_key(|c| (c.start_ms, c.end_ms, c.id));
        let id = selected[0].id;
        let mut merged = Cue::new(
            id,
            selected.iter().map(|c| c.start_ms).min().unwrap_or(0),
            selected.iter().map(|c| c.end_ms).max().unwrap_or(0),
            selected
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        );
        merged.ass = selected[0].ass.clone();
        let index = self
            .cues
            .iter()
            .position(|c| wanted.contains(&c.id))
            .unwrap_or(0);
        self.cues.retain(|c| !wanted.contains(&c.id));
        self.cues.insert(index, merged);
        Ok(id)
    }
    #[cfg(test)]
    pub fn offset_all(&mut self, offset_ms: i64) -> SubtitleResult<()> {
        let ids = self.cues.iter().map(|c| c.id).collect::<Vec<_>>();
        self.offset_cues(&ids, offset_ms)
    }
    /// Validates every resulting time before mutating any cue. Both boundaries
    /// move equally, so imported cue-relative effects keep their original timing.
    pub fn offset_cues(&mut self, ids: &[u64], offset_ms: i64) -> SubtitleResult<()> {
        let wanted: HashSet<_> = ids.iter().copied().collect();
        if self.cues.iter().filter(|c| wanted.contains(&c.id)).count() != wanted.len() {
            return Err("One of the selected subtitle cues no longer exists.".into());
        }
        let shift = |time: u64| -> SubtitleResult<u64> {
            let t = (time as i128) + (offset_ms as i128);
            if t < 0 || t > i64::MAX as i128 {
                Err(
                    "The timing adjustment would create a negative or unsupported timestamp."
                        .into(),
                )
            } else {
                Ok(t as u64)
            }
        };
        let changed: SubtitleResult<Vec<_>> = self
            .cues
            .iter()
            .enumerate()
            .filter(|(_, c)| wanted.contains(&c.id))
            .map(|(i, c)| Ok((i, shift(c.start_ms)?, shift(c.end_ms)?)))
            .collect();
        for (index, start, end) in changed? {
            self.cues[index].start_ms = start;
            self.cues[index].end_ms = end;
        }
        Ok(())
    }
    pub fn stage_track(&self, folder: &Path, format: SubtitleFormat) -> SubtitleResult<PathBuf> {
        let _guard = ensure_private_directory(folder)?;
        let path = folder.join(format!(
            "subtitle-preview-{}-{}.{}",
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed),
            if format == SubtitleFormat::Srt {
                "srt"
            } else {
                "ass"
            }
        ));
        self.export_new(&path, format)?;
        Ok(path)
    }
    fn render_srt(&self) -> String {
        let mut cues: Vec<_> = self.cues.iter().collect();
        cues.sort_by_key(|c| (c.start_ms, c.end_ms, c.id));
        let mut out = String::new();
        for (i, cue) in cues.iter().enumerate() {
            out.push_str(&format!(
                "{}\n{} --> {}\n{}\n\n",
                i + 1,
                format_srt_time(cue.start_ms),
                format_srt_time(cue.end_ms),
                cue.text.replace("\r\n", "\n").replace('\r', "\n")
            ));
        }
        out
    }
    fn render_ass(&self) -> SubtitleResult<String> {
        let preserve = self
            .imported_ass
            .as_ref()
            .filter(|_| !self.replace_imported_styles);
        let default_format = vec![
            "Layer", "Start", "End", "Style", "Name", "MarginL", "MarginR", "MarginV", "Effect",
            "Text",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        let (mut out, format) = if let Some(source) = preserve {
            (source.header.clone(), source.event_format.clone())
        } else {
            (self.generated_ass_header(), default_format)
        };
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for cue in &self.cues {
            if (cue.start_ms as u128 + 5) / 10 >= (cue.end_ms as u128 + 5) / 10 {
                return Err(format!(
                    "Cue {} is too short for ASS centisecond precision. Lengthen it before exporting ASS.",
                    cue.id
                ));
            }
            let unchanged = cue
                .ass
                .as_ref()
                .filter(|raw| raw.original_plain_text == cue.text);
            let text = if preserve.is_some() {
                unchanged
                    .map(|raw| raw.raw_text.clone())
                    .unwrap_or_else(|| escape_ass_text(&cue.text))
            } else {
                let fade = if self.style.fade_in_ms > 0 || self.style.fade_out_ms > 0 {
                    format!(
                        "{{\\fad({},{})}}",
                        self.style.fade_in_ms, self.style.fade_out_ms
                    )
                } else {
                    String::new()
                };
                format!("{fade}{}", escape_ass_text(&cue.text))
            };
            let mut fields = Vec::new();
            for field in &format {
                let name = field.to_ascii_lowercase();
                let value = match name.as_str() {
                    "start" => format_ass_time(cue.start_ms),
                    "end" => format_ass_time(cue.end_ms),
                    "text" => text.clone(),
                    "style" if preserve.is_none() => "Default".into(),
                    "layer" | "marked" | "marginl" | "marginr" | "marginv" => cue
                        .ass
                        .as_ref()
                        .and_then(|a| a.fields.get(&name))
                        .cloned()
                        .filter(|_| preserve.is_some())
                        .unwrap_or_else(|| {
                            if name == "marked" {
                                "Marked=0".into()
                            } else {
                                "0".into()
                            }
                        }),
                    "style" => cue
                        .ass
                        .as_ref()
                        .and_then(|a| a.fields.get(&name))
                        .cloned()
                        .unwrap_or_else(|| "Default".into()),
                    _ => cue
                        .ass
                        .as_ref()
                        .and_then(|a| a.fields.get(&name))
                        .cloned()
                        .filter(|_| preserve.is_some())
                        .unwrap_or_default(),
                };
                fields.push(value);
            }
            out.push_str("Dialogue: ");
            out.push_str(&fields.join(","));
            out.push('\n');
        }
        if let Some(source) = preserve {
            for line in &source.extra_events {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str(&source.trailing_sections);
        }
        Ok(out)
    }
    fn generated_ass_header(&self) -> String {
        let s = &self.style;
        let ass_bool = |x: bool| if x { -1 } else { 0 };
        format!(
            "[Script Info]\n; Language: en-GB\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nScaledBorderAndShadow: yes\nWrapStyle: 0\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,{},{},{},{},{},{},{},{},{},0,100,100,{},0,1,{},{},{},{},{},{},1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            s.font_family,
            s.font_size,
            s.text_colour.ass(),
            s.text_colour.ass(),
            s.outline_colour.ass(),
            s.shadow_colour.ass(),
            ass_bool(s.bold),
            ass_bool(s.italic),
            ass_bool(s.underline),
            s.letter_spacing,
            s.outline,
            s.shadow,
            s.alignment,
            s.margin_left,
            s.margin_right,
            s.margin_vertical
        )
    }
}

/// Format shared by the editor's fields, without a fixed upper hour limit.
pub fn format_timecode(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    )
}
pub fn parse_timecode(text: &str) -> SubtitleResult<u64> {
    parse_timestamp(text.trim(), false)
}
fn format_srt_time(ms: u64) -> String {
    format_timecode(ms).replace('.', ",")
}
fn format_ass_time(ms: u64) -> String {
    let cs = (ms as u128 + 5) / 10;
    format!(
        "{}:{:02}:{:02}.{:02}",
        cs / 360_000,
        (cs / 6000) % 60,
        (cs / 100) % 60,
        cs % 100
    )
}
fn parse_timestamp(input: &str, ass: bool) -> SubtitleResult<u64> {
    let bad = || {
        "Use a valid non-negative timestamp in hours:minutes:seconds.milliseconds form.".to_string()
    };
    let fields = input.split(':').collect::<Vec<_>>();
    if fields.len() != 3 {
        return Err(bad());
    }
    let seconds = fields[2].split(['.', ',']).collect::<Vec<_>>();
    if seconds.len() != 2 {
        return Err(bad());
    }
    if ![fields[0], fields[1], seconds[0], seconds[1]]
        .iter()
        .all(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(bad());
    }
    let hours = fields[0].parse::<u64>().map_err(|_| bad())?;
    let minutes = fields[1].parse::<u64>().map_err(|_| bad())?;
    let secs = seconds[0].parse::<u64>().map_err(|_| bad())?;
    if minutes > 59 || secs > 59 || seconds[1].len() > 3 || (ass && seconds[1].len() > 2) {
        return Err(bad());
    }
    let fraction =
        seconds[1].parse::<u64>().map_err(|_| bad())? * 10u64.pow(3 - seconds[1].len() as u32);
    let total = hours
        .checked_mul(3_600_000)
        .and_then(|n| n.checked_add(minutes * 60_000 + secs * 1000 + fraction))
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(bad)?;
    Ok(total)
}

fn parse_srt(text: &str) -> SubtitleResult<SubtitleDocument> {
    let mut doc = SubtitleDocument::new();
    let lines = text.lines().collect::<Vec<_>>();
    let mut index = 0;
    while index < lines.len() {
        while index < lines.len() && lines[index].trim().is_empty() {
            index += 1;
        }
        if index == lines.len() {
            break;
        }
        if !lines[index].contains("-->") {
            if !lines[index].trim().bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!(
                    "The subtitle entry near line {} has no valid sequence number or timing.",
                    index + 1
                ));
            }
            index += 1;
        }
        if index >= lines.len() {
            return Err("The final subtitle entry has no timing.".into());
        }
        let timing = lines[index].split_once("-->").ok_or_else(|| {
            format!(
                "The subtitle entry near line {} has no timing arrow.",
                index + 1
            )
        })?;
        let start = parse_timestamp(timing.0.trim(), false)?;
        // Standard SRT sometimes appends X1/X2/Y1/Y2 placement after the end.
        let end_token = timing
            .1
            .split_whitespace()
            .next()
            .ok_or("A subtitle entry has no end time.")?;
        let end = parse_timestamp(end_token, false)?;
        index += 1;
        let begin = index;
        while index < lines.len() && !lines[index].trim().is_empty() {
            index += 1;
        }
        let id = doc.cues.len() as u64 + 1;
        doc.cues
            .push(Cue::new(id, start, end, lines[begin..index].join("\n")));
    }
    if doc.cues.is_empty() && !text.trim().is_empty() {
        return Err("No subtitle cues were found in the text document.".into());
    }
    Ok(doc)
}

fn parse_ass(text: &str) -> SubtitleResult<SubtitleDocument> {
    let mut doc = SubtitleDocument::new();
    let mut header = String::new();
    let mut extra_events = Vec::new();
    let mut trailing = String::new();
    let mut in_events = false;
    let mut after_events = false;
    let mut format: Vec<String> = Vec::new();
    let mut found_section = false;
    for (line_number, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if trimmed.eq_ignore_ascii_case("[Events]") {
                if in_events || after_events {
                    return Err("Multiple subtitle event sections are not supported; consolidate them before importing.".into());
                }
                in_events = true;
                found_section = true;
                header.push_str(line);
                header.push('\n');
                continue;
            }
            if in_events {
                after_events = true;
                in_events = false;
            }
        }
        if after_events {
            trailing.push_str(line);
            trailing.push('\n');
            continue;
        }
        if !in_events {
            header.push_str(line);
            header.push('\n');
            continue;
        }
        if let Some((kind, value)) = line.split_once(':') {
            if kind.trim().eq_ignore_ascii_case("format") {
                if !format.is_empty() {
                    return Err("Changing the subtitle event format partway through a document is not supported.".into());
                }
                format = value.split(',').map(|s| s.trim().to_string()).collect();
                let lowered = format
                    .iter()
                    .map(|s| s.to_ascii_lowercase())
                    .collect::<Vec<_>>();
                if !["start", "end", "text"]
                    .iter()
                    .all(|field| lowered.iter().any(|x| x == field))
                    || lowered.last().map(String::as_str) != Some("text")
                    || lowered.iter().collect::<HashSet<_>>().len() != lowered.len()
                {
                    return Err("The subtitle event format must have unique Start, End and final Text fields.".into());
                }
                header.push_str(line);
                header.push('\n');
                continue;
            }
            if kind.trim().eq_ignore_ascii_case("dialogue") {
                if format.is_empty() {
                    return Err(
                        "The subtitle Events section needs a Format line before dialogue.".into(),
                    );
                }
                let fields = value
                    .trim_start()
                    .splitn(format.len(), ',')
                    .collect::<Vec<_>>();
                if fields.len() != format.len() {
                    return Err(format!(
                        "The subtitle dialogue near line {} has missing fields.",
                        line_number + 1
                    ));
                }
                let values = format
                    .iter()
                    .zip(fields.iter())
                    .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                    .collect::<BTreeMap<_, _>>();
                let start = parse_timestamp(
                    values.get("start").map(String::as_str).unwrap_or("").trim(),
                    true,
                )?;
                let end = parse_timestamp(
                    values.get("end").map(String::as_str).unwrap_or("").trim(),
                    true,
                )?;
                let raw = values.get("text").cloned().unwrap_or_default();
                let plain = plain_ass_text(&raw);
                let id = doc.cues.len() as u64 + 1;
                let mut fields = values;
                fields.remove("start");
                fields.remove("end");
                fields.remove("text");
                doc.cues.push(Cue {
                    id,
                    start_ms: start,
                    end_ms: end,
                    text: plain.clone(),
                    ass: Some(AssCueData {
                        fields,
                        raw_text: raw,
                        original_plain_text: plain,
                    }),
                });
                continue;
            }
        }
        extra_events.push(line.to_string());
    }
    if !found_section || format.is_empty() {
        return Err("No supported subtitle Events section was found. Choose a text ASS document, not a bitmap track.".into());
    }
    doc.imported_ass = Some(AssSource {
        header,
        event_format: format,
        extra_events,
        trailing_sections: trailing,
    });
    Ok(doc)
}

fn plain_ass_text(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    let mut drawing = false;
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut tags = String::new();
            for next in chars.by_ref() {
                if next == '}' {
                    break;
                }
                tags.push(next);
            }
            for part in tags.split('\\') {
                if let Some(p) = part.strip_prefix('p')
                    && let Ok(n) = p.trim().parse::<u32>()
                {
                    drawing = n != 0;
                }
            }
            continue;
        }
        if c == '\\' {
            match chars.peek().copied() {
                Some('N' | 'n') => {
                    chars.next();
                    if !drawing {
                        out.push('\n');
                    }
                }
                Some('h') => {
                    chars.next();
                    if !drawing {
                        out.push('\u{a0}');
                    }
                }
                Some('{' | '}' | '\\') => {
                    let literal = chars.next().unwrap_or('\\');
                    if !drawing {
                        out.push(literal);
                    }
                }
                _ => {
                    if !drawing {
                        out.push(c)
                    }
                }
            }
        } else if !drawing {
            out.push(c);
        }
    }
    out
}
fn escape_ass_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\\', "\\\\")
        .replace('{', "\\{")
        .replace('}', "\\}")
        .replace('\n', "\\N")
}

/// Use this expression for both rendered preview frames and burn-in output.
/// Pass it as one FFmpeg argument, never through a shell. Paths need two levels
/// of FFmpeg escaping: the filter's option parser and the filtergraph parser.
pub fn libass_filter(path: &Path, font_directory: Option<&Path>) -> SubtitleResult<String> {
    let escaped = |p: &Path| -> SubtitleResult<String> {
        let value = p
            .to_str()
            .ok_or("The subtitle location cannot be represented as Unicode.")?;
        if value.chars().any(|c| c == '\0' || c == '\n' || c == '\r') {
            return Err("The subtitle location contains an invalid control character.".into());
        }
        let option = value
            .replace('\\', "/")
            .chars()
            .flat_map(|c| {
                if matches!(c, ':' | '\'' | '\\') {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect::<String>();
        Ok(option
            .chars()
            .flat_map(|c| {
                if matches!(c, '\'' | '\\' | '[' | ']' | ',' | ';') {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect())
    };
    let mut filter = format!("subtitles=filename={}", escaped(path)?);
    if let Some(fonts) = font_directory {
        filter.push_str(":fontsdir=");
        filter.push_str(&escaped(fonts)?);
    }
    Ok(filter)
}

#[derive(Clone, Debug)]
pub struct SubtitleHistory {
    undo: Vec<HistorySnapshot>,
    redo: Vec<HistorySnapshot>,
    limit: usize,
    budget: usize,
    memory_limited: bool,
}
#[derive(Clone, Debug)]
struct HistorySnapshot {
    document: SubtitleDocument,
    bytes: usize,
}
const HISTORY_BUDGET: usize = 64 * 1024 * 1024;

// A conservative allocation estimate, not a promise about process RSS. Count
// cue/vector capacities, all plain/imported strings, ASS headers and event
// fields, plus allocator and B-tree node allowances. Source capacities can be
// larger than a clone needs; overestimating avoids an extra large allocation.
fn history_document_bytes(document: &SubtitleDocument) -> usize {
    fn string(value: &String) -> usize {
        value
            .capacity()
            .saturating_add(if value.capacity() > 0 { 32 } else { 0 })
    }
    fn strings(values: &Vec<String>) -> usize {
        values.iter().fold(
            values
                .capacity()
                .saturating_mul(std::mem::size_of::<String>())
                .saturating_add(32),
            |bytes, value| bytes.saturating_add(string(value)),
        )
    }
    let mut bytes = std::mem::size_of::<SubtitleDocument>()
        .saturating_add(string(&document.style.font_family))
        .saturating_add(string(&document.language))
        .saturating_add(string(&document.title))
        .saturating_add(
            document
                .cues
                .capacity()
                .saturating_mul(std::mem::size_of::<Cue>()),
        )
        .saturating_add(32);
    for cue in &document.cues {
        bytes = bytes.saturating_add(string(&cue.text));
        if let Some(ass) = &cue.ass {
            bytes = bytes
                .saturating_add(string(&ass.raw_text))
                .saturating_add(string(&ass.original_plain_text));
            for (key, value) in &ass.fields {
                bytes = bytes
                    .saturating_add(string(key))
                    .saturating_add(string(value))
                    .saturating_add(
                        std::mem::size_of::<(String, String)>()
                            .saturating_mul(16)
                            .saturating_add(128),
                    );
            }
        }
    }
    if let Some(ass) = &document.imported_ass {
        bytes = bytes
            .saturating_add(string(&ass.header))
            .saturating_add(string(&ass.trailing_sections))
            .saturating_add(strings(&ass.event_format))
            .saturating_add(strings(&ass.extra_events));
    }
    bytes
}
impl Default for SubtitleHistory {
    fn default() -> Self {
        Self::new(100)
    }
}
impl SubtitleHistory {
    pub fn new(limit: usize) -> Self {
        Self::with_budget(limit, HISTORY_BUDGET)
    }
    fn with_budget(limit: usize, budget: usize) -> Self {
        Self {
            undo: Vec::new(),
            redo: Vec::new(),
            limit: limit.clamp(1, 1000),
            budget,
            memory_limited: false,
        }
    }
    fn overhead(&self) -> usize {
        self.limit
            .saturating_mul(std::mem::size_of::<HistorySnapshot>())
            .saturating_mul(4)
    }
    fn retained_bytes(&self) -> usize {
        self.undo
            .iter()
            .chain(&self.redo)
            .fold(self.overhead(), |bytes, snapshot| {
                bytes.saturating_add(snapshot.bytes)
            })
    }
    fn make_room(&mut self, bytes: usize) -> bool {
        if bytes.saturating_add(self.overhead()) > self.budget {
            self.clear();
            self.memory_limited = true;
            return false;
        }
        while self.retained_bytes().saturating_add(bytes) > self.budget
            || self.undo.len() + self.redo.len() >= self.limit
        {
            if self.retained_bytes().saturating_add(bytes) > self.budget {
                self.memory_limited = true;
            }
            if !self.undo.is_empty() {
                self.undo.remove(0);
            } else if !self.redo.is_empty() {
                self.redo.remove(0);
            } else {
                break;
            }
        }
        true
    }
    /// Call immediately before a meaningful edit, not once per repaint.
    pub fn checkpoint(&mut self, document: &SubtitleDocument) {
        self.redo.clear();
        if self
            .undo
            .last()
            .is_some_and(|snapshot| snapshot.document == *document)
        {
            return;
        }
        let bytes = history_document_bytes(document);
        if self.make_room(bytes) {
            self.undo.push(HistorySnapshot {
                document: document.clone(),
                bytes,
            });
        }
    }
    pub fn undo(&mut self, document: &mut SubtitleDocument) -> bool {
        if self.undo.is_empty() {
            return false;
        }
        let bytes = history_document_bytes(document);
        // Refuse an oversized reverse snapshot before popping or changing the
        // live document. This avoids silently dropping the ability to redo.
        if bytes.saturating_add(self.overhead()) > self.budget {
            self.clear();
            self.memory_limited = true;
            return false;
        }
        if let Some(previous) = self.undo.pop() {
            self.make_room(bytes);
            self.redo.push(HistorySnapshot {
                document: document.clone(),
                bytes,
            });
            *document = previous.document;
            true
        } else {
            false
        }
    }
    pub fn redo(&mut self, document: &mut SubtitleDocument) -> bool {
        if self.redo.is_empty() {
            return false;
        }
        let bytes = history_document_bytes(document);
        if bytes.saturating_add(self.overhead()) > self.budget {
            self.clear();
            self.memory_limited = true;
            return false;
        }
        if let Some(next) = self.redo.pop() {
            self.make_room(bytes);
            self.undo.push(HistorySnapshot {
                document: document.clone(),
                bytes,
            });
            *document = next.document;
            true
        } else {
            false
        }
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn memory_limited(&self) -> bool {
        self.memory_limited
    }
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.memory_limited = false;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DraftEnvelope {
    language: String,
    version: u32,
    modified_unix_ms: u128,
    document: SubtitleDocument,
}
#[derive(Clone, Debug)]
pub struct DraftSummary {
    pub id: String,
    pub title: String,
    pub cue_count: usize,
    pub modified_unix_ms: u128,
}
#[derive(Clone, Debug)]
pub struct DraftStore {
    root: PathBuf,
}
impl DraftStore {
    pub fn open_default() -> SubtitleResult<Self> {
        let root = if let Some(path) = std::env::var_os("VIDEO_COMPRESSION_DRAFTS_ROOT") {
            PathBuf::from(path)
        } else if cfg!(windows) {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("The local application-data folder is unavailable; subtitle drafts cannot be saved.")?).join(crate::APP_NAME).join("subtitle-drafts")
        } else if cfg!(target_os = "macos") {
            PathBuf::from(
                std::env::var_os("HOME").ok_or(
                    "The user home folder is unavailable; subtitle drafts cannot be saved.",
                )?,
            )
            .join("Library/Application Support/VideoCompression/subtitle-drafts")
        } else {
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
                })
                .join("VideoCompression/subtitle-drafts")
        };
        Self::open_at(root)
    }
    pub fn open_at(root: impl Into<PathBuf>) -> SubtitleResult<Self> {
        let root = root.into();
        let _guard = ensure_private_directory(&root)?;
        Ok(Self { root })
    }
    fn write_lock(&self) -> SubtitleResult<File> {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(0x00200000)
            .open(self.root.join("drafts.lock"))
            .map_err(|error| format!("Could not secure subtitle draft storage for saving: {error}"))
    }
    pub(crate) fn save_checked(
        &self,
        id: &str,
        expected: Option<&SubtitleDocument>,
        document: &SubtitleDocument,
    ) -> SubtitleResult<bool> {
        let _directory = ensure_private_directory(&self.root)?;
        let _lock = self.write_lock()?;
        let path = self.path(id)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                if expected != Some(&read_draft(&path)?.document) {
                    return Ok(false);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if expected.is_some() {
                    return Ok(false);
                }
            }
            Err(error) => {
                return Err(format!(
                    "Could not inspect the existing subtitle draft: {error}"
                ));
            }
        }
        self.write_draft(id, document)?;
        Ok(true)
    }
    #[cfg(test)]
    pub fn save(&self, id: &str, document: &SubtitleDocument) -> SubtitleResult<()> {
        let _directory = ensure_private_directory(&self.root)?;
        let _lock = self.write_lock()?;
        self.write_draft(id, document)
    }
    fn write_draft(&self, id: &str, document: &SubtitleDocument) -> SubtitleResult<()> {
        document.validate()?;
        let path = self.path(id)?;
        let _guard = ensure_private_directory(&self.root)?;
        if fs::symlink_metadata(&path).is_ok() {
            read_draft(&path)?;
        }
        let envelope = DraftEnvelope {
            language: "en-GB".into(),
            version: DRAFT_VERSION,
            modified_unix_ms: now_ms(),
            document: document.clone(),
        };
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|_| "The subtitle draft could not be serialised.".to_string())?;
        if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
            return Err("The subtitle draft exceeds the 32 MiB limit.".into());
        }
        atomic_write_replace(&path, &bytes)
    }
    pub fn load(&self, id: &str) -> SubtitleResult<SubtitleDocument> {
        let _guard = ensure_private_directory(&self.root)?;
        let draft = read_draft(&self.path(id)?)?;
        draft.document.validate()?;
        Ok(draft.document)
    }
    pub fn list(&self) -> SubtitleResult<Vec<DraftSummary>> {
        let _guard = ensure_private_directory(&self.root)?;
        let mut list = Vec::new();
        for entry in fs::read_dir(&self.root)
            .map_err(|_| "The subtitle draft list could not be read.".to_string())?
        {
            let entry =
                entry.map_err(|_| "A subtitle draft entry could not be read.".to_string())?;
            let path = entry.path();
            if path.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if valid_draft_id(id).is_err() {
                continue;
            }
            // Preserve damaged/newer drafts; one bad entry must not hide the rest.
            if let Ok(draft) = read_draft(&path) {
                list.push(DraftSummary {
                    id: id.into(),
                    title: draft.document.title,
                    cue_count: draft.document.cues.len(),
                    modified_unix_ms: draft.modified_unix_ms,
                });
            }
        }
        list.sort_by_key(|s| std::cmp::Reverse(s.modified_unix_ms));
        Ok(list)
    }
    #[cfg(test)]
    pub fn remove(&self, id: &str) -> SubtitleResult<()> {
        let _guard = ensure_private_directory(&self.root)?;
        let _lock = self.write_lock()?;
        let path = self.path(id)?;
        check_existing_regular(&path)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("The subtitle draft could not be removed.".into()),
        }
    }
    fn path(&self, id: &str) -> SubtitleResult<PathBuf> {
        valid_draft_id(id)?;
        Ok(self.root.join(format!("{id}.json")))
    }
}
fn valid_draft_id(id: &str) -> SubtitleResult<()> {
    if id.is_empty()
        || id.len() > 80
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        Err("The subtitle draft identifier is invalid.".into())
    } else {
        Ok(())
    }
}
fn read_draft(path: &Path) -> SubtitleResult<DraftEnvelope> {
    let bytes = read_bounded_regular(path)?;
    let envelope: DraftEnvelope = serde_json::from_slice(&bytes)
        .map_err(|_| "A subtitle draft is damaged or uses an unsupported format.".to_string())?;
    if envelope.version != DRAFT_VERSION {
        return Err("This subtitle draft was saved by an unsupported application version; it has been preserved.".into());
    }
    Ok(envelope)
}

fn decode_text(bytes: &[u8]) -> SubtitleResult<String> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        if !(bytes.len() - 2).is_multiple_of(2) {
            return Err("The UTF-16 subtitle document ends with an incomplete character.".into());
        }
        let little = bytes[0] == 0xff;
        let units = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| {
                if little {
                    u16::from_le_bytes([v[0], v[1]])
                } else {
                    u16::from_be_bytes([v[0], v[1]])
                }
            })
            .collect::<Vec<_>>();
        return String::from_utf16(&units).map_err(|_|"The subtitle document contains invalid UTF-16. Re-export it as UTF-8 before importing.".into());
    }
    String::from_utf8(bytes.to_vec()).map_err(|_|"The subtitle document is not valid UTF-8. Re-export it as UTF-8, or UTF-16 with a byte-order mark, before importing; text has not been silently replaced.".into())
}
fn read_bounded_regular(path: &Path) -> SubtitleResult<Vec<u8>> {
    check_existing_regular(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1).custom_flags(0x0020_0000);
    }
    let mut file = options
        .open(path)
        .map_err(|_| "The subtitle document could not be opened.".to_string())?;
    let metadata = file
        .metadata()
        .map_err(|_| "The subtitle document information could not be read.".to_string())?;
    if !metadata.is_file() || metadata_link(&metadata) {
        return Err("Choose an ordinary subtitle document without links.".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "The subtitle document could not be read.".to_string())?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err("The subtitle document exceeds the 32 MiB limit.".into());
    }
    Ok(bytes)
}
fn check_existing_regular(path: &Path) -> SubtitleResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !metadata_link(&meta) => Ok(()),
        Ok(_) => Err("The subtitle destination cannot be a link, junction or directory.".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("The subtitle document information could not be read.".into()),
    }
}
fn metadata_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}
fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|x| x.as_millis())
        .unwrap_or(0)
}
fn temporary_path(destination: &Path) -> SubtitleResult<PathBuf> {
    let parent = destination
        .parent()
        .ok_or("Choose a destination folder for the subtitle document.")?;
    Ok(parent.join(format!(
        ".subtitle-write-{}-{}-{}",
        std::process::id(),
        now_ms(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )))
}
fn write_temporary(path: &Path, bytes: &[u8]) -> SubtitleResult<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|_| "A temporary subtitle document could not be created safely.".to_string())?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| {
            "The subtitle document could not be completely saved; the previous copy is unchanged."
                .to_string()
        })
}
fn atomic_write_new(destination: &Path, bytes: &[u8]) -> SubtitleResult<()> {
    check_absolute(destination)?;
    let parent = destination
        .parent()
        .ok_or("Choose a subtitle destination folder.")?;
    let _guard = pin_directory(parent, false)?;
    if fs::symlink_metadata(destination).is_ok() {
        return Err("The destination already exists. Choose a new destination; existing subtitles are never replaced by Export.".into());
    }
    let temp = temporary_path(destination)?;
    let result = (|| {
        write_temporary(&temp, bytes)?;
        publish_file_new(&temp, destination)
    })();
    let _ = fs::remove_file(&temp);
    result
}
#[cfg(windows)]
fn publish_file_new(from: &Path, to: &Path) -> SubtitleResult<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let from: Vec<_> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // No REPLACE_EXISTING flag: another writer winning the race is protected.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0x8) } == 0 {
        Err("The subtitle could not be published safely. The destination may already exist, be unavailable or refuse writes; existing content has not been replaced.".into())
    } else {
        Ok(())
    }
}
#[cfg(not(windows))]
fn publish_file_new(from: &Path, to: &Path) -> SubtitleResult<()> {
    fs::hard_link(from,to).map_err(|e|if e.kind()==std::io::ErrorKind::AlreadyExists {"The destination already exists; it has not been changed.".into()}else{"The destination filesystem could not publish the subtitle atomically. Choose a filesystem that supports hard links.".into()})
}
fn atomic_write_replace(destination: &Path, bytes: &[u8]) -> SubtitleResult<()> {
    check_absolute(destination)?;
    check_existing_regular(destination)?;
    let temp = temporary_path(destination)?;
    let result = (|| {
        write_temporary(&temp, bytes)?;
        replace_file(&temp, destination)
    })();
    let _ = fs::remove_file(&temp);
    result
}
#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> SubtitleResult<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let from: Vec<_> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<_> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0x1 | 0x8) } == 0 {
        Err(
            "The subtitle draft could not be published; the previous draft has been preserved."
                .into(),
        )
    } else {
        Ok(())
    }
}
#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> SubtitleResult<()> {
    fs::rename(from, to).map_err(|_| {
        "The subtitle draft could not be published; the previous draft has been preserved.".into()
    })
}
fn check_absolute(path: &Path) -> SubtitleResult<()> {
    if !path.is_absolute()
        || path.as_os_str().to_string_lossy().contains('\0')
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(
            "Choose an absolute subtitle location without relative path components.".into(),
        );
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if let Some(Component::Prefix(prefix)) = path.components().next()
            && matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_))
        {
            return Err("Device paths cannot be used for subtitle storage.".into());
        }
    }
    Ok(())
}
#[cfg(windows)]
struct DirectoryGuard {
    _pins: Vec<File>,
}
#[cfg(not(windows))]
struct DirectoryGuard;
fn ensure_private_directory(path: &Path) -> SubtitleResult<DirectoryGuard> {
    pin_directory(path, true)
}
fn pin_directory(path: &Path, create: bool) -> SubtitleResult<DirectoryGuard> {
    check_absolute(path)?;
    let mut ancestors = path.ancestors().collect::<Vec<_>>();
    ancestors.reverse();
    #[cfg(windows)]
    let mut pins = Vec::new();
    for directory in ancestors {
        let metadata = fs::symlink_metadata(directory);
        if metadata
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            && create
        {
            #[cfg(unix)]
            let mut builder = fs::DirBuilder::new();
            #[cfg(not(unix))]
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(directory) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => {
                    return Err("The private subtitle draft folder could not be created.".into());
                }
            }
        }
        let metadata = fs::symlink_metadata(directory)
            .map_err(|_| "The subtitle storage folder is unavailable.".to_string())?;
        if !metadata.is_dir() || metadata_link(&metadata) {
            return Err("Subtitle storage folders cannot contain links or junctions.".into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let file = OpenOptions::new()
                .access_mode(0)
                .share_mode(3)
                .custom_flags(0x0200_0000 | 0x0020_0000)
                .open(directory)
                .map_err(|_| "The subtitle storage folder could not be protected.".to_string())?;
            let metadata = file.metadata().map_err(|_| {
                "The subtitle storage folder information could not be read.".to_string()
            })?;
            if !metadata.is_dir() || metadata_link(&metadata) {
                return Err("Subtitle storage folders cannot contain links or junctions.".into());
            }
            pins.push(file);
        }
    }
    #[cfg(windows)]
    {
        Ok(DirectoryGuard { _pins: pins })
    }
    #[cfg(not(windows))]
    {
        Ok(DirectoryGuard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> SubtitleDocument {
        SubtitleDocument::import_text("1\r\n00:00:01,123 --> 00:00:03,456\r\nFirst line\r\nSecond line\r\n\r\n2\r\n00:00:04,000 --> 00:00:05,500\r\nA second cue.\r\n",SubtitleFormat::Srt).unwrap()
    }
    fn folder() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "subtitle-isolated-{}-{}-{}",
            std::process::id(),
            now_ms(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        p
    }
    fn imported_effect_fixture(raw: &str, effect: &str) -> SubtitleDocument {
        let source = format!(
            "[Script Info]\nScriptType: v4.00+\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Custom,Arial,30\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:05.00,Custom,,0,0,0,{effect},{raw}\n"
        );
        SubtitleDocument::import_text(&source, SubtitleFormat::Ass).unwrap()
    }
    #[test]
    fn timed_ass_split_and_duration_edits_are_rejected_without_mutation_or_style_loss() {
        for raw in [
            r"{\move(0,0,200,200,0,1000)}Animated",
            r"{\t(0,1000,\fs50)}Animated",
            r"{\fad(200,300)}Animated",
            r"{\fade(255,0,255,0,100,900,1000)}Animated",
            r"{\k20}Animated",
            r"{\K20}Animated",
            r"{\kf20}Animated",
            r"{\ko20}Animated",
            r"{\kt20}Animated",
        ] {
            let mut document = imported_effect_fixture(raw, "");
            let before = document.clone();
            let original_export = document.export_text(SubtitleFormat::Ass).unwrap();
            assert!(original_export.contains(raw));
            assert!(
                document
                    .split_cue(1, 3000)
                    .unwrap_err()
                    .contains("Replace Imported Styling")
            );
            assert_eq!(document, before);
            assert!(document.set_cue_timing(1, 1500, 5000).is_err());
            assert_eq!(document, before);
            assert!(document.set_cue_timing(1, 1000, 5500).is_err());
            assert_eq!(document, before);
            assert_eq!(
                document.export_text(SubtitleFormat::Ass).unwrap(),
                original_export
            );
        }
    }
    #[test]
    fn constant_offsets_keep_animated_ass_effects_and_reject_invalid_offsets_atomically() {
        let raw = r"{\move(0,0,100,100,100,2000)\t(200,1000,\fscx150)\fad(100,200)}Animated";
        let mut document = imported_effect_fixture(raw, "");
        document.add_cue(6000, 7000, "Other cue").unwrap();
        let raw_before = document.cues[0].ass.clone();
        document.offset_cues(&[1], 250).unwrap();
        assert_eq!(
            (document.cues[0].start_ms, document.cues[0].end_ms),
            (1250, 5250)
        );
        assert_eq!(document.cues[0].ass, raw_before);
        assert_eq!(
            (document.cues[1].start_ms, document.cues[1].end_ms),
            (6000, 7000)
        );
        document.offset_all(1000).unwrap();
        assert_eq!(
            (document.cues[0].start_ms, document.cues[0].end_ms),
            (2250, 6250)
        );
        document.set_cue_timing(1, 3000, 7000).unwrap();
        assert_eq!(document.cues[0].ass, raw_before);
        assert!(
            document
                .export_text(SubtitleFormat::Ass)
                .unwrap()
                .contains(raw)
        );
        let before = document.clone();
        assert!(document.offset_all(-4000).is_err());
        assert_eq!(document, before);
    }
    #[test]
    fn legacy_ass_event_effects_cannot_be_silently_restarted_or_merged() {
        for effect in [
            "Banner;20;0;0",
            "Scroll up;0;400;20",
            "Custom timing effect",
        ] {
            let mut document = imported_effect_fixture("Animated", effect);
            let other = document.add_cue(5000, 6000, "Other cue").unwrap();
            let before = document.clone();
            assert!(document.split_cue(1, 3000).is_err());
            assert!(document.set_cue_timing(1, 1000, 4000).is_err());
            assert!(document.merge_cues(&[1, other]).is_err());
            assert_eq!(document, before);
            document.offset_all(1000).unwrap();
            assert!(
                document
                    .export_text(SubtitleFormat::Ass)
                    .unwrap()
                    .contains(effect)
            );
        }
    }
    #[test]
    fn explicit_restyling_allows_split_and_merge_without_retaining_animated_ass() {
        let raw = r"{\move(0,0,100,100)\k20}Animated";
        let mut document = imported_effect_fixture(raw, "Banner;20;0;0");
        document.replace_imported_styles = true;
        document.set_cue_timing(1, 1500, 4500).unwrap();
        let second = document.split_cue(1, 3000).unwrap();
        document.merge_cues(&[1, second]).unwrap();
        let output = document.export_text(SubtitleFormat::Ass).unwrap();
        assert!(!output.contains(r"\move"));
        assert!(!output.contains(r"\k20"));
        assert!(!output.contains("Banner;20;0;0"));
        assert!(output.contains("Animated"));
    }
    #[test]
    fn static_ass_and_literal_tag_mentions_are_not_mistaken_for_animation() {
        assert!(!ass_override_has_relative_timing(r"Literal \move(0,0,1,1)"));
        assert!(!ass_override_has_relative_timing(
            r"{\pos(100,200)\an8\i1\fnTimes New Roman}Static"
        ));
        assert!(!ass_override_has_relative_timing(
            r"{\time(100)}Unknown longer tag"
        ));
        let mut document = imported_effect_fixture(r"{\pos(100,200)\i1}Static", "");
        document.set_cue_timing(1, 1500, 4000).unwrap();
        let other = document.split_cue(1, 2500).unwrap();
        assert!(
            document
                .export_text(SubtitleFormat::Ass)
                .unwrap()
                .contains(r"{\pos(100,200)\i1}Static")
        );
        document.merge_cues(&[1, other]).unwrap();
    }
    #[test]
    fn srt_roundtrip_keeps_millisecond_timing_and_multiline_text() {
        let a = sample();
        let b = SubtitleDocument::import_text(
            &a.export_text(SubtitleFormat::Srt).unwrap(),
            SubtitleFormat::Srt,
        )
        .unwrap();
        assert_eq!(a.cues, b.cues);
    }
    #[test]
    fn malformed_and_negative_timestamps_are_rejected() {
        for t in [
            "-1:00:00.000",
            "00:60:00.000",
            "00:00:60.000",
            "00:00:00.0000",
            "00:00:00",
            "00:+1:00.000",
        ] {
            assert!(parse_timecode(t).is_err());
        }
        assert!(
            SubtitleDocument::import_text(
                "1\n00:00:02,000 --> 00:00:01,000\nNo\n",
                SubtitleFormat::Srt
            )
            .is_err()
        );
    }
    #[test]
    fn centisecond_rounding_is_consistent_and_collapsed_cues_are_rejected() {
        let mut d = SubtitleDocument::new();
        d.add_cue(1005, 2015, "Rounded").unwrap();
        let out = d.export_text(SubtitleFormat::Ass).unwrap();
        assert!(out.contains("0:00:01.01,0:00:02.02"));
        let b = SubtitleDocument::import_text(&out, SubtitleFormat::Ass).unwrap();
        assert_eq!(b.cues[0].start_ms, 1010);
        assert_eq!(b.cues[0].end_ms, 2020);
        d.cues[0].end_ms = 1006;
        assert!(d.export_text(SubtitleFormat::Ass).is_err());
        assert!(d.export_text(SubtitleFormat::Srt).is_ok());
    }
    #[test]
    fn import_size_and_timestamp_overflow_are_bounded() {
        assert!(
            SubtitleDocument::import_text(
                &" ".repeat(MAX_DOCUMENT_BYTES as usize + 1),
                SubtitleFormat::Srt
            )
            .is_err()
        );
        assert!(parse_timecode("9999999999999999999:00:00.000").is_err());
        let mut d = sample();
        d.cues[0].end_ms = u64::MAX;
        assert!(d.validate().is_err());
    }
    #[test]
    fn offsets_are_atomic_and_do_not_clamp_negative_times() {
        let mut d = sample();
        let before = d.clone();
        assert!(d.offset_all(-2000).is_err());
        assert_eq!(d, before);
        d.offset_all(250).unwrap();
        assert_eq!(d.cues[0].start_ms, 1373);
    }
    #[test]
    fn ass_roundtrip_preserves_styles_overrides_and_metadata() {
        let source = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Custom,Arial,30\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 2,0:00:01.23,0:00:03.45,Custom,Speaker,0,0,0,,{\\i1}Hello, world{\\i0}\\NNext line\nComment: 0,0:00:00.00,0:00:00.00,Custom,,0,0,0,,Keep this comment\n";
        let mut d = SubtitleDocument::import_text(source, SubtitleFormat::Ass).unwrap();
        assert_eq!(d.cues[0].text, "Hello, world\nNext line");
        d.offset_all(1000).unwrap();
        let out = d.export_text(SubtitleFormat::Ass).unwrap();
        assert!(out.contains("Style: Custom,Arial,30"));
        assert!(out.contains("2,0:00:02.23,0:00:04.45,Custom,Speaker"));
        assert!(out.contains("{\\i1}Hello, world{\\i0}\\NNext line"));
        assert!(out.contains("Keep this comment"));
        let again = SubtitleDocument::import_text(&out, SubtitleFormat::Ass).unwrap();
        assert_eq!(again.cues, d.cues);
    }
    #[test]
    fn style_replacement_is_explicit_and_uses_readable_defaults() {
        let mut d = sample();
        d.replace_imported_styles = true;
        let out = d.export_text(SubtitleFormat::Ass).unwrap();
        assert!(out.contains("&H005EDFFF"));
        assert!(out.contains("ScaledBorderAndShadow: yes"));
        assert!(out.contains(",3,1.5,2,96,96,54,1"));
        assert!(out.contains("; Language: en-GB"));
    }
    #[test]
    fn overlaps_and_reading_speed_warn_without_blocking() {
        let mut d = sample();
        d.add_cue(1200, 1300, "An intentionally fast overlapping subtitle.")
            .unwrap();
        let warnings = d.validate().unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.kind == SubtitleWarningKind::Overlap)
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.kind == SubtitleWarningKind::ReadingSpeed)
        );
    }
    #[test]
    fn cue_editing_supports_many_cues_split_merge_and_history() {
        let mut d = sample();
        for i in 0..20 {
            d.add_cue(10000 + i * 2000, 11500 + i * 2000, "Text")
                .unwrap();
        }
        let mut h = SubtitleHistory::default();
        h.checkpoint(&d);
        let next = d.split_cue(1, 2000).unwrap();
        assert_eq!(d.cues.len(), 23);
        let merged = d.merge_cues(&[1, next]).unwrap();
        assert_eq!(merged, 1);
        assert_eq!(d.cues.len(), 22);
        assert!(h.undo(&mut d));
        assert_eq!(d.cues[0].text, "First line\nSecond line");
        assert!(h.redo(&mut d));
        assert!(d.cues[0].text.lines().count() > 2);
    }
    #[test]
    fn unicode_utf16_import_and_invalid_utf8_are_explicit() {
        let text = "1\n00:00:01,000 --> 00:00:02,000\n日本語\n";
        let mut bytes = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_text(&bytes).unwrap(), text);
        assert!(decode_text(&[0x80, 0x81]).is_err());
    }
    fn generated_large_history_document() -> SubtitleDocument {
        let mut document = SubtitleDocument::new();
        document.add_cue(1000, 3000, "x".repeat(64 * 1024)).unwrap();
        document.cues[0].ass = Some(AssCueData {
            fields: BTreeMap::from([("style".into(), "Generated".into())]),
            raw_text: "r".repeat(64 * 1024),
            original_plain_text: "p".repeat(64 * 1024),
        });
        document.imported_ass = Some(AssSource {
            header: "h".repeat(64 * 1024),
            event_format: vec!["Start".into(), "End".into(), "Text".into()],
            extra_events: vec!["e".repeat(16 * 1024)],
            trailing_sections: "t".repeat(16 * 1024),
        });
        document
    }
    #[test]
    fn history_budget_accounts_for_ass_and_bounds_combined_undo_and_redo() {
        let mut document = generated_large_history_document();
        let cost = history_document_bytes(&document);
        assert!(
            cost > 288 * 1024,
            "Plain text, raw ASS, original plain text, headers and extra sections all count."
        );
        let mut history = SubtitleHistory::with_budget(100, usize::MAX);
        history.budget = history.overhead() + cost * 2;
        for _ in 0..12 {
            history.checkpoint(&document);
            document.cues[0].start_ms += 1;
            assert!(history.retained_bytes() <= history.budget);
        }
        assert_eq!(history.undo.len(), 2);
        assert!(history.memory_limited());
        let final_time = document.cues[0].start_ms;
        assert!(history.undo(&mut document));
        assert_eq!(document.cues[0].start_ms, final_time - 1);
        assert!(history.retained_bytes() <= history.budget);
        assert!(history.undo(&mut document));
        assert_eq!(document.cues[0].start_ms, final_time - 2);
        assert!(!history.can_undo());
        assert!(history.redo(&mut document));
        assert!(history.redo(&mut document));
        assert_eq!(document.cues[0].start_ms, final_time);
        assert!(history.retained_bytes() <= history.budget);
    }
    #[test]
    fn history_budget_branch_discards_redo_and_preserves_the_new_edit() {
        let mut document = generated_large_history_document();
        let mut history = SubtitleHistory::with_budget(4, usize::MAX);
        history.budget = history.overhead() + history_document_bytes(&document) * 3;
        for _ in 0..5 {
            history.checkpoint(&document);
            document.cues[0].start_ms += 1;
        }
        assert!(history.undo(&mut document));
        let branch_time = document.cues[0].start_ms;
        assert!(history.can_redo());
        history.checkpoint(&document);
        document.cues[0].start_ms += 20;
        assert!(!history.can_redo());
        assert!(history.undo(&mut document));
        assert_eq!(document.cues[0].start_ms, branch_time);
        assert!(history.redo(&mut document));
        assert_eq!(document.cues[0].start_ms, branch_time + 20);
        assert!(history.retained_bytes() <= history.budget);
    }
    #[test]
    fn oversized_history_snapshots_are_refused_without_changing_the_live_document() {
        let mut document = SubtitleDocument::new();
        document.add_cue(1000, 3000, "Small generated cue").unwrap();
        let mut history = SubtitleHistory::with_budget(3, 32 * 1024);
        history.checkpoint(&document);
        assert!(history.can_undo());
        document.cues[0].text = "x".repeat(64 * 1024);
        assert!(!history.undo(&mut document));
        assert_eq!(document.cues[0].text.len(), 64 * 1024);
        assert!(!history.can_undo() && !history.can_redo());
        assert!(history.memory_limited());
        history.checkpoint(&document);
        assert!(!history.can_undo());
        assert!(history.retained_bytes() <= history.budget);
        document.cues[0].text = "Small again".into();
        history.checkpoint(&document);
        document.cues[0].start_ms = 1100;
        assert!(history.undo(&mut document));
        assert_eq!(document.cues[0].start_ms, 1000);
        history.clear();
        assert!(!history.memory_limited());
    }
    #[test]
    fn normal_history_retains_the_hundred_step_limit_across_undo_and_redo() {
        let mut document = SubtitleDocument::new();
        document.add_cue(1000, 3000, "Generated").unwrap();
        let mut history = SubtitleHistory::default();
        for _ in 0..150 {
            history.checkpoint(&document);
            document.cues[0].start_ms += 1;
        }
        assert_eq!(history.undo.len(), 100);
        assert!(!history.memory_limited());
        for _ in 0..50 {
            assert!(history.undo(&mut document));
            assert_eq!(history.undo.len() + history.redo.len(), 100);
        }
        for _ in 0..50 {
            assert!(history.redo(&mut document));
        }
        assert_eq!(document.cues[0].start_ms, 1150);
        assert!(history.retained_bytes() <= HISTORY_BUDGET);
    }
    #[test]
    fn exports_never_clobber_and_drafts_recover_separately() {
        let root = folder();
        let export = root.join("fixture.srt");
        let d = sample();
        d.export_new(&export, SubtitleFormat::Srt).unwrap();
        assert!(d.export_new(&export, SubtitleFormat::Srt).is_err());
        assert_eq!(SubtitleDocument::import_path(&export).unwrap().cues, d.cues);
        let drafts = DraftStore::open_at(root.join("drafts")).unwrap();
        drafts.save("test-1", &d).unwrap();
        assert_eq!(drafts.load("test-1").unwrap(), d);
        let mut changed = d.clone();
        changed.title = "A recoverable draft".into();
        drafts.save("test-1", &changed).unwrap();
        assert_eq!(drafts.load("test-1").unwrap(), changed);
        assert_eq!(drafts.list().unwrap().len(), 1);
        assert!(drafts.save("../escape", &d).is_err());
        assert!(!drafts.save_checked("test-1", Some(&d), &d).unwrap());
        assert_eq!(drafts.load("test-1").unwrap(), changed);
        assert!(drafts.save_checked("test-1-conflict", None, &d).unwrap());
        assert_eq!(drafts.load("test-1-conflict").unwrap(), d);
        drafts.remove("test-1").unwrap();
        assert_eq!(drafts.load("test-1-conflict").unwrap(), d);
        drafts.remove("test-1-conflict").unwrap();
        assert!(drafts.list().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn bitmap_import_does_not_claim_to_edit_text() {
        assert!(
            SubtitleFormat::from_extension(Path::new("fixture.sup"))
                .unwrap_err()
                .contains("OCR")
        );
    }
    #[test]
    fn filter_escaping_handles_option_and_filtergraph_delimiters() {
        let filter =
            libass_filter(Path::new("C:/folder,with;special's/[x]/caption.ass"), None).unwrap();
        assert!(!filter.contains("C:/"));
        assert!(filter.contains("\\,"));
        assert!(filter.contains("\\;"));
        assert!(filter.contains("\\["));
        assert!(!filter.contains('\n'));
    }
    #[test]
    fn invalid_style_cannot_inject_ass_fields() {
        let mut d = sample();
        d.style.font_family = "Arial\nStyle: Bad".into();
        assert!(d.export_text(SubtitleFormat::Ass).is_err());
        d.style = SubtitleStyle::default();
        d.style.outline = f32::NAN;
        assert!(d.validate().is_err());
    }
}

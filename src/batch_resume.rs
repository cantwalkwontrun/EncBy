// Language: en-GB
//! Durable manual batches. Recovery records are separate from preferences and job cleanup.
use crate::model::{MediaItem, Settings};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "batch_recovery.rs"]
pub(crate) mod recovery;

type Result<T> = std::result::Result<T, String>;
// Keep worst-case per-result reservation, with a bounded capacity for large libraries.
// This is a serialised-byte ceiling, not an up-front memory allocation.
const LIMIT: u64 = 512 * 1024 * 1024;
const RESULT_LIMIT: usize = 128 * 1024;
const MAX_ITEMS: usize = 20_000;
const SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SourceStamp {
    pub bytes: u64,
    pub written: u64,
}
impl SourceStamp {
    pub fn read(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        (metadata.is_file() && metadata.file_attributes() & 0x400 == 0).then_some(Self {
            bytes: metadata.len(),
            written: metadata.last_write_time(),
        })
    }
    pub fn matches(&self, path: &Path) -> bool {
        Self::read(path).is_some_and(|now| now.bytes == self.bytes && now.written == self.written)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedBatch {
    // Older checkpoints never opted into using a previous output as a new input.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_export: bool,
    pub id: String,
    pub settings: Settings,
    pub items: Vec<MediaItem>,
    pub source_stamps: Vec<Option<SourceStamp>>,
    pub results: Vec<Value>,
    pub state: String,
    pub elapsed_millis: u64,
    pub generation: u64,
}
impl SavedBatch {
    pub fn is_explicit_export(&self) -> bool {
        self.explicit_export && !self.settings.replace_originals
    }
    pub(crate) fn display_name(&self) -> String {
        let source = Path::new(&self.settings.source);
        source
            .file_name()
            .unwrap_or(source.as_os_str())
            .to_string_lossy()
            .into_owned()
    }
    pub fn pending(&self) -> bool {
        self.state != "Complete"
    }
    pub fn paths(&self) -> Vec<PathBuf> {
        self.items.iter().map(|item| item.path.clone()).collect()
    }
    fn validate(&self) -> Result<()> {
        if !valid_id(&self.id)
            || self.items.is_empty()
            || self.items.len() > MAX_ITEMS
            || self.items.len() != self.source_stamps.len()
            || self.results.len() > self.items.len()
            || ![
                "Running",
                "Paused",
                "Stopped",
                "Needs Attention",
                "Complete",
            ]
            .contains(&self.state.as_str())
        {
            return Err(
                "The saved batch has an invalid identity, state or queue; it has been retained."
                    .into(),
            );
        }
        crate::backend::validate_processing_settings(&self.settings)?;
        let source = Path::new(&self.settings.source);
        let work = Path::new(&self.settings.work);
        if !ordinary_path(source)
            || !ordinary_path(work)
            || (!self.settings.replace_originals
                && !self.settings.output.is_empty()
                && !ordinary_path(Path::new(&self.settings.output)))
        {
            return Err("Saved batch locations must be absolute, ordinary paths.".into());
        }
        let root = crate::queue_selection::key(source);
        let prefix = root.clone() + "\\";
        let mut seen = BTreeSet::new();
        for item in &self.items {
            let key = crate::queue_selection::key(&item.path);
            if !ordinary_path(&item.path)
                || (key != root && !key.starts_with(&prefix))
                || !seen.insert(key)
            {
                return Err(
                    "The saved queue contains duplicate, invalid or unrelated locations.".into(),
                );
            }
        }
        Ok(())
    }
    pub fn remember_result(&mut self, value: &Value) {
        let Some(path) = value["SourcePath"].as_str().map(Path::new) else {
            return;
        };
        let key = crate::queue_selection::key(path);
        let Some(item) = self
            .items
            .iter()
            .find(|item| crate::queue_selection::key(&item.path) == key)
        else {
            return;
        };
        let mut value = value.clone();
        value["SourcePath"] = serde_json::json!(item.path);
        merge_result(&mut self.results, &value);
    }
}

/// Windows path spelling must not create duplicate or lost outcomes in a queue.
pub(crate) fn merge_result(rows: &mut Vec<Value>, value: &Value) {
    let Some(key) = value["SourcePath"]
        .as_str()
        .map(|path| crate::queue_selection::key(Path::new(path)))
    else {
        return;
    };
    rows.retain(|old| {
        old["SourcePath"]
            .as_str()
            .map(|path| crate::queue_selection::key(Path::new(path)))
            != Some(key.clone())
    });
    rows.push(value.clone());
}

/// The last record for each Windows path wins. Keep a stable vector order
/// for serialisation and update an existing slot without scanning prior rows.
pub(crate) struct ResultSlots(std::collections::BTreeMap<String, usize>);
impl ResultSlots {
    pub fn new(rows: &[Value]) -> Self {
        Self(
            rows.iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    row["SourcePath"]
                        .as_str()
                        .map(|path| (crate::queue_selection::key(Path::new(path)), index))
                })
                .collect(),
        )
    }
    pub fn put(&mut self, rows: &mut Vec<Value>, value: Value) {
        let Some(path) = value["SourcePath"].as_str() else {
            return;
        };
        let key = crate::queue_selection::key(Path::new(path));
        if let Some(&index) = self.0.get(&key) {
            rows[index] = value;
        } else {
            self.0.insert(key, rows.len());
            rows.push(value);
        }
    }
}

pub(crate) struct BatchResultSlots {
    source: std::collections::BTreeMap<String, PathBuf>,
    results: ResultSlots,
}
impl BatchResultSlots {
    pub fn new(batch: &SavedBatch) -> Self {
        Self {
            source: batch
                .items
                .iter()
                .map(|item| (crate::queue_selection::key(&item.path), item.path.clone()))
                .collect(),
            results: ResultSlots::new(&batch.results),
        }
    }
    pub fn put(&mut self, batch: &mut SavedBatch, row: &Value) {
        let Some(path) = row["SourcePath"].as_str() else {
            return;
        };
        if let Some(source) = self
            .source
            .get(&crate::queue_selection::key(Path::new(path)))
        {
            let mut row = row.clone();
            row["SourcePath"] = serde_json::json!(source);
            self.results.put(&mut batch.results, row);
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Envelope<T = SavedBatch> {
    language: String,
    schema_version: u32,
    checksum: String,
    batch: T,
}

// Version 1 hashed the producer's struct representation. Preserve the exact
// pre-0.19 field order when checking old records before applying new defaults.
// New records hash canonical raw JSON instead, so adding a defaulted field can
// no longer invalidate a previously saved queue. serde_json's float_roundtrip
// feature is required: FPS and duration values must retain their original bits
// when either checksum representation is parsed and serialised again.
struct LegacySettings<'a>(&'a Settings);
impl Serialize for LegacySettings<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Settings", 21)?;
        macro_rules! fields {($($field:ident),+)=>{$(state.serialize_field(stringify!($field),&self.0.$field)?;)+};}
        fields!(
            source,
            work,
            output,
            container,
            crf,
            preset,
            encoder,
            gpu_quality,
            gpu_preset,
            processing_mode,
            max_concurrent_files,
            reserve_gib,
            max_batch_gib,
            min_saving_percent,
            move_originals,
            replace_originals,
            open_when_done,
            include_efficient_codecs,
            max_height,
            max_frame_rate,
            excluded_paths
        );
        state.end()
    }
}
fn legacy_batch_bytes(batch: &SavedBatch) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct LegacyBatch<'a> {
        id: &'a str,
        settings: LegacySettings<'a>,
        items: &'a [MediaItem],
        source_stamps: &'a [Option<SourceStamp>],
        results: &'a [Value],
        state: &'a str,
        elapsed_millis: u64,
        generation: u64,
    }
    serde_json::to_vec(&LegacyBatch {
        id: &batch.id,
        settings: LegacySettings(&batch.settings),
        items: &batch.items,
        source_stamps: &batch.source_stamps,
        results: &batch.results,
        state: &batch.state,
        elapsed_millis: batch.elapsed_millis,
        generation: batch.generation,
    })
    .map_err(|error| error.to_string())
}

fn ordinary_path(path: &Path) -> bool {
    path.is_absolute()
        && !path.components().any(|part| {
            matches!(
                part,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
}
fn valid_id(id: &str) -> bool {
    id.len() == 41
        && id.as_bytes()[32] == b'-'
        && id
            .bytes()
            .enumerate()
            .all(|(index, b)| index == 32 || b.is_ascii_hexdigit())
}
fn digest(bytes: &[u8]) -> Result<String> {
    let mut reader = bytes;
    crate::backend::hash_reader(&mut reader, &AtomicBool::new(false), |_| {})
}
fn encode(batch: &SavedBatch) -> Result<Vec<u8>> {
    batch.validate()?;
    let value = serde_json::to_value(batch).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
    serde_json::to_vec(&Envelope {
        language: "en-GB".into(),
        schema_version: SCHEMA_VERSION,
        checksum: digest(&bytes)?,
        batch: value,
    })
    .map_err(|error| error.to_string())
}
const CORRUPT_CHECKPOINT: &str =
    "The saved batch is incomplete or corrupt; recovery data is retained.";

struct ParsedCheckpoint {
    envelope: Result<Envelope<Value>>,
    source_hint: Option<PathBuf>,
    future_schema: bool,
}

fn parse_checkpoint(bytes: &[u8]) -> ParsedCheckpoint {
    let envelope =
        serde_json::from_slice::<Envelope<Value>>(bytes).map_err(|_| CORRUPT_CHECKPOINT.to_owned());
    let source_hint = |batch: &Value| {
        let source = batch["settings"]["source"].as_str()?;
        let path = Path::new(source);
        (source.len() <= 32_767 && ordinary_path(path)).then(|| path.to_path_buf())
    };
    let (source_hint, future_schema) = match &envelope {
        Ok(value) => (
            source_hint(&value.batch),
            value.schema_version > SCHEMA_VERSION,
        ),
        Err(_) => {
            // Preserve hints and detect future schemas even when their envelopes
            // cannot be decoded by this version.
            let metadata = serde_json::from_slice::<Value>(bytes).unwrap_or_default();
            (
                source_hint(&metadata["Batch"]),
                metadata["SchemaVersion"]
                    .as_u64()
                    .is_some_and(|version| version > u64::from(SCHEMA_VERSION)),
            )
        }
    };
    ParsedCheckpoint {
        envelope,
        source_hint,
        future_schema,
    }
}

#[cfg(test)]
fn decode(bytes: &[u8]) -> Result<SavedBatch> {
    decode_envelope(serde_json::from_slice(bytes).map_err(|_| CORRUPT_CHECKPOINT)?)
}

fn decode_envelope(envelope: Envelope<Value>) -> Result<SavedBatch> {
    if envelope.language != "en-GB" || !(1..=SCHEMA_VERSION).contains(&envelope.schema_version) {
        return Err("The saved batch uses an unsupported version; it has been retained.".into());
    }
    if envelope.schema_version == SCHEMA_VERSION {
        let raw = serde_json::to_vec(&envelope.batch).map_err(|error| error.to_string())?;
        if digest(&raw)? != envelope.checksum {
            return Err("The saved batch failed its checksum; recovery data is retained.".into());
        }
    }
    let legacy_settings = envelope.schema_version == 1
        && envelope.batch["settings"]
            .as_object()
            .is_some_and(|settings| {
                !settings.contains_key("advanced_encoding")
                    && !settings.contains_key("output_scope")
            });
    let batch: SavedBatch =
        serde_json::from_value(envelope.batch).map_err(|_| CORRUPT_CHECKPOINT)?;
    if envelope.schema_version == 1 {
        let current = serde_json::to_vec(&batch).map_err(|error| error.to_string())?;
        if digest(&current)? != envelope.checksum
            && (!legacy_settings || digest(&legacy_batch_bytes(&batch)?)? != envelope.checksum)
        {
            return Err("The saved batch failed its checksum; recovery data is retained.".into());
        }
    }
    batch.validate()?;
    Ok(batch)
}
// Bounded completion tail. Atomic replacement avoids partially appended records.
const COMPLETION_LIMIT: u64 = 16 * 1024 * 1024;
fn completion_bytes(batch: &SavedBatch, results: &[Value], elapsed: u64) -> Result<Vec<u8>> {
    let data = serde_json::json!({"BatchId":batch.id,"Generation":batch.generation,"ElapsedMillis":elapsed,"Results":results});
    let checksum = digest(&serde_json::to_vec(&data).map_err(|error| error.to_string())?)?;
    serde_json::to_vec(
        &serde_json::json!({"Language":"en-GB","Version":1,"Checksum":checksum,"Data":data}),
    )
    .map_err(|error| error.to_string())
}
fn completion_data(id: &str, bytes: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| "The completion journal is unreadable; retained.")?;
    let data = &value["Data"];
    if value["Language"] != "en-GB"
        || value["Version"] != 1
        || data["BatchId"].as_str() != Some(id)
        || value["Checksum"].as_str()
            != Some(digest(&serde_json::to_vec(data).map_err(|error| error.to_string())?)?.as_str())
    {
        return Err("The completion journal failed validation; retained.".into());
    }
    Ok(data.clone())
}
fn journal_outcome(row: &Value) -> bool {
    crate::backend::terminal_batch_result(row)
        || (row["Status"] == "Failed" && row["InheritedReviewHold"] != true)
}

fn replay_completions(batch: &mut SavedBatch, bytes: &[u8]) -> Result<Vec<Value>> {
    let data = completion_data(&batch.id, bytes)?;
    let generation = data["Generation"]
        .as_u64()
        .ok_or("Invalid completion journal generation.")?;
    if generation > batch.generation {
        return Err("The completion journal requires a newer checkpoint; retained.".into());
    }
    if generation < batch.generation {
        return Ok(Vec::new());
    }
    let rows: Vec<Value> = serde_json::from_value(data["Results"].clone())
        .map_err(|_| "Invalid completion journal results.")?;
    if rows.len() > 64 {
        return Err("The completion journal exceeds its result limit.".into());
    }
    let mut indexed = BatchResultSlots::new(batch);
    for row in &rows {
        if !journal_outcome(row)
            || !row["SourcePath"].as_str().is_some_and(|path| {
                indexed
                    .source
                    .contains_key(&crate::queue_selection::key(Path::new(path)))
            })
            || serde_json::to_vec(row).map_or(true, |bytes| bytes.len() > RESULT_LIMIT)
        {
            return Err("A completion journal result has an invalid scope; retained.".into());
        }
        indexed.put(batch, row);
    }
    batch.elapsed_millis = batch.elapsed_millis.max(
        data["ElapsedMillis"]
            .as_u64()
            .ok_or("Invalid completion journal elapsed time.")?,
    );
    Ok(rows)
}
fn scan_cache_path() -> Result<PathBuf> {
    Ok(default_root()?
        .join("scan-cache")
        .join("queue-snapshot-en-GB.json"))
}
pub(crate) fn cache_scanned_queue(
    source: &str,
    items: &[MediaItem],
    stamps: &[Option<SourceStamp>],
) -> Result<()> {
    cache_scanned_queue_at(&scan_cache_path()?, source, items, stamps)
}
fn cache_scanned_queue_at(
    path: &Path,
    source: &str,
    items: &[MediaItem],
    stamps: &[Option<SourceStamp>],
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    if items.len() > MAX_ITEMS || items.len() != stamps.len() {
        return Err("The scanned queue exceeds the saved-batch limits.".into());
    }
    let data = serde_json::json!({"Source":source,"Items":items,"SourceStamps":stamps});
    let checksum = digest(&serde_json::to_vec(&data).map_err(|error| error.to_string())?)?;
    let bytes = serde_json::to_vec(
        &serde_json::json!({"Language":"en-GB","Version":1,"Checksum":checksum,"Data":data}),
    )
    .map_err(|error| error.to_string())?;
    crate::preferences::save_document_bytes(path, &bytes, LIMIT, |existing| {
        if let Some(old) = crate::preferences::read_document_bytes(existing, LIMIT)? {
            let value: Value = serde_json::from_slice(&old)
                .map_err(|_| "An existing scan snapshot is unreadable; retained.")?;
            if value["Language"] != "en-GB" || value["Version"] != 1 {
                return Err(
                    "An existing scan snapshot uses an unsupported format; retained.".into(),
                );
            }
        }
        Ok(())
    })
}
type ScannedStamps = (Vec<Option<SourceStamp>>, Vec<u8>);
pub(crate) fn scanned_stamps(source: &str, items: &[MediaItem]) -> Result<Option<ScannedStamps>> {
    scanned_stamps_at(&scan_cache_path()?, source, items)
}
fn scanned_stamps_at(
    path: &Path,
    source: &str,
    items: &[MediaItem],
) -> Result<Option<ScannedStamps>> {
    let Some(bytes) = crate::preferences::read_document_bytes(path, LIMIT)? else {
        return Ok(None);
    };
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| "The scanned queue snapshot is unreadable; retained.")?;
    if value["Language"] != "en-GB" || value["Version"] != 1 {
        return Ok(None);
    }
    let data = &value["Data"];
    let raw = serde_json::to_vec(data).map_err(|error| error.to_string())?;
    if value["Checksum"].as_str() != Some(digest(&raw)?.as_str()) {
        return Err("The scanned queue snapshot failed its checksum; retained.".into());
    }
    if data["Source"]
        .as_str()
        .map(|value| crate::queue_selection::key(Path::new(value)))
        != Some(crate::queue_selection::key(Path::new(source)))
    {
        return Ok(None);
    }
    let scanned: Vec<MediaItem> =
        serde_json::from_value(data["Items"].clone()).map_err(|error| error.to_string())?;
    let stamps: Vec<Option<SourceStamp>> =
        serde_json::from_value(data["SourceStamps"].clone()).map_err(|error| error.to_string())?;
    if scanned.len() > MAX_ITEMS || scanned.len() != stamps.len() {
        return Err("The scanned queue snapshot has an invalid scope; retained.".into());
    }
    let by_path: std::collections::BTreeMap<_, _> = scanned
        .iter()
        .enumerate()
        .map(|(index, item)| (crate::queue_selection::key(&item.path), index))
        .collect();
    let mut selected = Vec::new();
    for item in items {
        let Some(&index) = by_path.get(&crate::queue_selection::key(&item.path)) else {
            return Ok(None);
        };
        if scanned[index].size_bytes != item.size_bytes {
            return Ok(None);
        }
        selected.push(stamps[index].clone());
    }
    Ok(Some((selected, bytes)))
}
pub(crate) fn consume_scan_snapshot(bytes: &[u8]) -> Result<()> {
    crate::preferences::remove_document_matching(&scan_cache_path()?, bytes, LIMIT)
}

fn default_root() -> Result<PathBuf> {
    let base = std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join(crate::APP_NAME))
        })
        .ok_or("Local application storage is unavailable; batch recovery cannot be saved.")?;
    Ok(base.join("batches"))
}
#[derive(Clone, Debug)]
pub struct BatchLoadIssue {
    pub reason: String,
    // Unverified metadata is useful only for deciding when to show a notice.
    // Recovery always reopens and fully validates the checkpoint independently.
    source_hints: Vec<PathBuf>,
}
impl BatchLoadIssue {
    fn new(reason: String, source_hints: Vec<PathBuf>) -> Self {
        Self {
            reason,
            source_hints,
        }
    }
}
struct LoadedCheckpoint {
    batch: SavedBatch,
    completion_tail: Vec<Value>,
    journal_bytes: Option<Vec<u8>>,
}

fn read_at(root: &Path, id: &str) -> Result<SavedBatch> {
    read_at_with_issue(root, id)
        .map(|record| record.batch)
        .map_err(|issue| issue.reason)
}
fn read_at_with_issue(
    root: &Path,
    id: &str,
) -> std::result::Result<LoadedCheckpoint, BatchLoadIssue> {
    if !valid_id(id) {
        return Err(BatchLoadIssue::new(
            "The saved batch identity is invalid.".into(),
            Vec::new(),
        ));
    }
    let mut valid = Vec::new();
    let mut error = None;
    let mut source_hints: Vec<PathBuf> = Vec::new();
    for name in ["checkpoint-a.json", "checkpoint-b.json"] {
        match crate::preferences::read_document_bytes(&root.join(id).join(name), LIMIT) {
            Ok(Some(bytes)) => {
                let parsed = parse_checkpoint(&bytes);
                if let Some(path) = parsed.source_hint {
                    let key = crate::queue_selection::key(&path);
                    if !source_hints
                        .iter()
                        .any(|old| crate::queue_selection::key(old) == key)
                    {
                        source_hints.push(path);
                    }
                }
                // A newer schema must never fall back to an older, writable record.
                if parsed.future_schema {
                    return Err(BatchLoadIssue::new(
                        "The saved batch requires a newer app version; it has been retained."
                            .into(),
                        source_hints,
                    ));
                }
                match parsed.envelope.and_then(decode_envelope) {
                    Ok(batch) if batch.id == id => valid.push(batch),
                    Ok(_) => {
                        error = Some(
                            "The saved batch identity differs from its storage location.".into(),
                        )
                    }
                    Err(reason) => error = Some(reason),
                }
            }
            Ok(None) => {}
            Err(reason) => error = Some(reason),
        }
    }
    let mut batch = valid
        .into_iter()
        .max_by_key(|batch| batch.generation)
        .ok_or_else(|| {
            BatchLoadIssue::new(
                error.unwrap_or(
                    "The saved batch record is missing; recovery data is retained.".into(),
                ),
                source_hints.clone(),
            )
        })?;
    let journal = crate::preferences::read_document_bytes(
        &root.join(id).join("completion-log.json"),
        COMPLETION_LIMIT,
    )
    .map_err(|reason| BatchLoadIssue::new(reason, source_hints.clone()))?;
    let completion_tail = match journal.as_deref() {
        Some(bytes) => replay_completions(&mut batch, bytes)
            .map_err(|reason| BatchLoadIssue::new(reason, source_hints))?,
        None => Vec::new(),
    };
    recovery::replay(&mut batch);
    Ok(LoadedCheckpoint {
        batch,
        completion_tail,
        journal_bytes: journal,
    })
}
#[derive(Debug)]
pub struct LoadedBatches {
    pub batches: Vec<SavedBatch>,
    pub warning: Option<String>,
    pub issues: Vec<BatchLoadIssue>,
}
impl LoadedBatches {
    /// Notification only: a matching hint never approves a record for recovery.
    /// No source file, folder or network location is inspected here.
    pub fn warning_for_source(&self, source: &Path) -> Option<String> {
        if !ordinary_path(source) {
            return None;
        }
        let selected = crate::queue_selection::key(source);
        let selected_prefix = selected.clone() + "\\";
        let count = self
            .issues
            .iter()
            .filter(|issue| {
                issue.source_hints.iter().any(|hint| {
                    let hint = crate::queue_selection::key(hint);
                    hint == selected
                        || hint.starts_with(&selected_prefix)
                        || selected.starts_with(&(hint + "\\"))
                })
            })
            .count();
        match count {
            0=>None,
            1=>Some("1 saved batch record associated with this source could not be loaded. Its recovery data is retained; other saved batches remain available.".into()),
            _=>Some(format!("{count} saved batch records associated with this source could not be loaded. Their recovery data is retained; other saved batches remain available.")),
        }
    }
}
#[cfg(test)]
pub(crate) fn loaded_issue_for_test(source: Option<&Path>) -> LoadedBatches {
    LoadedBatches {
        batches: Vec::new(),
        warning: Some("A saved batch could not be loaded.".into()),
        issues: vec![BatchLoadIssue::new(
            "The saved batch failed its checksum; recovery data is retained.".into(),
            source.into_iter().map(Path::to_path_buf).collect(),
        )],
    }
}
pub fn pending() -> Result<LoadedBatches> {
    load_pending_at(&default_root()?)
}
pub(crate) fn saved(id: &str) -> Result<SavedBatch> {
    let root = default_root()?;
    if valid_id(id) && metadata_path_absent(&root.join(id))? {
        return read_at(&root.join("finished"), id);
    }
    read_at(&root, id)
}
#[cfg(test)]
fn pending_at(root: &Path) -> Result<Vec<SavedBatch>> {
    Ok(load_pending_at(root)?.batches)
}
fn load_pending_at(root: &Path) -> Result<LoadedBatches> {
    load_pending_with(root, |_| {})
}
fn load_pending_with(root: &Path, mut finished: impl FnMut(&SavedBatch)) -> Result<LoadedBatches> {
    let Some(_pins) = crate::preferences::pin_directories(root, false)? else {
        return Ok(LoadedBatches {
            batches: Vec::new(),
            warning: None,
            issues: Vec::new(),
        });
    };
    let mut records = Vec::new();
    let mut issues = Vec::new();
    for entry in fs::read_dir(root).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let id = entry.file_name().to_string_lossy().into_owned();
        if valid_id(&id) {
            match read_at_with_issue(root, &id) {
                Ok(record) if record.batch.pending() => records.push(record.batch),
                Ok(record) => finished(&record.batch),
                Err(issue) => issues.push(issue),
            }
            if records.len() + issues.len() > 10_000 {
                return Err(
                    "Too many pending or unreadable saved batches; recovery data is retained."
                        .into(),
                );
            }
        }
    }
    let damaged = issues.len();
    records.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(LoadedBatches{batches:records,warning:(damaged>0).then(||format!("{damaged} saved batch record(s) could not be loaded. Their recovery data is retained; other saved batches remain available.")),issues})
}

/// Hide a saved queue reversibly. Only its recovery metadata is archived;
/// source media, processing output and job storage are never opened or changed.
pub fn clear_saved_batch(expected: &SavedBatch) -> Result<()> {
    let root = default_root()?;
    clear_saved_batch_matching_at(&root, expected)
}
fn clear_saved_batch_matching_at(root: &Path, expected: &SavedBatch) -> Result<()> {
    let (_pins, _owner) = Lease::claim(root)?;
    move_batch_metadata(root,&expected.id,"cleared",true,|actual| {
        if actual.generation != expected.generation || actual.elapsed_millis != expected.elapsed_millis || actual.results != expected.results {
            Err("This saved batch changed before it could be cleared. Its recovery records were retained. Reopen the app to review the latest saved batch.".into())
        } else { Ok(()) }
    }, |_|Ok(())).map(|_|())
}
#[cfg(test)]
fn clear_saved_batch_at(root: &Path, id: &str) -> Result<()> {
    move_saved_batch_at(root, id, true, |_| Ok(())).map(|_| ())
}
#[cfg(test)]
fn restore_cleared_batch_at(root: &Path, id: &str) -> Result<SavedBatch> {
    move_saved_batch_at(root, id, false, |_| Ok(()))
}

fn open_batch_directory(path: &Path) -> Result<File> {
    // DELETE access permits renaming this exact directory through its handle.
    // Denying write/delete sharing prevents reparse changes or replacement.
    let file = OpenOptions::new()
        .access_mode(0x0001_0000)
        .share_mode(1)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(path)
        .map_err(|error| format!("Protect saved batch metadata directory: {error}"))?;
    check_batch_directory(&file)?;
    Ok(file)
}
fn check_batch_directory(file: &File) -> Result<()> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("Inspect saved batch metadata directory: {error}"))?;
    if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
        return Err(
            "Saved batch metadata must be an ordinary directory without links or junctions.".into(),
        );
    }
    Ok(())
}
type CheckpointSnapshot = Vec<(&'static str, Vec<u8>)>;
fn checkpoint_snapshot(folder: &Path) -> Result<CheckpointSnapshot> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(folder)
        .map_err(|error| format!("Read saved batch metadata directory: {error}"))?
    {
        let entry = entry.map_err(|error| format!("Read saved batch metadata entry: {error}"))?;
        let name = entry.file_name();
        if ![
            "checkpoint-a.json",
            "checkpoint-b.json",
            "completion-log.json",
        ]
        .iter()
        .any(|known| name == *known)
            || !names.insert(name)
        {
            return Err("The saved batch directory contains unrecognised entries; all contents were retained.".into());
        }
    }
    if names.is_empty() {
        return Err("The saved batch metadata is missing; recovery data is retained.".into());
    }
    let mut snapshot = Vec::new();
    for name in [
        "checkpoint-a.json",
        "checkpoint-b.json",
        "completion-log.json",
    ] {
        if !names.contains(std::ffi::OsStr::new(name)) {
            continue;
        }
        // The caller holds this exact directory and all its ancestors. Keep
        // each bounded checkpoint read protected against writes and deletion.
        let mut file = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(0x0020_0000)
            .open(folder.join(name))
            .map_err(|error| format!("Protect saved batch checkpoint: {error}"))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("Inspect saved batch checkpoint: {error}"))?;
        if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 || metadata.len() > LIMIT
        {
            return Err("The saved batch checkpoint is linked, is not an ordinary file or exceeds its size limit.".into());
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("Read saved batch checkpoint: {error}"))?;
        if bytes.len() as u64 > LIMIT {
            return Err("The saved batch checkpoint exceeds its size limit.".into());
        }
        snapshot.push((name, bytes));
    }
    Ok(snapshot)
}
fn batch_from_snapshot(id: &str, snapshot: &CheckpointSnapshot) -> Result<SavedBatch> {
    let mut valid = Vec::new();
    let mut error = None;
    for (name, bytes) in snapshot {
        if *name == "completion-log.json" {
            continue;
        }
        let parsed = parse_checkpoint(bytes);
        if parsed.future_schema {
            return Err(
                "The saved batch requires a newer app version; it has been retained.".into(),
            );
        }
        match parsed.envelope.and_then(decode_envelope) {
            Ok(batch) if batch.id == id => valid.push(batch),
            Ok(_) => {
                error = Some("The saved batch identity differs from its storage location.".into())
            }
            Err(reason) => error = Some(reason),
        }
    }
    let mut batch = valid
        .into_iter()
        .max_by_key(|batch| batch.generation)
        .ok_or_else(|| {
            error
                .unwrap_or("The saved batch metadata is missing; recovery data is retained.".into())
        })?;
    if let Some((_, bytes)) = snapshot
        .iter()
        .find(|(name, _)| *name == "completion-log.json")
    {
        replay_completions(&mut batch, bytes)?;
    }
    recovery::replay(&mut batch);
    Ok(batch)
}
fn rename_batch_directory(file: &File, target: &Path) -> Result<()> {
    #[repr(C)]
    struct RenameInformation {
        replace: u32,
        root: isize,
        name_bytes: u32,
        name: [u16; 1],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileInformationByHandle(
            file: isize,
            class: u32,
            information: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    check_batch_directory(file)?;
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    if !ordinary_path(target) || name.contains(&0) || name.len() > 32_767 {
        return Err("The saved batch metadata target is invalid or too long.".into());
    }
    let bytes = name.len() * 2;
    let size = (std::mem::offset_of!(RenameInformation, name) + bytes + 2)
        .max(std::mem::size_of::<RenameInformation>());
    let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    let information = storage.as_mut_ptr().cast::<RenameInformation>();
    unsafe {
        // ReplaceIfExists and RootDirectory stay zero. An occupied target is
        // never overwritten, including one created after the earlier check.
        (*information).name_bytes = bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*information).name).cast::<u16>(),
            name.len(),
        );
        if SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            3,
            information.cast(),
            size as u32,
        ) == 0
        {
            return Err(format!(
                "Move saved batch metadata without replacing existing contents: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}
fn metadata_path_absent(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!("Inspect saved batch metadata location: {error}")),
    }
}
#[cfg(test)]
fn move_saved_batch_at(
    root: &Path,
    id: &str,
    clear: bool,
    after_move: impl FnOnce(&Path) -> Result<()>,
) -> Result<SavedBatch> {
    move_saved_batch_checked(root, id, clear, None, after_move)
}
#[cfg(test)]
fn move_saved_batch_checked(
    root: &Path,
    id: &str,
    clear: bool,
    expected_generation: Option<u64>,
    after_move: impl FnOnce(&Path) -> Result<()>,
) -> Result<SavedBatch> {
    let (_pins, _owner) = Lease::claim(root)?;
    move_batch_metadata(
        root,
        id,
        "cleared",
        clear,
        |batch| {
            if expected_generation.is_some_and(|generation| generation != batch.generation) {
                return Err("This saved batch changed before it could be cleared. Its recovery records were retained.".into());
            }
            Ok(())
        },
        after_move,
    )
}
fn move_batch_metadata(
    root: &Path,
    id: &str,
    archive_name: &str,
    clear: bool,
    check: impl FnOnce(&SavedBatch) -> Result<()>,
    after_move: impl FnOnce(&Path) -> Result<()>,
) -> Result<SavedBatch> {
    if !valid_id(id) {
        return Err("The saved batch identity is invalid.".into());
    }
    let archive = root.join(archive_name);
    let archive_pins = if clear {
        None
    } else {
        Some(
            crate::preferences::pin_directories(&archive, false)?
                .ok_or("There is no cleared saved batch to restore.")?,
        )
    };
    let source = if clear {
        root.join(id)
    } else {
        archive.join(id)
    };
    let target = if clear {
        archive.join(id)
    } else {
        root.join(id)
    };
    let directory = open_batch_directory(&source)?;
    let snapshot = checkpoint_snapshot(&source)?;
    let batch = batch_from_snapshot(id, &snapshot)?;
    check(&batch)?;
    let _archive_pins = if clear {
        crate::preferences::pin_directories(&archive, true)?
    } else {
        archive_pins
    };
    if !metadata_path_absent(&target)? {
        return Err("The saved batch metadata destination is already occupied; existing contents were retained.".into());
    }
    rename_batch_directory(&directory, &target)?;
    let verified = (|| -> Result<()> {
        after_move(&target)?;
        check_batch_directory(&directory)?;
        if !metadata_path_absent(&source)? || checkpoint_snapshot(&target)? != snapshot {
            return Err(
                "The saved batch metadata move did not pass exact readback verification.".into(),
            );
        }
        Ok(())
    })();
    if let Err(error) = verified {
        let rolled_back = rename_batch_directory(&directory, &source).and_then(|_| {
            if !metadata_path_absent(&target)? || checkpoint_snapshot(&source)? != snapshot {
                return Err("Metadata rollback could not be verified.".into());
            }
            Ok(())
        });
        return Err(if rolled_back.is_ok() {
            format!("{error} The original metadata location was restored.")
        } else {
            format!(
                "{error} Metadata was retained at its last location for recovery; no existing destination was replaced."
            )
        });
    }
    Ok(batch)
}

fn ensure_capacity(batch: &SavedBatch) -> Result<()> {
    let mut queue = batch.clone();
    queue.results.clear();
    let initial = encode(&queue)?.len() as u64;
    let reserved = (batch.items.len() as u64).saturating_mul(RESULT_LIMIT as u64 + 1024);
    if initial.saturating_add(reserved).saturating_add(4096) > LIMIT {
        return Err("This queue would exceed the 512 MiB recovery-metadata safety limit. Select fewer videos and process separate batches. This is not a free-disk-space error. Existing saved progress is retained.".into());
    }
    Ok(())
}

pub struct Lease {
    pub batch: SavedBatch,
    root: PathBuf,
    _pins: Vec<File>,
    _owner: File,
    base_elapsed: u64,
    started: Instant,
    last_saved: Instant,
    completion_tail: Vec<Value>,
    journal_bytes: Option<Vec<u8>>,
    source_keys: BTreeSet<String>,
}
impl Lease {
    pub fn pending_and_archive_history(
        &self,
        mut warn: impl FnMut(String),
    ) -> Result<LoadedBatches> {
        // Do not rename directories while enumerating them: a filesystem is
        // allowed to skip another entry after the directory list changes.
        let mut formerly_finished = Vec::new();
        let pending =
            load_pending_with(&self.root, |batch| formerly_finished.push(batch.id.clone()))?;
        for id in formerly_finished {
            if let Err(error) = self.archive_finished(&id) {
                warn(error);
            }
        }
        Ok(pending)
    }
    pub fn archive_finished(&self, id: &str) -> Result<()> {
        move_batch_metadata(
            &self.root,
            id,
            "finished",
            true,
            |batch| {
                if batch.pending() {
                    return Err(
                        "The batch is not complete; its recovery records were not archived.".into(),
                    );
                }
                Ok(())
            },
            |_| Ok(()),
        )
        .map(|_| ())
    }
    fn claim(root: &Path) -> Result<(Vec<File>, File)> {
        let pins = crate::preferences::pin_directories(root, true)?
            .ok_or("Batch storage is unavailable.")?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(0x0020_0000)
            .open(root.join("owner.lock"))
            .map_err(|_| {
                "Another application instance owns batch recovery. Wait for that worker to finish."
            })?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0 {
            return Err("The batch ownership record cannot be a link or directory.".into());
        }
        Ok((pins, file))
    }
    pub fn begin(settings: Settings, items: Vec<MediaItem>) -> Result<Self> {
        Self::begin_at(&default_root()?, settings, items)
    }
    fn begin_at(root: &Path, settings: Settings, items: Vec<MediaItem>) -> Result<Self> {
        let started = Instant::now();
        let (pins, owner) = Self::claim(root)?;
        let id = format!(
            "{:032x}-{:08x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|error| error.to_string())?
                .as_nanos(),
            std::process::id()
        );
        // Commit the exact queue before network metadata checks can block or be interrupted.
        let source_stamps = vec![None; items.len()];
        let batch = SavedBatch {
            explicit_export: !settings.replace_originals,
            id,
            settings,
            items,
            source_stamps,
            results: Vec::new(),
            state: "Running".into(),
            elapsed_millis: 0,
            generation: 0,
        };
        batch.validate()?;
        ensure_capacity(&batch)?;
        fs::create_dir(root.join(&batch.id))
            .map_err(|error| format!("Reserve a new saved batch: {error}"))?;
        let source_keys = batch
            .items
            .iter()
            .map(|item| crate::queue_selection::key(&item.path))
            .collect();
        let now = Instant::now();
        let mut lease = Self {
            batch,
            root: root.into(),
            _pins: pins,
            _owner: owner,
            base_elapsed: 0,
            started,
            last_saved: now,
            completion_tail: Vec::new(),
            journal_bytes: None,
            source_keys,
        };
        // Both slots contain the exact new queue before any media operation is admitted.
        lease.save("Running")?;
        lease.save("Running")?;
        Ok(lease)
    }
    pub fn resume(id: &str) -> Result<Self> {
        Self::resume_at(&default_root()?, id)
    }
    fn resume_at(root: &Path, id: &str) -> Result<Self> {
        let (pins, owner) = Self::claim(root)?;
        let LoadedCheckpoint {
            batch,
            completion_tail,
            journal_bytes,
        } = read_at_with_issue(root, id).map_err(|issue| issue.reason)?;
        if !batch.pending() {
            return Err("This saved batch has already finished.".into());
        }
        ensure_capacity(&batch)?;
        let now = Instant::now();
        let base_elapsed = batch.elapsed_millis;
        let source_keys = batch
            .items
            .iter()
            .map(|item| crate::queue_selection::key(&item.path))
            .collect();
        Ok(Self {
            batch,
            root: root.into(),
            _pins: pins,
            _owner: owner,
            base_elapsed,
            started: now,
            last_saved: now,
            completion_tail,
            journal_bytes,
            source_keys,
        })
    }
    pub fn save(&mut self, state: &str) -> Result<()> {
        if self
            .batch
            .results
            .iter()
            .any(|row| serde_json::to_vec(row).map_or(true, |bytes| bytes.len() > RESULT_LIMIT))
        {
            return Err("A recovery result exceeds the supported detail size. Progress and media are retained; review the run diagnostics.".into());
        }
        let mut next = self.batch.clone();
        next.state = state.into();
        next.generation = next
            .generation
            .checked_add(1)
            .ok_or("The recovery generation is exhausted.")?;
        next.elapsed_millis = self
            .base_elapsed
            .saturating_add(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        let name = if next.generation.is_multiple_of(2) {
            "checkpoint-a.json"
        } else {
            "checkpoint-b.json"
        };
        let bytes = encode(&next)?;
        let write_checkpoint = |name| {
            crate::preferences::save_document_bytes(
                &self.root.join(&next.id).join(name),
                &bytes,
                LIMIT,
                |path| {
                    if let Some(bytes) = crate::preferences::read_document_bytes(path, LIMIT)?
                        && serde_json::from_slice::<Value>(&bytes)
                            .ok()
                            .and_then(|value| value["SchemaVersion"].as_u64())
                            .is_some_and(|version| version > u64::from(SCHEMA_VERSION))
                    {
                        return Err("A newer recovery record cannot be overwritten.".into());
                    }
                    Ok(())
                },
            )
        };
        let journal = self.root.join(&next.id).join("completion-log.json");
        // Do not supersede a log that changed since this lease validated it.
        if let Some(expected) = &self.journal_bytes
            && crate::preferences::read_document_bytes(&journal, COMPLETION_LIMIT)?.as_ref()
                != Some(expected)
        {
            return Err("The completion journal changed. Its contents were retained.".into());
        }
        write_checkpoint(name)?;
        // After a crash between writes a valid older log may still be present.
        // Repair both slots before consuming it, even if replay was unnecessary.
        if let Some(expected) = &self.journal_bytes {
            let other = if name == "checkpoint-a.json" {
                "checkpoint-b.json"
            } else {
                "checkpoint-a.json"
            };
            write_checkpoint(other)?;
            // Compare and delete through a single protected handle. A sharing
            // violation is safe to retry on the next save after both writes.
            if crate::preferences::remove_document_matching(&journal, expected, COMPLETION_LIMIT)
                .is_ok()
            {
                self.journal_bytes = None;
            } else if crate::preferences::read_document_bytes(&journal, COMPLETION_LIMIT)?.as_ref()
                != Some(expected)
            {
                return Err(
                    "The completion journal changed during checkpointing. Review the saved batch."
                        .into(),
                );
            }
        }
        self.batch = next;
        self.completion_tail.clear();
        self.last_saved = Instant::now();
        Ok(())
    }
    pub fn save_completion(&mut self, value: &Value) -> Result<()> {
        if !journal_outcome(value) {
            return Err("Only finished or held results can be journalled.".into());
        }
        if self.completion_tail.len() >= 64 {
            let state = self.batch.state.clone();
            self.save(&state)?;
        }
        let mut tail = self.completion_tail.clone();
        merge_result(&mut tail, value);
        let selected = value["SourcePath"].as_str().is_some_and(|path| {
            self.source_keys
                .contains(&crate::queue_selection::key(Path::new(path)))
        });
        if !selected || serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > RESULT_LIMIT) {
            return Err(
                "The completion result is outside the saved queue or exceeds its limit.".into(),
            );
        }
        let elapsed = self
            .base_elapsed
            .saturating_add(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        let bytes = completion_bytes(&self.batch, &tail, elapsed)?;
        crate::preferences::save_document_bytes(
            &self.root.join(&self.batch.id).join("completion-log.json"),
            &bytes,
            COMPLETION_LIMIT,
            |path| {
                // Only replace the exact log created or verified by this lease.
                if crate::preferences::read_document_bytes(path, COMPLETION_LIMIT)?
                    != self.journal_bytes
                {
                    return Err(
                        "The completion journal changed. Its contents were retained.".into(),
                    );
                }
                Ok(())
            },
        )?;
        self.journal_bytes = Some(bytes);
        self.completion_tail = tail;
        self.batch.elapsed_millis = elapsed;
        Ok(())
    }
    pub fn tick(&mut self) -> Result<()> {
        if self.last_saved.elapsed() >= Duration::from_secs(30) {
            let state = self.batch.state.clone();
            self.save(&state)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrated_batch_resumes_with_its_completion_journal_and_storage_paths() {
        let root = TestRoot::new();
        let old = root.0.join("VideoCompression/batches");
        fs::create_dir_all(&old).unwrap();
        let mut items = root.items();
        items.push(MediaItem {
            path: root.0.join("source/two.mkv"),
            ..Default::default()
        });
        let mut lease = Lease::begin_at(&old, root.settings(), items).unwrap();
        let row = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&row);
        lease.save_completion(&row).unwrap();
        let id = lease.batch.id.clone();
        drop(lease);
        let original = serde_json::to_value(read_at(&old, &id).unwrap()).unwrap();

        assert!(!crate::profile::publish(&root.0, || Ok(false)).unwrap());
        let new = root.0.join(crate::APP_NAME).join("batches");
        assert_eq!(pending_at(&new).unwrap().len(), 1);
        let mut resumed = Lease::resume_at(&new, &id).unwrap();
        assert_eq!(serde_json::to_value(&resumed.batch).unwrap(), original);
        assert_eq!(resumed.batch.results.len(), 1);
        assert_eq!(resumed.batch.items.len(), 2);
        resumed.save("Stopped").unwrap();
        assert_eq!(
            serde_json::to_value(read_at(&old, &id).unwrap()).unwrap(),
            original
        );
    }

    #[test]
    fn completion_journal_recovers_without_rewriting_the_queue() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let folder = root.0.join(&lease.batch.id);
        let before = [
            fs::read(folder.join("checkpoint-a.json")).unwrap(),
            fs::read(folder.join("checkpoint-b.json")).unwrap(),
        ];
        let row = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&row);
        lease.save_completion(&row).unwrap();
        assert_eq!(
            before[0],
            fs::read(folder.join("checkpoint-a.json")).unwrap()
        );
        assert_eq!(
            before[1],
            fs::read(folder.join("checkpoint-b.json")).unwrap()
        );
        let id = lease.batch.id.clone();
        drop(lease);
        let mut resumed = Lease::resume_at(&root.0, &id).unwrap();
        assert_eq!(resumed.batch.results.len(), 1);
        resumed.save("Stopped").unwrap();
        assert!(!folder.join("completion-log.json").exists());
        drop(resumed);
        fs::write(folder.join("checkpoint-a.json"), b"{torn").unwrap();
        assert_eq!(read_at(&root.0, &id).unwrap().results.len(), 1);
    }
    #[test]
    fn interrupted_checkpoint_keeps_journal_until_both_slots_are_written() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let row = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&row);
        lease.save_completion(&row).unwrap();
        let id = lease.batch.id.clone();
        let folder = root.0.join(&id);
        let journal = folder.join("completion-log.json");
        let original = fs::read(&journal).unwrap();
        for blocked in ["checkpoint-b.json", "checkpoint-a.json"] {
            let guard = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(folder.join(blocked))
                .unwrap();
            assert!(lease.save("Stopped").is_err());
            assert_eq!(fs::read(&journal).unwrap(), original);
            drop(guard);
        }
        drop(lease);
        let mut resumed = Lease::resume_at(&root.0, &id).unwrap();
        assert_eq!(resumed.batch.results, vec![row.clone()]);
        resumed.save("Stopped").unwrap();
        assert!(!journal.exists());
        for slot in ["checkpoint-a.json", "checkpoint-b.json"] {
            assert_eq!(
                decode(&fs::read(folder.join(slot)).unwrap())
                    .unwrap()
                    .results,
                vec![row.clone()]
            );
        }
    }
    #[test]
    fn changed_log_is_neither_overwritten_nor_retired() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let row = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&row);
        lease.save_completion(&row).unwrap();
        let journal = root.0.join(&lease.batch.id).join("completion-log.json");
        for bytes in [
            b"{damaged".to_vec(),
            completion_bytes(&lease.batch, &[], 0).unwrap(),
        ] {
            fs::write(&journal, &bytes).unwrap();
            assert!(lease.save("Stopped").is_err());
            assert!(lease.save_completion(&row).is_err());
            assert_eq!(fs::read(&journal).unwrap(), bytes);
        }
    }
    #[test]
    fn large_queue_completion_writes_only_a_small_tail() {
        let root = TestRoot::new();
        let prototype = root.items()[0].clone();
        let items = (0..3000)
            .map(|index| MediaItem {
                path: Path::new(&root.settings().source).join(format!("{index}.mkv")),
                ..prototype.clone()
            })
            .collect();
        let mut lease = Lease::begin_at(&root.0, root.settings(), items).unwrap();
        let folder = root.0.join(&lease.batch.id);
        let full = fs::metadata(folder.join("checkpoint-a.json"))
            .unwrap()
            .len();
        let row = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&row);
        lease.save_completion(&row).unwrap();
        let tail = fs::metadata(folder.join("completion-log.json"))
            .unwrap()
            .len();
        assert!(
            tail * 20 < full,
            "Completion journal {tail} versus queue {full}"
        );
        println!(
            "Generated 3000-item queue: full checkpoint {full} bytes, completion journal {tail} bytes"
        );
    }
    #[test]
    fn completion_journal_compacts_and_preserves_all_results() {
        let root = TestRoot::new();
        let mut items = root.items();
        let prototype = items[0].clone();
        items = (0..65)
            .map(|index| MediaItem {
                path: Path::new(&root.settings().source).join(format!("{index}.mkv")),
                ..prototype.clone()
            })
            .collect();
        let mut lease = Lease::begin_at(&root.0, root.settings(), items).unwrap();
        for index in 0..65 {
            let row = serde_json::json!({"SourcePath":lease.batch.items[index].path,
                "Status":if index % 2 == 0 {"Failed"} else {"Kept"},"QueueComplete":index % 2 != 0});
            lease.batch.remember_result(&row);
            lease.save_completion(&row).unwrap();
        }
        let id = lease.batch.id.clone();
        let generation = lease.batch.generation;
        drop(lease);
        let recovered = read_at(&root.0, &id).unwrap();
        assert_eq!(recovered.results.len(), 65);
        assert_eq!(
            recovered
                .results
                .iter()
                .filter(|row| row["Status"] == "Failed")
                .count(),
            33
        );
        assert!(generation > 2);
    }
    #[test]
    fn corrupted_or_foreign_completion_journal_is_retained() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let row = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&row);
        lease.save_completion(&row).unwrap();
        let id = lease.batch.id.clone();
        drop(lease);
        let path = root.0.join(&id).join("completion-log.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["Data"]["Results"][0]["SourcePath"] = serde_json::json!("C:\\unrelated.mkv");
        let changed = serde_json::to_vec(&value).unwrap();
        fs::write(&path, &changed).unwrap();
        assert!(read_at(&root.0, &id).is_err());
        assert_eq!(fs::read(&path).unwrap(), changed);
    }
    #[test]
    fn changed_completion_tail_rejects_clear_even_without_a_new_generation() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let expected = lease.batch.clone();
        let result = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&result);
        lease.save_completion(&result).unwrap();
        assert_eq!(lease.batch.generation, expected.generation);
        drop(lease);
        assert!(
            clear_saved_batch_matching_at(&root.0, &expected)
                .unwrap_err()
                .contains("changed before")
        );
        let current = read_at(&root.0, &expected.id).unwrap();
        assert_eq!(current.results, [result]);
        clear_saved_batch_matching_at(&root.0, &current).unwrap();
        assert!(!root.0.join(&expected.id).exists());
    }
    #[test]
    fn finished_history_is_archived_without_hiding_the_pending_queue() {
        let root = TestRoot::new();
        let mut first = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        first.save("Complete").unwrap();
        let finished = first.batch.id.clone();
        let checkpoint = checkpoint_snapshot(&root.0.join(&finished)).unwrap();
        drop(first);
        let active = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let pending = active
            .pending_and_archive_history(|error| panic!("{error}"))
            .unwrap();
        assert_eq!(pending.batches.len(), 1);
        assert_eq!(pending.batches[0].id, active.batch.id);
        assert_eq!(
            checkpoint_snapshot(&root.0.join("finished").join(&finished)).unwrap(),
            checkpoint
        );
        assert!(!root.0.join(finished).exists());
    }
    #[test]
    fn clear_rejects_a_changed_generation_before_archiving() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let id = lease.batch.id.clone();
        let stale = lease.batch.generation;
        lease.save("Paused").unwrap();
        let fresh = lease.batch.generation;
        drop(lease);
        let original = root.0.join(&id);
        let snapshot = checkpoint_snapshot(&original).unwrap();
        let err =
            move_saved_batch_checked(&root.0, &id, true, Some(stale), |_| panic!("must not move"))
                .unwrap_err();
        assert!(err.contains("changed before"));
        assert_eq!(checkpoint_snapshot(&original).unwrap(), snapshot);
        move_saved_batch_checked(&root.0, &id, true, Some(fresh), |_| Ok(())).unwrap();
        assert!(!original.exists());
        assert_eq!(
            checkpoint_snapshot(&root.0.join("cleared").join(&id)).unwrap(),
            snapshot
        );
    }
    #[test]
    fn clear_and_undo_preserve_completion_journal() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let row = serde_json::json!({"SourcePath":lease.batch.items[0].path,"Status":"Kept","QueueComplete":true});
        lease.batch.remember_result(&row);
        lease.save_completion(&row).unwrap();
        let id = lease.batch.id.clone();
        drop(lease);
        clear_saved_batch_at(&root.0, &id).unwrap();
        restore_cleared_batch_at(&root.0, &id).unwrap();
        assert_eq!(read_at(&root.0, &id).unwrap().results.len(), 1);
    }
    #[test]
    fn saved_results_merge_windows_path_spellings_without_losing_completion() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let path = lease.batch.items[0].path.clone();
        let other_spelling = path.to_string_lossy().to_uppercase().replace('\\', "/");
        lease.batch.remember_result(&serde_json::json!({"SourcePath":other_spelling,"Status":"Failed","QueueComplete":false}));
        lease.batch.remember_result(
            &serde_json::json!({"SourcePath":path,"Status":"Kept","QueueComplete":true}),
        );
        assert_eq!(lease.batch.results.len(), 1);
        assert_eq!(lease.batch.results[0]["Status"], "Kept");
        assert_eq!(
            lease.batch.results[0]["SourcePath"],
            serde_json::json!(path)
        );
        lease.save("Paused").unwrap();
        let loaded = read_at(&root.0, &lease.batch.id).unwrap();
        assert_eq!(loaded.results.len(), 1);
        assert_eq!(loaded.results[0]["QueueComplete"], true);
        let mut rows = vec![serde_json::json!({"SourcePath":other_spelling,"Status":"Failed"})];
        merge_result(
            &mut rows,
            &serde_json::json!({"SourcePath":path,"Status":"Kept"}),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["Status"], "Kept");
    }
    #[test]
    fn recovery_capacity_is_reserved_before_starting_and_current_sized_queues_fit() {
        let root = TestRoot::new();
        let items = root.items();
        let batch = |count| SavedBatch {
            explicit_export: false,
            id: "00000000000000000000000000000001-00000001".into(),
            settings: root.settings(),
            items: (0..count)
                .map(|i| MediaItem {
                    path: root.0.join(format!("source/{i}.mkv")),
                    ..items[0].clone()
                })
                .collect(),
            source_stamps: vec![None; count],
            results: vec![],
            state: "Running".into(),
            elapsed_millis: 0,
            generation: 0,
        };
        assert!(ensure_capacity(&batch(592)).is_ok());
        assert!(ensure_capacity(&batch(2164)).is_ok());
        assert!(ensure_capacity(&batch(3000)).is_ok());
        assert!(
            ensure_capacity(&batch(5000))
                .unwrap_err()
                .contains("separate batches")
        );
        assert!(
            !root
                .0
                .join("00000000000000000000000000000001-00000001")
                .exists()
        );
    }
    #[test]
    fn large_queue_saves_resumes_and_preserves_completed_outcomes() {
        let root = TestRoot::new();
        let count = 3000;
        let items = (0..count)
            .map(|i| MediaItem {
                path: root.0.join(format!("source/{i}.mkv")),
                ..Default::default()
            })
            .collect();
        let mut lease = Lease::begin_at(&root.0, root.settings(), items).unwrap();
        let id = lease.batch.id.clone();
        for i in 0..count {
            lease.batch.results.push(serde_json::json!({"SourcePath":lease.batch.items[i].path,"Status":if i<2164{"Kept"}else{"Failed"},"QueueComplete":i<2164,"Reason":"Generated diagnostic detail. ".repeat(40)}));
        }
        lease.save("Paused").unwrap();
        drop(lease);
        let mut resumed = Lease::resume_at(&root.0, &id).unwrap();
        assert_eq!(resumed.batch.items.len(), 3000);
        assert_eq!(
            resumed
                .batch
                .results
                .iter()
                .filter(|v| v["QueueComplete"] == true)
                .count(),
            2164
        );
        resumed.save("Stopped").unwrap();
        drop(resumed);
        let loaded = read_at(&root.0, &id).unwrap();
        assert_eq!(loaded.results.len(), 3000);
        assert_eq!(loaded.state, "Stopped");
    }
    struct TestRoot(PathBuf);
    impl TestRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "batch-resume-test-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn settings(&self) -> Settings {
            Settings {
                source: self.0.join("source").to_string_lossy().into_owned(),
                work: self.0.join("jobs").to_string_lossy().into_owned(),
                output: self.0.join("output").to_string_lossy().into_owned(),
                replace_originals: false,
                move_originals: false,
                ..Default::default()
            }
        }
        fn items(&self) -> Vec<MediaItem> {
            vec![MediaItem {
                path: self.0.join("source/one.mkv"),
                ..Default::default()
            }]
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn clearable_record() -> (TestRoot, String, CheckpointSnapshot) {
        let root = TestRoot::new();
        let lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let id = lease.batch.id.clone();
        drop(lease);
        let snapshot = checkpoint_snapshot(&root.0.join(&id)).unwrap();
        (root, id, snapshot)
    }
    fn generated_junction(link: &Path, target: &Path) {
        use std::os::windows::process::CommandExt;
        assert!(
            link.parent().is_some_and(Path::is_dir),
            "The generated junction parent is missing."
        );
        assert!(target.is_dir(), "The generated junction target is missing.");
        assert!(
            metadata_path_absent(link).unwrap(),
            "The generated junction location is already occupied."
        );
        // cmd also parses its own executable name. A forward slash in that
        // name can be treated as command syntax, even when CreateProcess opens it.
        let command = PathBuf::from(
            std::env::var_os("SystemRoot").expect("Windows system directory is unavailable."),
        )
        .join("System32")
        .join("cmd.exe");
        let output = std::process::Command::new(command)
            .creation_flags(0x0800_0000)
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("Create generated directory junction.");
        assert!(
            output.status.success(),
            "The generated reparse-point fixture could not be created ({}; path lengths {}/{}; stdout: {}; stderr: {}).",
            output.status,
            link.as_os_str().encode_wide().count(),
            target.as_os_str().encode_wide().count(),
            String::from_utf8_lossy(&output.stdout)
                .chars()
                .take(500)
                .collect::<String>(),
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(500)
                .collect::<String>()
        );
    }
    #[test]
    fn scan_snapshot_is_checked_and_consumed_without_changing_the_queue() {
        let root = TestRoot::new();
        let path = root.0.join("scan-cache/snapshot.json");
        let mut items = root.items();
        fs::create_dir_all(items[0].path.parent().unwrap()).unwrap();
        fs::write(&items[0].path, b"source").unwrap();
        items[0].size_bytes = 6;
        let stamps: Vec<_> = items
            .iter()
            .map(|item| SourceStamp::read(&item.path))
            .collect();
        cache_scanned_queue_at(&path, &root.settings().source, &items, &stamps).unwrap();
        let (loaded, bytes) = scanned_stamps_at(&path, &root.settings().source, &items)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.len(), items.len());
        assert_eq!(
            loaded[0].as_ref().unwrap().bytes,
            stamps[0].as_ref().unwrap().bytes
        );
        assert!(crate::preferences::remove_document_matching(&path, b"different", LIMIT).is_err());
        assert!(path.exists());
        crate::preferences::remove_document_matching(&path, &bytes, LIMIT).unwrap();
        assert!(!path.exists());
        assert!(items[0].path.exists());
    }
    #[test]
    fn scanned_queue_checksum_rejects_a_changed_snapshot() {
        let root = TestRoot::new();
        let path = root.0.join("scan-cache/snapshot.json");
        let items = root.items();
        cache_scanned_queue_at(
            &path,
            &root.settings().source,
            &items,
            &vec![None; items.len()],
        )
        .unwrap();
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["Data"]["Source"] = Value::String("C:\\different".into());
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(scanned_stamps_at(&path, &root.settings().source, &items).is_err());
        assert!(path.exists());
    }
    #[test]
    fn clearing_a_saved_batch_hides_only_its_metadata_and_undo_restores_exact_checkpoint_bytes() {
        let (root, id, _) = clearable_record();
        // Retain even a torn alternate slot byte-for-byte; the other slot is valid.
        fs::write(
            root.0.join(&id).join("checkpoint-b.json"),
            b"{torn alternate retained",
        )
        .unwrap();
        let before = checkpoint_snapshot(&root.0.join(&id)).unwrap();
        let mut sentinels = Vec::new();
        for location in ["source", "jobs", "output"] {
            let folder = root.0.join(location);
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join("generated-sentinel.bin");
            let bytes = format!("Generated {location} sentinel").into_bytes();
            fs::write(&path, &bytes).unwrap();
            sentinels.push((path, bytes));
        }
        clear_saved_batch_at(&root.0, &id).unwrap();
        assert!(!root.0.join(&id).exists());
        assert_eq!(
            checkpoint_snapshot(&root.0.join("cleared").join(&id)).unwrap(),
            before
        );
        let loaded = load_pending_at(&root.0).unwrap();
        assert!(loaded.batches.is_empty() && loaded.warning.is_none());
        let restored = restore_cleared_batch_at(&root.0, &id).unwrap();
        assert_eq!(restored.id, id);
        assert_eq!(restored.state, "Running");
        assert_eq!(checkpoint_snapshot(&root.0.join(&id)).unwrap(), before);
        assert!(!root.0.join("cleared").join(&id).exists());
        assert_eq!(load_pending_at(&root.0).unwrap().batches.len(), 1);
        for (path, bytes) in sentinels {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }
    #[test]
    fn clear_and_restore_refuse_active_batch_ownership_without_changing_checkpoints() {
        let root = TestRoot::new();
        let lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let id = lease.batch.id.clone();
        let before = checkpoint_snapshot(&root.0.join(&id)).unwrap();
        assert!(
            clear_saved_batch_at(&root.0, &id)
                .unwrap_err()
                .contains("owns batch recovery")
        );
        assert!(
            restore_cleared_batch_at(&root.0, &id)
                .unwrap_err()
                .contains("owns batch recovery")
        );
        assert_eq!(checkpoint_snapshot(&root.0.join(&id)).unwrap(), before);
        drop(lease);
        clear_saved_batch_at(&root.0, &id).unwrap();
        let other = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        assert!(
            restore_cleared_batch_at(&root.0, &id)
                .unwrap_err()
                .contains("owns batch recovery")
        );
        assert_eq!(
            checkpoint_snapshot(&root.0.join("cleared").join(&id)).unwrap(),
            before
        );
        drop(other);
        assert_eq!(restore_cleared_batch_at(&root.0, &id).unwrap().id, id);
    }
    #[test]
    fn clear_and_undo_collisions_retain_both_existing_directories_without_overwriting() {
        let (root, id, before) = clearable_record();
        let archive = root.0.join("cleared").join(&id);
        fs::create_dir_all(&archive).unwrap();
        let occupied = archive.join("generated-occupied.bin");
        fs::write(&occupied, b"existing archive").unwrap();
        assert!(
            clear_saved_batch_at(&root.0, &id)
                .unwrap_err()
                .contains("occupied")
        );
        assert_eq!(checkpoint_snapshot(&root.0.join(&id)).unwrap(), before);
        assert_eq!(fs::read(&occupied).unwrap(), b"existing archive");
        fs::remove_file(&occupied).unwrap();
        fs::remove_dir(&archive).unwrap();
        clear_saved_batch_at(&root.0, &id).unwrap();
        let occupied = root.0.join(&id);
        fs::create_dir(&occupied).unwrap();
        fs::write(
            occupied.join("generated-occupied.bin"),
            b"existing destination",
        )
        .unwrap();
        assert!(
            restore_cleared_batch_at(&root.0, &id)
                .unwrap_err()
                .contains("occupied")
        );
        assert_eq!(
            fs::read(occupied.join("generated-occupied.bin")).unwrap(),
            b"existing destination"
        );
        assert_eq!(checkpoint_snapshot(&archive).unwrap(), before);
    }
    #[test]
    fn protected_metadata_rename_refuses_a_late_empty_target_instead_of_replacing_it() {
        let (root, id, before) = clearable_record();
        let (_pins, _owner) = Lease::claim(&root.0).unwrap();
        let source = root.0.join(&id);
        let directory = open_batch_directory(&source).unwrap();
        let target = root.0.join("late-target");
        fs::create_dir(&target).unwrap();
        assert!(rename_batch_directory(&directory, &target).is_err());
        assert_eq!(checkpoint_snapshot(&source).unwrap(), before);
        assert!(target.is_dir() && fs::read_dir(target).unwrap().next().is_none());
    }
    #[test]
    fn clear_and_restore_reject_invalid_missing_and_unreadable_records_without_archiving_them() {
        let (root, id, before) = clearable_record();
        for invalid in [
            "",
            r"..\outside",
            "invalid-record",
            r"00000000000000000000000000000001-00000001\extra",
        ] {
            assert!(
                clear_saved_batch_at(&root.0, invalid)
                    .unwrap_err()
                    .contains("identity")
            );
            assert!(
                restore_cleared_batch_at(&root.0, invalid)
                    .unwrap_err()
                    .contains("identity")
            );
        }
        let missing = "00000000000000000000000000000001-00000001";
        assert!(clear_saved_batch_at(&root.0, missing).is_err());
        assert!(restore_cleared_batch_at(&root.0, missing).is_err());
        fs::create_dir(root.0.join(missing)).unwrap();
        fs::write(root.0.join(missing).join("checkpoint-a.json"), b"{invalid").unwrap();
        assert!(clear_saved_batch_at(&root.0, missing).is_err());
        assert_eq!(
            fs::read(root.0.join(missing).join("checkpoint-a.json")).unwrap(),
            b"{invalid"
        );
        assert_eq!(checkpoint_snapshot(&root.0.join(&id)).unwrap(), before);
        assert!(!root.0.join("cleared").exists());
    }
    #[test]
    fn clear_and_restore_refuse_reparse_directories_and_archive_parents() {
        let (root, id, before) = clearable_record();
        let source = root.0.join(&id);
        let retained = root.0.join("retained-metadata");
        fs::rename(&source, &retained).unwrap();
        generated_junction(&source, &retained);
        assert!(clear_saved_batch_at(&root.0, &id).is_err());
        assert_eq!(checkpoint_snapshot(&retained).unwrap(), before);
        fs::remove_dir(&source).unwrap();
        fs::rename(&retained, &source).unwrap();
        let archive = root.0.join("cleared");
        let retained_archive = root.0.join("retained-archive");
        fs::create_dir(&retained_archive).unwrap();
        generated_junction(&archive, &retained_archive);
        assert!(clear_saved_batch_at(&root.0, &id).is_err());
        assert!(restore_cleared_batch_at(&root.0, &id).is_err());
        assert_eq!(checkpoint_snapshot(&source).unwrap(), before);
        fs::remove_dir(&archive).unwrap();
        clear_saved_batch_at(&root.0, &id).unwrap();
        let archived = archive.join(&id);
        fs::rename(&archived, &retained).unwrap();
        generated_junction(&archived, &retained);
        assert!(restore_cleared_batch_at(&root.0, &id).is_err());
        assert_eq!(checkpoint_snapshot(&retained).unwrap(), before);
        fs::remove_dir(&archived).unwrap();
    }
    #[test]
    fn unrecognised_saved_batch_contents_are_retained_in_place() {
        let (root, id, before) = clearable_record();
        let extra = root.0.join(&id).join("generated-unrecognised.bin");
        fs::write(&extra, b"retained extra").unwrap();
        assert!(
            clear_saved_batch_at(&root.0, &id)
                .unwrap_err()
                .contains("unrecognised")
        );
        assert_eq!(fs::read(&extra).unwrap(), b"retained extra");
        fs::remove_file(extra).unwrap();
        assert_eq!(checkpoint_snapshot(&root.0.join(&id)).unwrap(), before);
        assert!(!root.0.join("cleared").exists());
    }
    #[test]
    fn failed_clear_and_restore_verification_roll_back_the_original_metadata_location() {
        let (root, id, before) = clearable_record();
        let error = move_saved_batch_at(&root.0, &id, true, |_| {
            Err("Injected readback failure.".into())
        })
        .unwrap_err();
        assert!(error.contains("original metadata location was restored"));
        assert_eq!(checkpoint_snapshot(&root.0.join(&id)).unwrap(), before);
        assert!(!root.0.join("cleared").join(&id).exists());
        clear_saved_batch_at(&root.0, &id).unwrap();
        let error = move_saved_batch_at(&root.0, &id, false, |_| {
            Err("Injected readback failure.".into())
        })
        .unwrap_err();
        assert!(error.contains("original metadata location was restored"));
        assert!(!root.0.join(&id).exists());
        assert_eq!(
            checkpoint_snapshot(&root.0.join("cleared").join(&id)).unwrap(),
            before
        );
    }
    #[test]
    fn saved_batch_retains_exact_queue_settings_and_elapsed_across_reopening() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let id = lease.batch.id.clone();
        lease.base_elapsed = 123_456;
        lease.save("Paused").unwrap();
        drop(lease);
        let pending = pending_at(&root.0).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, "Paused");
        assert!(pending[0].elapsed_millis >= 123_456);
        let mut resumed = Lease::resume_at(&root.0, &id).unwrap();
        assert_eq!(
            resumed.batch.paths(),
            root.items()
                .iter()
                .map(|item| item.path.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(resumed.batch.settings.source, root.settings().source);
        resumed.save("Complete").unwrap();
        drop(resumed);
        assert!(pending_at(&root.0).unwrap().is_empty());
    }
    #[test]
    fn a_torn_latest_checkpoint_falls_back_without_losing_the_original_queue() {
        let root = TestRoot::new();
        let mut lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        lease.save("Paused").unwrap();
        let id = lease.batch.id.clone();
        drop(lease);
        fs::write(root.0.join(&id).join("checkpoint-b.json"), b"{torn").unwrap();
        let record = read_at(&root.0, &id).unwrap();
        assert_eq!(record.generation, 2);
        assert_eq!(record.items.len(), 1);
    }
    #[test]
    fn saved_batch_lease_prevents_duplicate_workers_and_future_schemas_are_retained() {
        let root = TestRoot::new();
        let lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let id = lease.batch.id.clone();
        assert!(Lease::resume_at(&root.0, &id).is_err());
        drop(lease);
        let path = root.0.join(&id).join("checkpoint-a.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["SchemaVersion"] = Value::from(SCHEMA_VERSION + 1);
        let bytes = serde_json::to_vec(&value).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(Lease::resume_at(&root.0, &id).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    #[test]
    fn saved_queue_rejects_unrelated_paths_and_modified_content() {
        let root = TestRoot::new();
        let lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let mut batch = lease.batch.clone();
        batch.items[0].path = root.0.join("outside.mkv");
        assert!(encode(&batch).is_err());
        let mut value: Value = serde_json::from_slice(&encode(&lease.batch).unwrap()).unwrap();
        value["Batch"]["elapsed_millis"] = Value::from(9_999);
        assert!(decode(&serde_json::to_vec(&value).unwrap()).is_err());
    }
    #[test]
    fn one_damaged_or_uninitialised_batch_does_not_hide_other_saved_batches() {
        let root = TestRoot::new();
        let lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let id = lease.batch.id.clone();
        drop(lease);
        let damaged = "00000000000000000000000000000001-00000001";
        fs::create_dir(root.0.join(damaged)).unwrap();
        let loaded = load_pending_at(&root.0).unwrap();
        assert_eq!(loaded.batches.len(), 1);
        assert_eq!(loaded.batches[0].id, id);
        assert!(loaded.warning.is_some());
    }
    fn old_producer_record() -> Vec<u8> {
        // Golden version-1 producer field order, independent of the migration
        // serializer. These locations are display-only and are never opened.
        let raw = concat!(
            r#"{"id":"00000000000000000000000000000001-00000001","settings":{"source":"F:\\legacy-source","work":"F:\\legacy-jobs","output":"F:\\legacy-output","container":"mkv","crf":20,"preset":"medium","encoder":"cpu","gpu_quality":24,"gpu_preset":"p6","processing_mode":"sequential","max_concurrent_files":2,"reserve_gib":100.0,"max_batch_gib":0.0,"min_saving_percent":10.0,"move_originals":false,"replace_originals":false,"open_when_done":false,"include_efficient_codecs":false,"max_height":0,"max_frame_rate":"original","excluded_paths":[]},"#,
            r#""items":[{"path":"F:\\legacy-source\\one.mkv","size_bytes":1,"duration_seconds":1.0,"width":320,"height":180,"codec":"h264","fps":24.0,"audio":"aac","colour":"bt709","status":"Candidate"}],"source_stamps":[null],"results":[],"state":"Paused","elapsed_millis":456,"generation":2}"#
        );
        let value: Value = serde_json::from_str(raw).unwrap();
        serde_json::to_vec(&serde_json::json!({"Language":"en-GB","SchemaVersion":1,"Checksum":digest(raw.as_bytes()).unwrap(),"Batch":value})).unwrap()
    }
    fn fractional_batch() -> SavedBatch {
        let mut batch = decode(&old_producer_record()).unwrap();
        let original = batch.items[0].clone();
        batch.items = [
            ("23.976514183015922", "1234.976514183015922"),
            ("23.723800535313426", "567.723800535313426"),
            ("29.972065977500762", "89.972065977500762"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (fps, duration))| {
            let mut item = original.clone();
            item.path =
                Path::new(&batch.settings.source).join(format!("generated-fractional-{index}.mkv"));
            // Parse with Rust's correctly rounded parser, independently of
            // serde_json, so its former one-ULP loss cannot mask this test.
            item.fps = fps.parse::<f64>().unwrap();
            item.duration_seconds = duration.parse::<f64>().unwrap();
            item
        })
        .collect();
        batch.source_stamps = vec![None; batch.items.len()];
        batch
    }
    fn original_version_one_bytes(batch: &SavedBatch) -> Vec<u8> {
        let raw = legacy_batch_bytes(batch).unwrap();
        // The old producer serialised its typed struct twice, without first
        // reparsing the floating-point values through a JSON Value.
        let mut wire = format!(
            "{{\"Language\":\"en-GB\",\"SchemaVersion\":1,\"Checksum\":\"{}\",\"Batch\":",
            digest(&raw).unwrap()
        )
        .into_bytes();
        wire.extend_from_slice(&raw);
        wire.push(b'}');
        wire
    }
    fn assert_fractional_bits(expected: &SavedBatch, actual: &SavedBatch) {
        assert_eq!(expected.items.len(), actual.items.len());
        for (before, after) in expected.items.iter().zip(&actual.items) {
            assert_eq!(
                before.fps.to_bits(),
                after.fps.to_bits(),
                "A frame-rate value changed during checksum validation."
            );
            assert_eq!(
                before.duration_seconds.to_bits(),
                after.duration_seconds.to_bits(),
                "A duration changed during checksum validation."
            );
        }
    }
    #[test]
    fn legacy_fractional_frame_rates_and_durations_retain_exact_bits_and_reject_tampering() {
        let batch = fractional_batch();
        let wire = original_version_one_bytes(&batch);
        let restored = decode(&wire).unwrap();
        assert_fractional_bits(&batch, &restored);
        assert_eq!(restored.settings.output_scope, "legacy");
        let mut tampered: Value = serde_json::from_slice(&wire).unwrap();
        tampered["Batch"]["items"][0]["fps"] = Value::from(batch.items[0].fps + 0.25);
        assert!(
            decode(&serde_json::to_vec(&tampered).unwrap())
                .unwrap_err()
                .contains("checksum")
        );
    }
    #[test]
    fn canonical_fractional_frame_rates_and_durations_retain_exact_bits_and_reject_tampering() {
        let batch = fractional_batch();
        let wire = encode(&batch).unwrap();
        let restored = decode(&wire).unwrap();
        assert_fractional_bits(&batch, &restored);
        let mut tampered: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(tampered["SchemaVersion"], SCHEMA_VERSION);
        tampered["Batch"]["items"][1]["duration_seconds"] =
            Value::from(batch.items[1].duration_seconds + 0.25);
        assert!(
            decode(&serde_json::to_vec(&tampered).unwrap())
                .unwrap_err()
                .contains("checksum")
        );
    }
    #[test]
    fn completed_fractional_batches_load_both_schemas_but_are_excluded_from_pending_recovery() {
        for schema in [1, SCHEMA_VERSION] {
            let root = TestRoot::new();
            let mut batch = fractional_batch();
            batch.settings = root.settings();
            for (index, item) in batch.items.iter_mut().enumerate() {
                item.path = Path::new(&batch.settings.source)
                    .join(format!("generated-fractional-{index}.mkv"));
            }
            let folder = root.0.join(&batch.id);
            fs::create_dir(&folder).unwrap();
            for (slot, state, generation) in [
                ("checkpoint-a.json", "Running", 1),
                ("checkpoint-b.json", "Complete", 2),
            ] {
                batch.state = state.into();
                batch.generation = generation;
                let wire = if schema == 1 {
                    original_version_one_bytes(&batch)
                } else {
                    encode(&batch).unwrap()
                };
                fs::write(folder.join(slot), wire).unwrap();
            }
            let restored = read_at(&root.0, &batch.id).unwrap();
            assert_fractional_bits(&batch, &restored);
            assert_eq!(restored.state, "Complete");
            assert_eq!(restored.generation, 2);
            let loaded = load_pending_at(&root.0).unwrap();
            assert!(
                loaded.batches.is_empty() && loaded.issues.is_empty() && loaded.warning.is_none()
            );
        }
    }
    #[test]
    fn damaged_record_notices_match_only_the_unverified_source_hint_without_source_access() {
        let root = TestRoot::new();
        let mut batch = fractional_batch();
        batch.settings = root.settings();
        for (index, item) in batch.items.iter_mut().enumerate() {
            item.path =
                Path::new(&batch.settings.source).join(format!("generated-fractional-{index}.mkv"));
        }
        let folder = root.0.join(&batch.id);
        fs::create_dir(&folder).unwrap();
        let mut damaged: Value = serde_json::from_slice(&encode(&batch).unwrap()).unwrap();
        damaged["Checksum"] = Value::String("0".repeat(64));
        let bytes = serde_json::to_vec(&damaged).unwrap();
        fs::write(folder.join("checkpoint-a.json"), &bytes).unwrap();
        fs::create_dir(root.0.join("00000000000000000000000000000002-00000002")).unwrap();
        let mut loaded = load_pending_at(&root.0).unwrap();
        assert_eq!(loaded.issues.len(), 2);
        assert!(loaded.warning.as_ref().unwrap().starts_with("2 "));
        assert!(
            loaded
                .issues
                .iter()
                .any(|issue| issue.reason.contains("checksum"))
        );
        assert!(
            loaded
                .warning_for_source(Path::new(&batch.settings.source))
                .unwrap()
                .starts_with("1 ")
        );
        let alias = batch
            .settings
            .source
            .replace('\\', "/")
            .to_ascii_uppercase();
        assert!(loaded.warning_for_source(Path::new(&alias)).is_some());
        assert!(
            loaded
                .warning_for_source(&root.0.join("unrelated"))
                .is_none()
        );
        assert!(
            loaded
                .warning_for_source(Path::new("relative-source"))
                .is_none()
        );
        loaded.batches.clear();
        assert!(
            loaded
                .warning_for_source(Path::new(&batch.settings.source))
                .is_some()
        );
        assert_eq!(fs::read(folder.join("checkpoint-a.json")).unwrap(), bytes);
    }
    #[test]
    fn unattributable_record_issues_do_not_warn_about_a_selected_source() {
        let loaded = loaded_issue_for_test(None);
        assert!(loaded.warning.is_some());
        assert!(
            loaded
                .warning_for_source(Path::new(r"F:\generated-source"))
                .is_none()
        );
    }
    #[test]
    fn a_selected_file_inside_a_historical_source_receives_the_notice() {
        let loaded = loaded_issue_for_test(Some(Path::new(r"F:\generated-source")));
        assert!(
            loaded
                .warning_for_source(Path::new(r"F:\generated-source\subfolder\generated.mkv"))
                .is_some()
        );
    }
    #[test]
    fn a_selected_subfolder_inside_a_historical_source_receives_the_notice() {
        let loaded = loaded_issue_for_test(Some(Path::new(r"F:\generated-source")));
        assert!(
            loaded
                .warning_for_source(Path::new(r"f:/GENERATED-SOURCE/subfolder/"))
                .is_some()
        );
    }
    #[test]
    fn a_selected_parent_containing_a_historical_source_receives_the_notice() {
        let loaded = loaded_issue_for_test(Some(Path::new(r"F:\generated-source\subfolder")));
        assert!(
            loaded
                .warning_for_source(Path::new(r"F:\generated-source"))
                .is_some()
        );
    }
    #[test]
    fn similarly_prefixed_siblings_do_not_receive_a_historical_source_notice() {
        let loaded = loaded_issue_for_test(Some(Path::new(r"F:\generated-source")));
        for source in [
            r"F:\generated-source-backup",
            r"F:\generated-source2\generated.mkv",
        ] {
            assert!(loaded.warning_for_source(Path::new(source)).is_none());
        }
        let other = loaded_issue_for_test(Some(Path::new(r"F:\generated-source-backup")));
        assert!(
            other
                .warning_for_source(Path::new(r"F:\generated-source"))
                .is_none()
        );
    }
    #[test]
    #[ignore = "Requires an explicitly selected private copy of saved recovery metadata."]
    fn copied_version_one_recovery_metadata_loads_without_media_access_or_writes() {
        let root = std::env::var_os("VIDEO_COMPRESSION_BATCH_LOAD_FIXTURE_ROOT")
            .map(PathBuf::from)
            .expect("Set the explicit copied recovery metadata fixture root.");
        assert!(
            ordinary_path(&root)
                && root.file_name().is_some_and(|name| name == "copies")
                && root.ancestors().any(|path| path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("batch-load-review-"))),
            "This test accepts only an explicit review copies directory."
        );
        let records: Vec<_> = fs::read_dir(&root)
            .expect("Read copied metadata directory.")
            .map(|entry| entry.expect("Read copied metadata entry.").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(valid_id)
            })
            .collect();
        assert_eq!(records.len(), 2, "Expected two copied recovery records.");
        let mut slots = 0;
        let mut completed = 0;
        for folder in records {
            let id = folder
                .file_name()
                .and_then(|name| name.to_str())
                .expect("Copied record identity is invalid.");
            for slot in ["checkpoint-a.json", "checkpoint-b.json"] {
                let bytes = crate::preferences::read_document_bytes(&folder.join(slot), LIMIT)
                    .expect("Read copied metadata slot.")
                    .expect("Copied metadata slot is missing.");
                let restored =
                    decode(&bytes).expect("Copied metadata checksum or validation failed.");
                assert!(
                    restored.id == id,
                    "Copied metadata identity differs from its directory."
                );
                slots += 1;
            }
            let latest = read_at(&root, id).expect("Select latest copied recovery metadata.");
            completed += usize::from(latest.state == "Complete");
        }
        assert_eq!(slots, 4);
        assert_eq!(completed, 1);
        let loaded = load_pending_at(&root).expect("Load copied recovery metadata.");
        assert_eq!(loaded.batches.len(), 1);
        assert_eq!(loaded.batches[0].state, "Needs Attention");
        assert!(
            loaded.warning.is_none() && loaded.issues.is_empty(),
            "Valid copied metadata must not create a recovery warning."
        );
    }
    #[test]
    fn genuine_pre_019_wire_shape_loads_without_changing_its_destination_or_elapsed_time() {
        let batch = decode(&old_producer_record()).unwrap();
        assert_eq!(batch.settings.output_scope, "legacy");
        assert_eq!(batch.settings.advanced_encoding, Default::default());
        assert_eq!(batch.settings.output, r"F:\legacy-output");
        assert_eq!(batch.elapsed_millis, 456);
        assert_eq!(batch.state, "Paused");
        let migrated = encode(&batch).unwrap();
        let envelope: Value = serde_json::from_slice(&migrated).unwrap();
        assert_eq!(envelope["SchemaVersion"], SCHEMA_VERSION);
        assert_eq!(decode(&migrated).unwrap().settings.output_scope, "legacy");
    }
    #[test]
    fn staged_019_version_one_records_with_explicit_encoding_fields_still_load() {
        let root = TestRoot::new();
        let lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let batch = lease.batch.clone();
        let bytes = serde_json::to_vec(&batch).unwrap();
        let old = Envelope {
            language: "en-GB".into(),
            schema_version: 1,
            checksum: digest(&bytes).unwrap(),
            batch,
        };
        let restored = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(restored.settings.output_scope, "source-root");
    }
    #[test]
    fn canonical_recovery_checksum_survives_formatting_but_rejects_omitted_default_fields() {
        let root = TestRoot::new();
        let lease = Lease::begin_at(&root.0, root.settings(), root.items()).unwrap();
        let mut value: Value = serde_json::from_slice(&encode(&lease.batch).unwrap()).unwrap();
        assert!(decode(&serde_json::to_vec_pretty(&value).unwrap()).is_ok());
        value["Batch"]["settings"]
            .as_object_mut()
            .unwrap()
            .remove("advanced_encoding");
        assert!(decode(&serde_json::to_vec(&value).unwrap()).is_err());
        let mut old: Value = serde_json::from_slice(&old_producer_record()).unwrap();
        old["Batch"]["settings"]["output_scope"] = Value::String("source-root".into());
        assert!(decode(&serde_json::to_vec(&old).unwrap()).is_err());
    }
}

#[cfg(test)]
mod local_checkpoint_validation {
    #[test]
    fn retained_checkpoint_copy_loads_with_production_checksum_validation() {
        let Some(root) = std::env::var_os("VIDEO_COMPRESSION_BATCH_AUDIT_ROOT") else {
            return;
        };
        let loaded = super::load_pending_at(std::path::Path::new(&root)).unwrap();
        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.batches.len(), 1);
        let batch = &loaded.batches[0];
        assert_eq!(batch.state, "Stopped");
        assert!(!batch.items.is_empty());
        assert!(batch.results.len() <= batch.items.len());
    }
}

#[cfg(test)]
mod retained_checkpoint_readonly_audit {
    #[test]
    fn copied_live_checkpoint_is_validated_without_processing_media() {
        let Some(root) = std::env::var_os("VIDEO_COMPRESSION_CHECKPOINT_AUDIT_ROOT") else {
            return;
        };
        let loaded = super::load_pending_at(std::path::Path::new(&root)).unwrap();
        assert!(loaded.issues.is_empty());
        assert_eq!(loaded.batches.len(), 1);
        assert!(loaded.batches[0].pending());
        assert!(!loaded.batches[0].items.is_empty());
    }
}

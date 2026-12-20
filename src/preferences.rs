// Language: en-GB
// Only user choices are persisted. Recovery journals and sample approvals belong
// to their existing job lifecycle and must never be restored as preferences.
use crate::model::Settings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::os::windows::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
    io::AsRawHandle,
};
use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const SCHEMA_VERSION: u64 = 1;
const NAVIGATION_ORDER_VERSION: u64 = 5;
const FILE_NAME: &str = "settings-en-GB.json";
const MAX_FILE_BYTES: u64 = 256 * 1024;
const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SetupPreferences {
    pub destination: String,
    pub desktop_shortcut: bool,
    pub start_menu_shortcut: bool,
}
impl Default for SetupPreferences {
    fn default() -> Self {
        Self {
            destination: String::new(),
            desktop_shortcut: true,
            start_menu_shortcut: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppPreferences {
    pub automatic_updates: bool,
    pub allow_multiple_instances: bool,
    pub show_notification_icon: bool,
    pub minimise_to_tray: bool,
    pub close_to_tray: bool,
    pub remember_source: bool,
    pub remember_output: bool,
    pub prevent_sleep: bool,
    pub cpu_limit_percent: u8,
    pub background_cpu_limit_percent: u8,
    pub background_processing: bool,
    pub compression_sidebar_collapsed: bool,
    pub queue_dock_position: String,
    pub queue_dock_height: f32,
    pub queue_dock_width: f32,
    pub queue_dock_height_manual: bool,
    pub queue_dock_width_manual: bool,
    pub queue_dock_collapsed: bool,
    pub queue_show_technical_columns: bool,
    pub table_layouts: crate::ui_table::SavedLayouts,
    pub theme: String,
    pub custom_themes: Vec<crate::themes::CustomTheme>,
    pub accessibility: crate::accessibility::AccessibilityPreferences,
    pub encoding_profiles: Vec<crate::encoding_profiles::EncodingProfile>,
    pub completion_sound: crate::completion_sound::Settings,
}
impl Default for AppPreferences {
    fn default() -> Self {
        Self {
            automatic_updates: false,
            allow_multiple_instances: false,
            show_notification_icon: true,
            minimise_to_tray: false,
            close_to_tray: false,
            remember_source: false,
            remember_output: false,
            prevent_sleep: true,
            cpu_limit_percent: 100,
            background_cpu_limit_percent: 50,
            background_processing: false,
            compression_sidebar_collapsed: false,
            queue_dock_position: "bottom".into(),
            queue_dock_height: 300.0,
            queue_dock_width: 520.0,
            queue_dock_height_manual: false,
            queue_dock_width_manual: false,
            queue_dock_collapsed: true,
            queue_show_technical_columns: false,
            table_layouts: Default::default(),
            theme: "neon-purple".into(),
            custom_themes: Vec::new(),
            accessibility: Default::default(),
            encoding_profiles: Vec::new(),
            completion_sound: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedPreferences {
    pub settings: Settings,
    pub manual_batch_gib: f64,
    pub setup: SetupPreferences,
    pub application: AppPreferences,
}
impl Default for SavedPreferences {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            manual_batch_gib: 100.0,
            setup: SetupPreferences::default(),
            application: AppPreferences::default(),
        }
    }
}

pub struct LoadedPreferences {
    pub preferences: SavedPreferences,
    pub warning: Option<String>,
    // A newer schema may contain choices this release cannot understand. Never
    // overwrite it, even if this older app's settings are subsequently changed.
    pub writable: bool,
}
impl Default for LoadedPreferences {
    fn default() -> Self {
        Self {
            preferences: SavedPreferences::default(),
            warning: None,
            writable: true,
        }
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetFileInformationByHandle(
        file: isize,
        class: u32,
        information: *const c_void,
        size: u32,
    ) -> i32;
}

fn settings_path() -> Result<PathBuf> {
    let root =
        if let Some(path) = std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT") {
            PathBuf::from(path)
        } else {
            PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or(
                "The local application-data folder is unavailable; settings cannot be saved.",
            )?)
            .join(crate::APP_NAME)
        };
    check_absolute(&root)?;
    Ok(root.join(FILE_NAME))
}

pub(crate) fn data_root() -> Result<PathBuf> {
    Ok(settings_path()?
        .parent()
        .ok_or("Application data is unavailable.")?
        .to_path_buf())
}

pub fn load() -> LoadedPreferences {
    match settings_path() {
        Ok(path) => load_from(&path),
        Err(error) => LoadedPreferences {
            warning: Some(error),
            writable: false,
            ..Default::default()
        },
    }
}

pub fn save(preferences: &SavedPreferences) -> Result<()> {
    save_to(&settings_path()?, preferences)
}

fn check_absolute(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path.as_os_str().encode_wide().any(|unit| unit == 0)
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err("The settings folder must be an absolute path without '.' or '..'.".into());
    }
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        use std::path::Prefix;
        if matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_)) {
            return Err("Device paths cannot be used for settings.".into());
        }
    }
    Ok(())
}

// Keep each existing ancestor open without delete sharing. This prevents a
// junction or directory replacement while reading or publishing the settings.
// Missing directories are created only when saving, one pinned level at a time.
pub(crate) fn pin_directories(folder: &Path, create: bool) -> Result<Option<Vec<File>>> {
    check_absolute(folder)?;
    let mut ancestors: Vec<_> = folder.ancestors().collect();
    ancestors.reverse();
    let mut pins = Vec::new();
    for path in ancestors {
        let mut opened = OpenOptions::new()
            .access_mode(1)
            .share_mode(3)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(path);
        if opened
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            if !create {
                return Ok(None);
            }
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(format!("Create settings folder: {error}")),
            }
            opened = OpenOptions::new()
                .access_mode(1)
                .share_mode(3)
                .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
                .open(path);
        }
        let file = opened.map_err(|error| format!("Protect settings folder: {error}"))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("Read settings folder: {error}"))?;
        if !metadata.is_dir() || metadata.file_attributes() & REPARSE != 0 {
            return Err("Settings folders cannot contain links or junctions.".into());
        }
        pins.push(file);
    }
    Ok(Some(pins))
}

fn ordinary_file(file: &File) -> Result<()> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("Read settings file information: {error}"))?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err("The settings file cannot be a link or directory.".into());
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err("The settings file exceeds the 256 KiB limit.".into());
    }
    Ok(())
}

fn load_from(path: &Path) -> LoadedPreferences {
    let bytes = match read_settings_bytes(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return LoadedPreferences::default(),
        Err(error) => {
            return LoadedPreferences {
                writable: false,
                warning: Some(format!(
                    "Settings are temporarily unavailable. Changes cannot be saved in this session. Reopen EncBy once the file is accessible. {error}"
                )),
                ..Default::default()
            };
        }
    };
    match decode_preferences(&bytes) {
        Ok(value) => value,
        Err(error) => LoadedPreferences {
            warning: Some(format!(
                "Saved settings could not be loaded; defaults are being used. {error}"
            )),
            ..Default::default()
        },
    }
}

fn decode_preferences(bytes: &[u8]) -> Result<LoadedPreferences> {
    let document: Value =
        serde_json::from_slice(bytes).map_err(|error| format!("Read settings JSON: {error}"))?;
    decode(&document)
}

// The provider store shares these bounded, pinned operations with ordinary
// preferences instead of maintaining a weaker temporary-file publisher.
pub(crate) fn read_settings_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    read_document_bytes(path, MAX_FILE_BYTES)
}

pub(crate) fn read_document_bytes(path: &Path, maximum: u64) -> Result<Option<Vec<u8>>> {
    check_absolute(path)?;
    let folder = path
        .parent()
        .ok_or("The settings file has no parent folder.")?;
    let Some(_pins) = pin_directories(folder, false)? else {
        return Ok(None);
    };
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Read settings file: {error}")),
    };
    if maximum == MAX_FILE_BYTES {
        ordinary_file(&file)?;
    } else {
        let metadata = file
            .metadata()
            .map_err(|error| format!("Inspect saved record: {error}"))?;
        if !metadata.is_file()
            || metadata.file_attributes() & REPARSE != 0
            || metadata.len() > maximum
        {
            return Err(
                "The saved record is linked, is not an ordinary file or exceeds its size limit."
                    .into(),
            );
        }
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(maximum.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Read settings file: {error}"))?;
    if bytes.len() as u64 > maximum {
        return Err("The saved record exceeds its size limit.".into());
    }
    Ok(Some(bytes))
}

/// Remove only the exact bounded metadata document already consumed by a
/// durable active checkpoint. The handle pins identity across readback/deletion.
pub(crate) fn remove_document_matching(path: &Path, expected: &[u8], maximum: u64) -> Result<()> {
    check_absolute(path)?;
    let parent = path.parent().ok_or("The cached record has no parent.")?;
    let Some(_pins) = pin_directories(parent, false)? else {
        return Ok(());
    };
    let mut file = match OpenOptions::new()
        .access_mode(0x80010000)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("Protect consumed metadata: {error}")),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 || metadata.len() > maximum
    {
        return Err("Consumed metadata is not an ordinary bounded file; retained.".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(maximum + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes != expected {
        return Err("The scan snapshot changed; it was retained.".into());
    }
    let delete = 1u8;
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as isize,
            4,
            (&delete as *const u8).cast(),
            1,
        )
    } == 0
    {
        return Err(format!(
            "Remove consumed scan snapshot: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn decode(document: &Value) -> Result<LoadedPreferences> {
    let object = document
        .as_object()
        .ok_or("The settings document is not an object.")?;
    let version = object
        .get("SchemaVersion")
        .and_then(Value::as_u64)
        .ok_or("The settings schema version is missing or invalid.")?;
    if version > SCHEMA_VERSION {
        return Ok(LoadedPreferences { warning: Some("These saved settings were written by a newer app version. Defaults are being used and this version will not overwrite that settings file.".into()), writable: false, ..Default::default() });
    }
    if version != SCHEMA_VERSION || object.get("Language").and_then(Value::as_str) != Some("en-GB")
    {
        return Err("The settings schema or language is unsupported.".into());
    }
    let navigation = navigation_order(document);
    let navigation_version = navigation
        .as_ref()
        .copied()
        .unwrap_or(NAVIGATION_ORDER_VERSION);
    let navigation_warning = navigation.err();
    let settings = object
        .get("Settings")
        .and_then(Value::as_object)
        .ok_or("The saved settings object is missing or invalid.")?;
    let mut loaded = LoadedPreferences {
        writable: navigation_warning.is_none(),
        ..Default::default()
    };
    let mut invalid = Vec::new();
    if let Some(application) = object.get("Application") {
        if let Some(application) = application.as_object() {
            let target = &mut loaded.preferences.application;
            read_bool(
                application,
                "allow_multiple_instances",
                &mut target.allow_multiple_instances,
                &mut invalid,
            );
            read_bool(
                application,
                "show_notification_icon",
                &mut target.show_notification_icon,
                &mut invalid,
            );
            read_bool(
                application,
                "minimise_to_tray",
                &mut target.minimise_to_tray,
                &mut invalid,
            );
            read_bool(
                application,
                "close_to_tray",
                &mut target.close_to_tray,
                &mut invalid,
            );
            read_bool(
                application,
                "remember_source",
                &mut target.remember_source,
                &mut invalid,
            );
            read_bool(
                application,
                "remember_output",
                &mut target.remember_output,
                &mut invalid,
            );
            read_bool(
                application,
                "prevent_sleep",
                &mut target.prevent_sleep,
                &mut invalid,
            );
            read_bool(
                application,
                "background_processing",
                &mut target.background_processing,
                &mut invalid,
            );
            for (key, target) in [
                ("cpu_limit_percent", &mut target.cpu_limit_percent),
                (
                    "background_cpu_limit_percent",
                    &mut target.background_cpu_limit_percent,
                ),
            ] {
                if let Some(value) = application.get(key) {
                    match value.as_u64().filter(|value| (10..=100).contains(value)) {
                        Some(value) => *target = value as u8,
                        None => invalid.push(key),
                    }
                }
            }
            read_bool(
                application,
                "compression_sidebar_collapsed",
                &mut target.compression_sidebar_collapsed,
                &mut invalid,
            );
            read_bool(
                application,
                "queue_dock_collapsed",
                &mut target.queue_dock_collapsed,
                &mut invalid,
            );
            read_bool(
                application,
                "queue_show_technical_columns",
                &mut target.queue_show_technical_columns,
                &mut invalid,
            );
            read_bool(
                application,
                "queue_dock_height_manual",
                &mut target.queue_dock_height_manual,
                &mut invalid,
            );
            read_bool(
                application,
                "queue_dock_width_manual",
                &mut target.queue_dock_width_manual,
                &mut invalid,
            );
            read_choice(
                application,
                "queue_dock_position",
                &mut target.queue_dock_position,
                &["bottom", "right"],
                &mut invalid,
            );
            for (key, target, range) in [
                (
                    "queue_dock_height",
                    &mut target.queue_dock_height,
                    140.0..=1600.0,
                ),
                (
                    "queue_dock_width",
                    &mut target.queue_dock_width,
                    280.0..=2400.0,
                ),
            ] {
                if let Some(value) = application.get(key) {
                    match value
                        .as_f64()
                        .filter(|n| n.is_finite() && range.contains(n))
                    {
                        Some(value) => *target = value as f32,
                        None => invalid.push(key),
                    }
                }
            }
            if let Some(value) = application.get("table_layouts") {
                match serde_json::from_value::<crate::ui_table::SavedLayouts>(value.clone()) {
                    Ok(layouts) if crate::ui_table::validate_saved_layouts(&layouts).is_ok() => {
                        target.table_layouts = layouts
                    }
                    _ => invalid.push("table_layouts"),
                }
            }
            if let Some(value) = application.get("custom_themes") {
                match serde_json::from_value::<Vec<crate::themes::CustomTheme>>(value.clone()) {
                    Ok(themes) if crate::themes::validate_custom_themes(&themes).is_ok() => {
                        target.custom_themes = themes
                    }
                    _ => invalid.push("custom_themes"),
                }
            }
            if let Some(value) = application.get("completion_sound") {
                match serde_json::from_value::<crate::completion_sound::Settings>(value.clone()) {
                    Ok(sound) if sound.valid() => target.completion_sound = sound,
                    _ => invalid.push("completion_sound"),
                }
            }
            if let Some(value) = application.get("encoding_profiles") {
                match serde_json::from_value::<Vec<crate::encoding_profiles::EncodingProfile>>(
                    value.clone(),
                ) {
                    Ok(profiles)
                        if crate::encoding_profiles::validate_profiles(&profiles).is_ok() =>
                    {
                        target.encoding_profiles = profiles
                    }
                    _ => invalid.push("encoding_profiles"),
                }
            }
            if let Some(value) = application.get("theme") {
                match value
                    .as_str()
                    .filter(|name| crate::themes::selected_valid(name, &target.custom_themes))
                {
                    Some(name) => target.theme = name.into(),
                    None => invalid.push("theme"),
                }
            }
            if let Some(value) = application.get("accessibility") {
                match serde_json::from_value::<crate::accessibility::AccessibilityPreferences>(
                    value.clone(),
                ) {
                    Ok(mut decoded) => {
                        let validation = if navigation_version < NAVIGATION_ORDER_VERSION
                            && value.get("bindings").is_some()
                        {
                            decoded.migrate_navigation_order(navigation_version)
                        } else {
                            decoded.validate()
                        };
                        if validation.is_ok() {
                            if navigation_warning.is_some() {
                                decoded.bindings = crate::accessibility::default_bindings();
                            }
                            target.accessibility = decoded;
                        } else {
                            invalid.push("accessibility");
                        }
                    }
                    _ => invalid.push("accessibility"),
                }
            }
        } else {
            invalid.push("Application");
        }
    }
    let target = &mut loaded.preferences.settings;
    if loaded.preferences.application.remember_source {
        read_path(settings, "source", &mut target.source, true, &mut invalid);
    }
    read_path(settings, "work", &mut target.work, false, &mut invalid);
    if loaded.preferences.application.remember_output {
        read_path(settings, "output", &mut target.output, true, &mut invalid);
    }
    read_choice(
        settings,
        "container",
        &mut target.container,
        &["original", "mp4", "mkv"],
        &mut invalid,
    );
    if let Some(value) = settings.get("max_frame_rate") {
        match value
            .as_str()
            .filter(|value| crate::model::valid_frame_rate(value))
        {
            Some(value) => target.max_frame_rate = value.into(),
            None => invalid.push("max_frame_rate"),
        }
    }
    read_choice(
        settings,
        "preset",
        &mut target.preset,
        &["veryfast", "fast", "medium", "slow", "slower"],
        &mut invalid,
    );
    read_choice(
        settings,
        "encoder",
        &mut target.encoder,
        &["cpu", "nvidia", "intel", "amd"],
        &mut invalid,
    );
    read_choice(
        settings,
        "gpu_preset",
        &mut target.gpu_preset,
        &["p1", "p2", "p3", "p4", "p5", "p6", "p7"],
        &mut invalid,
    );
    read_choice(
        settings,
        "processing_mode",
        &mut target.processing_mode,
        &["sequential", "concurrent"],
        &mut invalid,
    );
    if let Some(value) = settings.get("gpu_quality") {
        match value.as_u64().filter(|value| *value <= 51) {
            Some(value) => target.gpu_quality = value as u8,
            None => invalid.push("gpu_quality"),
        }
    }
    if let Some(value) = settings.get("max_concurrent_files") {
        match value.as_u64().filter(|value| (2..=4).contains(value)) {
            Some(value) => target.max_concurrent_files = value as u8,
            None => invalid.push("max_concurrent_files"),
        }
    }
    if let Some(value) = settings.get("crf") {
        match value.as_u64().filter(|value| (18..=28).contains(value)) {
            Some(value) => target.crf = value as u8,
            None => invalid.push("crf"),
        }
    }
    read_number(
        settings,
        "reserve_gib",
        &mut target.reserve_gib,
        |value| (50.0..=300.0).contains(&value),
        &mut invalid,
    );
    read_number(
        settings,
        "max_batch_gib",
        &mut target.max_batch_gib,
        |value| value == 0.0 || (1.0..=400.0).contains(&value),
        &mut invalid,
    );
    read_number(
        settings,
        "min_saving_percent",
        &mut target.min_saving_percent,
        |value| (0.0..=99.9).contains(&value),
        &mut invalid,
    );
    read_bool(
        settings,
        "move_originals",
        &mut target.move_originals,
        &mut invalid,
    );
    read_bool(
        settings,
        "replace_originals",
        &mut target.replace_originals,
        &mut invalid,
    );
    read_bool(
        settings,
        "open_when_done",
        &mut target.open_when_done,
        &mut invalid,
    );
    read_bool(
        settings,
        "include_efficient_codecs",
        &mut target.include_efficient_codecs,
        &mut invalid,
    );
    if let Some(value) = settings.get("max_height") {
        match value
            .as_u64()
            .filter(|value| [0, 480, 720, 1080, 1440, 2160].contains(value))
        {
            Some(value) => target.max_height = value as u32,
            None => invalid.push("max_height"),
        }
    }
    // Preferences configure new jobs; saved batch snapshots retain their own
    // layout through Settings' separate legacy deserialisation default.
    read_choice(
        settings,
        "output_scope",
        &mut target.output_scope,
        &["legacy", "source-root", "selected-folders"],
        &mut invalid,
    );
    if let Some(value) = settings.get("advanced_encoding") {
        match serde_json::from_value::<crate::model::AdvancedEncoding>(value.clone()) {
            Ok(advanced) => {
                let mut candidate = target.clone();
                candidate.advanced_encoding = advanced;
                if candidate.validate_encoding().is_ok() {
                    target.advanced_encoding = candidate.advanced_encoding;
                } else {
                    invalid.push("advanced_encoding");
                }
            }
            _ => invalid.push("advanced_encoding"),
        }
    }
    // Exclusions deliberately remain empty: avoiding a file is a decision for
    // the current session, not a permanent preference hidden on the next scan.
    target.excluded_paths.clear();
    read_number(
        object,
        "ManualBatchGiB",
        &mut loaded.preferences.manual_batch_gib,
        |value| (1.0..=400.0).contains(&value),
        &mut invalid,
    );
    // An active manual cap has one authoritative value. Older or hand-edited
    // documents must not show a different slider value from the engine's cap.
    if target.max_batch_gib > 0.0 {
        loaded.preferences.manual_batch_gib = target.max_batch_gib;
    }
    if let Some(setup) = object.get("Setup") {
        if let Some(setup) = setup.as_object() {
            read_path(
                setup,
                "destination",
                &mut loaded.preferences.setup.destination,
                true,
                &mut invalid,
            );
            read_bool(
                setup,
                "desktop_shortcut",
                &mut loaded.preferences.setup.desktop_shortcut,
                &mut invalid,
            );
            read_bool(
                setup,
                "start_menu_shortcut",
                &mut loaded.preferences.setup.start_menu_shortcut,
                &mut invalid,
            );
        } else {
            invalid.push("Setup");
        }
    }
    if !invalid.is_empty() {
        loaded.warning = Some(format!(
            "Some saved settings were invalid and have been reset to their defaults: {}.",
            invalid.join(", ")
        ));
    }
    if let Some(warning) = navigation_warning {
        loaded.warning = Some(match loaded.warning.take() {
            Some(existing) => format!("{warning} {existing}"),
            None => warning,
        });
    }
    Ok(loaded)
}

fn navigation_order(document: &Value) -> Result<u64> {
    match document.get("NavigationOrderVersion") {
        None => Ok(1),
        Some(value) => match value.as_u64() {
            Some(version @ 1..=NAVIGATION_ORDER_VERSION) => Ok(version),
            _ => Err("Saved navigation settings use an unsupported order version. Default shortcuts are being used, and these settings will not be overwritten.".into()),
        },
    }
}

fn valid_path(value: &str, allow_empty: bool) -> bool {
    if value.is_empty() {
        return allow_empty;
    }
    value.encode_utf16().count() <= 32_767 && check_absolute(Path::new(value)).is_ok()
}
fn read_path(
    object: &Map<String, Value>,
    key: &'static str,
    target: &mut String,
    allow_empty: bool,
    invalid: &mut Vec<&'static str>,
) {
    if let Some(value) = object.get(key) {
        match value
            .as_str()
            .filter(|value| valid_path(value, allow_empty))
        {
            Some(value) => *target = value.into(),
            None => invalid.push(key),
        }
    }
}
fn read_choice(
    object: &Map<String, Value>,
    key: &'static str,
    target: &mut String,
    choices: &[&str],
    invalid: &mut Vec<&'static str>,
) {
    if let Some(value) = object.get(key) {
        match value.as_str().filter(|value| choices.contains(value)) {
            Some(value) => *target = value.into(),
            None => invalid.push(key),
        }
    }
}
fn read_number(
    object: &Map<String, Value>,
    key: &'static str,
    target: &mut f64,
    valid: impl Fn(f64) -> bool,
    invalid: &mut Vec<&'static str>,
) {
    if let Some(value) = object.get(key) {
        match value
            .as_f64()
            .filter(|value| value.is_finite() && valid(*value))
        {
            Some(value) => *target = value,
            None => invalid.push(key),
        }
    }
}
fn read_bool(
    object: &Map<String, Value>,
    key: &'static str,
    target: &mut bool,
    invalid: &mut Vec<&'static str>,
) {
    if let Some(value) = object.get(key) {
        match value.as_bool() {
            Some(value) => *target = value,
            None => invalid.push(key),
        }
    }
}

fn encoded(preferences: &SavedPreferences) -> Result<Vec<u8>> {
    let mut preferences = preferences.clone();
    preferences.settings.excluded_paths.clear();
    if !preferences.application.remember_source {
        preferences.settings.source.clear();
    }
    if !preferences.application.remember_output {
        preferences.settings.output.clear();
    }
    let document = serde_json::json!({ "Language": "en-GB", "SchemaVersion": SCHEMA_VERSION, "NavigationOrderVersion":NAVIGATION_ORDER_VERSION, "Settings": preferences.settings, "ManualBatchGiB": preferences.manual_batch_gib, "Setup": preferences.setup,"Application":preferences.application });
    // Apply exactly the same validation on write. Invalid text being edited in
    // a path field is not allowed to destroy the previous usable preferences.
    let validated = decode(&document)?;
    if validated.warning.is_some() {
        return Err("Settings were not saved because a path or setting value is invalid. The previous saved settings have been retained.".into());
    }
    let mut bytes = serde_json::to_vec_pretty(&document)
        .map_err(|error| format!("Serialise settings: {error}"))?;
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(
            "Settings exceed the 256 KiB limit; the previous settings have been retained.".into(),
        );
    }
    Ok(bytes)
}

fn refuse_newer_schema(path: &Path) -> Result<()> {
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("Check saved settings before replacement: {error}")),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("Read existing settings information: {error}"))?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 {
        return Err(
            "The settings file cannot be a link or directory; existing data has been retained."
                .into(),
        );
    }
    // A malformed or oversized document may be replaced after the user makes
    // a real edit, but an intelligible newer schema is always protected.
    if metadata.len() <= MAX_FILE_BYTES {
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("Read existing settings before replacement: {error}"))?;
        if let Ok(document) = serde_json::from_slice::<Value>(&bytes) {
            if document
                .get("SchemaVersion")
                .and_then(Value::as_u64)
                .is_some_and(|version| version > SCHEMA_VERSION)
            {
                return Err("A newer app version has saved these settings. This version will not overwrite that settings file.".into());
            }
            if navigation_order(&document).is_err() {
                return Err("Saved navigation settings use an unsupported order version. Existing settings have been retained.".into());
            }
        }
    }
    Ok(())
}

fn save_to(path: &Path, preferences: &SavedPreferences) -> Result<()> {
    let bytes = encoded(preferences)?;
    save_settings_bytes(path, &bytes, refuse_newer_schema)
}

pub(crate) fn save_settings_bytes(
    path: &Path,
    bytes: &[u8],
    check_existing: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Settings exceed the 256 KiB limit; existing data has been retained.".into());
    }
    save_document_bytes(path, bytes, MAX_FILE_BYTES, check_existing)
}

pub(crate) fn save_document_bytes(
    path: &Path,
    bytes: &[u8],
    maximum: u64,
    mut check_existing: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    check_absolute(path)?;
    if bytes.len() as u64 > maximum {
        return Err(
            "The saved record exceeds its size limit; existing data has been retained.".into(),
        );
    }
    let folder = path
        .parent()
        .ok_or("The settings file has no parent folder.")?;
    let _pins = pin_directories(folder, true)?.ok_or("The settings folder is unavailable.")?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 => {
            return Err(
                "The settings file cannot be a link or directory; existing data has been retained."
                    .into(),
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Inspect existing settings: {error}")),
    }
    check_existing(path)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = folder.join(format!(
        ".settings-en-GB.{}-{stamp}-{sequence}.tmp",
        std::process::id()
    ));
    // Delete sharing permits the atomic rename while this exact file remains
    // open for read-back verification and handle-based cleanup on failure.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .access_mode(0xC001_0000)
        .create_new(true)
        .share_mode(5)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(&temporary)
        .map_err(|error| format!("Create temporary settings: {error}"))?;
    let publish = (|| -> Result<()> {
        file.write_all(bytes)
            .map_err(|error| format!("Write settings: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Flush settings: {error}"))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|error| format!("Rewind settings: {error}"))?;
        let mut verified = Vec::new();
        file.read_to_end(&mut verified)
            .map_err(|error| format!("Verify settings: {error}"))?;
        if verified != bytes {
            return Err("The saved settings failed read-back verification; previous settings have been retained.".into());
        }
        check_existing(path)?;
        // Rename the verified object through its held handle. A replacement at
        // the temporary pathname must never become the published settings.
        #[repr(C)]
        struct RenameInformation {
            replace_if_exists: u32,
            root_directory: isize,
            name_length: u32,
            name: [u16; 1],
        }
        // SetFileInformationByHandle resolves an absolute Win32 destination
        // consistently across supported Windows versions. Parent handles stay
        // pinned without delete sharing throughout this operation.
        let name: Vec<u16> = path.as_os_str().encode_wide().collect();
        let name_bytes = name
            .len()
            .checked_mul(2)
            .ok_or("The settings name is too long.")?;
        let size = std::mem::offset_of!(RenameInformation, name)
            .checked_add(name_bytes + 2)
            .ok_or("The settings name is too long.")?
            .max(std::mem::size_of::<RenameInformation>());
        let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
        let information = storage.as_mut_ptr().cast::<RenameInformation>();
        unsafe {
            (*information).replace_if_exists = 1;
            (*information).root_directory = 0;
            (*information).name_length =
                u32::try_from(name_bytes).map_err(|_| "The settings name is too long.")?;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                std::ptr::addr_of_mut!((*information).name).cast::<u16>(),
                name.len(),
            );
            if SetFileInformationByHandle(
                file.as_raw_handle() as isize,
                3,
                information.cast(),
                u32::try_from(size).map_err(|_| "The settings name is too long.")?,
            ) == 0
            {
                return Err(format!(
                    "Publish settings atomically: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(())
    })();
    if publish.is_err() {
        let delete = 1u8;
        unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as isize,
                4,
                (&delete as *const u8).cast(),
                1,
            );
        }
    }
    publish
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestFolder(PathBuf);
    impl TestFolder {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "video-compression-preferences-{}-{stamp}-{}",
                std::process::id(),
                TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn file(&self) -> PathBuf {
            self.0.join(FILE_NAME)
        }
    }
    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn document() -> Value {
        serde_json::from_slice(&encoded(&SavedPreferences::default()).unwrap()).unwrap()
    }

    #[test]
    fn table_layouts_and_technical_columns_round_trip_without_session_data() {
        let mut preferences = SavedPreferences::default();
        preferences.settings.crf = 27;
        preferences.application.queue_show_technical_columns = true;
        preferences.application.table_layouts.insert(
            "integrity-results".into(),
            crate::ui_table::SavedLayout {
                widths: vec![65.0, 320.0, 100.0],
                manual: vec![false, true, false],
                sort: Some((2, false)),
            },
        );
        let value: Value = serde_json::from_slice(&encoded(&preferences).unwrap()).unwrap();
        let loaded = decode(&value).unwrap();
        assert!(loaded.warning.is_none());
        assert_eq!(
            loaded.preferences.application.table_layouts,
            preferences.application.table_layouts
        );
        assert!(loaded.preferences.application.queue_show_technical_columns);
        assert_eq!(loaded.preferences.settings.crf, 27);
        assert!(
            !value["Application"]["table_layouts"]
                .to_string()
                .contains("selected")
        );
        let mut legacy = value;
        legacy["Application"]
            .as_object_mut()
            .unwrap()
            .remove("table_layouts");
        legacy["Application"]
            .as_object_mut()
            .unwrap()
            .remove("queue_show_technical_columns");
        let defaults = decode(&legacy).unwrap();
        assert!(defaults.warning.is_none());
        assert!(defaults.preferences.application.table_layouts.is_empty());
        assert!(
            !defaults
                .preferences
                .application
                .queue_show_technical_columns
        );
    }

    #[test]
    fn invalid_table_layouts_preserve_other_preferences_and_cannot_be_saved() {
        for layout in [
            serde_json::json!({"widths":[0],"manual":[true],"sort":null}),
            serde_json::json!({"widths":[2401],"manual":[true],"sort":null}),
            serde_json::json!({"widths":[100],"manual":[],"sort":null}),
            serde_json::json!({"widths":[100],"manual":[false],"sort":[1,true]}),
        ] {
            let mut value = document();
            value["Settings"]["crf"] = serde_json::json!(27);
            value["Application"]["table_layouts"] = serde_json::json!({"generated-table":layout});
            let loaded = decode(&value).unwrap();
            assert!(loaded.warning.is_some());
            assert!(loaded.preferences.application.table_layouts.is_empty());
            assert_eq!(loaded.preferences.settings.crf, 27);
        }
        let mut invalid = SavedPreferences::default();
        invalid.application.table_layouts.insert(
            "generated-table".into(),
            crate::ui_table::SavedLayout {
                widths: vec![f32::INFINITY],
                manual: vec![true],
                sort: None,
            },
        );
        assert!(encoded(&invalid).is_err());
    }

    #[test]
    fn cpu_budget_preferences_keep_independent_modes_and_reject_invalid_limits() {
        let folder = TestFolder::new();
        let mut saved = SavedPreferences::default();
        assert_eq!(saved.application.cpu_limit_percent, 100);
        assert_eq!(saved.application.background_cpu_limit_percent, 50);
        assert!(!saved.application.background_processing);
        saved.application.cpu_limit_percent = 85;
        saved.application.background_cpu_limit_percent = 35;
        saved.application.background_processing = true;
        save_to(&folder.file(), &saved).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.preferences.application, saved.application);
        for invalid in [
            serde_json::json!(0),
            serde_json::json!(9),
            serde_json::json!(101),
            serde_json::json!(-1),
            serde_json::json!(50.5),
            serde_json::json!("50"),
        ] {
            let mut value = document();
            value["Application"]["cpu_limit_percent"] = invalid.clone();
            value["Application"]["background_cpu_limit_percent"] = invalid;
            let loaded = decode(&value).unwrap();
            assert!(loaded.warning.is_some());
            assert_eq!(loaded.preferences.application.cpu_limit_percent, 100);
            assert_eq!(
                loaded.preferences.application.background_cpu_limit_percent,
                50
            );
        }
        let original = fs::read(folder.file()).unwrap();
        saved.application.cpu_limit_percent = 0;
        assert!(save_to(&folder.file(), &saved).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), original);
    }

    #[test]
    fn older_preferences_use_cpu_defaults_without_changing_other_choices() {
        let mut value = document();
        let application = value["Application"].as_object_mut().unwrap();
        for field in [
            "cpu_limit_percent",
            "background_cpu_limit_percent",
            "background_processing",
        ] {
            application.remove(field);
        }
        value["Settings"]["crf"] = serde_json::json!(24);
        let loaded = decode(&value).unwrap();
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.preferences.settings.crf, 24);
        assert_eq!(loaded.preferences.application.cpu_limit_percent, 100);
        assert_eq!(
            loaded.preferences.application.background_cpu_limit_percent,
            50
        );
        assert!(!loaded.preferences.application.background_processing);
    }

    #[test]
    fn atomic_publication_uses_the_verified_handle_after_a_temporary_name_is_replaced() {
        let folder = TestFolder::new();
        let target = folder.file();
        fs::write(&target, b"previous generated settings").unwrap();
        let mut checks = 0;
        let mut replacement = None;
        save_settings_bytes(&target, b"verified generated settings", |_| {
            checks += 1;
            if checks == 2 {
                let temporary = fs::read_dir(&folder.0)
                    .unwrap()
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .find(|path| {
                        path.file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with(".settings-en-GB.")
                    })
                    .unwrap();
                fs::rename(&temporary, folder.0.join("renamed-owned.tmp")).unwrap();
                fs::write(&temporary, b"unrelated generated replacement").unwrap();
                replacement = Some(temporary);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(target).unwrap(), b"verified generated settings");
        assert_eq!(
            fs::read(replacement.unwrap()).unwrap(),
            b"unrelated generated replacement"
        );
        assert!(!folder.0.join("renamed-owned.tmp").exists());
    }
    #[test]
    fn failed_publication_deletes_only_its_pinned_object_and_retains_previous_settings() {
        let folder = TestFolder::new();
        let target = folder.file();
        fs::write(&target, b"previous generated settings").unwrap();
        let mut checks = 0;
        let mut replacement = None;
        let result = save_settings_bytes(&target, b"verified generated settings", |_| {
            checks += 1;
            if checks == 2 {
                let temporary = fs::read_dir(&folder.0)
                    .unwrap()
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .find(|path| {
                        path.file_name()
                            .unwrap()
                            .to_string_lossy()
                            .starts_with(".settings-en-GB.")
                    })
                    .unwrap();
                fs::rename(&temporary, folder.0.join("renamed-owned.tmp")).unwrap();
                fs::write(&temporary, b"unrelated generated replacement").unwrap();
                replacement = Some(temporary);
                return Err("Generated late publication refusal".into());
            }
            Ok(())
        });
        assert!(result.unwrap_err().contains("late publication refusal"));
        assert_eq!(fs::read(target).unwrap(), b"previous generated settings");
        assert_eq!(
            fs::read(replacement.unwrap()).unwrap(),
            b"unrelated generated replacement"
        );
        assert!(!folder.0.join("renamed-owned.tmp").exists());
    }

    #[test]
    fn custom_themes_round_trip_with_the_selected_palette_and_other_preferences() {
        let folder = TestFolder::new();
        let mut active = SavedPreferences::default();
        active.application.custom_themes = vec![
            crate::themes::CustomTheme::from_builtin("custom-test-a", "Readable A", "neon-purple"),
            crate::themes::CustomTheme::from_builtin("custom-test-b", "Readable B", "forest-dark"),
        ];
        active.application.theme = "custom-test-b".into();
        active.settings.crf = 26;
        save_to(&folder.file(), &active).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.preferences.application, active.application);
        assert_eq!(loaded.preferences.settings.crf, 26);
        active.application.custom_themes.clear();
        active.application.theme = "neon-purple".into();
        save_to(&folder.file(), &active).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.preferences.application.custom_themes.is_empty());
        assert_eq!(loaded.preferences.application.theme, "neon-purple");
    }

    #[test]
    fn invalid_custom_library_falls_back_without_losing_other_choices_or_prior_saved_data() {
        let folder = TestFolder::new();
        let mut active = SavedPreferences::default();
        active.settings.crf = 27;
        save_to(&folder.file(), &active).unwrap();
        let original = fs::read(folder.file()).unwrap();
        let custom =
            crate::themes::CustomTheme::from_builtin("custom-test-a", "Readable A", "neon-purple");
        active.application.custom_themes = vec![custom.clone(), custom];
        active.application.theme = "custom-test-a".into();
        assert!(save_to(&folder.file(), &active).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), original);
        let mut value = document();
        value["Settings"]["crf"] = serde_json::json!(27);
        value["Application"]["custom_themes"] =
            serde_json::to_value(&active.application.custom_themes).unwrap();
        value["Application"]["theme"] = serde_json::json!("custom-test-a");
        let loaded = decode(&value).unwrap();
        assert!(loaded.warning.is_some());
        assert!(loaded.preferences.application.custom_themes.is_empty());
        assert_eq!(loaded.preferences.application.theme, "neon-purple");
        assert_eq!(loaded.preferences.settings.crf, 27);
    }
    fn legacy_document(version: u64) -> Value {
        use crate::accessibility::{Action, KeyBinding, Shortcut};
        let mut value = document();
        value["NavigationOrderVersion"] = serde_json::json!(version);
        let count = if version == 3 { 7 } else { 9 };
        let bindings: Vec<_> = (0..count)
            .map(|index| KeyBinding {
                action: Action::TopTab(index),
                shortcut: Some(Shortcut {
                    key: (index + 1).to_string(),
                    ctrl: false,
                    alt: false,
                    shift: false,
                }),
            })
            .chain(
                crate::accessibility::default_bindings()
                    .into_iter()
                    .filter(|binding| {
                        !matches!(binding.action, Action::TopTab(_) | Action::OpenFormatGuide)
                            && (version == 3
                                || !matches!(
                                    binding.action,
                                    Action::OpenInstallSetup | Action::OpenAbout
                                ))
                    }),
            )
            .collect();
        value["Application"]["accessibility"]["bindings"] = serde_json::to_value(bindings).unwrap();
        value
    }

    #[test]
    fn legacy_default_navigation_adopts_new_number_keys_without_changing_other_choices() {
        let mut value = legacy_document(1);
        value
            .as_object_mut()
            .unwrap()
            .remove("NavigationOrderVersion");
        value["Settings"]["crf"] = serde_json::json!(27);
        value["Application"]["theme"] = serde_json::json!("forest-dark");
        value["Application"]["accessibility"]["zoom_percent"] = serde_json::json!(125);
        value["Application"]["accessibility"]["bindings"][9]["shortcut"] =
            serde_json::json!({"key":"F1","ctrl":false,"alt":false,"shift":false});
        let loaded = decode(&value).unwrap();
        assert!(loaded.writable);
        assert!(loaded.warning.is_none());
        let accessibility = &loaded.preferences.application.accessibility;
        for index in 0..crate::accessibility::TOP_TAB_LABELS.len() {
            assert_eq!(
                crate::accessibility::hint(
                    accessibility,
                    crate::accessibility::Action::TopTab(index)
                ),
                (index + 1).to_string()
            );
        }
        assert_eq!(
            crate::accessibility::hint(
                accessibility,
                crate::accessibility::Action::OpenInstallSetup
            ),
            "Unassigned"
        );
        assert_eq!(
            crate::accessibility::hint(accessibility, crate::accessibility::Action::OpenAbout),
            "Unassigned"
        );
        assert_eq!(
            crate::accessibility::hint(accessibility, crate::accessibility::Action::SubTab(0)),
            "F1"
        );
        assert_eq!(accessibility.zoom_percent, 125);
        assert_eq!(loaded.preferences.application.theme, "forest-dark");
        assert_eq!(loaded.preferences.settings.crf, 27);
    }

    #[test]
    fn customised_legacy_navigation_migrates_once_and_future_saves_mark_the_new_order() {
        for navigation_version in [None, Some(1), Some(2)] {
            let version = navigation_version.unwrap_or(1);
            let folder = TestFolder::new();
            let mut value = legacy_document(version);
            if navigation_version.is_none() {
                value
                    .as_object_mut()
                    .unwrap()
                    .remove("NavigationOrderVersion");
            }
            value["Application"]["accessibility"]["bindings"][0]["shortcut"] = Value::Null;
            value["Application"]["accessibility"]["bindings"][if version == 1 { 3 } else { 6 }]["shortcut"] =
                serde_json::json!({"key":"F2","ctrl":false,"alt":false,"shift":false});
            value["Application"]["accessibility"]["bindings"][5]["shortcut"] =
                serde_json::json!({"key":"F8","ctrl":false,"alt":false,"shift":false});
            value["Application"]["accessibility"]["bindings"][if version == 1 { 7 } else { 8 }]["shortcut"] =
                serde_json::json!({"key":"F9","ctrl":false,"alt":false,"shift":false});
            value["Application"]["accessibility"]["bindings"][18]["shortcut"] =
                serde_json::json!({"key":"1","ctrl":false,"alt":false,"shift":false});
            let loaded = decode(&value).unwrap();
            assert!(loaded.warning.is_none());
            assert!(loaded.writable);
            let accessibility = &loaded.preferences.application.accessibility;
            accessibility.validate().unwrap();
            assert_eq!(
                crate::accessibility::hint(accessibility, crate::accessibility::Action::TopTab(4)),
                "F2"
            );
            assert_eq!(
                crate::accessibility::hint(
                    accessibility,
                    crate::accessibility::Action::OpenFormatGuide
                ),
                if version == 1 { "5" } else { "4" }
            );
            assert_eq!(
                crate::accessibility::hint(accessibility, crate::accessibility::Action::TopTab(3)),
                if version == 1 { "9" } else { "5" }
            );
            assert_eq!(
                crate::accessibility::hint(
                    accessibility,
                    crate::accessibility::Action::OpenInstallSetup
                ),
                "F8"
            );
            assert_eq!(
                crate::accessibility::hint(accessibility, crate::accessibility::Action::OpenAbout),
                "F9"
            );
            assert_eq!(
                crate::accessibility::hint(accessibility, crate::accessibility::Action::ZoomIn),
                "1"
            );
            save_to(&folder.file(), &loaded.preferences).unwrap();
            let stored: Value = serde_json::from_slice(&fs::read(folder.file()).unwrap()).unwrap();
            assert_eq!(stored["NavigationOrderVersion"], NAVIGATION_ORDER_VERSION);
            let reloaded = load_from(&folder.file());
            assert!(reloaded.warning.is_none());
            assert_eq!(
                reloaded.preferences.application.accessibility,
                *accessibility
            );
            save_to(&folder.file(), &reloaded.preferences).unwrap();
            assert_eq!(
                load_from(&folder.file())
                    .preferences
                    .application
                    .accessibility,
                *accessibility
            );
        }
    }

    #[test]
    fn previous_navigation_version_migrates_defaults_and_custom_bindings_once() {
        use crate::accessibility::{Action, hint};
        for customise in [false, true] {
            let folder = TestFolder::new();
            let mut value = legacy_document(3);
            value["Settings"]["crf"] = serde_json::json!(26);
            value["Settings"]["max_frame_rate"] = serde_json::json!("30000/1001");
            value["Application"]["theme"] = serde_json::json!("forest-dark");
            value["Application"]["accessibility"]["zoom_percent"] = serde_json::json!(125);
            // Array entries retain their original semantic page before mapping.
            if customise {
                value["Application"]["accessibility"]["bindings"][3]["shortcut"] =
                    serde_json::json!({"key":"F2","ctrl":false,"alt":false,"shift":false});
            }
            let loaded = decode(&value).unwrap();
            assert!(loaded.writable);
            assert!(loaded.warning.is_none());
            let prefs = &loaded.preferences;
            let keys = &prefs.application.accessibility;
            assert_eq!(prefs.settings.crf, 26);
            assert_eq!(prefs.settings.max_frame_rate, "30000/1001");
            assert_eq!(prefs.application.theme, "forest-dark");
            assert_eq!(keys.zoom_percent, 125);
            for (index, default, custom) in [(3, "4", "5"), (4, "5", "6"), (5, "6", "7")] {
                assert_eq!(
                    hint(keys, Action::TopTab(index)),
                    if customise { custom } else { default }
                );
            }
            assert_eq!(
                hint(keys, Action::OpenFormatGuide),
                if customise { "F2" } else { "Unassigned" }
            );
            save_to(&folder.file(), prefs).unwrap();
            let stored: Value = serde_json::from_slice(&fs::read(folder.file()).unwrap()).unwrap();
            assert_eq!(stored["NavigationOrderVersion"], NAVIGATION_ORDER_VERSION);
            let reloaded = load_from(&folder.file());
            assert!(reloaded.warning.is_none());
            assert_eq!(reloaded.preferences.application, prefs.application);
            assert_eq!(reloaded.preferences.settings.max_frame_rate, "30000/1001");
        }
    }

    #[test]
    fn six_page_preferences_keep_existing_shortcuts_and_add_analysis_once() {
        use crate::accessibility::{ANALYSIS_TAB, Action, hint};
        for occupied in [false, true] {
            let folder = TestFolder::new();
            let mut previous = SavedPreferences::default();
            let keys = &mut previous.application.accessibility;
            keys.bindings
                .retain(|binding| binding.action != Action::TopTab(ANALYSIS_TAB));
            keys.zoom_percent = 175;
            for binding in &mut keys.bindings {
                match binding.action {
                    Action::TopTab(2) => binding.shortcut = None,
                    Action::TopTab(4) => binding.shortcut.as_mut().unwrap().key = "F2".into(),
                    Action::ZoomReset if occupied => {
                        binding.shortcut = Some(crate::accessibility::Shortcut {
                            key: "Digit7".into(),
                            ctrl: false,
                            alt: false,
                            shift: false,
                        });
                    }
                    _ => {}
                }
            }
            let original = keys.clone();
            let mut value = document();
            value["NavigationOrderVersion"] = serde_json::json!(4);
            value["Application"]["accessibility"] = serde_json::to_value(keys).unwrap();
            let migrated = decode(&value).unwrap();
            assert!(migrated.writable && migrated.warning.is_none());
            let keys = &migrated.preferences.application.accessibility;
            assert_eq!(keys.zoom_percent, 175);
            assert_eq!(
                hint(keys, Action::TopTab(ANALYSIS_TAB)),
                if occupied { "Unassigned" } else { "7" }
            );
            for existing in original.bindings {
                assert_eq!(
                    keys.bindings
                        .iter()
                        .find(|binding| binding.action == existing.action),
                    Some(&existing)
                );
            }
            save_to(&folder.file(), &migrated.preferences).unwrap();
            let reloaded = load_from(&folder.file());
            assert!(reloaded.writable && reloaded.warning.is_none());
            assert_eq!(reloaded.preferences.application.accessibility, *keys);
        }
    }

    #[test]
    fn unsupported_navigation_orders_retain_other_choices_and_block_replacement() {
        for marker in [
            serde_json::json!(NAVIGATION_ORDER_VERSION + 1),
            serde_json::json!(0),
            serde_json::json!("unknown"),
            Value::Null,
            serde_json::json!(true),
        ] {
            let folder = TestFolder::new();
            let mut value = document();
            value["NavigationOrderVersion"] = marker;
            value["Settings"]["crf"] = serde_json::json!(27);
            value["Application"]["theme"] = serde_json::json!("forest-dark");
            value["Application"]["accessibility"]["zoom_percent"] = serde_json::json!(125);
            value["Application"]["accessibility"]["bindings"][0]["shortcut"] = Value::Null;
            let bytes = serde_json::to_vec(&value).unwrap();
            fs::write(folder.file(), &bytes).unwrap();
            let loaded = load_from(&folder.file());
            assert!(!loaded.writable);
            assert!(loaded.warning.is_some());
            assert_eq!(loaded.preferences.settings.crf, 27);
            assert_eq!(loaded.preferences.application.theme, "forest-dark");
            assert_eq!(
                loaded.preferences.application.accessibility.zoom_percent,
                125
            );
            assert_eq!(
                loaded.preferences.application.accessibility.bindings,
                crate::accessibility::default_bindings()
            );
            assert!(save_to(&folder.file(), &loaded.preferences).is_err());
            assert_eq!(fs::read(folder.file()).unwrap(), bytes);
        }
    }

    #[test]
    fn conflicting_legacy_shortcuts_reset_accessibility_without_losing_other_choices() {
        let mut value = legacy_document(1);
        value
            .as_object_mut()
            .unwrap()
            .remove("NavigationOrderVersion");
        value["Settings"]["crf"] = serde_json::json!(27);
        value["Application"]["theme"] = serde_json::json!("forest-dark");
        value["Application"]["accessibility"]["bindings"][4]["shortcut"] =
            value["Application"]["accessibility"]["bindings"][3]["shortcut"].clone();
        let loaded = decode(&value).unwrap();
        assert!(loaded.warning.is_some());
        assert!(loaded.writable);
        assert_eq!(
            loaded.preferences.application.accessibility,
            crate::accessibility::AccessibilityPreferences::default()
        );
        assert_eq!(loaded.preferences.settings.crf, 27);
        assert_eq!(loaded.preferences.application.theme, "forest-dark");
    }

    #[test]
    fn preferences_round_trip_offline_paths_and_choices_without_session_exclusions() {
        let folder = TestFolder::new();
        let mut original = SavedPreferences::default();
        original.settings.source = "\\\\offline-server\\media\\Videos".into();
        original.settings.work = "Q:\\Unavailable drive\\Job storage".into();
        original.settings.output = "R:\\Compressed videos".into();
        original.settings.container = "mkv".into();
        original.settings.crf = 25;
        original.settings.preset = "slower".into();
        original.settings.reserve_gib = 155.0;
        original.settings.max_batch_gib = 88.0;
        original.settings.min_saving_percent = 4.5;
        original.settings.move_originals = false;
        original.settings.replace_originals = false;
        original.settings.open_when_done = true;
        original.settings.include_efficient_codecs = true;
        original.settings.max_height = 720;
        original.settings.excluded_paths = vec!["Q:\\session-only.mp4".into()];
        original.manual_batch_gib = 88.0;
        original.setup.destination = "T:\\Install here".into();
        original.setup.desktop_shortcut = false;
        original.application = AppPreferences {
            show_notification_icon: false,
            minimise_to_tray: true,
            close_to_tray: true,
            remember_source: true,
            remember_output: true,
            prevent_sleep: false,
            theme: "forest-dark".into(),
            ..Default::default()
        };
        save_to(&folder.file(), &original).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.warning.is_none());
        assert!(loaded.writable);
        original.settings.excluded_paths.clear();
        assert_eq!(
            serde_json::to_value(original).unwrap(),
            serde_json::to_value(loaded.preferences).unwrap()
        );
        let stored: Value = serde_json::from_slice(&fs::read(folder.file()).unwrap()).unwrap();
        assert_eq!(stored["Language"], "en-GB");
        assert_eq!(stored["SchemaVersion"], 1);
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
    }

    #[test]
    fn missing_preferences_do_not_create_folders_or_files() {
        let folder = TestFolder::new();
        let missing = folder.0.join("not-created").join(FILE_NAME);
        let loaded = load_from(&missing);
        assert!(loaded.warning.is_none());
        assert!(loaded.writable);
        assert!(!missing.parent().unwrap().exists());
        assert_eq!(loaded.preferences.settings.crf, 20);
    }

    #[test]
    fn application_preferences_migrate_defaults_and_reject_invalid_flags() {
        let mut value = document();
        value.as_object_mut().unwrap().remove("Application");
        assert_eq!(
            decode(&value).unwrap().preferences.application,
            AppPreferences::default()
        );
        value["Application"] = serde_json::json!({"show_notification_icon":"yes","minimise_to_tray":true,"close_to_tray":false});
        let loaded = decode(&value).unwrap();
        assert!(loaded.warning.is_some());
        assert!(loaded.preferences.application.show_notification_icon);
        assert!(loaded.preferences.application.minimise_to_tray);
        assert!(!loaded.preferences.application.close_to_tray);
    }

    #[test]
    fn accessibility_choices_round_trip_and_invalid_shortcuts_preserve_other_preferences() {
        let folder = TestFolder::new();
        let mut active = SavedPreferences::default();
        active.application.accessibility.zoom_percent = 150;
        active.application.accessibility.larger_controls = true;
        active.application.accessibility.reduced_motion = true;
        active.application.accessibility.bindings[0].shortcut = None;
        save_to(&folder.file(), &active).unwrap();
        assert_eq!(
            load_from(&folder.file())
                .preferences
                .application
                .accessibility,
            active.application.accessibility
        );
        let mut value = document();
        value["Application"]["theme"] = serde_json::json!("forest-dark");
        value["Application"]["accessibility"]["zoom_percent"] = serde_json::json!(500);
        let loaded = decode(&value).unwrap();
        assert!(loaded.warning.is_some());
        assert_eq!(loaded.preferences.application.theme, "forest-dark");
        assert_eq!(
            loaded.preferences.application.accessibility,
            crate::accessibility::AccessibilityPreferences::default()
        );
        let original = fs::read(folder.file()).unwrap();
        active.application.accessibility.bindings[1].shortcut =
            active.application.accessibility.bindings[2]
                .shortcut
                .clone();
        assert!(save_to(&folder.file(), &active).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), original);
    }

    #[test]
    fn source_and_output_selection_persistence_is_independent() {
        for source in [r"T:\offline\library", r"T:\offline\one-video.mkv"] {
            for remember_source in [false, true] {
                for remember_output in [false, true] {
                    let folder = TestFolder::new();
                    let mut active = SavedPreferences::default();
                    active.settings.source = source.into();
                    active.settings.output = r"T:\offline\separate-output".into();
                    active.settings.work = r"T:\offline\job-storage".into();
                    active.settings.encoder = "nvidia".into();
                    active.settings.gpu_quality = 27;
                    active.settings.gpu_preset = "p5".into();
                    active.settings.processing_mode = "concurrent".into();
                    active.settings.max_concurrent_files = 3;
                    active.application.remember_source = remember_source;
                    active.application.remember_output = remember_output;
                    save_to(&folder.file(), &active).unwrap();
                    let loaded = load_from(&folder.file());
                    assert!(loaded.warning.is_none());
                    assert_eq!(
                        loaded.preferences.settings.source,
                        if remember_source { source } else { "" }
                    );
                    assert_eq!(
                        loaded.preferences.settings.output,
                        if remember_output {
                            active.settings.output.as_str()
                        } else {
                            ""
                        }
                    );
                    assert_eq!(loaded.preferences.settings.work, active.settings.work);
                    assert_eq!(loaded.preferences.settings.encoder, "nvidia");
                    assert_eq!(loaded.preferences.settings.gpu_quality, 27);
                    assert_eq!(loaded.preferences.settings.gpu_preset, "p5");
                    assert_eq!(loaded.preferences.settings.processing_mode, "concurrent");
                    assert_eq!(loaded.preferences.settings.max_concurrent_files, 3);
                    // Saving a sanitised snapshot must not change the active run's selections.
                    assert_eq!(active.settings.source, source);
                    assert_eq!(active.settings.output, r"T:\offline\separate-output");
                }
            }
        }
    }

    #[test]
    fn disabling_remember_flags_clears_previously_saved_selections_only() {
        let folder = TestFolder::new();
        let mut active = SavedPreferences::default();
        active.settings.source = r"T:\offline\library".into();
        active.settings.output = r"T:\offline\output".into();
        active.settings.work = r"T:\offline\job-storage".into();
        active.settings.crf = 25;
        active.application.remember_source = true;
        active.application.remember_output = true;
        save_to(&folder.file(), &active).unwrap();
        active.application.remember_source = false;
        save_to(&folder.file(), &active).unwrap();
        let first = load_from(&folder.file());
        assert!(first.preferences.settings.source.is_empty());
        assert_eq!(first.preferences.settings.output, active.settings.output);
        active.application.remember_output = false;
        save_to(&folder.file(), &active).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.preferences.settings.source.is_empty());
        assert!(loaded.preferences.settings.output.is_empty());
        assert_eq!(loaded.preferences.settings.work, active.settings.work);
        assert_eq!(loaded.preferences.settings.crf, 25);
        let stored: Value = serde_json::from_slice(&fs::read(folder.file()).unwrap()).unwrap();
        assert_eq!(stored["Settings"]["source"], "");
        assert_eq!(stored["Settings"]["output"], "");
        assert!(!active.settings.source.is_empty());
        assert!(!active.settings.output.is_empty());
    }

    #[test]
    fn older_preferences_do_not_restore_selections_without_an_explicit_choice() {
        let mut value = document();
        value["Settings"]["source"] = serde_json::json!(r"T:\offline\library");
        value["Settings"]["output"] = serde_json::json!(r"T:\offline\output");
        value["Settings"]["work"] = serde_json::json!(r"T:\offline\job-storage");
        value.as_object_mut().unwrap().remove("Application");
        for key in [
            "encoder",
            "gpu_quality",
            "gpu_preset",
            "processing_mode",
            "max_concurrent_files",
            "advanced_encoding",
            "output_scope",
        ] {
            value["Settings"].as_object_mut().unwrap().remove(key);
        }
        let loaded = decode(&value).unwrap();
        assert!(loaded.warning.is_none());
        assert!(loaded.preferences.settings.source.is_empty());
        assert!(loaded.preferences.settings.output.is_empty());
        assert_eq!(loaded.preferences.settings.work, r"T:\offline\job-storage");
        assert!(loaded.preferences.application.prevent_sleep);
        assert_eq!(loaded.preferences.settings.encoder, "cpu");
        assert_eq!(loaded.preferences.settings.gpu_quality, 24);
        assert_eq!(loaded.preferences.settings.gpu_preset, "p6");
        assert_eq!(loaded.preferences.settings.processing_mode, "sequential");
        assert_eq!(loaded.preferences.settings.max_concurrent_files, 2);
        assert_eq!(
            loaded.preferences.settings.advanced_encoding,
            crate::model::AdvancedEncoding::default()
        );
        assert_eq!(loaded.preferences.settings.output_scope, "source-root");
    }
    #[test]
    fn advanced_encoding_and_custom_profiles_round_trip_without_changing_locations() {
        let folder = TestFolder::new();
        let mut saved = SavedPreferences::default();
        saved.settings.encoder = "intel".into();
        saved.settings.container = "mkv".into();
        saved.settings.advanced_encoding.video_codec = "h264".into();
        saved.settings.advanced_encoding.audio_mode = "aac".into();
        saved.settings.advanced_encoding.audio_bitrate_kbps = 192;
        saved.settings.advanced_encoding.crop_left = 8;
        saved.settings.advanced_encoding.denoise = "light".into();
        saved.application.encoding_profiles.push(
            crate::encoding_profiles::EncodingProfile::create("Lecture", &saved.settings).unwrap(),
        );
        let before = serde_json::to_value(&saved.settings).unwrap();
        save_to(&folder.file(), &saved).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.warning.is_none());
        assert_eq!(
            loaded.preferences.settings.advanced_encoding,
            saved.settings.advanced_encoding
        );
        assert_eq!(loaded.preferences.settings.encoder, "intel");
        assert_eq!(
            loaded.preferences.application.encoding_profiles,
            saved.application.encoding_profiles
        );
        assert_eq!(serde_json::to_value(&saved.settings).unwrap(), before);
        let original = fs::read(folder.file()).unwrap();
        saved.application.encoding_profiles[0]
            .options
            .advanced_encoding
            .video_codec = "unknown".into();
        assert!(save_to(&folder.file(), &saved).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), original);
    }

    #[test]
    fn completion_sound_round_trip_preserves_other_preferences_and_rejects_bad_volume() {
        let folder = TestFolder::new();
        let mut saved = SavedPreferences::default();
        saved.application.theme = "firefly-inspired".into();
        saved.application.completion_sound.selected = "warm".into();
        saved.application.completion_sound.volume = 37;
        saved.application.completion_sound.move_original = false;
        save_to(&folder.file(), &saved).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.preferences.application, saved.application);
        let original = fs::read(folder.file()).unwrap();
        saved.application.completion_sound.volume = 101;
        assert!(save_to(&folder.file(), &saved).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), original);
    }

    #[test]
    fn corrupt_and_future_preferences_are_preserved() {
        let folder = TestFolder::new();
        fs::write(folder.file(), b"{broken").unwrap();
        let corrupt = load_from(&folder.file());
        assert!(corrupt.warning.is_some());
        assert!(corrupt.writable);
        assert_eq!(fs::read(folder.file()).unwrap(), b"{broken");
        let mut future = document();
        future["SchemaVersion"] = serde_json::json!(2);
        future["Settings"]["crf"] = serde_json::json!(27);
        let bytes = serde_json::to_vec(&future).unwrap();
        fs::write(folder.file(), &bytes).unwrap();
        let loaded = load_from(&folder.file());
        assert!(!loaded.writable);
        assert!(loaded.warning.unwrap().contains("newer app version"));
        assert_eq!(loaded.preferences.settings.crf, 20);
        assert_eq!(fs::read(folder.file()).unwrap(), bytes);
        assert!(save_to(&folder.file(), &SavedPreferences::default()).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), bytes);
    }

    #[test]
    fn individual_invalid_values_reset_without_losing_valid_choices() {
        let mut value = document();
        value["Application"]["remember_source"] = serde_json::json!(true);
        value["Settings"]["work"] = serde_json::json!("relative\\folder");
        value["Settings"]["source"] = serde_json::json!("\\\\offline\\media");
        value["Settings"]["container"] = serde_json::json!("avi");
        value["Settings"]["crf"] = serde_json::json!(0);
        value["Settings"]["reserve_gib"] = serde_json::json!(301);
        value["Settings"]["max_batch_gib"] = serde_json::json!(-1);
        value["Settings"]["max_height"] = serde_json::json!(900);
        value["Settings"]["preset"] = serde_json::json!("slow");
        value["Settings"]["min_saving_percent"] = serde_json::json!(100);
        value["Settings"]["move_originals"] = serde_json::json!("yes");
        value["Settings"]["encoder"] = serde_json::json!("unknown");
        value["Settings"]["gpu_quality"] = serde_json::json!(52);
        value["Settings"]["gpu_preset"] = serde_json::json!("p0");
        value["Settings"]["processing_mode"] = serde_json::json!("parallel");
        value["Settings"]["max_concurrent_files"] = serde_json::json!(1);
        value["ManualBatchGiB"] = serde_json::json!(401);
        value["Setup"]["destination"] = serde_json::json!("install");
        let loaded = decode(&value).unwrap();
        let defaults = SavedPreferences::default();
        assert!(loaded.warning.is_some());
        assert_eq!(loaded.preferences.settings.work, defaults.settings.work);
        assert_eq!(loaded.preferences.settings.crf, 20);
        assert_eq!(loaded.preferences.settings.container, "original");
        assert_eq!(loaded.preferences.settings.reserve_gib, 100.0);
        assert_eq!(loaded.preferences.settings.max_batch_gib, 0.0);
        assert_eq!(loaded.preferences.settings.max_height, 0);
        assert_eq!(loaded.preferences.settings.min_saving_percent, 10.0);
        assert!(loaded.preferences.settings.move_originals);
        assert_eq!(loaded.preferences.settings.encoder, "cpu");
        assert_eq!(loaded.preferences.settings.gpu_quality, 24);
        assert_eq!(loaded.preferences.settings.gpu_preset, "p6");
        assert_eq!(loaded.preferences.settings.processing_mode, "sequential");
        assert_eq!(loaded.preferences.settings.max_concurrent_files, 2);
        assert_eq!(loaded.preferences.settings.source, "\\\\offline\\media");
        assert_eq!(loaded.preferences.settings.preset, "slow");
        assert_eq!(loaded.preferences.manual_batch_gib, 100.0);
        assert!(loaded.preferences.setup.destination.is_empty());
        value["Settings"]["max_batch_gib"] = serde_json::json!(65);
        value["ManualBatchGiB"] = serde_json::json!(120);
        assert_eq!(decode(&value).unwrap().preferences.manual_batch_gib, 65.0);
        value.as_object_mut().unwrap().remove("ManualBatchGiB");
        assert_eq!(decode(&value).unwrap().preferences.manual_batch_gib, 65.0);
    }

    #[test]
    fn frame_rate_and_shared_dock_choices_persist_with_safe_defaults() {
        let defaults = SavedPreferences::default();
        assert_eq!(defaults.settings.max_frame_rate, "original");
        assert_eq!(defaults.application.queue_dock_position, "bottom");
        assert_eq!(defaults.application.queue_dock_height, 300.0);
        assert_eq!(defaults.application.queue_dock_width, 520.0);
        assert!(!defaults.application.compression_sidebar_collapsed);
        assert!(defaults.application.queue_dock_collapsed);
        assert!(
            !defaults.application.queue_dock_height_manual
                && !defaults.application.queue_dock_width_manual
        );
        for (cap, _) in crate::model::FRAME_RATE_OPTIONS {
            for position in ["bottom", "right"] {
                let folder = TestFolder::new();
                let mut preferences = defaults.clone();
                preferences.settings.max_frame_rate = (*cap).into();
                preferences.settings.crf = 27;
                preferences.application.compression_sidebar_collapsed = true;
                preferences.application.queue_dock_position = position.into();
                preferences.application.queue_dock_height = 470.0;
                preferences.application.queue_dock_width = 830.0;
                preferences.application.queue_dock_collapsed = true;
                preferences.application.queue_dock_height_manual = true;
                preferences.application.queue_dock_width_manual = true;
                preferences.application.theme = "forest-dark".into();
                save_to(&folder.file(), &preferences).unwrap();
                let loaded = load_from(&folder.file());
                assert!(loaded.warning.is_none());
                assert_eq!(loaded.preferences.settings.max_frame_rate, *cap);
                assert_eq!(loaded.preferences.settings.crf, 27);
                assert_eq!(loaded.preferences.application, preferences.application);
            }
        }
        let mut missing = document();
        missing["Settings"]
            .as_object_mut()
            .unwrap()
            .remove("max_frame_rate");
        for key in [
            "compression_sidebar_collapsed",
            "queue_dock_position",
            "queue_dock_height",
            "queue_dock_width",
            "queue_dock_height_manual",
            "queue_dock_width_manual",
            "queue_dock_collapsed",
        ] {
            missing["Application"].as_object_mut().unwrap().remove(key);
        }
        let loaded = decode(&missing).unwrap();
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.preferences.settings.max_frame_rate, "original");
        assert_eq!(loaded.preferences.application, defaults.application);
    }

    #[test]
    fn invalid_frame_rate_and_dock_values_reset_only_the_affected_choice() {
        let invalid = [
            ("max_frame_rate", serde_json::json!("29.97")),
            ("max_frame_rate", Value::Null),
            ("max_frame_rate", serde_json::json!(25)),
            ("queue_dock_position", serde_json::json!("left")),
            ("queue_dock_height", serde_json::json!(139.9)),
            ("queue_dock_height", serde_json::json!(1600.1)),
            ("queue_dock_width", serde_json::json!(279.9)),
            ("queue_dock_width", serde_json::json!(2400.1)),
            ("queue_dock_collapsed", serde_json::json!("true")),
        ];
        for (key, bad) in invalid {
            let mut value = document();
            value["Settings"]["crf"] = serde_json::json!(27);
            value["Application"]["theme"] = serde_json::json!("forest-dark");
            value["Application"]["queue_dock_position"] = serde_json::json!("right");
            value["Application"]["queue_dock_height"] = serde_json::json!(470);
            value["Application"]["queue_dock_width"] = serde_json::json!(830);
            value["Application"]["queue_dock_collapsed"] = serde_json::json!(true);
            value["Settings"]["max_frame_rate"] = serde_json::json!("25");
            value[if key == "max_frame_rate" {
                "Settings"
            } else {
                "Application"
            }][key] = bad;
            let loaded = decode(&value).unwrap();
            assert!(
                loaded
                    .warning
                    .as_ref()
                    .is_some_and(|warning| warning.contains(key))
            );
            let expected = AppPreferences::default();
            let actual = &loaded.preferences.application;
            assert_eq!(loaded.preferences.settings.crf, 27);
            assert_eq!(actual.theme, "forest-dark");
            assert_eq!(
                loaded.preferences.settings.max_frame_rate,
                if key == "max_frame_rate" {
                    "original"
                } else {
                    "25"
                }
            );
            assert_eq!(
                actual.queue_dock_position,
                if key == "queue_dock_position" {
                    "bottom"
                } else {
                    "right"
                }
            );
            assert_eq!(
                actual.queue_dock_height,
                if key == "queue_dock_height" {
                    expected.queue_dock_height
                } else {
                    470.0
                }
            );
            assert_eq!(
                actual.queue_dock_width,
                if key == "queue_dock_width" {
                    expected.queue_dock_width
                } else {
                    830.0
                }
            );
            assert!(actual.queue_dock_collapsed);
        }
    }

    #[test]
    fn invalid_dock_or_frame_rate_edits_cannot_replace_saved_preferences() {
        let folder = TestFolder::new();
        let mut preferences = SavedPreferences::default();
        save_to(&folder.file(), &preferences).unwrap();
        let original = fs::read(folder.file()).unwrap();
        preferences.settings.max_frame_rate = "120".into();
        assert!(save_to(&folder.file(), &preferences).is_err());
        preferences.settings.max_frame_rate = "25".into();
        preferences.application.queue_dock_height = f32::NAN;
        assert!(save_to(&folder.file(), &preferences).is_err());
        preferences.application.queue_dock_height = 300.0;
        preferences.application.queue_dock_width = f32::INFINITY;
        assert!(save_to(&folder.file(), &preferences).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), original);
        for (height, width) in [(140.0, 280.0), (1600.0, 2400.0)] {
            preferences.application.queue_dock_height = height;
            preferences.application.queue_dock_width = width;
            save_to(&folder.file(), &preferences).unwrap();
            let loaded = load_from(&folder.file());
            assert!(loaded.warning.is_none());
            assert_eq!(loaded.preferences.application.queue_dock_height, height);
            assert_eq!(loaded.preferences.application.queue_dock_width, width);
        }
    }

    #[test]
    fn missing_fields_use_defaults_and_invalid_edits_keep_last_good_file() {
        let folder = TestFolder::new();
        let minimal = serde_json::json!({"Language":"en-GB", "SchemaVersion":1, "Settings":{"container":"mp4"}});
        let loaded = decode(&minimal).unwrap();
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.preferences.settings.crf, 20);
        assert_eq!(loaded.preferences.settings.container, "mp4");
        save_to(&folder.file(), &loaded.preferences).unwrap();
        let bytes = fs::read(folder.file()).unwrap();
        let mut invalid = loaded.preferences;
        invalid.application.remember_source = true;
        invalid.settings.source = "typing relative path".into();
        assert!(save_to(&folder.file(), &invalid).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), bytes);
    }

    #[test]
    fn locked_start_does_not_reset_other_preferences() {
        let folder = TestFolder::new();
        let mut settings = SavedPreferences::default();
        settings.settings.crf = 27;
        save_to(&folder.file(), &settings).unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(folder.file())
            .unwrap();
        let loaded = load_from(&folder.file());
        drop(reader);
        assert!(!loaded.writable && loaded.warning.is_some());
        assert_eq!(load_from(&folder.file()).preferences.settings.crf, 27);
    }
    #[test]
    fn interrupted_atomic_publish_preserves_previous_settings() {
        let folder = TestFolder::new();
        let settings = SavedPreferences::default();
        save_to(&folder.file(), &settings).unwrap();
        let bytes = fs::read(folder.file()).unwrap();
        // A reader without delete sharing reproduces a file temporarily locked
        // by another process. Atomic replacement must fail without truncation.
        let _reader = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(folder.file())
            .unwrap();
        let mut changed = settings;
        changed.settings.crf = 27;
        assert!(save_to(&folder.file(), &changed).is_err());
        assert_eq!(fs::read(folder.file()).unwrap(), bytes);
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1);
    }

    #[test]
    fn oversized_preferences_and_directory_targets_are_rejected() {
        let folder = TestFolder::new();
        fs::write(folder.file(), vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
        let loaded = load_from(&folder.file());
        assert!(loaded.warning.unwrap().contains("256 KiB"));
        let target = folder.0.join("directory-target");
        fs::create_dir(&target).unwrap();
        assert!(save_to(&target, &SavedPreferences::default()).is_err());
        assert!(target.is_dir());
    }

    #[test]
    fn settings_junction_is_rejected_without_writing_to_its_target() {
        let folder = TestFolder::new();
        let target = folder.0.join("target");
        fs::create_dir(&target).unwrap();
        let link = folder.0.join("junction");
        let status = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "Cannot create the test junction: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let path = link.join(FILE_NAME);
        let loaded = load_from(&path);
        assert!(loaded.warning.is_some());
        assert!(save_to(&path, &SavedPreferences::default()).is_err());
        assert!(!target.join(FILE_NAME).exists());
        fs::remove_dir(&link).unwrap();
    }
}

#[cfg(test)]
mod multiple_instance_preference_tests {
    #[test]
    fn missing_option_defaults_off_and_explicit_choice_round_trips() {
        let old: super::AppPreferences = serde_json::from_str("{}").unwrap();
        assert!(!old.allow_multiple_instances);
        let new = super::AppPreferences {
            allow_multiple_instances: true,
            ..Default::default()
        };
        let loaded: super::AppPreferences =
            serde_json::from_value(serde_json::to_value(new).unwrap()).unwrap();
        assert!(loaded.allow_multiple_instances);
        let mut settings = super::SavedPreferences::default();
        settings.application.allow_multiple_instances = true;
        let bytes = super::encoded(&settings).unwrap();
        let mut doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            super::decode(&doc)
                .unwrap()
                .preferences
                .application
                .allow_multiple_instances
        );
        doc["Application"]
            .as_object_mut()
            .unwrap()
            .remove("allow_multiple_instances");
        assert!(
            !super::decode(&doc)
                .unwrap()
                .preferences
                .application
                .allow_multiple_instances
        );
    }
}

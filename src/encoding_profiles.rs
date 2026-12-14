// Language: en-GB
// Profiles contain encoding choices only; never locations or credentials.
use crate::model::{AdvancedEncoding, Settings};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

pub const MAX_DOCUMENT_BYTES: u64 = 64 * 1024;
pub const MAX_PROFILES: usize = 24;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodingOptions {
    pub container: String,
    pub crf: u8,
    pub preset: String,
    pub encoder: String,
    pub gpu_quality: u8,
    pub gpu_preset: String,
    pub max_height: u32,
    pub max_frame_rate: String,
    pub advanced_encoding: AdvancedEncoding,
}
impl EncodingOptions {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            container: settings.container.clone(),
            crf: settings.crf,
            preset: settings.preset.clone(),
            encoder: settings.encoder.clone(),
            gpu_quality: settings.gpu_quality,
            gpu_preset: settings.gpu_preset.clone(),
            max_height: settings.max_height,
            max_frame_rate: settings.max_frame_rate.clone(),
            advanced_encoding: settings.advanced_encoding.clone(),
        }
    }
    pub fn apply(&self, target: &mut Settings) -> Result<(), String> {
        self.validate()?;
        target.container = self.container.clone();
        target.crf = self.crf;
        target.preset = self.preset.clone();
        target.encoder = self.encoder.clone();
        target.gpu_quality = self.gpu_quality;
        target.gpu_preset = self.gpu_preset.clone();
        target.max_height = self.max_height;
        target.max_frame_rate = self.max_frame_rate.clone();
        target.advanced_encoding = self.advanced_encoding.clone();
        Ok(())
    }
    pub fn validate(&self) -> Result<(), String> {
        if !["original", "mp4", "mkv"].contains(&self.container.as_str()) {
            return Err("The profile container is unsupported.".into());
        }
        if !(18..=28).contains(&self.crf) || self.gpu_quality > 51 {
            return Err("The profile quality is outside the supported range.".into());
        }
        if !["veryfast", "fast", "medium", "slow", "slower"].contains(&self.preset.as_str())
            || !["p1", "p2", "p3", "p4", "p5", "p6", "p7"].contains(&self.gpu_preset.as_str())
        {
            return Err("The profile speed setting is unsupported.".into());
        }
        if ![0, 480, 720, 1080, 1440, 2160].contains(&self.max_height)
            || !crate::model::valid_frame_rate(&self.max_frame_rate)
        {
            return Err("The profile resolution or frame rate is unsupported.".into());
        }
        let settings = Settings {
            container: self.container.clone(),
            encoder: self.encoder.clone(),
            advanced_encoding: self.advanced_encoding.clone(),
            ..Default::default()
        };
        settings.validate_encoding()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodingProfile {
    pub id: String,
    pub name: String,
    pub options: EncodingOptions,
}
impl EncodingProfile {
    pub fn create(name: &str, settings: &Settings) -> Result<Self, String> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "The system clock cannot create a profile identifier.")?
            .as_nanos();
        let profile = Self {
            id: format!(
                "custom-{stamp:x}-{:x}-{:x}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ),
            name: name.trim().into(),
            options: EncodingOptions::from_settings(settings),
        };
        validate_profiles(std::slice::from_ref(&profile))?;
        Ok(profile)
    }
}
fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name == name.trim()
        && name.chars().count() <= 64
        && !name.chars().any(char::is_control)
}
pub fn validate_profiles(profiles: &[EncodingProfile]) -> Result<(), String> {
    if profiles.len() > MAX_PROFILES {
        return Err(format!(
            "At most {MAX_PROFILES} custom encoding profiles can be stored."
        ));
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut names = std::collections::BTreeSet::new();
    for profile in profiles {
        if !profile.id.starts_with("custom-")
            || profile.id.len() > 96
            || !profile
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err("The profile identifier is invalid or reserved.".into());
        }
        if !ids.insert(&profile.id)
            || !valid_name(&profile.name)
            || !names.insert(profile.name.to_lowercase())
        {
            return Err("Profile names must be unique, contain 1 to 64 characters and have no control characters.".into());
        }
        profile.options.validate()?;
    }
    Ok(())
}
pub fn built_ins() -> Vec<EncodingProfile> {
    [
        (
            "compatibility",
            "Compatibility",
            "h264",
            "mp4",
            20,
            "medium",
        ),
        ("balanced", "Balanced", "hevc", "mkv", 22, "medium"),
        ("small-size", "Smaller Output", "av1", "mkv", 25, "slow"),
    ]
    .into_iter()
    .map(|(id, name, codec, container, crf, preset)| {
        let mut settings = Settings {
            container: container.into(),
            crf,
            preset: preset.into(),
            ..Default::default()
        };
        settings.advanced_encoding.video_codec = codec.into();
        if id == "compatibility" {
            settings.advanced_encoding.audio_mode = "aac".into();
            settings.advanced_encoding.audio_channels = "stereo".into();
        }
        EncodingProfile {
            id: format!("builtin-{id}"),
            name: name.into(),
            options: EncodingOptions::from_settings(&settings),
        }
    })
    .collect()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileDocument {
    language: String,
    schema_version: u32,
    profiles: Vec<EncodingProfile>,
}
pub fn export(profiles: &[EncodingProfile]) -> Result<Vec<u8>, String> {
    validate_profiles(profiles)?;
    let bytes = serde_json::to_vec_pretty(&ProfileDocument {
        language: "en-GB".into(),
        schema_version: 1,
        profiles: profiles.to_vec(),
    })
    .map_err(|error| format!("Encode profiles: {error}"))?;
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err("The profile document exceeds the 64 KiB limit.".into());
    }
    Ok(bytes)
}
pub fn import(bytes: &[u8]) -> Result<Vec<EncodingProfile>, String> {
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err("The profile document exceeds the 64 KiB limit.".into());
    }
    let document: ProfileDocument =
        serde_json::from_slice(bytes).map_err(|error| format!("Read profiles: {error}"))?;
    if document.language != "en-GB" || document.schema_version != 1 {
        return Err("The profile language or version is unsupported.".into());
    }
    validate_profiles(&document.profiles)?;
    Ok(document.profiles)
}
pub fn merge(
    existing: &[EncodingProfile],
    incoming: Vec<EncodingProfile>,
) -> Result<Vec<EncodingProfile>, String> {
    let mut next = existing.to_vec();
    for profile in incoming {
        if let Some(index) = next.iter().position(|item| item.id == profile.id) {
            next[index] = profile;
        } else {
            next.push(profile);
        }
    }
    validate_profiles(&next)?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exported_profiles_round_trip_with_stable_ids_and_no_private_paths() {
        let settings = Settings {
            source: r"Q:\private-source".into(),
            output: r"Q:\private-output".into(),
            work: r"Q:\private-work".into(),
            ..Default::default()
        };
        let profile = EncodingProfile::create("Series", &settings).unwrap();
        let bytes = export(std::slice::from_ref(&profile)).unwrap();
        assert_eq!(import(&bytes).unwrap(), vec![profile]);
        let text = String::from_utf8(bytes).unwrap();
        for word in [
            "private-source",
            "private-output",
            "private-work",
            "password",
            "api_key",
            "output_scope",
            "move_originals",
        ] {
            assert!(!text.contains(word));
        }
    }
    #[test]
    fn built_in_profiles_are_valid_and_have_deliberate_compatibility_choices() {
        let profiles = built_ins();
        for profile in &profiles {
            profile.options.validate().unwrap();
        }
        assert_eq!(profiles[0].options.advanced_encoding.audio_mode, "aac");
        assert_eq!(
            profiles[0].options.advanced_encoding.audio_channels,
            "stereo"
        );
        assert_eq!(profiles[1].options.advanced_encoding.audio_mode, "copy");
        assert_eq!(profiles[2].options.advanced_encoding.video_codec, "av1");
    }
    #[test]
    fn applying_profile_preserves_all_locations_and_transfer_policy() {
        let mut settings = Settings {
            source: "source".into(),
            output: "output".into(),
            work: "work".into(),
            move_originals: false,
            replace_originals: false,
            output_scope: "legacy".into(),
            reserve_gib: 175.0,
            max_batch_gib: 75.0,
            min_saving_percent: 2.0,
            excluded_paths: vec!["excluded".into()],
            ..Default::default()
        };
        let before = settings.clone();
        built_ins()[0].options.apply(&mut settings).unwrap();
        assert_eq!(settings.source, before.source);
        assert_eq!(settings.output, before.output);
        assert_eq!(settings.work, before.work);
        assert_eq!(settings.move_originals, before.move_originals);
        assert_eq!(settings.replace_originals, before.replace_originals);
        assert_eq!(settings.output_scope, "legacy");
        assert_eq!(settings.reserve_gib, 175.0);
        assert_eq!(settings.max_batch_gib, 75.0);
        assert_eq!(settings.min_saving_percent, 2.0);
        assert_eq!(settings.excluded_paths, before.excluded_paths);
        assert_eq!(settings.advanced_encoding.video_codec, "h264");
    }
    #[test]
    fn import_rejects_unknown_fields_duplicates_and_unsupported_options() {
        let profile = EncodingProfile::create("Example", &Settings::default()).unwrap();
        let bytes = export(std::slice::from_ref(&profile)).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value["profiles"][0]["options"]["source"] = "secret".into();
        assert!(import(&serde_json::to_vec(&value).unwrap()).is_err());
        assert!(validate_profiles(&[profile.clone(), profile.clone()]).is_err());
        let mut invalid = profile.clone();
        invalid.options.advanced_encoding.video_codec = "unsupported".into();
        assert!(validate_profiles(&[invalid]).is_err());
        assert!(import(&vec![b' '; MAX_DOCUMENT_BYTES as usize + 1]).is_err());
        let mut target = Settings::default();
        let before = serde_json::to_value(&target).unwrap();
        let mut invalid = profile.options;
        invalid.advanced_encoding.multipass = true;
        assert!(invalid.apply(&mut target).is_err());
        assert_eq!(serde_json::to_value(target).unwrap(), before);
    }
}

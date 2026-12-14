// Language: en-GB
//! Compress verified recovery copies with the library encoder.
use super::{
    HealthReport, HealthRow, Result, check_cancel, error, read_recovery_record,
    recovery_output_root, recovery_record_path, run_folder, save_recovery_record, source_guard,
};
use crate::{
    backend,
    model::{Event, Settings},
    return_outputs::RecordedPair,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
    },
};

pub(crate) const OPERATION: &str = "Compressed recovery copies";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CompressedRecovery {
    input_sha256: String,
    pub(crate) settings_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    pub(crate) pair: RecordedPair,
}

impl HealthRow {
    pub(crate) fn verified_compression_input(&self) -> Option<&RecordedPair> {
        self.recovery_pair.as_ref().filter(|pair| {
            self.approved_replacement.is_none()
                && self.path == pair.original_path
                && self.output_path.as_ref() == Some(&pair.output_path)
        })
    }

    pub(crate) fn compressed_recovery(&self) -> Option<&CompressedRecovery> {
        if self.recovery_compression_note.is_some() {
            return None;
        }
        self.recorded_compressed_recovery()
    }

    /// A prior success remains available to open after a changed profile fails.
    pub(crate) fn recorded_compressed_recovery(&self) -> Option<&CompressedRecovery> {
        let input = self.recovery_pair.as_ref()?;
        self.compressed_recovery.as_ref().filter(|receipt| {
            self.output_path.as_ref() == Some(&input.output_path)
                && self.path == input.original_path
                && receipt.input_sha256 == input.output_sha256
                && receipt.pair.original_path == input.original_path
                && receipt.pair.original_length == input.original_length
                && receipt.pair.original_sha256 == input.original_sha256
                && receipt.pair.output_path != input.output_path
                && receipt.pair.output_path.parent().and_then(Path::parent)
                    == input.output_path.parent().and_then(Path::parent)
        })
    }
}

impl CompressedRecovery {
    pub(super) fn needs_container_evidence(&self) -> bool {
        self.profile.is_none()
            && !self
                .pair
                .original_path
                .extension()
                .zip(self.pair.output_path.extension())
                .is_some_and(|(original, output)| original.eq_ignore_ascii_case(output))
    }

    pub(crate) fn profile_label(&self) -> String {
        let container = self
            .pair
            .output_path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_uppercase();
        format!(
            "{container} · {}",
            self.profile
                .as_deref()
                .unwrap_or("Profile details unavailable in this older record")
        )
    }
}

fn profile_description(settings: &Settings) -> String {
    let advanced = &settings.advanced_encoding;
    let quality = if advanced.rate_control == "bitrate" {
        format!("{} kbit/s", advanced.video_bitrate_kbps)
    } else if settings.encoder == "cpu" {
        format!("CRF {} · {}", settings.crf, settings.preset)
    } else {
        format!("CQ {} · {}", settings.gpu_quality, settings.gpu_preset)
    };
    let resolution = if settings.max_height == 0 {
        "original size".into()
    } else {
        format!("up to {}p", settings.max_height)
    };
    let mut detail = format!(
        "{} · {quality} · {resolution}",
        advanced.video_codec.to_ascii_uppercase()
    );
    if settings.max_frame_rate != "original" {
        detail.push_str(&format!(" · up to {} fps", settings.max_frame_rate));
    }
    if advanced.audio_mode == "copy" {
        detail.push_str(" · original audio");
    } else {
        detail.push_str(&format!(
            " · {} {} kbit/s ({})",
            advanced.audio_mode.to_ascii_uppercase(),
            advanced.audio_bitrate_kbps,
            advanced.audio_channels
        ));
    }
    detail
}

fn requested_extension<'a>(settings: &'a Settings, original: &'a Path) -> &'a str {
    if settings.container == "original" {
        original
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
    } else {
        &settings.container
    }
}

pub(crate) fn check_requested_container(settings: &Settings, pair: &RecordedPair) -> Result<()> {
    let expected = requested_extension(settings, &pair.original_path);
    if [pair.output_path.as_path(), pair.target_path.as_path()]
        .into_iter()
        .all(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
        })
    {
        Ok(())
    } else {
        Err(format!(
            "This older compressed copy has the wrong container for its recorded settings. Choose Compress Recovered Copies again to create the requested {}. The existing copy and original backup, if present, are retained.",
            expected.to_ascii_uppercase()
        ))
    }
}

fn hold_verified_copy(
    settings: &Settings,
    path: &Path,
    length: u64,
    sha256: &str,
    cancelled: &AtomicBool,
) -> Result<(Vec<File>, File)> {
    recovery_output_root(settings, path)?;
    let folders =
        backend::sample_pin_directories(path.parent().ok_or("The recovery copy has no parent.")?)?;
    let (mut file, metadata) = source_guard(path)?;
    if metadata.len() != length
        || !backend::hash_reader(&mut file, cancelled, |_| {})?.eq_ignore_ascii_case(sha256)
    {
        return Err("The copy differs from its verified recovery record.".into());
    }
    Ok((folders, file))
}

fn compress_one(
    settings: &Settings,
    row: &mut HealthRow,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<()> {
    let input = row
        .verified_compression_input()
        .cloned()
        .ok_or("Validate the recovery copy before compressing it.")?;
    let health_root = recovery_output_root(settings, &input.output_path)?;
    let _lease = crate::workspace_cleanup::recovery_workspace_lock(
        input
            .output_path
            .parent()
            .ok_or("The recovery copy has no containing folder.")?,
    )?;
    if let Some(latest) = read_recovery_record(&recovery_record_path(&input.output_path))? {
        if latest.verified_compression_input() != Some(&input) {
            return Err(
                "This recovery changed. Reopen saved recoveries before trying again.".into(),
            );
        }
        super::check_unapproved_record(&health_root.join("approved-returns"), &latest)?;
        row.compressed_recovery = latest.compressed_recovery;
    }
    // Invalidate the former approval before starting another profile. A crash
    // can leave this marker, but can never silently reselect the former copy.
    let container = requested_extension(settings, &row.path).to_ascii_uppercase();
    row.recovery_compression_note = Some(format!(
        "The latest {container} compression has no verified result. Retry compression with the chosen settings."
    ));
    save_recovery_record(row)?;
    let result = encode_or_reuse(settings, row, input, tx, cancelled);
    if let Err(reason) = &result {
        row.recovery_compression_note = Some(compression_failure(settings, &row.path, reason));
        save_recovery_record(row).map_err(|failure| {
            format!("{reason}. Save the failed compression attempt: {failure}")
        })?;
    }
    result
}

fn compression_failure(settings: &Settings, source: &Path, reason: &str) -> String {
    let detail = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let container = requested_extension(settings, source).to_ascii_uppercase();
    format!("Compression did not produce the requested {container} copy. {detail}")
        .chars()
        .take(1200)
        .collect()
}

fn encode_or_reuse(
    settings: &Settings,
    row: &mut HealthRow,
    input: RecordedPair,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) -> Result<()> {
    let key = crate::queue_selection::key(&row.path);
    if settings
        .excluded_paths
        .iter()
        .any(|path| crate::queue_selection::key(Path::new(path)) == key)
    {
        return Err("The original is on the Compression avoid list.".into());
    }
    let (_, settings_hash) = backend::sample_expected_settings(settings)?;
    check_cancel(cancelled)?;
    let _input_guard = hold_verified_copy(
        settings,
        &input.output_path,
        input.output_length,
        &input.output_sha256,
        cancelled,
    )?;
    let extension = requested_extension(settings, &input.original_path);
    if let Some(receipt) = row.recorded_compressed_recovery().filter(|receipt| {
        receipt.settings_hash == settings_hash
            && check_requested_container(settings, &receipt.pair).is_ok()
    }) {
        match hold_verified_copy(
            settings,
            &receipt.pair.output_path,
            receipt.pair.output_length,
            &receipt.pair.output_sha256,
            cancelled,
        ) {
            Ok(_guard) => {
                let note = row.recovery_compression_note.take();
                let upgraded = row
                    .compressed_recovery
                    .as_mut()
                    .filter(|receipt| receipt.profile.is_none())
                    .map(|receipt| receipt.profile = Some(profile_description(settings)))
                    .is_some();
                if let Err(error) = save_recovery_record(row) {
                    row.recovery_compression_note = note;
                    if upgraded && let Some(receipt) = &mut row.compressed_recovery {
                        receipt.profile = None;
                    }
                    return Err(error);
                }
                return Ok(());
            }
            Err(_) => {
                check_cancel(cancelled)?;
                row.compressed_recovery = None;
            }
        }
    }
    let folder = run_folder(settings)?;
    // This is the same library encoder and options, with safe copy-only locations
    // for independent recovery inputs. File replacement still needs approval.
    let encoding = Settings {
        source: input.output_path.to_string_lossy().into_owned(),
        output: folder.to_string_lossy().into_owned(),
        work: Path::new(settings.work.trim())
            .join("recovery-compression-work")
            .to_string_lossy()
            .into_owned(),
        output_scope: "legacy".into(),
        replace_originals: false,
        move_originals: false,
        open_when_done: false,
        ..settings.clone()
    };
    let outcome =
        backend::encode_recovered_copy(encoding, &input.output_path, &row.path, tx, cancelled)
            .and_then(|outcome| {
                if outcome["Status"] == "Kept" && outcome["QueueComplete"] == true {
                    Ok(outcome)
                } else {
                    Err(outcome["Reason"]
                        .as_str()
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or("No compressed copy passed verification.")
                        .into())
                }
            });
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(reason) => {
            let empty_folder = folder.to_path_buf();
            drop(folder);
            // Delete only the empty folder created by this attempt. Any
            // staged or final media is retained for recovery.
            let _ = std::fs::remove_dir(empty_folder);
            return Err(reason);
        }
    };
    if !outcome["SourceHash"]
        .as_str()
        .is_some_and(|hash| hash.eq_ignore_ascii_case(&input.output_sha256))
    {
        return Err("The encoder did not read the recorded recovery copy.".into());
    }
    let output = Path::new(
        outcome["OutputPath"]
            .as_str()
            .ok_or("The compression result has no output path.")?,
    );
    if output.parent() != Some(&*folder) {
        return Err("The compressed copy left its assigned recovery folder.".into());
    }
    let output_length = outcome["OutputBytes"]
        .as_u64()
        .ok_or("The compression result has no output length.")?;
    let output_sha256 = outcome["OutputHash"]
        .as_str()
        .ok_or("The compression result has no output checksum.")?;
    let _output_guard =
        hold_verified_copy(settings, output, output_length, output_sha256, cancelled)?;
    if !output
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
    {
        return Err("The recovered output container differs from the requested profile.".into());
    }
    let receipt = CompressedRecovery {
        input_sha256: input.output_sha256.clone(),
        settings_hash,
        profile: Some(if outcome["ContainerCopy"] == true {
            "Original picture and sound copied".into()
        } else {
            profile_description(settings)
        }),
        pair: RecordedPair {
            audio_repair_stream: None,
            output_path: output.to_owned(),
            output_length,
            output_sha256: output_sha256.into(),
            target_path: row.path.with_extension(extension),
            ..input
        },
    };
    let previous = row.compressed_recovery.replace(receipt);
    let previous_note = row.recovery_compression_note.take();
    if let Err(failure) = save_recovery_record(row) {
        row.compressed_recovery = previous;
        row.recovery_compression_note = previous_note;
        return Err(error(
            "Save the verified compressed copy for review",
            failure,
        ));
    }
    Ok(())
}

pub(crate) fn compress_recoveries(
    settings: &Settings,
    report: &mut HealthReport,
    tx: &Sender<Event>,
    cancelled: &AtomicBool,
) {
    let count = report
        .rows
        .iter()
        .filter(|row| row.verified_compression_input().is_some())
        .count();
    for (index, row) in report
        .rows
        .iter_mut()
        .filter(|row| row.verified_compression_input().is_some())
        .enumerate()
    {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        let _ = tx.send(Event::State(format!(
            "Compressing recovery copy {} of {count}",
            index + 1
        )));
        let row_settings = row.recovery_settings(settings);
        match compress_one(&row_settings, row, tx, cancelled) {
            Ok(()) => {}
            Err(reason) if cancelled.load(Ordering::Acquire) => {
                row.recovery_compression_note =
                    Some(compression_failure(&row_settings, &row.path, &reason));
                let _ = tx.send(Event::Log(reason));
                break;
            }
            Err(reason) => {
                let note = compression_failure(&row_settings, &row.path, &reason);
                row.recovery_compression_note = Some(note.clone());
                let _ = tx.send(Event::Log(format!("{} · {note}", row.path.display())));
            }
        }
    }
}

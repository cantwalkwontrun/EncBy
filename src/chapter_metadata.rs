// Language: en-GB
//! Bounded preservation of ordinary flat chapters and programme metadata.
use serde_json::Value;
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, String>;
const MAX_CHAPTERS: usize = 10_000;
const TOLERANCE_US: u64 = 2_000;
type Tags = BTreeMap<String, String>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chapter {
    start: u64,
    end: u64,
    tags: Tags,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Timeline {
    chapters: Vec<Chapter>,
    tags: Tags,
}
fn micros(seconds: f64) -> Result<u64> {
    if !seconds.is_finite() || !(0.0..=1_000_000_000.0).contains(&seconds) {
        return Err("Chapter timestamps are outside the supported ordinary timeline; review this source separately.".into());
    }
    Ok((seconds * 1_000_000.0).round() as u64)
}
fn seconds(value: &Value) -> Result<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .filter(|number| number.is_finite())
        .ok_or("A chapter has an invalid or missing timestamp.".into())
}
fn tags(value: &Value, global: bool) -> Result<Tags> {
    let Some(values) = value.as_object() else {
        return if value.is_null() {
            Ok(Tags::new())
        } else {
            Err("Chapter or programme tags are not an ordinary text dictionary.".into())
        };
    };
    if values.len() > 256 {
        return Err("Chapter or programme metadata exceeds the supported tag limit.".into());
    }
    let mut result = Tags::new();
    let mut total = 0usize;
    for (key, value) in values {
        let key = key.to_ascii_lowercase();
        // These describe the rebuilt container, not user-authored metadata.
        if global
            && [
                "encoder",
                "encoding_tool",
                "major_brand",
                "minor_version",
                "compatible_brands",
                "duration",
            ]
            .contains(&key.as_str())
        {
            continue;
        }
        let value = value
            .as_str()
            .ok_or("Chapter and programme metadata must contain text values.")?;
        total = total.saturating_add(key.len()).saturating_add(value.len());
        if key.is_empty()
            || key.len() > 256
            || value.len() > 16 * 1024
            || total > 1024 * 1024
            || key.chars().any(char::is_control)
            || value
                .chars()
                .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
            || result.insert(key, value.to_owned()).is_some()
        {
            return Err("Chapter or programme metadata has ambiguous, oversized or unsupported text; review this source separately.".into());
        }
    }
    Ok(result)
}
impl Timeline {
    pub(crate) fn from_probe(probe: &Value, duration: f64) -> Result<Self> {
        Self::read(probe, Some(duration))
    }

    /// A verified return only compares an existing timeline. Overlap is
    /// legitimate in both copies and needs no editing or normalisation.
    pub(crate) fn for_comparison(probe: &Value) -> Result<Self> {
        Self::read(probe, None)
    }

    fn read(probe: &Value, edit_duration: Option<f64>) -> Result<Self> {
        let mut result = Self {
            tags: tags(&probe["format"]["tags"], true)?,
            chapters: Vec::new(),
        };
        let Some(chapters) = probe["chapters"].as_array() else {
            return if probe["chapters"].is_null() {
                Ok(result)
            } else {
                Err("The source chapter list is invalid.".into())
            };
        };
        if chapters.len() > MAX_CHAPTERS {
            return Err("The chapter count exceeds the supported preservation limit.".into());
        }
        let duration = edit_duration.map(micros).transpose()?;
        let mut previous_end = 0;
        for chapter in chapters {
            let start = micros(seconds(&chapter["start_time"])?)?;
            let end = micros(seconds(&chapter["end_time"])?)?;
            // Chapter time bases can be finer than format.duration's
            // microseconds. Permit only that final rounding unit, then clamp
            // it so merged chapters cannot overlap the following programme.
            let end = if let Some(duration) = duration {
                if end > duration.saturating_add(1)
                    || start < previous_end
                    || end.min(duration) <= start
                {
                    return Err("Overlapping, empty or out-of-range chapters require individual review; no chapter data was discarded.".into());
                }
                end.min(duration)
            } else {
                end
            };
            result.chapters.push(Chapter {
                start,
                end,
                tags: tags(&chapter["tags"], false)?,
            });
            previous_end = end;
        }
        Ok(result)
    }
    pub(crate) fn validate_container(&self, extension: &str) -> Result<()> {
        if matches!(
            extension.to_ascii_lowercase().as_str(),
            "mp4" | "m4v" | "mov"
        ) && self
            .chapters
            .iter()
            .any(|chapter| chapter.tags.keys().any(|key| key != "title"))
        {
            return Err("This programme has chapter tags that MP4/MOV cannot preserve. Choose MKV to retain the complete chapter metadata.".into());
        }
        Ok(())
    }
    pub(crate) fn validate_source_origin(&self, probe: &Value) -> Result<()> {
        if !self.chapters.is_empty() {
            let origin = probe["format"]["start_time"]
                .as_str()
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0);
            if !origin.is_finite() || origin.abs() > 0.001 {
                return Err("Chapters on a shifted media timestamp origin require individual review before merging or trimming.".into());
            }
        }
        Ok(())
    }
    pub(crate) fn merged(inputs: &[(Self, f64)]) -> Result<Self> {
        let mut result = Self {
            tags: inputs
                .first()
                .map(|(input, _)| input.tags.clone())
                .unwrap_or_default(),
            chapters: Vec::new(),
        };
        let mut offset = 0u64;
        for (input, duration) in inputs {
            let duration = micros(*duration)?;
            for chapter in &input.chapters {
                if chapter.end > duration {
                    return Err("An encoded part ends before one of its source chapters. Review its timeline separately; chapters were not discarded.".into());
                }
                result.chapters.push(Chapter {
                    start: chapter
                        .start
                        .checked_add(offset)
                        .ok_or("Merged chapter time overflow.")?,
                    end: chapter
                        .end
                        .checked_add(offset)
                        .ok_or("Merged chapter time overflow.")?,
                    tags: chapter.tags.clone(),
                });
            }
            offset = offset
                .checked_add(duration)
                .ok_or("Merged chapter time overflow.")?;
            if result.chapters.len() > MAX_CHAPTERS {
                return Err("Merged chapters exceed the supported preservation limit.".into());
            }
        }
        Ok(result)
    }
    pub(crate) fn trimmed(&self, kept: &[(f64, f64, f64)]) -> Result<Self> {
        let mut result = Self {
            tags: self.tags.clone(),
            chapters: Vec::new(),
        };
        let mut offset = 0u64;
        for &(start, end, output_duration) in kept {
            let (start, end) = (micros(start)?, micros(end)?);
            let output_duration = micros(output_duration)?;
            if end <= start {
                return Err("The retained chapter timeline is invalid.".into());
            }
            for chapter in &self.chapters {
                let (left, right) = (chapter.start.max(start), chapter.end.min(end));
                let (left, right) = (
                    left.saturating_sub(start).min(output_duration),
                    right.saturating_sub(start).min(output_duration),
                );
                if right > left {
                    result.chapters.push(Chapter {
                        start: offset + left,
                        end: offset + right,
                        tags: chapter.tags.clone(),
                    });
                }
            }
            offset = offset
                .checked_add(output_duration)
                .ok_or("Trimmed chapter time overflow.")?;
            if result.chapters.len() > MAX_CHAPTERS {
                return Err("Retimed chapters exceed the supported preservation limit.".into());
            }
        }
        Ok(result)
    }
    pub(crate) fn ffmetadata(&self) -> Result<String> {
        fn escaped(text: &str) -> String {
            let mut result = String::new();
            for character in text.chars() {
                if matches!(character, '\\' | '=' | ';' | '#' | '\n') {
                    result.push('\\');
                }
                result.push(character);
            }
            result
        }
        let mut result = ";FFMETADATA1\n; Language: en-GB\n".to_owned();
        let write_tags = |tags: &Tags, output: &mut String| {
            for (key, value) in tags {
                output.push_str(&format!("{}={}\n", escaped(key), escaped(value)));
            }
        };
        write_tags(&self.tags, &mut result);
        for chapter in &self.chapters {
            result.push_str(&format!(
                "[CHAPTER]\nTIMEBASE=1/1000000\nSTART={}\nEND={}\n",
                chapter.start, chapter.end
            ));
            write_tags(&chapter.tags, &mut result);
            if result.len() > 8 * 1024 * 1024 {
                return Err(
                    "Combined chapter metadata exceeds its 8 MiB preservation limit.".into(),
                );
            }
        }
        Ok(result)
    }
    pub(crate) fn validate_output(&self, actual: &Self) -> Result<()> {
        if self.chapters.len() != actual.chapters.len()
            || self
                .chapters
                .iter()
                .zip(&actual.chapters)
                .any(|(expected, actual)| {
                    expected.start.abs_diff(actual.start) > TOLERANCE_US
                        || expected.end.abs_diff(actual.end) > TOLERANCE_US
                        || expected.tags != actual.tags
                })
            || self
                .tags
                .iter()
                .any(|(key, value)| actual.tags.get(key) != Some(value))
        {
            return Err("Output verification found changed or missing chapters or programme metadata. The original media is unchanged.".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn unchanged_overlapping_chapters_can_be_returned_and_changed_ends_are_rejected() {
        let data = json!({"chapters":[
            {"start_time":"0","end_time":"0.80","tags":{"title":"Opening"}},
            {"start_time":"0.60","end_time":"0.95","tags":{"title":"Ending"}}]});
        let chapters = Timeline::for_comparison(&data).unwrap();
        assert!(
            chapters
                .validate_output(&Timeline::for_comparison(&data).unwrap())
                .is_ok()
        );
        let mut changed = data.clone();
        changed["chapters"][0]["end_time"] = json!("0.60");
        assert!(
            chapters
                .validate_output(&Timeline::for_comparison(&changed).unwrap())
                .is_err()
        );
        assert!(Timeline::from_probe(&data, 1.0).is_err());
    }
    fn source() -> Timeline {
        Timeline::from_probe(
            &json!({"format":{"tags":{"title":"Programme = #1; \\ Test"}},"chapters":[
            {"start_time":"0.0","end_time":"4.0","tags":{"title":"Opening"}},
            {"start_time":"6.0","end_time":"10.0","tags":{"title":"Ending"}}]}),
            10.0,
        )
        .unwrap()
    }
    #[test]
    fn merge_offsets_and_trim_intersections_preserve_titles() {
        let source = source();
        let merged = Timeline::merged(&[(source.clone(), 10.0), (source.clone(), 10.0)]).unwrap();
        assert_eq!(
            merged
                .chapters
                .iter()
                .map(|chapter| (chapter.start, chapter.end))
                .collect::<Vec<_>>(),
            [
                (0, 4_000_000),
                (6_000_000, 10_000_000),
                (10_000_000, 14_000_000),
                (16_000_000, 20_000_000)
            ]
        );
        let trimmed = source
            .trimmed(&[(0.0, 3.0, 3.0), (7.0, 10.0, 3.0)])
            .unwrap();
        assert_eq!(
            trimmed
                .chapters
                .iter()
                .map(|chapter| (chapter.start, chapter.end))
                .collect::<Vec<_>>(),
            [(0, 3_000_000), (3_000_000, 6_000_000)]
        );
        assert_eq!(trimmed.tags, source.tags);
        assert_eq!(trimmed.chapters[1].tags["title"], "Ending");
        assert!(trimmed.validate_output(&source).is_err());
        assert!(
            trimmed
                .ffmetadata()
                .unwrap()
                .contains("title=Programme \\= \\#1\\; \\\\ Test")
        );
    }
    #[test]
    fn invalid_overlapping_and_shifted_chapters_are_refused() {
        for chapters in [
            json!([{"start_time":"0","end_time":"0"}]),
            json!([{"start_time":"0","end_time":"11"}]),
            json!([{"start_time":"NaN","end_time":"1"}]),
            json!([{"start_time":"0","end_time":"6"},{"start_time":"5","end_time":"8"}]),
        ] {
            assert!(Timeline::from_probe(&json!({"chapters":chapters}), 10.0).is_err());
        }
        assert!(
            source()
                .validate_source_origin(&json!({"format":{"start_time":"3.0"}}))
                .is_err()
        );
        assert!(
            source()
                .validate_source_origin(&json!({"format":{"start_time":"0.0"}}))
                .is_ok()
        );
    }
    #[test]
    fn final_chapter_rounding_is_limited_to_one_microsecond() {
        let probe = |end: &str| json!({"chapters":[{"start_time":"0.0","end_time":end,"tags":{"title":"Ending"}}]});
        let rounded = Timeline::from_probe(&probe("1.000001"), 1.0).unwrap();
        assert_eq!(rounded.chapters[0].end, 1_000_000);
        assert!(Timeline::from_probe(&probe("1.000002"), 1.0).is_err());
    }
    #[test]
    fn mp4_accepts_ordinary_titles_but_refuses_unrepresentable_auxiliary_chapter_tags() {
        assert!(source().validate_container("MP4").is_ok());
        let extended = Timeline::from_probe(
            &json!({"chapters":[{"start_time":"0","end_time":"1",
            "tags":{"title":"Opening","start":"An ordinary metadata value"}}]}),
            1.0,
        )
        .unwrap();
        assert!(extended.validate_container("mkv").is_ok());
        assert!(extended.validate_container("mp4").is_err());
        assert!(
            extended
                .trimmed(&[(1.0, 2.0, 1.0)])
                .unwrap()
                .validate_container("mp4")
                .is_ok()
        );
    }
    #[test]
    fn metadata_keys_are_normalised_before_section_like_prefixes_are_written() {
        let timeline = Timeline::from_probe(
            &json!({"format":{"tags":{"[CHAPTER]":"Literal value"}},"chapters":[]}),
            1.0,
        )
        .unwrap();
        assert!(
            timeline
                .ffmetadata()
                .unwrap()
                .contains("\n[chapter]=Literal value\n")
        );
    }
}

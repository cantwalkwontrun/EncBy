// Language: en-GB
//! Convert a measured overall ETA to an explicitly approximate local finish time.
use crate::work_progress::Eta;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalTime {
    year: u16,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
    utc_offset_minutes: i32,
}

impl LocalTime {
    fn date(self) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        format!(
            "{} {} {}",
            self.day,
            MONTHS[usize::from(self.month - 1)],
            self.year
        )
    }
    fn clock(self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }
    fn date_key(self) -> (u16, u16, u16) {
        (self.year, self.month, self.day)
    }
    fn offset(self) -> String {
        let minutes = self.utc_offset_minutes.unsigned_abs();
        format!(
            "UTC{}{:02}:{:02}",
            if self.utc_offset_minutes < 0 {
                '-'
            } else {
                '+'
            },
            minutes / 60,
            minutes % 60
        )
    }
}

fn format_range(first: LocalTime, last: LocalTime) -> String {
    let date = first.date();
    let first_clock = first.clock();
    let last_clock = last.clock();
    if first == last {
        return format!("Estimated finish: around {date} {first_clock}");
    }
    if first.utc_offset_minutes != last.utc_offset_minutes {
        return format!(
            "Estimated finish: {date} {first_clock} ({}) to {} {last_clock} ({})",
            first.offset(),
            last.date(),
            last.offset()
        );
    }
    if first.date_key() == last.date_key() {
        format!("Estimated finish: {date} {first_clock} to {last_clock}")
    } else {
        format!(
            "Estimated finish: {date} {first_clock} to {} {last_clock}",
            last.date()
        )
    }
}

/// Add the full remaining duration before converting to local time. Round up
/// to the next minute so the display never promises an earlier finish.
fn rounded_finish(now: SystemTime, seconds: i64) -> Option<SystemTime> {
    let seconds = u64::try_from(seconds).ok()?;
    let finish = now.checked_add(Duration::from_secs(seconds))?;
    let since_epoch = finish.duration_since(UNIX_EPOCH).ok()?;
    let whole = since_epoch
        .as_secs()
        .checked_add(u64::from(since_epoch.subsec_nanos() != 0))?;
    let rounded = whole.checked_add((60 - whole % 60) % 60)?;
    UNIX_EPOCH.checked_add(Duration::from_secs(rounded))
}

fn format_with(
    now: SystemTime,
    eta: Eta,
    local: impl Fn(SystemTime) -> Option<LocalTime>,
) -> Option<String> {
    if eta.seconds < 0 {
        return None;
    }
    let (low, high) = match eta.range {
        Some((low, high)) if low >= 0 && low <= eta.seconds && high >= eta.seconds => (low, high),
        Some(_) => return None,
        None => (eta.seconds, eta.seconds),
    };
    Some(format_range(
        local(rounded_finish(now, low)?)?,
        local(rounded_finish(now, high)?)?,
    ))
}

pub fn format(now: SystemTime, eta: Eta) -> Option<String> {
    format_with(now, eta, local_time)
}

#[cfg(windows)]
fn local_time(time: SystemTime) -> Option<LocalTime> {
    // Windows applies the configured time zone rules for the *finish* date,
    // including a daylight-saving change during a long run.
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct SystemTimeParts {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(
            file_time: *const FileTime,
            system_time: *mut SystemTimeParts,
        ) -> i32;
        fn SystemTimeToFileTime(
            system_time: *const SystemTimeParts,
            file_time: *mut FileTime,
        ) -> i32;
        fn SystemTimeToTzSpecificLocalTimeEx(
            zone: *const std::ffi::c_void,
            utc: *const SystemTimeParts,
            local: *mut SystemTimeParts,
        ) -> i32;
    }
    let since_epoch = time.duration_since(UNIX_EPOCH).ok()?;
    let ticks = since_epoch
        .as_secs()
        .checked_mul(10_000_000)?
        .checked_add(116_444_736_000_000_000)?;
    let utc_file = FileTime {
        low: ticks as u32,
        high: (ticks >> 32) as u32,
    };
    let mut utc = SystemTimeParts::default();
    let mut local = SystemTimeParts::default();
    let mut local_file = FileTime { low: 0, high: 0 };
    // All buffers are valid and remain alive for the duration of each call.
    let ok = unsafe {
        FileTimeToSystemTime(&utc_file, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc, &mut local) != 0
            && SystemTimeToFileTime(&local, &mut local_file) != 0
    };
    if !ok || !(1..=12).contains(&local.month) {
        return None;
    }
    let local_ticks = (u64::from(local_file.high) << 32) | u64::from(local_file.low);
    let offset = (i128::from(local_ticks) - i128::from(ticks)) / 600_000_000;
    Some(LocalTime {
        year: local.year,
        month: local.month,
        day: local.day,
        hour: local.hour,
        minute: local.minute,
        utc_offset_minutes: i32::try_from(offset).ok()?,
    })
}

#[cfg(not(windows))]
fn local_time(_: SystemTime) -> Option<LocalTime> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn local(day: u16, hour: u16, minute: u16, offset: i32) -> LocalTime {
        LocalTime {
            year: 2026,
            month: 10,
            day,
            hour,
            minute,
            utc_offset_minutes: offset,
        }
    }
    #[test]
    fn date_and_range_are_clear_across_days_and_clock_changes() {
        assert_eq!(
            format_range(local(28, 14, 15, 0), local(28, 18, 20, 0)),
            "Estimated finish: 28 Oct 2026 14:15 to 18:20"
        );
        assert_eq!(
            format_range(local(28, 23, 0, 0), local(29, 1, 10, 0)),
            "Estimated finish: 28 Oct 2026 23:00 to 29 Oct 2026 01:10"
        );
        assert_eq!(
            format_range(local(25, 1, 10, 60), local(25, 1, 10, 0)),
            "Estimated finish: 25 Oct 2026 01:10 (UTC+01:00) to 25 Oct 2026 01:10 (UTC+00:00)"
        );
        assert_eq!(
            format_range(local(28, 14, 15, 0), local(28, 14, 15, 0)),
            "Estimated finish: around 28 Oct 2026 14:15"
        );
    }
    #[test]
    fn finish_uses_both_eta_bounds_rounds_up_and_rejects_invalid_values() {
        let now = UNIX_EPOCH + Duration::from_millis(1_001);
        let eta = Eta {
            seconds: 90,
            range: Some((59, 119)),
        };
        let rendered = format_with(now, eta, |time| {
            let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
            Some(local(28, 0, (seconds / 60) as u16, 0))
        })
        .unwrap();
        assert_eq!(rendered, "Estimated finish: 28 Oct 2026 00:02 to 00:03");
        assert!(
            format_with(
                now,
                Eta {
                    seconds: -1,
                    range: None
                },
                |_| Some(local(28, 0, 0, 0))
            )
            .is_none()
        );
        assert!(
            format_with(
                now,
                Eta {
                    seconds: 1,
                    range: Some((2, 1))
                },
                |_| Some(local(28, 0, 0, 0))
            )
            .is_none()
        );
        assert!(
            format_with(
                now,
                Eta {
                    seconds: 20,
                    range: Some((30, 40))
                },
                |_| Some(local(28, 0, 0, 0))
            )
            .is_none()
        );
        assert!(rounded_finish(now, i64::MAX).and_then(local_time).is_none());
    }
    #[test]
    fn local_conversion_matches_the_windows_clock_for_now() {
        let current =
            local_time(SystemTime::now()).expect("Windows local time should be available");
        assert!(
            (1..=12).contains(&current.month)
                && (1..=31).contains(&current.day)
                && current.hour < 24
                && current.minute < 60
        );
        assert!((-14 * 60..=14 * 60).contains(&current.utc_offset_minutes));
    }
}

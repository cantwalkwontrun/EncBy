// Language: en-GB
//! Validate the encoding engine's immutable archive identities.
use super::*;

// The worker emits round-trip UTC dates. Older offset/local spellings are
// normalised by the same managed runtime that the engine uses.
fn canonical_utc(text: &str) -> Option<String> {
    let b = text.as_bytes();
    if !(b.len() == 20 || (22..=28).contains(&b.len())) || *b.last()? != b'Z' {
        return None;
    }
    for (i, &byte) in b[..19].iter().enumerate() {
        let valid = match i {
            4 | 7 => byte == b'-',
            10 => byte == b'T',
            13 | 16 => byte == b':',
            _ => byte.is_ascii_digit(),
        };
        if !valid {
            return None;
        }
    }
    let year: u32 = text[..4].parse().ok()?;
    let month: u32 = text[5..7].parse().ok()?;
    let day: u32 = text[8..10].parse().ok()?;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if year == 0
        || !(1..=days).contains(&day)
        || &text[11..13] > "23"
        || &text[14..16] > "59"
        || &text[17..19] > "59"
    {
        return None;
    }
    let fraction = if b.len() == 20 {
        ""
    } else {
        if b[19] != b'.' || !b[20..b.len() - 1].iter().all(u8::is_ascii_digit) {
            return None;
        }
        &text[20..b.len() - 1]
    };
    Some(format!("{}.{fraction:0<7}Z", &text[..19]))
}

const MANAGED_CHECK: &str = r#"
$ErrorActionPreference='Stop'
[Console]::InputEncoding=[Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
while ($null -ne ($line=[Console]::ReadLine())) {
    $doc=$null
    try {
        $doc=[Text.Json.JsonDocument]::Parse($line)
        $r=$doc.RootElement
        $id=$r[0].GetString().ToUpperInvariant()+'|'+$r[1].GetString().ToUpperInvariant()+'|'+$r[2].GetString()
        $hash=[Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($id)))
        $date=[DateTime]::Parse($r[3].GetString(),[Globalization.CultureInfo]::InvariantCulture,[Globalization.DateTimeStyles]::RoundtripKind)
        [Console]::WriteLine($hash+' '+$date.ToUniversalTime().ToString('o',[Globalization.CultureInfo]::InvariantCulture))
    } catch { [Console]::WriteLine('-') } finally { if ($doc) { $doc.Dispose() } }
}"#;

// One hidden process per scan, opened only for names or dates requiring managed
// semantics. Blocking pipe I/O runs outside the verification/cancellation loop.
struct ManagedCheck {
    child: Child,
    input: Option<Sender<Vec<u8>>>,
    output: Receiver<String>,
    io: Option<thread::JoinHandle<()>>,
}
impl ManagedCheck {
    fn start() -> Result<Self> {
        let mut child = command(executable("pwsh"))
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                MANAGED_CHECK,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| err("Start archive identity verification", e))?;
        let mut stdin = child.stdin.take().expect("piped input");
        let mut stdout = BufReader::new(child.stdout.take().expect("piped output"));
        let (input, requests) = mpsc::channel::<Vec<u8>>();
        let (answers, output) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("archive-identity".into())
            .spawn(move || {
                for bytes in requests {
                    let mut line = String::new();
                    if stdin
                        .write_all(&bytes)
                        .and_then(|_| stdin.write_all(b"\n"))
                        .and_then(|_| stdin.flush())
                        .is_err()
                        || !matches!(stdout.by_ref().take(128).read_line(&mut line), Ok(1..))
                        || !line.ends_with('\n')
                        || answers.send(line.trim_end().to_owned()).is_err()
                    {
                        break;
                    }
                }
            });
        match thread {
            Ok(io) => Ok(Self {
                child,
                input: Some(input),
                output,
                io: Some(io),
            }),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(err("Start archive verification reader", e))
            }
        }
    }
    fn check(&self, fields: [&str; 4], cancelled: &AtomicBool) -> Result<String> {
        let bytes = serde_json::to_vec(&fields).map_err(|e| err("Prepare archive identity", e))?;
        self.input
            .as_ref()
            .ok_or("Archive verifier closed.")?
            .send(bytes)
            .map_err(|_| "Archive identity verifier stopped.")?;
        let start = Instant::now();
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err("Batch verification stopped safely.".into());
            }
            if start.elapsed() > Duration::from_secs(15) {
                return Err(
                    "The archive identity check timed out. Recovery records were retained.".into(),
                );
            }
            match self.output.recv_timeout(Duration::from_millis(40)) {
                Ok(reply) => return Ok(reply),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(
                        "Archive identity verifier stopped before returning its result.".into(),
                    );
                }
            }
        }
    }
}
impl Drop for ManagedCheck {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(io) = self.io.take() {
            let _ = io.join();
        }
    }
}

#[derive(Default)]
pub(super) struct ArchiveIdentity {
    managed: Option<ManagedCheck>,
}
impl ArchiveIdentity {
    // Use the exact JSON spellings including verbatim-path prefixes. The worker
    // hashes its original two strings, without normalising separators or case first.
    pub(super) fn verified_time(
        &mut self,
        value: &Value,
        id: &str,
        hasher: &CheckpointHasher,
        cancelled: &AtomicBool,
    ) -> Result<Option<String>> {
        let Some(date) = value["UpdatedUtc"].as_str() else {
            return Ok(None);
        };
        self.check(value, id, date, hasher, cancelled)
    }
    pub(super) fn active_matches(
        &mut self,
        value: &Value,
        id: &str,
        hasher: &CheckpointHasher,
        cancelled: &AtomicBool,
    ) -> Result<bool> {
        // The worker validates an active job's directory identity independently of its timestamp.
        Ok(self
            .check(value, id, "2000-01-01T00:00:00Z", hasher, cancelled)?
            .is_some())
    }
    fn check(
        &mut self,
        value: &Value,
        id: &str,
        date: &str,
        hasher: &CheckpointHasher,
        cancelled: &AtomicBool,
    ) -> Result<Option<String>> {
        let (Some(source), Some(target), Some(mode)) = (
            value["SourcePath"].as_str(),
            value["OutputPath"].as_str(),
            value["Mode"].as_str(),
        ) else {
            return Ok(None);
        };
        if source.is_ascii() && target.is_ascii() {
            let expected = format!(
                "{}|{}|{mode}",
                source.to_ascii_uppercase(),
                target.to_ascii_uppercase()
            );
            if !hasher
                .hash(expected.as_bytes(), cancelled)?
                .eq_ignore_ascii_case(id)
            {
                return Ok(None);
            }
            if let Some(stamp) = canonical_utc(date) {
                return Ok(Some(stamp));
            }
        }
        if self.managed.is_none() {
            self.managed = Some(ManagedCheck::start()?);
        }
        let answer = self
            .managed
            .as_ref()
            .unwrap()
            .check([source, target, mode, date], cancelled)?;
        Ok(answer.split_once(' ').and_then(|(hash, time)| {
            hash.eq_ignore_ascii_case(id)
                .then(|| canonical_utc(time))
                .flatten()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utc_archive_times_order_fractions_and_validate_calendar_dates() {
        assert_eq!(
            canonical_utc("2024-02-29T12:33:59Z").as_deref(),
            Some("2024-02-29T12:33:59.0000000Z")
        );
        assert_eq!(
            canonical_utc("2024-02-29T12:33:59.12Z").as_deref(),
            Some("2024-02-29T12:33:59.1200000Z")
        );
        for bad in [
            "2025-02-29T12:33:59Z",
            "2024-02-29T24:33:59Z",
            "2024-02-29T12:60:59Z",
            "2024-02-29T12:33:99Z",
            "2024-02-29T12:33:59.xZ",
        ] {
            assert!(canonical_utc(bad).is_none());
        }
    }
    #[test]
    fn managed_archive_fallback_preserves_unicode_verbatim_paths_and_offset_times() {
        let check = AtomicBool::new(false);
        let hash = CheckpointHasher::new().unwrap();
        let value = json!({"SourcePath":r"\\?\C:\Straße\ı\日本語.mkv","OutputPath":r"C:\BÜCHER\日本語.mkv","Mode":"Keep","UpdatedUtc":"2026-04-01T00:30:00+01:00"});
        // Managed invariant case preserves sharp s and dotless i.
        let id = hash
            .hash(
                r"\\?\C:\STRAßE\ı\日本語.MKV|C:\BÜCHER\日本語.MKV|Keep".as_bytes(),
                &check,
            )
            .unwrap();
        let mut verifier = ArchiveIdentity::default();
        assert_eq!(
            verifier
                .verified_time(&value, &id, &hash, &check)
                .unwrap()
                .as_deref(),
            Some("2026-03-31T23:30:00.0000000Z")
        );
        assert!(
            verifier
                .verified_time(&value, &"0".repeat(64), &hash, &check)
                .unwrap()
                .is_none()
        );
        check.store(true, Ordering::Release);
        assert!(verifier.verified_time(&value, &id, &hash, &check).is_err());
    }
}

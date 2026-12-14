// Language: en-GB
//! A user-initiated, read-only check. Releases are opened in the browser.
use eframe::egui;
use std::{io::Read, sync::mpsc, time::Duration};
const ENDPOINT: &str = "https://api.github.com/repos/cantwalkwontrun/EncBy/releases/latest";
const RELEASES: &str = "https://github.com/cantwalkwontrun/EncBy/releases";
const LIMIT: u64 = 512 * 1024;

fn version(value: &str) -> Option<[u32; 3]> {
    let mut parts = value.strip_prefix('v').unwrap_or(value).split('.');
    let mut number = [0; 3];
    for slot in &mut number {
        let raw = parts.next()?;
        if raw.is_empty()
            || !raw.bytes().all(|b| b.is_ascii_digit())
            || (raw.len() > 1 && raw.starts_with('0'))
        {
            return None;
        }
        *slot = raw.parse().ok()?;
    }
    parts.next().is_none().then_some(number)
}
#[derive(Debug, PartialEq)]
enum Status {
    Available(String),
    Current,
    Newer,
    Unpublished,
}
type Result = std::result::Result<Status, String>;
fn interpret(code: u16, body: &[u8], installed: &str) -> Result {
    match code {
        404 => return Ok(Status::Unpublished),
        403 | 429 => return Err("GitHub is limiting requests. Try again later.".into()),
        200 => {}
        _ => return Err(format!("GitHub returned HTTP {code}. Try again later.")),
    }
    if body.len() as u64 > LIMIT {
        return Err("The release response exceeded the size limit.".into());
    }
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        draft: bool,
        prerelease: bool,
    }
    let release: Release =
        serde_json::from_slice(body).map_err(|_| "The release information could not be read.")?;
    if release.draft || release.prerelease {
        return Ok(Status::Unpublished);
    }
    let latest = version(&release.tag_name).ok_or("Unrecognised release tag.")?;
    let current = version(installed).ok_or("Unrecognised application version.")?;
    Ok(match latest.cmp(&current) {
        std::cmp::Ordering::Greater => Status::Available(release.tag_name),
        std::cmp::Ordering::Equal => Status::Current,
        std::cmp::Ordering::Less => Status::Newer,
    })
}
fn check() -> Result {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(crate::APP_USER_AGENT)
        .build()
        .map_err(|_| "Could not initialise the update check.")?;
    let response = client
        .get(ENDPOINT)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|_| "Could not reach GitHub. Check your connection and try again.")?;
    let status = response.status().as_u16();
    let mut data = Vec::new();
    if status == 200 {
        response
            .take(LIMIT + 1)
            .read_to_end(&mut data)
            .map_err(|_| "The connection to GitHub was interrupted.")?;
    }
    interpret(status, &data, env!("CARGO_PKG_VERSION"))
}

#[derive(Default)]
pub(crate) struct Checker {
    pending: Option<mpsc::Receiver<Result>>,
    result: Option<Result>,
}
impl Checker {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(200));
                }
                result => {
                    self.pending = None;
                    self.result =
                        Some(result.unwrap_or_else(|_| Err("Update check interrupted.".into())));
                }
            }
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.pending.is_none(),
                    egui::Button::new("Check for Updates"),
                )
                .clicked()
            {
                let (tx, rx) = mpsc::channel();
                self.result = None;
                let ctx = ui.ctx().clone();
                match std::thread::Builder::new()
                    .name("encby-release-check".into())
                    .spawn(move || {
                        let _ = tx.send(check());
                        ctx.request_repaint();
                    }) {
                    Ok(_) => {
                        self.pending = Some(rx);
                        ui.ctx().request_repaint();
                    }
                    Err(_) => self.result = Some(Err("Cannot start the update check.".into())),
                }
            }
            if self.pending.is_some() {
                ui.label("Checking GitHub…");
            }
            if let Some(result) = &self.result {
                match result {
                    Ok(Status::Available(tag)) => {
                        ui.hyperlink_to(
                            format!("Get EncBy {tag}"),
                            format!("{RELEASES}/tag/{tag}"),
                        );
                    }
                    Ok(Status::Current) => {
                        ui.label("You have the latest release.");
                    }
                    Ok(Status::Newer) => {
                        ui.label("Your build is newer than the published release.");
                    }
                    Ok(Status::Unpublished) => {
                        ui.label("No public release is available yet.");
                    }
                    Err(e) => {
                        ui.colored_label(ui.visuals().warn_fg_color, e);
                    }
                }
            }
        });
        ui.weak("Checks GitHub only when requested. Downloads and installation are manual.");
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_versions_compare_numerically() {
        for (tag, expect) in [
            ("v0.20.100", Status::Available("v0.20.100".into())),
            ("0.20.51", Status::Current),
            ("v0.20.9", Status::Newer),
        ] {
            let data = format!(r#"{{"tag_name":"{tag}","draft":false,"prerelease":false}}"#);
            assert_eq!(interpret(200, data.as_bytes(), "0.20.51").unwrap(), expect);
        }
    }
    #[test]
    fn unpublished_failures_and_invalid_tags_cannot_offer_downloads() {
        assert_eq!(interpret(404, b"", "0.1.0").unwrap(), Status::Unpublished);
        for code in [301, 403, 429, 503, 200] {
            assert!(interpret(code, b"", "0.1.0").is_err());
        }
        for tag in [
            "1.0.0-rc",
            "1.0",
            "v1.0.0/../../",
            "1.0.0.1",
            "+1.0.0",
            "01.2.3",
        ] {
            assert!(version(tag).is_none());
        }
        assert!(interpret(200, &vec![0; LIMIT as usize + 1], "0.1.0").is_err());
        for (draft, pre) in [(true, false), (false, true)] {
            let data = format!(r#"{{"tag_name":"v2.0.0","draft":{draft},"prerelease":{pre}}}"#);
            assert_eq!(
                interpret(200, data.as_bytes(), "1.0.0").unwrap(),
                Status::Unpublished
            );
        }
    }
}

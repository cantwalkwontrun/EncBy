// Language: en-GB
//! Stable GitHub releases. Only an opted-in Windows Installer copy can apply
//! an update. A completed download is handed off at a clean application exit.
mod dialog;
use crate::themes::Checkbox;
use eframe::egui;
use reqwest::blocking::Client;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
const ENDPOINT: &str = "https://api.github.com/repos/cantwalkwontrun/EncBy/releases/latest";
const RELEASES: &str = "https://github.com/cantwalkwontrun/EncBy/releases";
const LIMIT: u64 = 512 * 1024;
const MAX_MSI: u64 = 256 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(24 * 3600);
const VERSION: &str = env!("CARGO_PKG_VERSION");
type Result<T> = std::result::Result<T, String>;

#[derive(serde::Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}
#[derive(serde::Deserialize)]
struct Asset {
    name: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
    state: String,
}
#[derive(Debug, PartialEq, Clone)]
struct Package {
    file: String,
    size: u64,
    digest: String,
    url: String,
}
impl Release {
    fn package(&self) -> Option<Package> {
        let version = self.tag_name.strip_prefix('v').unwrap_or(&self.tag_name);
        let file = format!("EncBy-{version}-setup-x64.msi");
        let url = format!("{RELEASES}/download/{}/{file}", self.tag_name);
        let mut matches = self.assets.iter().filter(|a| a.name == file);
        let asset = matches.next()?;
        let hash = asset.digest.as_deref()?.strip_prefix("sha256:")?;
        if matches.next().is_some()
            || asset.browser_download_url != url
            || asset.state != "uploaded"
            || !(1..=MAX_MSI).contains(&asset.size)
            || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        Some(Package {
            file,
            size: asset.size,
            digest: hash.to_ascii_uppercase(),
            url,
        })
    }
}

#[derive(Debug, PartialEq, Clone)]
struct News {
    tag: String,
    notes: String,
}

impl News {
    fn url(&self) -> String {
        format!("{RELEASES}/tag/{}", self.tag)
    }
}

#[derive(Debug, PartialEq, Clone)]
enum Status {
    Available(News, Option<Package>),
    Ready(News, Package),
    Current,
    Newer,
    Unpublished,
}
fn interpret(code: u16, body: &[u8], installed: &str) -> Result<Status> {
    match code {
        404 => return Ok(Status::Unpublished),
        403 | 429 => return Err("GitHub is limiting requests. Try again later.".into()),
        200 => {}
        _ => return Err(format!("GitHub returned HTTP {code}. Try again later.")),
    }
    if body.len() as u64 > LIMIT {
        return Err("The release response exceeded the size limit.".into());
    }
    let release: Release =
        serde_json::from_slice(body).map_err(|_| "The release information could not be read.")?;
    if release.draft || release.prerelease {
        return Ok(Status::Unpublished);
    }
    let latest = version(&release.tag_name).ok_or("Unrecognised release tag.")?;
    let current = version(installed).ok_or("Unrecognised application version.")?;
    Ok(match latest.cmp(&current) {
        std::cmp::Ordering::Greater => {
            let package = release.package();
            Status::Available(
                News {
                    tag: release.tag_name,
                    notes: dialog::summary(release.body.as_deref().unwrap_or_default()),
                },
                package,
            )
        }
        std::cmp::Ordering::Equal => Status::Current,
        std::cmp::Ordering::Less => Status::Newer,
    })
}

fn client() -> Result<Client> {
    Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(crate::APP_USER_AGENT)
        .build()
        .map_err(|_| "Could not initialise the update check.".into())
}
fn check(client: &Client, installed: &str) -> Result<Status> {
    let response = client
        .get(ENDPOINT)
        .timeout(Duration::from_secs(15))
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|_| "Could not reach GitHub. Check your connection and try again.")?;
    let code = response.status().as_u16();
    let mut data = Vec::new();
    if code == 200 {
        response
            .take(LIMIT + 1)
            .read_to_end(&mut data)
            .map_err(|_| "The connection to GitHub was interrupted.")?;
    }
    interpret(code, &data, installed)
}

fn asset_redirect(location: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(location).map_err(|_| "Invalid download address.")?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
        )
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("GitHub returned an unexpected download location.".into());
    }
    Ok(url)
}

fn download(client: &Client, pkg: &Package, dir: &Path, cancel: &AtomicBool) -> Result<()> {
    stage(|| fetch(client, pkg), pkg, dir, cancel)
}

fn fetch(client: &Client, pkg: &Package) -> Result<reqwest::blocking::Response> {
    let request = |url: reqwest::Url| {
        client
            .get(url)
            .timeout(Duration::from_secs(180))
            .send()
            .map_err(|_| "Could not download the installer. Check your connection.")
    };
    let mut response = request(reqwest::Url::parse(&pkg.url).map_err(|_| "Invalid release URL.")?)?;
    if response.status().is_redirection() {
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or("Missing download address.")?;
        response = request(asset_redirect(location)?)?;
    }
    if response.status() != 200 || response.content_length().is_some_and(|n| n != pkg.size) {
        return Err("GitHub did not return the expected installer.".into());
    }
    Ok(response)
}

// Defer the HTTP request until we know there is no verified cached copy.
fn stage<R: Read>(
    fetch: impl FnOnce() -> Result<R>,
    pkg: &Package,
    dir: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    let _pins =
        crate::preferences::pin_directories(dir, true)?.ok_or("Update folder unavailable.")?;
    let path = dir.join(&pkg.file);
    if path
        .try_exists()
        .map_err(|_| "Cannot access the update cache.")?
    {
        if fs::symlink_metadata(&path).is_ok_and(|m| m.len() == pkg.size)
            && crate::setup::file_hash(&path)?.eq_ignore_ascii_case(&pkg.digest)
        {
            return Ok(());
        }
        return Err(
            "The cached installer has changed. Remove it from the updates folder and retry.".into(),
        );
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Download cancelled.".into());
    }
    let mut input = fetch()?;
    crate::setup::stage_installer(&path, &pkg.digest, |out| {
        let mut buf = [0u8; 65536];
        let mut total = 0;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Download cancelled.".into());
            }
            let count = input.read(&mut buf).map_err(|_| "Download interrupted.")?;
            if count == 0 {
                break;
            }
            total += count as u64;
            if total > pkg.size {
                return Err("The installer exceeded the published size.".into());
            }
            out.write_all(&buf[..count])
                .map_err(|_| "Cannot save the installer. Check free space.")?;
        }
        if total != pkg.size {
            return Err("Incomplete installer download.".into());
        }
        Ok(())
    })
}

// All running MSI instances share this file. The installer helper requires
// exclusive access after the last process has exited.
pub(crate) struct Session {
    _guard: File,
    folder: PathBuf,
}
fn session_folder() -> Result<Option<PathBuf>> {
    let exe = std::env::current_exe().map_err(|_| "Cannot locate EncBy.")?;
    let Some(parent) = exe.parent() else {
        return Ok(None);
    };
    let marker = parent.join("EncBy.msi-managed");
    if !marker.is_file()
        || exe != crate::setup::default_paths()?.install_dir.join("EncBy.exe")
        || fs::read_to_string(marker).unwrap_or_default().trim()
            != format!("EncBy Windows Installer {VERSION}")
    {
        return Ok(None);
    }
    let folder = crate::preferences::data_root()?.join("updates");
    let _pins =
        crate::preferences::pin_directories(&folder, true)?.ok_or("Update folder unavailable.")?;
    Ok(Some(folder))
}

pub(crate) fn session() -> Result<Option<Session>> {
    let folder = match session_folder() {
        Ok(Some(folder)) => folder,
        Ok(None) => return Ok(None),
        Err(error) => {
            crate::diagnostics::record("update-unavailable", &error);
            return Ok(None);
        }
    };
    let guard = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(3)
        .custom_flags(0x00200000)
        .open(folder.join("sessions.lock"))
    {
        Ok(guard) => guard,
        Err(e) if e.raw_os_error() == Some(32) => {
            return Err("An update is installing. Please reopen EncBy shortly.".into());
        }
        Err(error) => {
            crate::diagnostics::record("update-unavailable", &error.to_string());
            return Ok(None);
        }
    };
    Ok(Some(Session {
        _guard: guard,
        folder,
    }))
}

fn handoff(folder: &Path, pkg: &Package) -> Result<()> {
    let windows = std::env::var_os("SystemRoot").ok_or("Windows folder unavailable.")?;
    let system = PathBuf::from(windows).join("System32");
    let mut cmd = Command::new(system.join("WindowsPowerShell/v1.0/powershell.exe"));
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        include_str!("../assets/Install-Update.ps1"),
    ])
    .env("ENCBY_PARENT", std::process::id().to_string())
    .env("ENCBY_UPDATE_FOLDER", folder)
    .env("ENCBY_UPDATE_NAME", &pkg.file)
    .env("ENCBY_UPDATE_HASH", &pkg.digest)
    .env("ENCBY_UPDATE_SIZE", pkg.size.to_string())
    .env("ENCBY_CURRENT_VERSION", VERSION)
    .env(
        "ENCBY_CURRENT_EXE",
        std::env::current_exe().map_err(|_| "Cannot locate the installed app.")?,
    )
    .current_dir(&system)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .creation_flags(0x08000000)
    .spawn()
    .map_err(|_| "Could not start the Windows update helper.")?;
    Ok(())
}

struct Pending {
    rx: mpsc::Receiver<Result<Status>>,
    cancel: Arc<AtomicBool>,
    automatic: bool,
}
#[derive(Default)]
pub(crate) struct Checker {
    session: Option<Session>,
    pending: Option<Pending>,
    result: Option<Result<Status>>,
    next: Option<Instant>,
    last_install: Option<String>,
    manual_install: bool,
    prompt: bool,
}
impl Checker {
    pub(crate) fn enable(&mut self, session: Session) {
        let receipt = session.folder.join("last-install.txt");
        self.session = Some(session);
        if let Ok(value) = fs::read_to_string(&receipt) {
            self.last_install = Some(match value.trim() {
                "installed" => format!("Update installed. Running EncBy {VERSION}."),
                "restart" => "Windows needs a restart to finish the update.".into(),
                "busy" => "Update deferred because another EncBy window was open.".into(),
                _ => "The last update could not finish. Check for updates to retry or use the GitHub download.".into(),
            });
            let _ = fs::remove_file(receipt);
        }
    }

    fn cancel(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.cancel.store(true, Ordering::Relaxed);
        }
        self.manual_install = false;
        self.prompt = false;
        self.result = None;
        self.next = Some(Instant::now() + INTERVAL);
    }

    fn start(&mut self, ctx: &egui::Context, automatic: bool, package: Option<(News, Package)>) {
        if self.pending.is_some() {
            return;
        }
        self.next = Some(Instant::now() + INTERVAL);
        self.prompt = false;
        self.manual_install = package.is_some();
        let folder = self
            .session
            .as_ref()
            .map(|s| s.folder.clone())
            .filter(|_| automatic || self.manual_install);
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        self.result = None;
        match std::thread::Builder::new()
            .name("encby-release-check".into())
            .spawn(move || {
                let result = (|| {
                    let client = client()?;
                    let status = if let Some((news, pkg)) = package {
                        Status::Available(news, Some(pkg))
                    } else {
                        check(&client, VERSION)?
                    };
                    if let (Some(dir), Status::Available(news, Some(pkg))) = (folder, &status) {
                        if flag.load(Ordering::Relaxed) {
                            return Err("Cancelled.".into());
                        }
                        download(&client, pkg, &dir, &flag)?;
                        return Ok(Status::Ready(news.clone(), pkg.clone()));
                    }
                    Ok(status)
                })();
                let _ = tx.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.pending = Some(Pending {
                    rx,
                    cancel,
                    automatic,
                })
            }
            Err(_) => self.result = Some(Err("Cannot start update check.".into())),
        }
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context, automatic: bool) {
        if let Some(p) = &self.pending {
            match p.rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                result => {
                    self.result =
                        Some(result.unwrap_or_else(|_| Err("Update check interrupted.".into())));
                    self.prompt = matches!(
                        &self.result,
                        Some(Ok(Status::Ready(..) | Status::Available(..)))
                    );
                    self.pending = None;
                }
            }
        }
        if self.session.is_some()
            && automatic
            && !matches!(self.result, Some(Ok(Status::Ready(..))))
        {
            if let Some(next) = self.next.filter(|t| *t > Instant::now()) {
                ctx.request_repaint_after(next.saturating_duration_since(Instant::now()));
            } else {
                self.start(ctx, true, None);
            }
        }
    }

    fn ready_to_install(&self, automatic: bool) -> Option<(&Path, &Package)> {
        match (&self.session, &self.result) {
            (Some(session), Some(Ok(Status::Ready(_, pkg))))
                if automatic || self.manual_install =>
            {
                Some((&session.folder, pkg))
            }
            _ => None,
        }
    }

    pub(crate) fn prompt_pending(&self) -> bool {
        self.prompt
    }

    /// Return true only for an explicit request to exit for a verified update.
    pub(crate) fn show_prompt(&mut self, ctx: &egui::Context, automatic: bool) -> bool {
        if !self.prompt || dialog::blocked(ctx) {
            return false;
        }
        let (news, action) = match &self.result {
            Some(Ok(Status::Ready(news, _))) if self.ready_to_install(automatic).is_some() => {
                (news, dialog::Action::Install)
            }
            Some(Ok(Status::Available(news, Some(_)))) if self.session.is_some() => {
                (news, dialog::Action::Download)
            }
            Some(Ok(Status::Available(news, _))) => (news, dialog::Action::Release),
            _ => return false,
        };
        let Some(choice) = dialog::show(ctx, news, action) else {
            return false;
        };
        self.prompt = false;
        match choice {
            dialog::Action::Install => return action == dialog::Action::Install,
            dialog::Action::Download => {
                if let Some(Ok(Status::Available(news, Some(pkg)))) = &self.result {
                    self.start(ctx, false, Some((news.clone(), pkg.clone())));
                }
            }
            dialog::Action::Release => ctx.open_url(egui::OpenUrl::new_tab(news.url())),
            dialog::Action::Later => {}
        }
        false
    }

    pub(crate) fn on_exit(&mut self, automatic: bool) {
        if let Some(pending) = &self.pending {
            pending.cancel.store(true, Ordering::Relaxed);
        }
        if let Some((folder, pkg)) = self.ready_to_install(automatic)
            && let Err(error) = handoff(folder, pkg)
        {
            crate::diagnostics::record("update-error", &error);
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, automatic: &mut bool) {
        ui.label(egui::RichText::new(format!("Updates · EncBy {VERSION}")).strong());
        if self.session.is_some() {
            if ui
                .add(Checkbox::new(
                    automatic,
                    "Automatically download and install updates",
                ))
                .changed()
            {
                self.next = None;
                if !*automatic && !self.manual_install {
                    self.cancel();
                }
            }
            ui.weak("Checks GitHub on launch and daily. Verified updates install when you exit all EncBy windows. Closing to the tray keeps EncBy running.");
        } else {
            ui.weak("Automatic updates require the Windows installer. Portable and manual copies can check for new releases here.");
        }
        if let Some(last) = &self.last_install {
            ui.label(last);
        }
        ui.horizontal_wrapped(|ui| self.controls(ui, *automatic));
    }

    fn controls(&mut self, ui: &mut egui::Ui, automatic: bool) {
        if let Some(pending) = &self.pending {
            ui.spinner();
            ui.label(if pending.automatic || self.manual_install {
                "Checking and downloading any available update…"
            } else {
                "Checking GitHub…"
            });
            if ui.button("Cancel").clicked() {
                self.cancel();
            }
            return;
        }
        if let Some(Ok(Status::Ready(_, pkg))) = &self.result {
            ui.label(format!("{} verified. Exit EncBy to install.", pkg.file));
            if ui.button("What's new").clicked() {
                self.prompt = true;
            }
            if ui.button("Cancel Update").clicked() {
                self.cancel();
            }
            return;
        }
        if ui.button("Check for Updates").clicked() {
            self.start(ui.ctx(), automatic, None);
        }
        let Some(result) = &self.result else { return };
        match result {
            Ok(Status::Available(news, package)) => {
                if ui.button("What's new").clicked() {
                    self.prompt = true;
                }
                ui.hyperlink_to(format!("EncBy {} on GitHub", news.tag), news.url());
                if self.session.is_some() {
                    if let Some(pkg) = package {
                        if ui.button("Download and Install on Exit").clicked() {
                            self.start(ui.ctx(), false, Some((news.clone(), pkg.clone())));
                        }
                    } else {
                        ui.label("No verifiable Windows installer is available for this release.");
                    }
                }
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
            Ok(Status::Ready(..)) => {}
            Err(error) => {
                ui.colored_label(ui.visuals().warn_fg_color, error);
                ui.hyperlink_to("View releases", RELEASES);
            }
        }
    }
}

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
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_versions_compare_numerically() {
        for (tag, expect) in [
            (
                "v0.20.100",
                Status::Available(
                    News {
                        tag: "v0.20.100".into(),
                        notes: String::new(),
                    },
                    None,
                ),
            ),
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

    fn example() -> serde_json::Value {
        serde_json::json!({
            "tag_name":"v1.2.3","draft":false,"prerelease":false,
            "assets":[{"name":"EncBy-1.2.3-setup-x64.msi", "size":3,"state":"uploaded",
                "digest":"sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                "browser_download_url":format!("{RELEASES}/download/v1.2.3/EncBy-1.2.3-setup-x64.msi")}]
        })
    }

    fn available(data: &serde_json::Value) -> Option<Package> {
        let status = interpret(200, &serde_json::to_vec(data).unwrap(), "0.20.51").unwrap();
        let Status::Available(_, pkg) = status else {
            panic!("unexpected version")
        };
        pkg
    }

    #[test]
    fn accepts_only_one_exact_x64_installer_with_published_hash() {
        let data = example();
        assert!(available(&data).is_some());
        for (field, bad) in [
            ("state", serde_json::json!("open")),
            ("size", serde_json::json!(0)),
            ("size", serde_json::json!(MAX_MSI + 1)),
            ("digest", serde_json::json!(null)),
            ("digest", serde_json::json!("sha256:invalid")),
            (
                "browser_download_url",
                serde_json::json!("https://example.org/setup.msi"),
            ),
            ("name", serde_json::json!("../../unexpected.msi")),
        ] {
            let mut altered = data.clone();
            altered["assets"][0][field] = bad;
            assert!(available(&altered).is_none(), "{field}");
        }
        let mut duplicate = data.clone();
        duplicate["assets"]
            .as_array_mut()
            .unwrap()
            .push(data["assets"][0].clone());
        assert!(available(&duplicate).is_none());
    }

    #[test]
    fn downloads_only_redirect_to_https_github_asset_hosts() {
        assert!(asset_redirect("https://release-assets.githubusercontent.com/a").is_ok());
        for url in [
            "https://example.org",
            "http://objects.githubusercontent.com/x",
            "https://release-assets.githubusercontent.com.example.org/a",
            "https://objects.githubusercontent.com:444/test",
            "https://user@objects.githubusercontent.com/",
        ] {
            assert!(asset_redirect(url).is_err());
        }
    }

    #[test]
    fn invalid_incomplete_or_cancelled_downloads_leave_no_installer() {
        let dir = std::env::temp_dir().join(format!("encby-update-stage-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let pkg = available(&example()).unwrap();
        for (data, cancel) in [
            ("ab", false),
            ("abcd", false),
            ("xyz", false),
            ("abc", true),
        ] {
            assert!(stage(|| Ok(data.as_bytes()), &pkg, &dir, &AtomicBool::new(cancel)).is_err());
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        }
        let path = dir.join(&pkg.file);
        stage(|| Ok("abc".as_bytes()), &pkg, &dir, &AtomicBool::new(false)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        stage::<&[u8]>(
            || panic!("should reuse verified cache"),
            &pkg,
            &dir,
            &AtomicBool::new(false),
        )
        .unwrap();
        fs::write(&path, b"bad").unwrap();
        assert!(stage(|| Ok("abc".as_bytes()), &pkg, &dir, &AtomicBool::new(false)).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"bad");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn existing_profiles_default_to_manual_and_portable_never_auto_checks() {
        let mut prefs: crate::preferences::AppPreferences = serde_json::from_str("{}").unwrap();
        assert!(!prefs.automatic_updates);
        prefs.automatic_updates = true;
        let roundtrip: crate::preferences::AppPreferences =
            serde_json::from_str(&serde_json::to_string(&prefs).unwrap()).unwrap();
        assert!(roundtrip.automatic_updates);
        let mut checker = Checker::default();
        checker.poll(&egui::Context::default(), true);
        assert!(checker.pending.is_none());
    }

    #[test]
    fn consent_and_verified_result_required_and_cancellation_wins() {
        let dir = std::env::temp_dir().join(format!("encby-update-session-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let lock = dir.join("sessions.lock");
        let mut checker = Checker::default();
        fs::write(dir.join("last-install.txt"), "busy").unwrap();
        checker.enable(Session {
            _guard: File::create(&lock).unwrap(),
            folder: dir.clone(),
        });
        assert!(checker.last_install.as_ref().unwrap().contains("deferred"));
        let ctx = egui::Context::default();
        checker.poll(&ctx, false);
        assert!(checker.pending.is_none());
        checker.next = Some(Instant::now() + INTERVAL);
        checker.poll(&ctx, true);
        assert!(checker.pending.is_none());
        checker.result = Some(Ok(Status::Current));
        assert!(checker.ready_to_install(true).is_none());
        checker.result = Some(Ok(Status::Ready(
            News {
                tag: "v1.2.3".into(),
                notes: String::new(),
            },
            available(&example()).unwrap(),
        )));
        assert!(checker.ready_to_install(false).is_none());
        assert!(checker.ready_to_install(true).is_some());
        checker.manual_install = true;
        assert!(checker.ready_to_install(false).is_some());
        checker.cancel();
        assert!(checker.ready_to_install(true).is_none());
        assert!(!checker.manual_install);
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        checker.pending = Some(Pending {
            rx,
            cancel: cancel.clone(),
            automatic: true,
        });
        checker.cancel();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(
            tx.send(Ok(Status::Ready(
                News {
                    tag: "v1.2.3".into(),
                    notes: String::new()
                },
                available(&example()).unwrap()
            )))
            .is_err()
        );
        drop(checker);
        fs::remove_file(lock).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn ready_dialog_dismissal_preserves_the_verified_update_and_install_requires_a_click() {
        let dir = std::env::temp_dir().join(format!("encby-update-prompt-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let lock = dir.join("sessions.lock");
        let mut checker = Checker::default();
        checker.enable(Session {
            _guard: File::create(&lock).unwrap(),
            folder: dir.clone(),
        });
        let mut release = example();
        release["body"] = serde_json::json!(
            "## What's new\n- **Tray menu** Rounded corners.\n## Upgrading\nWindows setup"
        );
        let Status::Available(news, Some(pkg)) =
            interpret(200, &serde_json::to_vec(&release).unwrap(), "0.20.51").unwrap()
        else {
            panic!("missing offer")
        };
        assert_eq!(news.notes, "Tray menu Rounded corners.");
        let (tx, rx) = mpsc::channel();
        checker.pending = Some(Pending {
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            automatic: true,
        });
        tx.send(Ok(Status::Ready(news, pkg))).unwrap();
        let ctx = egui::Context::default();
        checker.poll(&ctx, true);
        assert!(checker.prompt);
        let frame = |checker: &mut Checker, events: Vec<egui::Event>| {
            let mut exit = false;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(720., 520.),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    exit |= checker.show_prompt(ctx, true);
                },
            );
            exit
        };
        for _ in 0..3 {
            assert!(!frame(&mut checker, vec![]));
        }
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(!frame(&mut checker, vec![escape]));
        assert!(!checker.prompt);
        assert!(checker.ready_to_install(true).is_some());
        for (index, exit) in [(1, false), (0, true)] {
            checker.prompt = true;
            for _ in 0..3 {
                assert!(!frame(&mut checker, vec![]));
            }
            let pos = ctx
                .data(|d| d.get_temp::<[egui::Rect; 2]>(egui::Id::new("news-controls")))
                .unwrap()[index]
                .center();
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            assert!(!frame(
                &mut checker,
                vec![egui::Event::PointerMoved(pos), button(true)]
            ));
            assert_eq!(frame(&mut checker, vec![button(false)]), exit);
            assert!(!checker.prompt);
        }
        drop(checker);
        fs::remove_file(lock).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}

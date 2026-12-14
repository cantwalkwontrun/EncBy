// Language: en-GB
//! Explicit, opt-in subtitle REST providers. Credentials never enter the settings document.
use reqwest::{
    Url,
    blocking::{Client, RequestBuilder, Response},
    header::{HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use zeroize::{Zeroize, Zeroizing};

type Result<T> = std::result::Result<T, String>;
const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SUBTITLE_BYTES: u64 = 4 * 1024 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum ProviderKind {
    #[default]
    OpenSubtitles,
    GenericJson,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum AuthMode {
    None,
    #[default]
    ApiKey,
    Bearer,
    Basic,
    LoginToken,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GenericMapping {
    pub results_pointer: String,
    pub id_pointer: String,
    pub title_pointer: String,
    pub language_pointer: String,
    pub release_pointer: String,
    pub download_pointer: String,
    pub download_url_template: String,
    pub query_parameters: BTreeMap<String, String>,
    pub static_headers: BTreeMap<String, String>,
    pub login_username_key: String,
    pub login_password_key: String,
    pub login_token_pointer: String,
}
impl Default for GenericMapping {
    fn default() -> Self {
        Self {
            results_pointer: "/data".into(),
            id_pointer: "/id".into(),
            title_pointer: "/title".into(),
            language_pointer: "/language".into(),
            release_pointer: "/release".into(),
            download_pointer: "/download_url".into(),
            download_url_template: String::new(),
            query_parameters: BTreeMap::from([
                ("query".into(), "{query}".into()),
                ("language".into(), "{language}".into()),
            ]),
            static_headers: BTreeMap::new(),
            login_username_key: "username".into(),
            login_password_key: "password".into(),
            login_token_pointer: "/token".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub kind: ProviderKind,
    pub base_url: String,
    pub search_endpoint: String,
    pub download_endpoint: String,
    pub login_endpoint: String,
    pub connection_endpoint: String,
    pub auth: AuthMode,
    pub api_key_header: String,
    pub languages: String,
    /// Exact HTTPS host names, never wildcard or suffix matches.
    pub download_hosts: Vec<String>,
    pub mapping: GenericMapping,
}
impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            id: new_id(),
            name: "OpenSubtitles".into(),
            enabled: false,
            kind: ProviderKind::OpenSubtitles,
            base_url: "https://api.opensubtitles.com/api/v1/".into(),
            search_endpoint: "subtitles".into(),
            download_endpoint: "download".into(),
            login_endpoint: "login".into(),
            connection_endpoint: "infos/languages".into(),
            auth: AuthMode::ApiKey,
            api_key_header: "Api-Key".into(),
            languages: "en".into(),
            download_hosts: vec![
                "dl.opensubtitles.com".into(),
                "www.opensubtitles.com".into(),
            ],
            mapping: GenericMapping::default(),
        }
    }
}
fn new_id() -> String {
    format!(
        "p{:x}{:x}{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

/// OpenSubtitles' fingerprint is the wrapping sum of the byte length and the
/// little-endian 64-bit words in the first and final 64 KiB. It is calculated
/// locally on explicit request; none of the video bytes are uploaded.
pub fn movie_hash(path: &Path) -> Result<String> {
    use std::io::{Seek, SeekFrom};
    let initial = fs::symlink_metadata(path)
        .map_err(|_| "The selected video could not be opened for fingerprinting.")?;
    if !initial.is_file() || initial.file_type().is_symlink() {
        return Err("Video fingerprints require an ordinary video document.".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if initial.file_attributes() & 0x400 != 0 {
            return Err("Linked video documents cannot be fingerprinted.".into());
        }
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1).custom_flags(0x0020_0000);
    }
    let mut file = options
        .open(path)
        .map_err(|_| "The video is unavailable or is being changed by another application.")?;
    let metadata = file
        .metadata()
        .map_err(|_| "The video information could not be read.")?;
    if !metadata.is_file() || metadata.len() < 128 * 1024 {
        return Err(
            "A video must contain at least 128 KiB to calculate this subtitle fingerprint.".into(),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err("Linked video documents cannot be fingerprinted.".into());
        }
    }
    let mut sum = metadata.len();
    let mut block = [0u8; 64 * 1024];
    for offset in [0, metadata.len() - 64 * 1024] {
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| "The video could not be read for fingerprinting.")?;
        file.read_exact(&mut block)
            .map_err(|_| "The video changed or ended while calculating its fingerprint.")?;
        for word in block.as_chunks::<8>().0 {
            sum = sum.wrapping_add(u64::from_le_bytes(*word));
        }
    }
    block.zeroize();
    let finished = file
        .metadata()
        .map_err(|_| "The video could not be checked after fingerprinting.")?;
    if finished.len() != metadata.len() || finished.modified().ok() != metadata.modified().ok() {
        return Err("The video changed while its subtitle fingerprint was being calculated. Try again after it finishes downloading.".into());
    }
    Ok(format!("{sum:016x}"))
}

impl ProviderConfig {
    pub fn generic() -> Self {
        Self {
            name: "Custom JSON Provider".into(),
            kind: ProviderKind::GenericJson,
            base_url: "https://example.invalid/api/".into(),
            search_endpoint: "subtitles".into(),
            download_endpoint: String::new(),
            login_endpoint: "login".into(),
            connection_endpoint: String::new(),
            auth: AuthMode::None,
            download_hosts: vec!["example.invalid".into()],
            ..Self::default()
        }
    }
    pub fn validate(&self) -> Result<()> {
        if self.id.is_empty()
            || self.id.len() > 100
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("The provider identifier is invalid.".into());
        }
        if self.name.trim().is_empty() || self.name.len() > 100 {
            return Err("Enter a provider name with up to 100 characters.".into());
        }
        let base = secure_url(&self.base_url)?;
        if base.query().is_some() {
            return Err(
                "The provider base address cannot contain query parameters or credentials.".into(),
            );
        }
        for endpoint in [
            &self.search_endpoint,
            &self.download_endpoint,
            &self.login_endpoint,
            &self.connection_endpoint,
        ] {
            if !endpoint.is_empty() {
                endpoint_url(self, endpoint)?;
            }
        }
        if self.search_endpoint.is_empty() {
            return Err("A search endpoint is required.".into());
        }
        if self.auth == AuthMode::LoginToken && self.login_endpoint.is_empty() {
            return Err("Account-token authentication requires a login endpoint.".into());
        }
        HeaderName::from_bytes(self.api_key_header.as_bytes())
            .map_err(|_| "The API-key header name is invalid.")?;
        if self.download_hosts.is_empty() || self.download_hosts.len() > 20 {
            return Err("Define between one and twenty exact download host names.".into());
        }
        for host in &self.download_hosts {
            validate_host(host)?;
        }
        if self.languages.len() > 100
            || !self
                .languages
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == ',' || c == '-' || c == ' ')
        {
            return Err("Languages must be short language codes separated by commas.".into());
        }
        let mapping = &self.mapping;
        for pointer in [
            &mapping.results_pointer,
            &mapping.id_pointer,
            &mapping.title_pointer,
            &mapping.language_pointer,
            &mapping.release_pointer,
            &mapping.download_pointer,
            &mapping.login_token_pointer,
        ] {
            if pointer.len() > 512 || (!pointer.is_empty() && !pointer.starts_with('/')) {
                return Err(
                    "Response mappings must be JSON pointers, such as /data or /language.".into(),
                );
            }
        }
        if mapping.query_parameters.len() > 24 || mapping.static_headers.len() > 16 {
            return Err("The custom provider has too many query parameters or headers.".into());
        }
        for (key, value) in &mapping.query_parameters {
            if sensitive_key(key)
                || key.len() > 100
                || value.len() > 1000
                || key.chars().any(char::is_control)
                || value.chars().any(char::is_control)
            {
                return Err("Query parameters cannot contain credentials, control characters or oversized values. Use the authentication controls for secrets.".into());
            }
        }
        for (key, value) in &mapping.static_headers {
            let placeholder = matches!(value.as_str(), "{api_key}" | "{bearer_token}");
            if sensitive_key(key) && !placeholder {
                return Err("Secret headers must use {api_key} or {bearer_token}; enter their values in the masked credential controls.".into());
            }
            if !placeholder
                && !matches!(
                    key.to_ascii_lowercase().as_str(),
                    "accept" | "accept-language" | "user-agent" | "content-type"
                )
            {
                return Err("Custom authentication headers must use a secure-vault placeholder instead of a literal value.".into());
            }
            HeaderName::from_bytes(key.as_bytes())
                .map_err(|_| "A custom header name is invalid.")?;
            HeaderValue::from_str(value).map_err(|_| "A custom header value is invalid.")?;
            if value.len() > 1000 {
                return Err("A custom header is too long.".into());
            }
        }
        for key in [&mapping.login_username_key, &mapping.login_password_key] {
            if key.is_empty() || key.len() > 100 || key.chars().any(char::is_control) {
                return Err("Login field names are invalid.".into());
            }
        }
        if mapping.login_username_key == mapping.login_password_key {
            return Err("The account-name and password field names must be different.".into());
        }
        if !mapping.download_url_template.is_empty() {
            let sample = mapping.download_url_template.replace("{id}", "example");
            let url = secure_url(&sample)?;
            ensure_download_host(self, &url)?;
        }
        Ok(())
    }
    fn binding(&self) -> Result<String> {
        let base = secure_url(&self.base_url)?;
        Ok(format!(
            "{}|{:?}|{:?}|{}|{}",
            base.origin().ascii_serialization(),
            self.kind,
            self.auth,
            self.api_key_header,
            self.login_endpoint
        ))
    }
}

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase().replace(['-', '_'], "");
    [
        "auth",
        "password",
        "passwd",
        "apikey",
        "token",
        "secret",
        "cookie",
        "credential",
        "session",
        "account",
        "username",
        "userid",
        "login",
    ]
    .iter()
    .any(|word| key.contains(word))
        || key == "key"
        || key == "uid"
        || key == "user"
}
fn validate_host(host: &str) -> Result<()> {
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        || !host.contains('.')
        || host.ends_with('.')
        || host.starts_with('.')
        || host.contains("..")
        || host.parse::<std::net::IpAddr>().is_ok()
        || host.ends_with(".localhost")
        || host.ends_with(".local")
    {
        return Err("Download hosts must be exact public DNS names without schemes, ports, IP addresses or wildcards.".into());
    }
    Ok(())
}
fn secure_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| "A provider address is invalid.")?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Provider addresses must use HTTPS without embedded credentials or fragments.".into(),
        );
    }
    let host = url
        .host_str()
        .ok_or("The provider address needs a host name.")?;
    validate_host(host)?;
    if url.port_or_known_default() != Some(443) {
        return Err("Provider connections use standard HTTPS port 443.".into());
    }
    if let Some(query) = url.query() {
        for (key, _) in url.query_pairs() {
            if sensitive_key(&key) {
                return Err("Credentials cannot be placed in provider addresses.".into());
            }
        }
        if query.len() > 4096 {
            return Err("The provider query is too long.".into());
        }
    }
    Ok(url)
}
fn endpoint_url(config: &ProviderConfig, endpoint: &str) -> Result<Url> {
    let base = secure_url(&config.base_url)?;
    let result = base
        .join(endpoint)
        .map_err(|_| "The endpoint address is invalid.")?;
    secure_url(result.as_str())?;
    if result.origin() != base.origin() {
        return Err("API and login endpoints must use the configured provider origin.".into());
    }
    if result.query().is_some() {
        return Err(
            "Put non-secret search parameters in the query mapping, not the endpoint address."
                .into(),
        );
    }
    Ok(result)
}
fn ensure_download_host(config: &ProviderConfig, url: &Url) -> Result<()> {
    let host = url.host_str().ok_or("The subtitle download has no host.")?;
    if !config
        .download_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
    {
        return Err(
            "The provider returned a download from a host outside the allowlist in Settings."
                .into(),
        );
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Default)]
pub struct ProviderSecrets {
    pub api_key: String,
    pub username: String,
    pub password: String,
    pub bearer_token: String,
    binding: String,
}
impl Drop for ProviderSecrets {
    fn drop(&mut self) {
        self.api_key.zeroize();
        self.username.zeroize();
        self.password.zeroize();
        self.bearer_token.zeroize();
        self.binding.zeroize();
    }
}
impl ProviderSecrets {
    pub fn is_empty(&self) -> bool {
        self.api_key.is_empty()
            && self.username.is_empty()
            && self.password.is_empty()
            && self.bearer_token.is_empty()
    }
}

/// The native credential vault encrypts values for the current Windows account.
/// No plaintext or cross-platform fallback is provided.
pub fn save_credentials(config: &ProviderConfig, secrets: &mut ProviderSecrets) -> Result<()> {
    config.validate()?;
    if secrets.is_empty() {
        return Err("Enter an API key, token or account details before saving credentials.".into());
    }
    if (config.kind == ProviderKind::OpenSubtitles || config.auth == AuthMode::ApiKey)
        && secrets.api_key.is_empty()
    {
        return Err("This provider needs an API key. Enter the complete replacement credentials before saving.".into());
    }
    if secrets.username.is_empty() != secrets.password.is_empty()
        || matches!(config.auth, AuthMode::Basic | AuthMode::LoginToken)
            && (secrets.username.is_empty() || secrets.password.is_empty())
    {
        return Err("Enter both an account name and password, or leave both blank when account login is optional.".into());
    }
    if config.auth == AuthMode::Bearer && secrets.bearer_token.is_empty() {
        return Err("This authentication mode requires a bearer token.".into());
    }
    for value in config.mapping.static_headers.values() {
        if value == "{api_key}" && secrets.api_key.is_empty()
            || value == "{bearer_token}" && secrets.bearer_token.is_empty()
        {
            return Err(
                "Enter every credential required by the custom-header placeholders before saving."
                    .into(),
            );
        }
    }
    secrets.binding = config.binding()?;
    let bytes = Zeroizing::new(
        serde_json::to_vec(secrets).map_err(|_| "The credentials could not be encoded.")?,
    );
    vault::write(&credential_target(&config.id), &bytes)
}
pub fn delete_credentials(config: &ProviderConfig) -> Result<()> {
    vault::delete(&credential_target(&config.id))
}
pub fn has_credentials(config: &ProviderConfig) -> bool {
    vault::read(&credential_target(&config.id)).is_ok_and(|value| value.is_some())
}
fn load_credentials(config: &ProviderConfig) -> Result<ProviderSecrets> {
    match vault::read(&credential_target(&config.id))? {
        Some(bytes) => {
            let secrets: ProviderSecrets = serde_json::from_slice(&bytes)
                .map_err(|_| "Stored credentials could not be read; replace them in Settings.")?;
            if secrets.binding != config.binding()? {
                return Err("The provider connection has changed. Re-enter and save its credentials before connecting.".into());
            }
            Ok(secrets)
        }
        None => Ok(ProviderSecrets::default()),
    }
}
fn credential_target(id: &str) -> String {
    format!("VideoCompression/SubtitleProvider/{id}")
}

#[cfg(windows)]
mod vault {
    use super::*;
    use std::{ffi::c_void, ptr};
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct Credential {
        flags: u32,
        kind: u32,
        target: *mut u16,
        comment: *mut u16,
        last_written: FileTime,
        blob_size: u32,
        blob: *mut u8,
        persist: u32,
        attribute_count: u32,
        attributes: *mut c_void,
        alias: *mut u16,
        username: *mut u16,
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn CredWriteW(credential: *const Credential, flags: u32) -> i32;
        fn CredReadW(
            target: *const u16,
            kind: u32,
            flags: u32,
            credential: *mut *mut Credential,
        ) -> i32;
        fn CredDeleteW(target: *const u16, kind: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut c_void);
    }
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
    pub fn write(target: &str, bytes: &[u8]) -> Result<()> {
        if bytes.len() > 2560 {
            return Err("The credential bundle exceeds the secure-vault limit.".into());
        }
        let mut target = wide(target);
        let mut username = wide("Subtitle Provider");
        let credential = Credential {
            flags: 0,
            kind: 1,
            target: target.as_mut_ptr(),
            comment: ptr::null_mut(),
            last_written: FileTime { low: 0, high: 0 },
            blob_size: bytes.len() as u32,
            blob: bytes.as_ptr() as *mut u8,
            persist: 2,
            attribute_count: 0,
            attributes: ptr::null_mut(),
            alias: ptr::null_mut(),
            username: username.as_mut_ptr(),
        };
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err("Windows Credential Manager could not save these credentials.".into());
        }
        Ok(())
    }
    pub fn read(target: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let target = wide(target);
        let mut raw = ptr::null_mut();
        if unsafe { CredReadW(target.as_ptr(), 1, 0, &mut raw) } == 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(1168) {
                return Ok(None);
            }
            return Err("Windows Credential Manager is unavailable for this account.".into());
        }
        if raw.is_null() {
            return Err("Windows Credential Manager returned an invalid credential.".into());
        }
        let result = unsafe {
            let credential = &*raw;
            if credential.blob_size > 2560
                || (credential.blob_size > 0 && credential.blob.is_null())
            {
                Err("Stored credentials exceed the secure-vault limit.".into())
            } else if credential.blob_size == 0 {
                Ok(Some(Zeroizing::new(Vec::new())))
            } else {
                let bytes =
                    std::slice::from_raw_parts(credential.blob, credential.blob_size as usize);
                let copy = Zeroizing::new(bytes.to_vec());
                std::slice::from_raw_parts_mut(credential.blob, credential.blob_size as usize)
                    .zeroize();
                Ok(Some(copy))
            }
        };
        unsafe { CredFree(raw.cast()) };
        result
    }
    pub fn delete(target: &str) -> Result<()> {
        let target = wide(target);
        if unsafe { CredDeleteW(target.as_ptr(), 1, 0) } == 0
            && std::io::Error::last_os_error().raw_os_error() != Some(1168)
        {
            return Err("Windows Credential Manager could not remove these credentials.".into());
        }
        Ok(())
    }
}
#[cfg(not(windows))]
mod vault {
    use super::*;
    pub fn write(_: &str, _: &[u8]) -> Result<()> {
        Err("Secure provider credentials require a supported native credential store on this platform.".into())
    }
    pub fn read(_: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        Err("Secure provider credentials are unavailable on this platform.".into())
    }
    pub fn delete(_: &str) -> Result<()> {
        Err("Secure provider credentials are unavailable on this platform.".into())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderStore {
    #[serde(default = "language")]
    pub language: String,
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub configs: Vec<ProviderConfig>,
    #[serde(skip)]
    pub warning: Option<String>,
    #[serde(skip)]
    loaded_bytes: Option<Vec<u8>>,
}
fn language() -> String {
    "en-GB".into()
}
impl Default for ProviderStore {
    fn default() -> Self {
        Self {
            language: language(),
            schema_version: 1,
            configs: vec![ProviderConfig::default()],
            warning: None,
            loaded_bytes: None,
        }
    }
}
impl ProviderStore {
    pub fn load_default() -> Self {
        match provider_path() {
            Ok(path) => Self::load_from(&path),
            Err(error) => Self {
                warning: Some(error),
                ..Self::default()
            },
        }
    }
    fn load_from(path: &Path) -> Self {
        let result = (|| {
            #[cfg(windows)]
            let bytes = match crate::preferences::read_settings_bytes(path)? {
                Some(bytes) => bytes,
                None => return Ok(Self::default()),
            };
            #[cfg(not(windows))]
            let bytes = {
                if !path.exists() {
                    return Ok(Self::default());
                }
                ordinary_settings_path(path)?;
                let file =
                    fs::File::open(path).map_err(|_| "Provider settings could not be opened.")?;
                let mut bytes = Vec::new();
                file.take(MAX_CONFIG_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "Provider settings could not be read.")?;
                if bytes.len() as u64 > MAX_CONFIG_BYTES {
                    return Err("Provider settings exceed the size limit.".into());
                }
                bytes
            };
            let mut data: Self =
                serde_json::from_slice(&bytes).map_err(|_| "Provider settings are invalid.")?;
            if data.schema_version > 1 {
                return Err("Provider settings were written by a newer app version.".into());
            }
            if data.schema_version != 1 || data.language != "en-GB" || data.configs.len() > 30 {
                return Err("Provider settings use an unsupported schema.".into());
            }
            let mut ids = std::collections::HashSet::new();
            for config in &data.configs {
                config.validate()?;
                if !ids.insert(&config.id) {
                    return Err("Provider settings contain repeated identifiers.".into());
                }
            }
            data.loaded_bytes = Some(bytes);
            Ok(data)
        })();
        match result {
            Ok(store) => store,
            Err(error) => Self {
                warning: Some(error),
                ..Self::default()
            },
        }
    }
    pub fn save(&mut self) -> Result<()> {
        self.save_to(&provider_path()?)
    }
    fn save_to(&mut self, path: &Path) -> Result<()> {
        self.save_with(path, || Ok(()))
    }
    pub(super) fn save_removing(&mut self, removed: &ProviderConfig) -> Result<()> {
        let mut deleted = false;
        let result = self.save_with(&provider_path()?, || {
            delete_credentials(removed)?;
            deleted = true;
            Ok(())
        });
        result.map_err(|error| if deleted {
            format!("Saved credentials were removed, but provider settings could not be saved. The provider remains listed; retry removal. {error}")
        } else { error })
    }
    #[cfg(windows)]
    fn check_revision(&self, path: &Path) -> Result<()> {
        if crate::preferences::read_settings_bytes(path)? != self.loaded_bytes {
            return Err(
                "Saved providers changed since this window opened. Reload providers before saving."
                    .into(),
            );
        }
        Ok(())
    }
    pub(super) fn change_credentials(&self, action: impl FnOnce() -> Result<()>) -> Result<()> {
        if self.warning.is_some() {
            return Err("Reload valid provider settings before changing credentials.".into());
        }
        #[cfg(windows)]
        {
            let path = provider_path()?;
            let (_pins, _lease) = provider_write_lease(&path)?;
            self.check_revision(&path)?;
            action()
        }
        #[cfg(not(windows))]
        {
            action()
        }
    }
    fn save_with(&mut self, path: &Path, before_write: impl FnOnce() -> Result<()>) -> Result<()> {
        if let Some(reason) = &self.warning {
            return Err(format!(
                "{reason} Restore or correct the saved file, then reload the providers."
            ));
        }
        if self.configs.len() > 30 {
            return Err("A maximum of thirty providers can be configured.".into());
        }
        let mut ids = std::collections::HashSet::new();
        for config in &self.configs {
            config.validate()?;
            if !ids.insert(&config.id) {
                return Err("Provider identifiers must be unique.".into());
            }
        }
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|_| "Provider settings could not be encoded.")?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return Err("Provider settings exceed the size limit.".into());
        }
        #[cfg(windows)]
        {
            let (_pins, _lease) = provider_write_lease(path)?;
            self.check_revision(path)?;
            before_write()?;
            crate::preferences::save_settings_bytes(path, &bytes, |p| self.check_revision(p))?;
        }
        #[cfg(not(windows))]
        {
            let parent = path
                .parent()
                .ok_or("The provider settings location is invalid.")?;
            ordinary_settings_path(&path)?;
            fs::create_dir_all(parent)
                .map_err(|_| "The provider settings folder could not be created.")?;
            ordinary_settings_path(&path)?;
            let existing = match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return Err("Provider settings could not be read.".into()),
            };
            if existing != self.loaded_bytes {
                return Err("Saved providers changed. Reload providers before saving.".into());
            }
            before_write()?;
            let temporary = parent.join(format!(".providers-{}.tmp", new_id()));
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(|_| "Provider settings could not be prepared.")?;
            let result = (|| {
                use std::io::Write;
                file.write_all(&bytes)
                    .map_err(|_| "Provider settings could not be written.")?;
                file.sync_all()
                    .map_err(|_| "Provider settings could not be synchronised.")?;
                drop(file);
                publish_settings(&temporary, &path)
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temporary);
            }
            result?;
        }
        self.loaded_bytes = Some(bytes);
        Ok(())
    }
}
#[cfg(windows)]
fn provider_write_lease(path: &Path) -> Result<(Vec<fs::File>, fs::File)> {
    use std::os::windows::fs::OpenOptionsExt;
    let parent = path
        .parent()
        .ok_or("The provider settings location is invalid.")?;
    let pins = crate::preferences::pin_directories(parent, true)?
        .ok_or("Provider settings storage is unavailable.")?;
    // Only the new empty lease owned by this handle is deleted on close, including after a crash.
    let lock = fs::OpenOptions::new().write(true).create_new(true).access_mode(0xC001_0000).share_mode(0)
        .custom_flags(0x0400_0000 | 0x0020_0000).open(path.with_extension("write-lock"))
        .map_err(|e| format!("Could not lock provider settings for writing. Try again after the other save finishes. {e}"))?;
    Ok((pins, lock))
}

pub(super) fn provider_path() -> Result<PathBuf> {
    let root = if let Some(root) = std::env::var_os("VIDEO_COMPRESSION_PREFERENCES_ROOT") {
        PathBuf::from(root)
    } else {
        PathBuf::from(
            std::env::var_os("LOCALAPPDATA").ok_or("Local application data is unavailable.")?,
        )
        .join(crate::APP_NAME)
    };
    if !root.is_absolute()
        || root.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err("The provider settings location must be an absolute ordinary folder.".into());
    }
    Ok(root.join("subtitle-providers-en-GB.json"))
}
#[cfg(not(windows))]
fn ordinary_settings_path(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        if let Ok(metadata) = fs::symlink_metadata(ancestor) {
            if metadata.file_type().is_symlink() {
                return Err("Provider settings cannot use linked folders or documents.".into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 {
                    return Err("Provider settings cannot use reparse points.".into());
                }
            }
        }
    }
    if let Ok(metadata) = fs::metadata(path) {
        if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
            return Err("The existing provider settings document is invalid.".into());
        }
    }
    Ok(())
}
#[cfg(not(windows))]
fn publish_settings(source: &Path, destination: &Path) -> Result<()> {
    fs::rename(source, destination).map_err(|_| "Provider settings could not be published.".into())
}

#[derive(Clone, Debug, Default)]
pub struct SubtitleQuery {
    pub title: String,
    pub language: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub movie_hash: Option<String>,
}
#[derive(Clone)]
pub struct SubtitleCandidate {
    pub title: String,
    pub language: String,
    pub release: String,
    pub hearing_impaired: bool,
    pub hash_match: bool,
    provider_id: String,
    remote_id: String,
    download_url: Option<String>,
}
impl std::fmt::Debug for SubtitleCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitleCandidate")
            .field("language", &self.language)
            .field("hearing_impaired", &self.hearing_impaired)
            .field("hash_match", &self.hash_match)
            .field("remote_details", &"[redacted]")
            .finish()
    }
}
pub struct SubtitleDownload {
    pub bytes: Vec<u8>,
    pub extension: String,
}
pub enum ProviderEvent {
    Search(Result<Vec<SubtitleCandidate>>),
    Download(Result<SubtitleDownload>),
    Connection(Result<String>),
}
pub fn spawn_search(config: ProviderConfig, query: SubtitleQuery) -> Receiver<ProviderEvent> {
    spawn(move || ProviderEvent::Search(search(&config, &query)))
}
pub fn spawn_download(
    config: ProviderConfig,
    candidate: SubtitleCandidate,
) -> Receiver<ProviderEvent> {
    spawn(move || ProviderEvent::Download(download(&config, &candidate)))
}
pub fn spawn_test(config: ProviderConfig) -> Receiver<ProviderEvent> {
    spawn(move || ProviderEvent::Connection(test_connection(&config)))
}
fn spawn(work: impl FnOnce() -> ProviderEvent + Send + 'static) -> Receiver<ProviderEvent> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    receiver
}

struct Session {
    client: Client,
    secrets: ProviderSecrets,
    token: Zeroizing<String>,
    api_base: Option<String>,
}
impl Session {
    fn new(config: &ProviderConfig) -> Result<Self> {
        config.validate()?;
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .user_agent(crate::APP_USER_AGENT)
            .build()
            .map_err(|_| "The secure provider connection could not be initialised.")?;
        let secrets = load_credentials(config)?;
        let mut session = Self {
            client,
            secrets,
            token: Zeroizing::new(String::new()),
            api_base: None,
        };
        let login = config.auth == AuthMode::LoginToken
            || (config.kind == ProviderKind::OpenSubtitles
                && !session.secrets.username.is_empty()
                && !session.secrets.password.is_empty());
        if login {
            if session.secrets.username.is_empty() || session.secrets.password.is_empty() {
                return Err(
                    "This provider requires both an account name and password in Settings.".into(),
                );
            }
            let mut payload = Zeroizing::new(Vec::new());
            let mut body = serde_json::Map::new();
            body.insert(
                config.mapping.login_username_key.clone(),
                Value::String(session.secrets.username.clone()),
            );
            body.insert(
                config.mapping.login_password_key.clone(),
                Value::String(session.secrets.password.clone()),
            );
            serde_json::to_writer(&mut *payload, &body)
                .map_err(|_| "The login request could not be prepared.")?;
            for value in body.values_mut() {
                if let Value::String(value) = value {
                    value.zeroize();
                }
            }
            drop(body);
            let request = session
                .client
                .post(endpoint_url(config, &config.login_endpoint)?)
                .header("Content-Type", "application/json")
                .body(payload.to_vec());
            let request =
                session.add_static_headers(config, session.add_api_key(config, request)?)?;
            let mut data = read_json(send(request)?)?;
            let pointer = if config.kind == ProviderKind::OpenSubtitles {
                "/token"
            } else {
                &config.mapping.login_token_pointer
            };
            let token = data
                .pointer(pointer)
                .and_then(Value::as_str)
                .map(str::to_owned);
            let vendor_base = if config.kind == ProviderKind::OpenSubtitles {
                data.get("base_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            };
            wipe_json(&mut data);
            session.token =
                Zeroizing::new(token.ok_or(
                    "The provider did not return a login token; check its response mapping.",
                )?);
            if let Some(base) = vendor_base {
                session.api_base = opensubtitles_session_base(config, &base)?;
            }
            if session.token.is_empty() || session.token.len() > 16 * 1024 {
                return Err("The provider returned an invalid login token.".into());
            }
        }
        Ok(session)
    }
    fn endpoint(&self, config: &ProviderConfig, endpoint: &str) -> Result<Url> {
        if let Some(base) = &self.api_base {
            let mut routed = config.clone();
            routed.base_url = base.clone();
            endpoint_url(&routed, endpoint)
        } else {
            endpoint_url(config, endpoint)
        }
    }
    fn add_api_key(
        &self,
        config: &ProviderConfig,
        request: RequestBuilder,
    ) -> Result<RequestBuilder> {
        if config.kind == ProviderKind::OpenSubtitles
            || config.auth == AuthMode::ApiKey
            || (config.auth == AuthMode::LoginToken && !self.secrets.api_key.is_empty())
        {
            if self.secrets.api_key.is_empty() {
                return Err("Save an API key in provider Settings before connecting.".into());
            }
            let mut value = HeaderValue::from_str(&self.secrets.api_key)
                .map_err(|_| "The saved API key contains unsupported characters.")?;
            value.set_sensitive(true);
            Ok(request.header(&config.api_key_header, value))
        } else {
            Ok(request)
        }
    }
    fn add_static_headers(
        &self,
        config: &ProviderConfig,
        mut request: RequestBuilder,
    ) -> Result<RequestBuilder> {
        for (key, value) in &config.mapping.static_headers {
            let secret = match value.as_str() {
                "{api_key}" => Some(&self.secrets.api_key),
                "{bearer_token}" => Some(&self.secrets.bearer_token),
                _ => None,
            };
            if let Some(secret) = secret {
                if secret.is_empty() {
                    return Err("A custom authentication header needs a value saved in the secure credential controls.".into());
                }
                let mut header = HeaderValue::from_str(secret)
                    .map_err(|_| "A saved custom-header credential is invalid.")?;
                header.set_sensitive(true);
                request = request.header(key, header);
            } else {
                request = request.header(key, value);
            }
        }
        Ok(request)
    }
    fn authenticated(
        &self,
        config: &ProviderConfig,
        request: RequestBuilder,
    ) -> Result<RequestBuilder> {
        let mut request = self.add_static_headers(config, self.add_api_key(config, request)?)?;
        if !self.token.is_empty() {
            request = bearer(request, &self.token)?;
        } else if config.auth == AuthMode::Bearer {
            if self.secrets.bearer_token.is_empty() {
                return Err("Save a bearer token in provider Settings before connecting.".into());
            }
            request = bearer(request, &self.secrets.bearer_token)?;
        } else if config.auth == AuthMode::Basic {
            if self.secrets.username.is_empty() || self.secrets.password.is_empty() {
                return Err(
                    "Save an account name and password in provider Settings before connecting."
                        .into(),
                );
            }
            request = request.basic_auth(&self.secrets.username, Some(&self.secrets.password));
        }
        Ok(request)
    }
}
fn opensubtitles_session_base(config: &ProviderConfig, value: &str) -> Result<Option<String>> {
    let configured = secure_url(&config.base_url)?;
    if !matches!(
        configured.host_str(),
        Some("api.opensubtitles.com" | "vip-api.opensubtitles.com")
    ) {
        return Ok(None);
    }
    let url = if value.contains("://") {
        secure_url(value)?
    } else {
        secure_url(&format!("https://{value}/"))?
    };
    if !matches!(
        url.host_str(),
        Some("api.opensubtitles.com" | "vip-api.opensubtitles.com")
    ) || url.query().is_some()
    {
        return Err("The login response requested an unrecognised API server. Credentials were not forwarded.".into());
    }
    Ok(Some(format!(
        "https://{}/api/v1/",
        url.host_str().expect("validated host")
    )))
}
fn bearer(request: RequestBuilder, token: &str) -> Result<RequestBuilder> {
    let token = Zeroizing::new(format!("Bearer {token}"));
    let mut value =
        HeaderValue::from_str(&token).map_err(|_| "The saved authentication token is invalid.")?;
    value.set_sensitive(true);
    Ok(request.header("Authorization", value))
}
fn response_error(status: u16) -> Option<String> {
    match status{200..=299=>None,301..=399=>Some("The provider returned a redirect. Update its endpoint in Settings; credentials are never forwarded automatically.".into()),401|403=>Some("The provider refused authentication. Check the saved API key, account permissions and download allowance.".into()),404=>Some("The provider endpoint was not found. Check its Settings.".into()),429=>Some("The provider rate limit or download allowance has been reached. Try again later.".into()),_=>Some("The provider returned an unsuccessful response. Try again later or check its API configuration.".into())}
}
fn send(request: RequestBuilder) -> Result<Response> {
    let response = request.send().map_err(
        |_| "The provider could not be reached securely. Check the connection and its Settings.",
    )?;
    if let Some(error) = response_error(response.status().as_u16()) {
        return Err(error);
    }
    Ok(response)
}
fn read_limited(mut response: Response, max: u64) -> Result<Vec<u8>> {
    if response.content_length().is_some_and(|size| size > max) {
        return Err("The provider response exceeds the permitted size.".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut response)
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "The provider response could not be read.")?;
    if bytes.len() as u64 > max {
        return Err("The provider response exceeds the permitted size.".into());
    }
    Ok(bytes)
}
fn read_json(response: Response) -> Result<Value> {
    let bytes = Zeroizing::new(read_limited(response, MAX_JSON_BYTES)?);
    serde_json::from_slice(&bytes).map_err(|_| {
        "The provider did not return valid JSON. HTML websites require a supported API.".into()
    })
}
fn wipe_json(value: &mut Value) {
    match value {
        Value::String(text) => text.zeroize(),
        Value::Array(items) => items.iter_mut().for_each(wipe_json),
        Value::Object(items) => items.values_mut().for_each(wipe_json),
        _ => {}
    }
}

fn test_connection(config: &ProviderConfig) -> Result<String> {
    let session = Session::new(config)?;
    let endpoint = if config.connection_endpoint.is_empty() {
        &config.search_endpoint
    } else {
        &config.connection_endpoint
    };
    let response = send(session.authenticated(
        config,
        session.client.get(session.endpoint(config, endpoint)?),
    )?)?;
    let mut data = read_json(response)?;
    wipe_json(&mut data);
    Ok("Secure connection and JSON response verified. A subtitle search is still needed to check the result mappings.".into())
}
fn search(config: &ProviderConfig, query: &SubtitleQuery) -> Result<Vec<SubtitleCandidate>> {
    if !config.enabled {
        return Err("Enable this provider in Settings before searching.".into());
    }
    if query.title.trim().is_empty() && query.movie_hash.is_none() {
        return Err("Enter a title or choose a video to search.".into());
    }
    if query.title.len() > 300
        || query.language.len() > 40
        || query
            .movie_hash
            .as_ref()
            .is_some_and(|value| value.len() > 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(
            "The subtitle search is too long or contains an invalid video fingerprint.".into(),
        );
    }
    let session = Session::new(config)?;
    let mut url = session.endpoint(config, &config.search_endpoint)?;
    if config.kind == ProviderKind::OpenSubtitles {
        let mut pairs = url.query_pairs_mut();
        if !query.title.trim().is_empty() {
            pairs.append_pair("query", query.title.trim());
        }
        pairs.append_pair("languages", &query.language);
        if let Some(value) = query.season {
            pairs.append_pair("season_number", &value.to_string());
        }
        if let Some(value) = query.episode {
            pairs.append_pair("episode_number", &value.to_string());
        }
        if let Some(value) = &query.movie_hash {
            pairs.append_pair("moviehash", value);
        }
    } else {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in &config.mapping.query_parameters {
            let value = value
                .replace("{query}", query.title.trim())
                .replace("{language}", &query.language)
                .replace(
                    "{season}",
                    &query.season.map(|v| v.to_string()).unwrap_or_default(),
                )
                .replace(
                    "{episode}",
                    &query.episode.map(|v| v.to_string()).unwrap_or_default(),
                )
                .replace("{hash}", query.movie_hash.as_deref().unwrap_or_default());
            pairs.append_pair(key, &value);
        }
    }
    let data = read_json(send(
        session.authenticated(config, session.client.get(url))?,
    )?)?;
    parse_candidates(config, &data)
}
fn text_at(value: &Value, pointer: &str) -> String {
    match value.pointer(pointer) {
        Some(Value::String(text)) => text
            .chars()
            .filter(|c| !c.is_control() || *c == ' ')
            .take(300)
            .collect(),
        Some(Value::Number(value)) => value.to_string(),
        _ => String::new(),
    }
}
pub fn parse_candidates(config: &ProviderConfig, data: &Value) -> Result<Vec<SubtitleCandidate>> {
    let pointer = if config.kind == ProviderKind::OpenSubtitles {
        "/data"
    } else {
        &config.mapping.results_pointer
    };
    let rows = data
        .pointer(pointer)
        .and_then(Value::as_array)
        .ok_or("The configured result mapping did not select a JSON array.")?;
    let mut candidates = Vec::new();
    for row in rows.iter().take(100) {
        if config.kind == ProviderKind::OpenSubtitles {
            let Some(files) = row.pointer("/attributes/files").and_then(Value::as_array) else {
                continue;
            };
            for file in files.iter().take(8) {
                let id = text_at(file, "/file_id");
                if id.is_empty() {
                    continue;
                }
                candidates.push(SubtitleCandidate {
                    title: text_at(row, "/attributes/feature_details/title"),
                    language: text_at(row, "/attributes/language"),
                    release: text_at(row, "/attributes/release"),
                    hearing_impaired: row
                        .pointer("/attributes/hearing_impaired")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    hash_match: row
                        .pointer("/attributes/moviehash_match")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    provider_id: config.id.clone(),
                    remote_id: id,
                    download_url: None,
                });
            }
        } else {
            let id = text_at(row, &config.mapping.id_pointer);
            let link = text_at(row, &config.mapping.download_pointer);
            if id.is_empty() && link.is_empty() {
                continue;
            }
            let download_url = if link.is_empty() {
                None
            } else {
                let url = secure_url(&link)?;
                ensure_download_host(config, &url)?;
                Some(url.to_string())
            };
            candidates.push(SubtitleCandidate {
                title: text_at(row, &config.mapping.title_pointer),
                language: text_at(row, &config.mapping.language_pointer),
                release: text_at(row, &config.mapping.release_pointer),
                hearing_impaired: false,
                hash_match: false,
                provider_id: config.id.clone(),
                remote_id: id,
                download_url,
            });
        }
    }
    candidates.sort_by_key(|candidate| !candidate.hash_match);
    Ok(candidates)
}
fn download(config: &ProviderConfig, candidate: &SubtitleCandidate) -> Result<SubtitleDownload> {
    if !config.enabled || candidate.provider_id != config.id {
        return Err("The selected result does not belong to this enabled provider.".into());
    }
    let session = Session::new(config)?;
    let link = if config.kind == ProviderKind::OpenSubtitles {
        let id = candidate
            .remote_id
            .parse::<u64>()
            .map_err(|_| "The selected subtitle identifier is invalid.")?;
        let response = send(
            session.authenticated(
                config,
                session
                    .client
                    .post(session.endpoint(config, &config.download_endpoint)?)
                    .json(&json!({"file_id":id})),
            )?,
        )?;
        let mut data = read_json(response)?;
        let link = data
            .pointer("/link")
            .and_then(Value::as_str)
            .map(str::to_owned);
        wipe_json(&mut data);
        link.ok_or("The provider did not return a subtitle download link.")?
    } else if let Some(link) = &candidate.download_url {
        link.clone()
    } else {
        if config.mapping.download_url_template.is_empty() {
            return Err("This provider needs a download URL mapping or a download URL template in Settings.".into());
        }
        config
            .mapping
            .download_url_template
            .replace("{id}", &percent_component(&candidate.remote_id))
    };
    let url = secure_url(&link)?;
    ensure_download_host(config, &url)?;
    // Download servers never receive API keys, account passwords or bearer tokens.
    let response = send(session.client.get(url.clone()))?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/html")
        || content_type.contains("application/json")
        || content_type.contains("javascript")
    {
        return Err("The download is a webpage or API response rather than subtitle text.".into());
    }
    let bytes = read_limited(response, MAX_SUBTITLE_BYTES)?;
    let extension = validate_subtitle_payload(&bytes, &url)?;
    Ok(SubtitleDownload { bytes, extension })
}
fn percent_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
fn validate_subtitle_payload(bytes: &[u8], url: &Url) -> Result<String> {
    if bytes.is_empty()
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(&[0x1f, 0x8b])
        || bytes.contains(&0)
    {
        return Err("The download is empty, archived or binary. This provider must return extracted text subtitles.".into());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "The subtitle text is not UTF-8. Use an extracted UTF-8 subtitle source.")?
        .trim_start_matches('\u{feff}')
        .trim_start();
    let lower = text
        .chars()
        .take(200)
        .collect::<String>()
        .to_ascii_lowercase();
    if lower.starts_with("<!doctype")
        || lower.starts_with("<html")
        || lower.starts_with('{')
        || lower.starts_with('[') && !lower.starts_with("[script info]")
    {
        return Err("The provider returned content that is not a supported text subtitle.".into());
    }
    if text.starts_with("WEBVTT") {
        return Err(
            "This provider returned WebVTT. Choose an SRT or ASS subtitle result for the editor."
                .into(),
        );
    }
    let extension = if text.contains("[Script Info]") && text.contains("[Events]") {
        "ass"
    } else if text.contains(" --> ") || text.contains("--> ") {
        "srt"
    } else {
        return Err(
            "Only valid SRT or ASS text subtitles can be downloaded into the editor.".into(),
        );
    };
    let _ = url;
    Ok(extension.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_rejects_secret_urls_and_redirect_origins() {
        for address in [
            "http://provider.example/api/",
            "https://name:secret@provider.example/",
            "https://provider.example/?api_key=secret",
            "https://127.0.0.1/",
        ] {
            let mut config = ProviderConfig::generic();
            config.base_url = address.into();
            assert!(config.validate().is_err());
        }
        let mut config = ProviderConfig::generic();
        config.search_endpoint = "https://other.example/search".into();
        assert!(config.validate().is_err());
    }
    #[test]
    fn config_rejects_secret_mapping() {
        let mut config = ProviderConfig::generic();
        config
            .mapping
            .query_parameters
            .insert("api_key".into(), "never persist".into());
        assert!(config.validate().is_err());
        config.mapping.query_parameters.clear();
        config
            .mapping
            .static_headers
            .insert("Authorization".into(), "never persist".into());
        assert!(config.validate().is_err());
    }
    #[test]
    fn alternate_authentication_query_names_never_persist() {
        for key in [
            "auth",
            "X-Auth-Token",
            "session_id",
            "account",
            "login",
            "user_id",
        ] {
            let mut config = ProviderConfig::generic();
            config
                .mapping
                .query_parameters
                .insert(key.into(), "isolated-fixture-secret".into());
            assert!(
                config.validate().is_err(),
                "authentication query must be rejected"
            );
            let address = format!("https://provider.example/?{key}=isolated-fixture-secret");
            assert!(secure_url(&address).is_err());
        }
    }
    #[test]
    fn config_serialisation_never_contains_secrets() {
        let config = ProviderConfig::default();
        let value = serde_json::to_value(&config).unwrap();
        let object = value.as_object().unwrap();
        for secret in [
            "api_key",
            "username",
            "password",
            "bearer_token",
            "credentials",
        ] {
            assert!(!object.contains_key(secret));
        }
    }
    #[test]
    fn generic_parser_applies_mappings_and_checks_download_host() {
        let config = ProviderConfig::generic();
        let data = json!({"data":[{"id":"12","title":"Example Episode","language":"en","release":"Example","download_url":"https://example.invalid/caption"}]});
        let found = parse_candidates(&config, &data).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].language, "en");
        let data = json!({"data":[{"id":"12","download_url":"https://untrusted.example/caption"}]});
        assert!(parse_candidates(&config, &data).is_err());
    }
    #[test]
    fn opensubtitles_parser_selects_file_id() {
        let config = ProviderConfig::default();
        let data = json!({"data":[{"attributes":{"language":"en","release":"Example","moviehash_match":true,"feature_details":{"title":"Example"},"files":[{"file_id":12}]}}]});
        let found = parse_candidates(&config, &data).unwrap();
        assert_eq!(found[0].remote_id, "12");
        assert!(found[0].hash_match);
    }
    #[test]
    fn subtitle_download_rejects_html_archives_and_binary() {
        let url = Url::parse("https://example.invalid/download").unwrap();
        for bytes in [
            b"<html>Sign in</html>".as_slice(),
            b"PK\x03\x04zip".as_slice(),
            b"binary\0".as_slice(),
        ] {
            assert!(validate_subtitle_payload(bytes, &url).is_err());
        }
        assert_eq!(
            validate_subtitle_payload(b"1\n00:00:01,000 --> 00:00:02,000\nExample", &url).unwrap(),
            "srt"
        );
        assert_eq!(
            validate_subtitle_payload(b"[Script Info]\nTitle: Example\n[Events]\n", &url).unwrap(),
            "ass"
        );
    }
    #[test]
    fn download_allowlist_is_exact() {
        let config = ProviderConfig::default();
        assert!(
            ensure_download_host(
                &config,
                &Url::parse("https://dl.opensubtitles.com/a").unwrap()
            )
            .is_ok()
        );
        assert!(
            ensure_download_host(
                &config,
                &Url::parse("https://dl.opensubtitles.com.evil.example/a").unwrap()
            )
            .is_err()
        );
    }
    #[test]
    fn query_component_cannot_escape_url() {
        assert_eq!(percent_component("a/b?c=d&token"), "a%2Fb%3Fc%3Dd%26token");
    }
    #[cfg(windows)]
    #[test]
    fn provider_store_never_overwrites_a_newer_schema_even_after_loading_defaults() {
        let root = std::env::temp_dir().join(format!("provider-schema-test-{}", new_id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("generated-provider-settings.json");
        let mut future = serde_json::to_value(ProviderStore::default()).unwrap();
        future["schema_version"] = serde_json::json!(2);
        future["future_setting"] = serde_json::json!("retain this generated value");
        let original = serde_json::to_vec_pretty(&future).unwrap();
        fs::write(&path, &original).unwrap();
        let mut loaded = ProviderStore::load_from(&path);
        assert!(loaded.warning.is_some());
        loaded.configs[0].name = "Changed draft".into();
        assert!(
            loaded
                .save_to(&path)
                .unwrap_err()
                .contains("newer app version")
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }
    #[cfg(windows)]
    #[test]
    fn provider_settings_round_trip_and_recheck_a_schema_changed_after_review() {
        let root = std::env::temp_dir().join(format!("provider-save-test-{}", new_id()));
        fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let path = root.join("generated-provider-settings.json");
        let mut store = ProviderStore::default();
        store.configs[0].name = "Generated 日本語 provider".into();
        store.save_to(&path).unwrap();
        let mut loaded = ProviderStore::load_from(&path);
        assert!(loaded.warning.is_none());
        assert_eq!(loaded.configs[0].name, store.configs[0].name);
        let mut future = serde_json::to_value(&store).unwrap();
        future["schema_version"] = serde_json::json!(2);
        let original = serde_json::to_vec(&future).unwrap();
        fs::write(&path, &original).unwrap();
        assert!(loaded.save_to(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }
    #[cfg(windows)]
    #[test]
    fn invalid_and_stale_provider_saves_preserve_other_profiles_and_skip_vault_changes() {
        let root = std::env::temp_dir().join(format!("provider-revision-{}", new_id()));
        fs::create_dir(&root).unwrap();
        let path = root.join("providers.json");
        let mut original = ProviderStore::default();
        original.configs.push(ProviderConfig::generic());
        original.save_to(&path).unwrap();
        let mut stale = ProviderStore::load_from(&path);
        original.configs.remove(1);
        original.save_to(&path).unwrap();
        let expected = fs::read(&path).unwrap();
        stale.configs[0].name = "Generated stale change".into();
        assert!(
            stale
                .save_with(&path, || panic!("Stale removal must preserve credentials"))
                .unwrap_err()
                .contains("Reload")
        );
        assert_eq!(fs::read(&path).unwrap(), expected);
        let mut invalid = serde_json::to_value(&stale).unwrap();
        invalid["configs"][0]["name"] = json!("");
        for damaged in [
            serde_json::to_vec(&invalid).unwrap(),
            b"unfinished {".to_vec(),
        ] {
            fs::write(&path, &damaged).unwrap();
            let mut fallback = ProviderStore::load_from(&path);
            assert!(fallback.warning.is_some());
            assert!(
                fallback
                    .save_with(&path, || panic!("Failed load must preserve credentials"))
                    .is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
        fs::write(&path, &expected).unwrap();
        let mut refreshed = ProviderStore::load_from(&path);
        refreshed.configs[0].name = "Reviewed change".into();
        let lease = provider_write_lease(&path).unwrap();
        assert!(refreshed.save_to(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), expected);
        drop(lease);
        refreshed.save_to(&path).unwrap();
        let reloaded = ProviderStore::load_from(&path);
        assert_eq!(reloaded.configs.len(), 1);
        assert_eq!(reloaded.configs[0].name, "Reviewed change");
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn response_status_errors_do_not_include_remote_messages_or_secrets() {
        assert!(response_error(200).is_none());
        for status in [302, 401, 403, 404, 429, 500] {
            let error = response_error(status).unwrap();
            assert!(!error.contains("https://"));
            assert!(!error.contains("isolated-fixture-secret"));
        }
        assert!(response_error(302).unwrap().contains("redirect"));
        assert!(response_error(429).unwrap().contains("allowance"));
    }
    #[test]
    fn secure_custom_header_uses_placeholder_not_literal_credentials() {
        let mut config = ProviderConfig::generic();
        config
            .mapping
            .static_headers
            .insert("X-Anime-Token".into(), "{api_key}".into());
        assert!(config.validate().is_ok());
        config
            .mapping
            .static_headers
            .insert("X-Anime-Token".into(), "isolated-fixture-secret".into());
        assert!(config.validate().is_err());
    }
    #[test]
    fn vendor_login_routing_never_accepts_arbitrary_hosts() {
        let config = ProviderConfig::default();
        assert_eq!(
            opensubtitles_session_base(&config, "vip-api.opensubtitles.com")
                .unwrap()
                .unwrap(),
            "https://vip-api.opensubtitles.com/api/v1/"
        );
        assert!(
            opensubtitles_session_base(&config, "https://api.opensubtitles.com.evil.example/")
                .is_err()
        );
        assert!(opensubtitles_session_base(&config, "http://api.opensubtitles.com/").is_err());
    }
    #[test]
    fn fingerprint_reads_generated_first_and_last_blocks() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!("vc-subtitle-hash-{}", new_id()));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _cleanup = Cleanup(path.clone());
        let mut file = fs::File::create(&path).unwrap();
        let mut block = vec![0u8; 128 * 1024];
        for word in block.as_chunks_mut::<8>().0 {
            word.copy_from_slice(&1u64.to_le_bytes());
        }
        file.write_all(&block).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(movie_hash(&path).unwrap(), "0000000000024000");
        fs::write(&path, b"too short").unwrap();
        assert!(movie_hash(&path).is_err());
    }
    #[cfg(windows)]
    #[test]
    fn native_vault_roundtrip_uses_isolated_target() {
        let config = ProviderConfig::generic();
        let mut secrets = ProviderSecrets::default();
        secrets.api_key = "isolated-fixture-secret".into();
        struct Cleanup(ProviderConfig);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = delete_credentials(&self.0);
            }
        }
        let _cleanup = Cleanup(config.clone());
        save_credentials(&config, &mut secrets).unwrap();
        let loaded = load_credentials(&config).unwrap();
        assert_eq!(loaded.api_key, "isolated-fixture-secret");
        delete_credentials(&config).unwrap();
        assert!(!has_credentials(&config));
    }
}

// Language: en-GB
//! Explicit current-user startup registration. Loading is strictly read-only.
//! Run values are documented at:
//! https://learn.microsoft.com/windows/win32/setupapi/run-and-runonce-registry-keys
//! Windows Startup Apps can independently disable an existing registration.

#[cfg(windows)]
mod windows {
    use std::{
        os::windows::ffi::OsStrExt,
        path::{Component, Path, Prefix},
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "VideoCompression";
    const REG_SZ: u32 = 1;
    const MAX_COMMAND_UNITS: usize = 260;
    const MAX_VALUE_BYTES: usize = (MAX_COMMAND_UNITS + 1) * 2;
    const HKCU: isize = 0x8000_0001u32 as i32 as isize;
    const QUERY_VALUE: u32 = 1;
    const SET_VALUE: u32 = 2;
    const NOT_FOUND: i32 = 2;
    const PATH_NOT_FOUND: i32 = 3;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            key: isize,
            subkey: *const u16,
            options: u32,
            access: u32,
            result: *mut isize,
        ) -> i32;
        fn RegCreateKeyExW(
            key: isize,
            subkey: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            access: u32,
            security: *const std::ffi::c_void,
            result: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            key: isize,
            value: *const u16,
            reserved: *mut u32,
            kind: *mut u32,
            data: *mut u8,
            bytes: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            key: isize,
            value: *const u16,
            reserved: u32,
            kind: u32,
            data: *const u8,
            bytes: u32,
        ) -> i32;
        fn RegDeleteValueW(key: isize, value: *const u16) -> i32;
        fn RegCloseKey(key: isize) -> i32;
        #[cfg(test)]
        fn RegDeleteKeyW(key: isize, subkey: *const u16) -> i32;
    }

    type Result<T> = std::result::Result<T, String>;
    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }
    fn api_error(operation: &str, code: i32) -> String {
        format!("{operation}: {}", std::io::Error::from_raw_os_error(code))
    }
    fn unexpected() -> String {
        "The startup entry contains unexpected data or refers to a different application location. The existing entry has been retained. Review it in Windows Startup Apps before changing this location.".into()
    }

    fn command_for(path: &Path) -> Result<Vec<u8>> {
        let mut components = path.components();
        if !path.is_absolute()
            || !matches!(components.next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(_, _)))
        {
            return Err(
                "Startup requires an ordinary absolute Windows executable location.".into(),
            );
        }
        for component in components {
            match component {
                Component::RootDir => {}
                Component::Normal(part) => {
                    let units: Vec<_> = part.encode_wide().collect();
                    if units.iter().any(|unit| {
                        *unit < 32 || matches!(*unit, 34 | 42 | 58 | 60 | 62 | 63 | 124)
                    }) || units.last().is_some_and(|unit| matches!(*unit, 32 | 46))
                    {
                        return Err("The application location cannot be represented safely as a startup command.".into());
                    }
                }
                _ => return Err("Startup cannot use relative components or device paths.".into()),
            }
        }
        if !path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("exe"))
        {
            return Err("Startup requires a Windows executable.".into());
        }
        let units: Vec<_> = path.as_os_str().encode_wide().collect();
        if String::from_utf16(&units).is_err()
            || units
                .iter()
                .any(|unit| *unit < 32 || matches!(*unit, 34 | 42 | 60 | 62 | 63 | 124))
        {
            return Err("The application location contains unsupported text.".into());
        }
        if units.len() + 2 > MAX_COMMAND_UNITS {
            return Err("The quoted application location exceeds the Windows startup command limit of 260 characters. Move the app to a shorter location before enabling startup.".into());
        }
        // Quoting the entire executable, with no arguments or shell, avoids
        // whitespace splitting and command injection through portable paths.
        Ok(std::iter::once(34u16)
            .chain(units)
            .chain([34, 0])
            .flat_map(u16::to_le_bytes)
            .collect())
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Value {
        kind: u32,
        bytes: Vec<u8>,
    }
    fn owned(value: &Value, expected: &[u8]) -> Result<()> {
        if value.kind != REG_SZ
            || value.bytes.len() < 2
            || value.bytes.len() > MAX_VALUE_BYTES
            || !value.bytes.len().is_multiple_of(2)
        {
            return Err(unexpected());
        }
        let units: Vec<_> = value
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        if units.last() != Some(&0)
            || units[..units.len() - 1].contains(&0)
            || String::from_utf16(&units[..units.len() - 1]).is_err()
            || value.bytes != expected
        {
            return Err(unexpected());
        }
        Ok(())
    }

    struct Key(isize);
    impl Drop for Key {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
    impl Key {
        fn open(path: &str, access: u32) -> Result<Option<Self>> {
            let mut handle = 0;
            let status =
                unsafe { RegOpenKeyExW(HKCU, wide(path).as_ptr(), 0, access, &mut handle) };
            match status {
                0 => Ok(Some(Self(handle))),
                NOT_FOUND | PATH_NOT_FOUND => Ok(None),
                code => Err(api_error("Read startup registration", code)),
            }
        }
        fn create(path: &str) -> Result<Self> {
            let mut handle = 0;
            let status = unsafe {
                RegCreateKeyExW(
                    HKCU,
                    wide(path).as_ptr(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    QUERY_VALUE | SET_VALUE,
                    std::ptr::null(),
                    &mut handle,
                    std::ptr::null_mut(),
                )
            };
            if status != 0 {
                return Err(api_error("Open startup registration for changes", status));
            }
            Ok(Self(handle))
        }
        fn read(&self) -> Result<Option<Value>> {
            let name = wide(VALUE_NAME);
            let mut kind = 0;
            let mut length = 0;
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    std::ptr::null_mut(),
                    &mut length,
                )
            };
            if status == NOT_FOUND {
                return Ok(None);
            }
            if status != 0 {
                return Err(api_error("Read startup entry", status));
            }
            // A value this large cannot be this app's bounded command. Return
            // a deliberately invalid value for ownership classification rather
            // than allocating untrusted registry data or retaining a stale flag.
            if length as usize > MAX_VALUE_BYTES {
                return Ok(Some(Value {
                    kind,
                    bytes: Vec::new(),
                }));
            }
            let mut bytes = vec![0u8; length as usize];
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    name.as_ptr(),
                    std::ptr::null_mut(),
                    &mut kind,
                    bytes.as_mut_ptr(),
                    &mut length,
                )
            };
            if status == NOT_FOUND {
                return Ok(None);
            }
            if status != 0 {
                return Err(api_error("Read startup entry", status));
            }
            if length as usize > bytes.len() {
                return Err(
                    "The startup entry changed while it was being read. No changes were made."
                        .into(),
                );
            }
            bytes.truncate(length as usize);
            Ok(Some(Value { kind, bytes }))
        }
        fn write(&self, bytes: &[u8]) -> Result<()> {
            let status = unsafe {
                RegSetValueExW(
                    self.0,
                    wide(VALUE_NAME).as_ptr(),
                    0,
                    REG_SZ,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                )
            };
            if status == 0 {
                Ok(())
            } else {
                Err(api_error("Enable startup", status))
            }
        }
        fn delete(&self) -> Result<()> {
            match unsafe { RegDeleteValueW(self.0, wide(VALUE_NAME).as_ptr()) } {
                0 | NOT_FOUND => Ok(()),
                code => Err(api_error("Disable startup", code)),
            }
        }
    }

    pub struct Startup {
        key: String,
        command: Result<Vec<u8>>,
        enabled: bool,
        error: Option<String>,
    }
    impl Startup {
        pub fn load() -> Self {
            let command = std::env::current_exe()
                .map_err(|error| format!("Locate the application for startup: {error}"))
                .and_then(|path| command_for(&path));
            Self::load_from(RUN_KEY.into(), command)
        }
        fn load_from(key: String, command: Result<Vec<u8>>) -> Self {
            let mut startup = Self {
                key,
                command,
                enabled: false,
                error: None,
            };
            startup.refresh();
            startup
        }
        pub fn enabled(&self) -> bool {
            self.enabled
        }
        pub fn error(&self) -> Option<&str> {
            self.error.as_deref()
        }
        fn refresh(&mut self) {
            let command = match &self.command {
                Ok(value) => value,
                Err(error) => {
                    self.error = Some(error.clone());
                    return;
                }
            };
            match Key::open(&self.key, QUERY_VALUE).and_then(|key| match key {
                Some(key) => key.read(),
                None => Ok(None),
            }) {
                Ok(None) => {
                    self.enabled = false;
                    self.error = None;
                }
                Ok(Some(value)) => match owned(&value, command) {
                    Ok(()) => {
                        self.enabled = true;
                        self.error = None;
                    }
                    Err(error) => {
                        self.enabled = false;
                        self.error = Some(error);
                    }
                },
                // A failed read cannot prove an existing registration vanished.
                Err(error) => self.error = Some(error),
            }
        }
        fn change(&self, enable: bool) -> Result<()> {
            let command = self.command.as_ref().map_err(Clone::clone)?;
            let key = match Key::open(&self.key, QUERY_VALUE | SET_VALUE)? {
                Some(key) => key,
                None if enable => Key::create(&self.key)?,
                None => return Ok(()),
            };
            // Re-read using this exact handle immediately before mutation.
            // Only an absent value or this exact app-owned command is writable.
            let existing = key.read()?;
            if let Some(value) = &existing {
                owned(value, command)?;
            }
            if enable && existing.is_none() {
                key.write(command)?;
            }
            if !enable && existing.is_some() {
                key.delete()?;
            }
            match (enable, key.read()?) {
                (false, None) => Ok(()),
                (true, Some(value)) => owned(&value, command),
                _ => Err("The startup change could not be verified. Refresh the startup setting before continuing.".into()),
            }
        }
        pub fn set_enabled(&mut self, enable: bool) -> Result<()> {
            let result = self.change(enable);
            self.refresh();
            if let Err(error) = result {
                self.error = Some(error.clone());
                return Err(error);
            }
            if let Some(error) = &self.error {
                return Err(error.clone());
            }
            if self.enabled != enable {
                let error = "The startup registration changed before verification. Refresh the startup setting before continuing.".to_owned();
                self.error = Some(error.clone());
                return Err(error);
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn command_quotes_spaces_and_unicode_without_shell_arguments() {
            let bytes = command_for(Path::new(r"C:\Media Tools\映像.exe")).unwrap();
            let text: Vec<_> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            assert_eq!(
                String::from_utf16(&text).unwrap(),
                "\"C:\\Media Tools\\映像.exe\"\0"
            );
            assert!(command_for(Path::new(r"\\server\share\Media Tools\app.exe")).is_ok());
        }
        #[test]
        fn command_rejects_ambiguous_or_unsupported_locations() {
            for path in [
                r"app.exe",
                r"C:app.exe",
                r"C:\Folder\..\app.exe",
                r"\\?\C:\app.exe",
                r"C:\bad\app.dll",
                "C:\\bad\".exe",
                "C:\\bad\0.exe",
                "C:\\bad\n.exe",
                r"C:\bad.\app.exe",
                r"C:\app.exe:stream",
            ] {
                assert!(
                    command_for(Path::new(path)).is_err(),
                    "unsupported startup location accepted"
                );
            }
            assert!(command_for(Path::new(&format!("C:\\{}\\app.exe", "a".repeat(260)))).is_err());
        }
        #[test]
        fn ownership_rejects_unexpected_types_terminators_and_other_commands() {
            let expected = command_for(Path::new(r"C:\Media Tools\app.exe")).unwrap();
            let valid = Value {
                kind: REG_SZ,
                bytes: expected.clone(),
            };
            owned(&valid, &expected).unwrap();
            for value in [
                Value {
                    kind: 2,
                    ..valid.clone()
                },
                Value {
                    kind: REG_SZ,
                    bytes: expected[..expected.len() - 2].into(),
                },
                Value {
                    kind: REG_SZ,
                    bytes: vec![1, 0, 0],
                },
                Value {
                    kind: REG_SZ,
                    bytes: command_for(Path::new(r"C:\Other\app.exe")).unwrap(),
                },
            ] {
                assert!(owned(&value, &expected).is_err());
            }
            let mut embedded = valid.clone();
            embedded.bytes.splice(2..2, [0, 0]);
            assert!(owned(&embedded, &expected).is_err());
        }

        struct TestKey {
            path: String,
            created: bool,
        }
        impl Drop for TestKey {
            fn drop(&mut self) {
                if self.created {
                    unsafe {
                        RegDeleteKeyW(HKCU, wide(&self.path).as_ptr());
                    }
                }
            }
        }
        #[test]
        fn isolated_registry_toggle_preserves_foreign_entries_and_never_registers_startup() {
            use std::time::{SystemTime, UNIX_EPOCH};
            let mut root = TestKey {
                path: format!(
                    r"Software\VideoCompression.StartupTest.{}.{}",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ),
                created: false,
            };
            assert!(Key::open(&root.path, QUERY_VALUE).unwrap().is_none());
            let expected = command_for(Path::new(r"C:\Generated Startup Test\app.exe")).unwrap();
            let mut startup = Startup::load_from(root.path.clone(), Ok(expected.clone()));
            assert!(!startup.enabled());
            assert!(startup.error().is_none());
            assert!(
                Key::open(&root.path, QUERY_VALUE).unwrap().is_none(),
                "loading must not create a registry key"
            );
            startup.set_enabled(true).unwrap();
            root.created = true;
            assert!(startup.enabled());
            assert!(Startup::load_from(root.path.clone(), Ok(expected.clone())).enabled());
            let key = Key::open(&root.path, QUERY_VALUE | SET_VALUE)
                .unwrap()
                .unwrap();
            let unrelated = wide("UnrelatedTestValue");
            assert_eq!(
                unsafe {
                    RegSetValueExW(key.0, unrelated.as_ptr(), 0, 3, [11u8, 22, 33].as_ptr(), 3)
                },
                0
            );
            startup.set_enabled(false).unwrap();
            assert!(!startup.enabled());
            let mut unrelated_data = [0u8; 3];
            let mut size = unrelated_data.len() as u32;
            assert_eq!(
                unsafe {
                    RegQueryValueExW(
                        key.0,
                        unrelated.as_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        unrelated_data.as_mut_ptr(),
                        &mut size,
                    )
                },
                0
            );
            assert_eq!(unrelated_data, [11, 22, 33]);
            let foreign = command_for(Path::new(r"C:\Different Location\app.exe")).unwrap();
            key.write(&foreign).unwrap();
            assert!(startup.set_enabled(true).is_err());
            assert!(startup.error().is_some());
            assert!(!startup.enabled());
            assert!(startup.set_enabled(false).is_err());
            assert_eq!(key.read().unwrap().unwrap().bytes, foreign);
            key.write(&expected).unwrap();
            startup.refresh();
            assert!(startup.enabled());
            key.delete().unwrap();
            startup.set_enabled(false).unwrap();
            assert!(!startup.enabled());
        }
    }
}

#[cfg(windows)]
pub use windows::Startup;

#[cfg(not(windows))]
pub struct Startup;
#[cfg(not(windows))]
impl Startup {
    pub fn load() -> Self {
        Self
    }
    pub fn enabled(&self) -> bool {
        false
    }
    pub fn error(&self) -> Option<&str> {
        Some("Start With Windows is available on Windows only.")
    }
    pub fn set_enabled(&mut self, _enabled: bool) -> std::result::Result<(), String> {
        Err(self.error().unwrap_or_default().into())
    }
}

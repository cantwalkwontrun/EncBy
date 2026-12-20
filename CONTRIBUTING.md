---
lang: en-GB
---

# Working on EncBy

Run the local Rust checks from the application directory in a Windows Developer
PowerShell with Rustfmt, Clippy and the Windows SDK available.

~~~powershell
cargo fmt
.\Build.ps1 -Check
~~~

The check runs Rustfmt and Clippy for the application and its test targets.
Clippy treats correctness and suspicious-code findings as errors. Review its
remaining guidance where it improves clarity or efficiency. Keep any lint
exception close to the affected code and give its reason.

- Return errors with enough context to diagnose file, process and settings
  failures. Reserve panics for internal invariants and test assertions.
- Give operation modes names with enums. Keep the existing format of saved
  settings, job records and receipts when improving internal types.
- Use standard resource owners such as `File` and `OwnedHandle`. Scope Win32
  calls to the smallest useful block and document the handle lifetime, buffer
  layout or other invariant with a `// SAFETY:` comment.
- Exercise changes to job handling, cancellation and replacement using
  generated media and isolated preferences.

[Idiomatic Rust resources](https://github.com/mre/idiomatic-rust) ·
[Canonical’s Rust best practices](https://canonical.github.io/rust-best-practices/) ·
[Rust API Guidelines](https://rust-lang.github.io/api-guidelines/)

## Packaging for Windows x64

Build from a Windows x64 developer shell with PowerShell 7.2 or later, the
Windows SDK, Rust MSVC and the .NET SDK. The packaging project restores its
pinned WiX SDK and UI extension via NuGet. Use a fresh output folder.

~~~powershell
cargo test --locked
.\Build.ps1
.\Package.ps1 -OutputDirectory .\dist
~~~

Distribute only the MSI, portable ZIP and SHA256SUMS.txt from the output
folder after reviewing their contents and checking the hashes. The sibling
build folder contains internal WiX build files. Keep it private.

### What changes on a user's PC

- The per-user MSI puts EncBy.exe under %LOCALAPPDATA%\Programs\EncBy,
  creates a Start menu entry and registers with Windows Installed apps.
  Upgrade that copy using the newer MSI. Close EncBy first.
- The ZIP runs from a writable folder without registration. The in-app
  Install a Copy option makes a manual copy and can create shortcuts.
- Both versions share %LOCALAPPDATA%\EncBy for the signed-in user.
  A fresh profile starts with no selected media. Job Storage defaults to
  a folder beside the executable. PowerShell 7, FFmpeg and FFprobe are
  separate tools. Use App Settings to check their availability.
- On the first normal launch, close the previous application. EncBy copies
  and verifies %LOCALAPPDATA%\VideoCompression before switching profiles.
  Existing job storage and media are left in place. After upgrading,
  use the new launcher. The old profile is a point-in-time fallback and
  does not receive later queue progress.
- Uninstall the MSI from Windows Installed apps. The profile and job
  storage remain. Never delete job storage while originals await return.
- Check for Updates uses the latest stable GitHub release. MSI users can
  opt in to automatic downloads and installation at clean exit. Keep the
  release tag, x64 MSI filename, upgrade code and GitHub SHA-256 asset
  digest consistent with src/updates.rs and assets/Install-Update.ps1.
- Run `.\tests\update-handoff.ps1 -OldExe <previous-exe> -Msi <new-msi>`
  in PowerShell 7. The test reads the previous binary's version, checks a
  temporary copy of the new MSI and substitutes a stub for msiexec.

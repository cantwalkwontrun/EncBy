// Language: en-GB
//! User-initiated, visible WinGet installations of missing runtime dependencies.
use std::os::windows::process::CommandExt;
use std::process::Command;

#[derive(Clone, Copy, Debug)]
pub enum Package {
    PowerShell,
    FFmpeg,
}

fn arguments(package: Package) -> Vec<&'static str> {
    let mut args = vec![
        "install",
        "--id",
        match package {
            Package::PowerShell => "Microsoft.PowerShell",
            Package::FFmpeg => "Gyan.FFmpeg",
        },
        "--exact",
        "--source",
        "winget",
        "--scope",
        "user",
        "--interactive",
        "--no-upgrade",
        "--wait",
    ];
    if matches!(package, Package::PowerShell) {
        args.extend(["--installer-type", "msix"]);
    }
    args
}

pub fn command_preview(package: Package) -> String {
    format!("winget {}", arguments(package).join(" "))
}

pub fn install(package: Package) -> Result<String, String> {
    let path = crate::backend::executable("winget");
    // A separate visible console keeps agreements and installer prompts under the
    // user's control. All arguments are fixed; no shell command string is built.
    let mut child = Command::new(path)
        .args(arguments(package))
        .creation_flags(0x00000010)
        .spawn()
        .map_err(|e| format!("Cannot open WinGet: {e}"))?;
    let status = child
        .wait()
        .map_err(|e| format!("Cannot wait for WinGet: {e}"))?;
    if !status.success() {
        return Err(format!(
            "WinGet finished with {status}. Review its messages, then check dependencies again. Existing working tools were not requested for upgrade."
        ));
    }
    Ok("WinGet finished. Check dependencies again to verify the selected tools. A restart may be needed for new app-execution aliases.".into())
}

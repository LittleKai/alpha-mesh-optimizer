//! Self-update from the B2 release manifest.
//!
//! The only network access in the app lives here, on the Rust side, through
//! Windows PowerShell (system TLS); the webview keeps `connect-src 'none'`.
//! It only GETs the pinned manifest and release ZIP — no model, texture or
//! local path ever leaves the machine.

use serde::{Deserialize, Serialize};
#[cfg(windows)]
use std::path::PathBuf;
use std::process::Command;

const MANIFEST_URL: &str =
    "https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/version.json";
const RELEASE_PREFIX: &str =
    "https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/releases/";
#[cfg(target_os = "macos")]
const RELEASE_PAGE_URL: &str = "https://giaiphapsangtao.com/studio/mesh-optimizer";
#[cfg(windows)]
const GUI_EXE: &str = "alpha-mesh-optimizer.exe";
#[cfg(windows)]
const SCRIPT: &str = include_str!("update.ps1");

#[derive(Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    body: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
    #[serde(default)]
    sha256: String,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub notes: String,
    pub available: bool,
    pub can_self_update: bool,
    #[serde(skip)]
    #[cfg_attr(not(windows), allow(dead_code))]
    url: String,
    #[serde(skip)]
    #[cfg_attr(not(windows), allow(dead_code))]
    size: u64,
    #[serde(skip)]
    #[cfg_attr(not(windows), allow(dead_code))]
    sha256: String,
    #[serde(skip)]
    #[cfg_attr(not(windows), allow(dead_code))]
    kind: String,
}

/// Validates the manifest against the pinned CDN prefix and compares versions.
fn pick_update_for(
    manifest_json: &str,
    current: &str,
    platform: &str,
    ext: &str,
    can_self_update: bool,
    kind: &str,
) -> Result<UpdateInfo, String> {
    let m: Manifest = serde_json::from_str(manifest_json.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Invalid update manifest: {e}"))?;
    let latest = semver::Version::parse(&m.version).map_err(|e| format!("Invalid version: {e}"))?;
    let cur = semver::Version::parse(current).map_err(|e| format!("Invalid version: {e}"))?;
    let mut info = UpdateInfo {
        current: current.to_string(),
        latest: latest.to_string(),
        notes: m.body,
        available: false,
        can_self_update,
        url: String::new(),
        size: 0,
        sha256: String::new(),
        kind: kind.to_string(),
    };
    if latest <= cur {
        return Ok(info);
    }
    let name = format!("alpha-mesh-optimizer-{platform}-v{latest}.{ext}");
    let asset = m
        .assets
        .into_iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("Manifest has no {name}"))?;
    if asset.browser_download_url != format!("{RELEASE_PREFIX}{name}") {
        return Err("Update URL is outside the official release CDN.".into());
    }
    if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Manifest is missing a valid sha256.".into());
    }
    info.available = true;
    info.url = asset.browser_download_url;
    info.size = asset.size;
    info.sha256 = asset.sha256;
    Ok(info)
}

#[cfg(windows)]
fn is_current_exe_nsis() -> bool {
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| mesh_opt_core::protocol::is_nsis_installed_exe(&exe))
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn pick_update(manifest_json: &str, current: &str) -> Result<UpdateInfo, String> {
    #[cfg(windows)]
    {
        if is_current_exe_nsis() {
            pick_update_for(manifest_json, current, "setup", "exe", true, "nsis")
        } else {
            pick_update_for(manifest_json, current, "windows", "zip", true, "zip")
        }
    }
    #[cfg(target_os = "macos")]
    {
        pick_update_for(manifest_json, current, "macos", "dmg", false, "dmg")
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (manifest_json, current);
        Err("Update check is only supported on Windows and macOS.".into())
    }
}

#[cfg(windows)]
fn powershell() -> Command {
    use std::os::windows::process::CommandExt;
    let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let mut cmd = Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass"]);
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

#[cfg(any(windows, target_os = "macos"))]
fn stderr_text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

pub fn check() -> Result<UpdateInfo, String> {
    #[cfg(windows)]
    {
        let out = powershell()
            .args([
                "-Command",
                "[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false; \
                 [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
                 $w = New-Object Net.WebClient; $w.Encoding = [Text.Encoding]::UTF8; \
                 $w.DownloadString($env:AMO_URL)",
            ])
            .env("AMO_URL", format!("{MANIFEST_URL}?t={}", unix_millis()))
            .output()
            .map_err(|e| format!("Cannot start PowerShell: {e}"))?;
        if !out.status.success() {
            return Err(format!("Update check failed: {}", stderr_text(&out)));
        }
        pick_update(&String::from_utf8_lossy(&out.stdout), env!("CARGO_PKG_VERSION"))
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/bin/curl")
            .args([
                "-fsSL",
                "--max-time",
                "15",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--tlsv1.2",
                &format!("{MANIFEST_URL}?t={}", unix_millis()),
            ])
            .output()
            .map_err(|e| format!("Cannot start curl: {e}"))?;
        if !out.status.success() {
            return Err(format!("Update check failed: {}", stderr_text(&out)));
        }
        pick_update(&String::from_utf8_lossy(&out.stdout), env!("CARGO_PKG_VERSION"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Err("Update check is only supported on Windows and macOS.".into())
    }
}

#[cfg(target_os = "macos")]
pub fn open_release_page() -> Result<(), String> {
    let status = Command::new("/usr/bin/open")
        .arg(RELEASE_PAGE_URL)
        .status()
        .map_err(|e| format!("Cannot open release page: {e}"))?;
    if !status.success() {
        return Err(format!("open exited with status {status}"));
    }
    Ok(())
}

/// Downloads, verifies (size + SHA-256) and extracts the new release while the
/// app keeps running, then spawns the detached apply step. Caller must exit
/// the app right after `Ok` so the apply step can overwrite the exe.
#[cfg(windows)]
pub fn download_and_stage() -> Result<(), String> {
    if cfg!(debug_assertions) {
        return Err("Self-update is disabled in dev builds.".into());
    }
    let info = check()?;
    if !info.available {
        return Err("Already on the latest version.".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let app_dir = exe.parent().ok_or("Cannot resolve app folder.")?;
    let work = std::env::temp_dir().join(format!("alpha-mesh-optimizer-update-{}", unix_millis()));
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let script = work.join("update.ps1");
    // BOM so Windows PowerShell 5.1 decodes the script as UTF-8.
    std::fs::write(&script, format!("\u{feff}{SCRIPT}")).map_err(|e| e.to_string())?;

    let run = |phase: &str| {
        let mut cmd = powershell();
        cmd.arg("-File")
            .arg(&script)
            .arg("-Phase")
            .arg(phase)
            .env("AMO_WORK", &work)
            .env("AMO_URL", &info.url)
            .env("AMO_SIZE", info.size.to_string())
            .env("AMO_SHA256", &info.sha256)
            .env("AMO_KIND", &info.kind)
            .env("AMO_EXE", GUI_EXE)
            .env("AMO_APP_DIR", app_dir)
            .env("AMO_PID", std::process::id().to_string());
        cmd
    };

    let out = run("download").output().map_err(|e| format!("Cannot start PowerShell: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&work);
        return Err(format!("Update download failed: {}", stderr_text(&out)));
    }
    run("apply").spawn().map_err(|e| format!("Cannot start updater: {e}"))?;
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(name: &str, version: &str, url: &str, sha: &str) -> String {
        format!(
            r#"{{"version":"{version}","body":"notes","assets":[{{"name":"{name}","browser_download_url":"{url}","size":10,"sha256":"{sha}"}}]}}"#
        )
    }
    const SHA: &str = "aa00000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn newer_official_release_is_available() {
        let name = "alpha-mesh-optimizer-windows-v1.1.0.zip";
        let url = format!("{RELEASE_PREFIX}{name}");
        let info = pick_update_for(&manifest(name, "1.1.0", &url, SHA), "1.0.0", "windows", "zip", true, "zip")
            .unwrap();
        assert!(info.available);
        assert!(info.can_self_update);
        assert_eq!(info.kind, "zip");
        assert_eq!((info.url.as_str(), info.size), (url.as_str(), 10));
    }

    #[test]
    fn nsis_install_selects_setup_exe_with_sha256() {
        let name = "alpha-mesh-optimizer-setup-v1.7.0.exe";
        let url = format!("{RELEASE_PREFIX}{name}");
        let info = pick_update_for(&manifest(name, "1.7.0", &url, SHA), "1.6.0", "setup", "exe", true, "nsis")
            .unwrap();
        assert!(info.available);
        assert!(info.can_self_update);
        assert_eq!(info.kind, "nsis");
        assert_eq!(info.url, url);
    }

    #[test]
    fn macos_dmg_release_is_available_without_self_update() {
        let name = "alpha-mesh-optimizer-macos-v1.3.0.dmg";
        let url = format!("{RELEASE_PREFIX}{name}");
        let info = pick_update_for(&manifest(name, "1.3.0", &url, SHA), "1.2.0", "macos", "dmg", false, "dmg")
            .unwrap();
        assert!(info.available);
        assert!(!info.can_self_update);
        assert_eq!((info.url.as_str(), info.size), (url.as_str(), 10));
    }

    #[test]
    fn same_or_older_version_is_not_available() {
        let name = "alpha-mesh-optimizer-windows-v1.0.0.zip";
        let url = format!("{RELEASE_PREFIX}{name}");
        assert!(
            !pick_update_for(&manifest(name, "1.0.0", &url, ""), "1.0.0", "windows", "zip", true, "zip")
                .unwrap()
                .available
        );
        assert!(
            !pick_update_for(&manifest(name, "0.9.0", &url, ""), "1.0.0", "windows", "zip", true, "zip")
                .unwrap()
                .available
        );
    }

    #[test]
    fn rejects_foreign_url_and_missing_hash() {
        let name = "alpha-mesh-optimizer-windows-v1.1.0.zip";
        let evil = "https://evil.example/alpha-mesh-optimizer-windows-v1.1.0.zip";
        assert!(
            pick_update_for(&manifest(name, "1.1.0", evil, SHA), "1.0.0", "windows", "zip", true, "zip")
                .is_err()
        );
        let url = format!("{RELEASE_PREFIX}{name}");
        assert!(
            pick_update_for(&manifest(name, "1.1.0", &url, ""), "1.0.0", "windows", "zip", true, "zip")
                .is_err()
        );
    }

    #[test]
    fn macos_rejects_foreign_url_and_missing_hash() {
        let name = "alpha-mesh-optimizer-macos-v1.3.0.dmg";
        let evil = "https://evil.example/alpha-mesh-optimizer-macos-v1.3.0.dmg";
        assert!(
            pick_update_for(&manifest(name, "1.3.0", evil, SHA), "1.2.0", "macos", "dmg", false, "dmg")
                .is_err()
        );
        let url = format!("{RELEASE_PREFIX}{name}");
        assert!(
            pick_update_for(&manifest(name, "1.3.0", &url, ""), "1.2.0", "macos", "dmg", false, "dmg")
                .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn update_script_has_no_embedded_bom() {
        assert!(
            !SCRIPT.starts_with('\u{feff}'),
            "src-tauri/src/update.ps1 must be UTF-8 without BOM because download_and_stage prepends one BOM"
        );
    }
}

//! Self-update from the B2 release manifest.
//!
//! The only network access in the app lives here, on the Rust side, through
//! Windows PowerShell (system TLS); the webview keeps `connect-src 'none'`.
//! It only GETs the pinned manifest and release ZIP — no model, texture or
//! local path ever leaves the machine.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;

const MANIFEST_URL: &str =
    "https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/version.json";
const RELEASE_PREFIX: &str =
    "https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/releases/";
const GUI_EXE: &str = "alpha-mesh-optimizer.exe";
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
    #[serde(skip)]
    url: String,
    #[serde(skip)]
    size: u64,
    #[serde(skip)]
    sha256: String,
}

/// Validates the manifest against the pinned CDN prefix and compares versions.
fn pick_update(manifest_json: &str, current: &str) -> Result<UpdateInfo, String> {
    let m: Manifest = serde_json::from_str(manifest_json.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Invalid update manifest: {e}"))?;
    let latest = semver::Version::parse(&m.version).map_err(|e| format!("Invalid version: {e}"))?;
    let cur = semver::Version::parse(current).map_err(|e| format!("Invalid version: {e}"))?;
    let mut info = UpdateInfo {
        current: current.to_string(),
        latest: latest.to_string(),
        notes: m.body,
        available: false,
        url: String::new(),
        size: 0,
        sha256: String::new(),
    };
    if latest <= cur {
        return Ok(info);
    }
    let name = format!("alpha-mesh-optimizer-windows-v{latest}.zip");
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

fn powershell() -> Command {
    let root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let mut cmd = Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn stderr_text(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

pub fn check() -> Result<UpdateInfo, String> {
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

/// Downloads, verifies (size + SHA-256) and extracts the new release while the
/// app keeps running, then spawns the detached apply step. Caller must exit
/// the app right after `Ok` so the apply step can overwrite the exe.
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

fn unix_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str, url: &str, sha: &str) -> String {
        format!(
            r#"{{"version":"{version}","body":"notes","assets":[{{"name":"alpha-mesh-optimizer-windows-v{version}.zip","browser_download_url":"{url}","size":10,"sha256":"{sha}"}}]}}"#
        )
    }
    const SHA: &str = "aa00000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn newer_official_release_is_available() {
        let url = format!("{RELEASE_PREFIX}alpha-mesh-optimizer-windows-v1.1.0.zip");
        let info = pick_update(&manifest("1.1.0", &url, SHA), "1.0.0").unwrap();
        assert!(info.available);
        assert_eq!((info.url.as_str(), info.size), (url.as_str(), 10));
    }

    #[test]
    fn same_or_older_version_is_not_available() {
        let url = format!("{RELEASE_PREFIX}alpha-mesh-optimizer-windows-v1.0.0.zip");
        assert!(!pick_update(&manifest("1.0.0", &url, ""), "1.0.0").unwrap().available);
        assert!(!pick_update(&manifest("0.9.0", &url, ""), "1.0.0").unwrap().available);
    }

    #[test]
    fn rejects_foreign_url_and_missing_hash() {
        let evil = "https://evil.example/alpha-mesh-optimizer-windows-v1.1.0.zip";
        assert!(pick_update(&manifest("1.1.0", evil, SHA), "1.0.0").is_err());
        let url = format!("{RELEASE_PREFIX}alpha-mesh-optimizer-windows-v1.1.0.zip");
        assert!(pick_update(&manifest("1.1.0", &url, ""), "1.0.0").is_err());
    }
}

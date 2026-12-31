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

#[cfg_attr(not(windows), allow(dead_code))]
pub const UPDATE_CANCELLED_CODE: &str = "UPDATE_CANCELLED";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgressEvent {
    pub phase: String,
    pub downloaded: u64,
    pub total: u64,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_progress_line(line: &str) -> Option<UpdateProgressEvent> {
    let mut parts = line.trim().split('|');
    if parts.next()? != "PROGRESS" {
        return None;
    }
    let phase = parts.next()?;
    if !matches!(
        phase,
        "connecting" | "downloading" | "verifying" | "extracting" | "applying"
    ) {
        return None;
    }
    let downloaded = parts.next()?.parse::<u64>().ok()?;
    let total = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(UpdateProgressEvent {
        phase: phase.to_string(),
        downloaded,
        total,
    })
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

#[cfg(windows)]
fn run_child_with_cancel(
    cmd: &mut Command,
    cancel: &mesh_opt_core::types::CancelToken,
    mut on_stdout_line: impl FnMut(&str) + Send + 'static,
) -> Result<std::process::Output, String> {
    use std::io::{BufRead, BufReader, Read};
    use std::process::Stdio;
    use std::time::Duration;

    if cancel.is_cancelled() {
        return Err(UPDATE_CANCELLED_CODE.into());
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Cannot start PowerShell: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut lines = Vec::new();
        if let Some(out) = stdout {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                on_stdout_line(&line);
                lines.push(line);
            }
        }
        lines.join("\n").into_bytes()
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr {
            let _ = err.read_to_end(&mut buf);
        }
        buf
    });
    let status = loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return Err(UPDATE_CANCELLED_CODE.into());
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("Failed waiting for updater: {e}"));
            }
        }
    };
    let out_bytes = stdout_handle.join().unwrap_or_default();
    let err_bytes = stderr_handle.join().unwrap_or_default();
    if cancel.is_cancelled() {
        return Err(UPDATE_CANCELLED_CODE.into());
    }
    Ok(std::process::Output {
        status,
        stdout: out_bytes,
        stderr: err_bytes,
    })
}

pub fn check() -> Result<UpdateInfo, String> {
    check_with_cancel(None)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn check_with_cancel(
    cancel: Option<&mesh_opt_core::types::CancelToken>,
) -> Result<UpdateInfo, String> {
    #[cfg(windows)]
    {
        let mut cmd = powershell();
        cmd.args([
            "-Command",
            "[Console]::OutputEncoding = New-Object Text.UTF8Encoding $false; \
             [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
             $w = New-Object Net.WebClient; $w.Encoding = [Text.Encoding]::UTF8; \
             $w.DownloadString($env:AMO_URL)",
        ])
        .env("AMO_URL", format!("{MANIFEST_URL}?t={}", unix_millis()));
        let out = match cancel {
            Some(tok) => run_child_with_cancel(&mut cmd, tok, |_| {})?,
            None => cmd
                .output()
                .map_err(|e| format!("Cannot start PowerShell: {e}"))?,
        };
        if !out.status.success() {
            if cancel.is_some_and(|tok| tok.is_cancelled()) {
                return Err(UPDATE_CANCELLED_CODE.into());
            }
            return Err(format!("Update check failed: {}", stderr_text(&out)));
        }
        pick_update(&String::from_utf8_lossy(&out.stdout), env!("CARGO_PKG_VERSION"))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = cancel;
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
        let _ = cancel;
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
pub fn download_and_stage(
    cancel: &mesh_opt_core::types::CancelToken,
    on_progress: impl Fn(UpdateProgressEvent) + Send + Sync + 'static,
) -> Result<(), String> {
    use std::sync::Arc;
    use std::time::Duration;

    if cfg!(debug_assertions) {
        return Err("Self-update is disabled in dev builds.".into());
    }
    if cancel.is_cancelled() {
        return Err(UPDATE_CANCELLED_CODE.into());
    }
    let on_progress = Arc::new(on_progress);
    on_progress(UpdateProgressEvent {
        phase: "connecting".into(),
        downloaded: 0,
        total: 0,
    });
    let info = check_with_cancel(Some(cancel))?;
    if !info.available {
        return Err("Already on the latest version.".into());
    }
    if cancel.is_cancelled() {
        return Err(UPDATE_CANCELLED_CODE.into());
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

    let cb = Arc::clone(&on_progress);
    let mut dl_cmd = run("download");
    let out = match run_child_with_cancel(&mut dl_cmd, cancel, move |line| {
        if let Some(ev) = parse_progress_line(line) {
            cb(ev);
        }
    }) {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&work);
            return Err(e);
        }
    };
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&work);
        if cancel.is_cancelled() {
            return Err(UPDATE_CANCELLED_CODE.into());
        }
        return Err(format!("Update download failed: {}", stderr_text(&out)));
    }
    if cancel.is_cancelled() {
        let _ = std::fs::remove_dir_all(&work);
        return Err(UPDATE_CANCELLED_CODE.into());
    }

    on_progress(UpdateProgressEvent {
        phase: "applying".into(),
        downloaded: info.size,
        total: info.size,
    });
    run("apply").spawn().map_err(|e| {
        let _ = std::fs::remove_dir_all(&work);
        format!("Cannot start updater: {e}")
    })?;
    // Give the Tauri IPC Channel a moment to flush and paint the applying phase before app.exit(0).
    std::thread::sleep(Duration::from_millis(300));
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
        let same = pick_update_for(&manifest(name, "1.0.0", &url, ""), "1.0.0", "windows", "zip", true, "zip")
            .unwrap();
        assert!(!same.available);
        assert_eq!(same.latest, "1.0.0");
        assert_eq!(same.notes, "notes");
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

    #[test]
    fn parse_progress_line_accepts_valid_events_and_rejects_noise() {
        for phase in [
            "connecting",
            "downloading",
            "verifying",
            "extracting",
            "applying",
        ] {
            assert_eq!(
                parse_progress_line(&format!("  PROGRESS|{phase}|1024|4096\r\n")),
                Some(UpdateProgressEvent {
                    phase: phase.to_string(),
                    downloaded: 1024,
                    total: 4096,
                })
            );
        }
        assert_eq!(parse_progress_line(""), None);
        assert_eq!(parse_progress_line("hello world"), None);
        assert_eq!(parse_progress_line("PROGRESS|unknown|1|2"), None);
        assert_eq!(parse_progress_line("PROGRESS|downloading|abc|2"), None);
        assert_eq!(parse_progress_line("PROGRESS|downloading|1|-2"), None);
        assert_eq!(parse_progress_line("PROGRESS|downloading|1|2|extra"), None);
        assert_eq!(parse_progress_line("PROGRESS|downloading|1"), None);
    }

    #[cfg(windows)]
    #[test]
    fn check_with_cancel_returns_cancelled_for_cancelled_token() {
        let tok = mesh_opt_core::types::CancelToken::new();
        tok.cancel();
        let err = check_with_cancel(Some(&tok)).unwrap_err();
        assert_eq!(err, UPDATE_CANCELLED_CODE);
    }

    #[cfg(windows)]
    #[test]
    fn run_child_with_cancel_terminates_sleeping_powershell() {
        let tok = mesh_opt_core::types::CancelToken::new();
        let tok_bg = tok.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            tok_bg.cancel();
        });
        let mut cmd = powershell();
        cmd.args(["-Command", "Start-Sleep -Seconds 15"]);
        let start = std::time::Instant::now();
        let err = run_child_with_cancel(&mut cmd, &tok, |_| {}).unwrap_err();
        let elapsed = start.elapsed();
        let _ = canceller.join();
        assert_eq!(err, UPDATE_CANCELLED_CODE);
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "cancel took too long: {elapsed:?}"
        );
    }
}

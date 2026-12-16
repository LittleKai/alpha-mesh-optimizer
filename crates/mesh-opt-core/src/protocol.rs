//! OS Custom URL Protocol (`alpha-mesh-opt://`) registration & single-instance GUI wake helpers.
//!
//! Security boundary:
//! - Only accepts exact no-path action `alpha-mesh-opt://serve` (rejects query, path, or arguments).
//! - Windows HKCU registration (`HKCU\Software\Classes\alpha-mesh-opt`) requires no Admin rights.
//! - macOS/Linux compile cleanly without Windows-only imports (`clippy -D warnings` safe).

use crate::types::OptError;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const PROTOCOL_SCHEME: &str = "alpha-mesh-opt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeProtocolAction {
    Serve,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolStatus {
    pub supported: bool,
    pub registered: bool,
    pub command: Option<String>,
    pub scheme: &'static str,
}

/// Strictly parse `alpha-mesh-opt://serve` (rejects any path, query, fragment, or shell payload).
pub fn parse_bridge_url(raw: &str) -> Result<BridgeProtocolAction, OptError> {
    let trimmed = raw.trim();
    let prefix = format!("{PROTOCOL_SCHEME}://");
    // `get` (not `[..]`): a non-ASCII argv byte at the prefix boundary must not panic.
    if !trimmed
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    {
        return Err(OptError::Bridge(format!(
            "Unsupported protocol URL scheme (expected {PROTOCOL_SCHEME}://serve)."
        )));
    }
    let rest = &trimmed[prefix.len()..];
    let normalized = rest.strip_suffix('/').unwrap_or(rest);
    if normalized.eq_ignore_ascii_case("serve") {
        Ok(BridgeProtocolAction::Serve)
    } else {
        Err(OptError::Bridge(format!(
            "Unsupported protocol action '{normalized}' (only '{PROTOCOL_SCHEME}://serve' is allowed)."
        )))
    }
}

pub fn bridge_root_dir() -> PathBuf {
    std::env::temp_dir().join("alpha-mesh-opt-bridge")
}

pub fn gui_pid_path() -> PathBuf {
    bridge_root_dir().join("gui.pid")
}

pub fn gui_wake_req_path() -> PathBuf {
    bridge_root_dir().join("gui-wake.req")
}

pub fn write_gui_pid() -> Result<(), OptError> {
    let dir = bridge_root_dir();
    fs::create_dir_all(&dir)?;
    fs::write(gui_pid_path(), std::process::id().to_string())?;
    Ok(())
}

pub fn remove_gui_pid() {
    let path = gui_pid_path();
    if let Ok(raw) = fs::read_to_string(&path) {
        if raw.trim().parse::<u32>().ok() == Some(std::process::id()) {
            let _ = fs::remove_file(&path);
        }
    }
}

pub fn read_running_gui_pid() -> Option<u32> {
    let raw = fs::read_to_string(gui_pid_path()).ok()?;
    let pid = raw.trim().parse::<u32>().ok()?;
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    if is_pid_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

pub fn request_gui_bridge_wake() -> Result<(), OptError> {
    let dir = bridge_root_dir();
    fs::create_dir_all(&dir)?;
    fs::write(gui_wake_req_path(), b"serve")?;
    Ok(())
}

pub fn take_gui_bridge_wake() -> bool {
    let path = gui_wake_req_path();
    if path.is_file() {
        let _ = fs::remove_file(&path);
        return true;
    }
    false
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> *mut core::ffi::c_void;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }
    // SAFETY: Standard Win32 OpenProcess + CloseHandle probe; handle is closed immediately.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            false
        } else {
            let _ = CloseHandle(handle);
            true
        }
    }
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(not(any(windows, unix)))]
fn is_pid_alive(_pid: u32) -> bool {
    false
}

#[cfg(windows)]
pub fn register_protocol_handler(exe_path: &Path) -> Result<ProtocolStatus, OptError> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    if !exe_path.is_file() {
        return Err(OptError::Bridge(format!(
            "Executable path does not exist: {}",
            exe_path.display()
        )));
    }
    let canonical = fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
    let exe_str = canonical.to_string_lossy();
    let exe_clean = exe_str.strip_prefix(r"\\?\").unwrap_or(&exe_str);
    let command = format!("\"{exe_clean}\" --bridge-url \"%1\"");
    let icon = format!("\"{exe_clean}\",0");

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let base_path = format!(r"Software\Classes\{PROTOCOL_SCHEME}");
    let (scheme_key, _) = hkcu
        .create_subkey(&base_path)
        .map_err(|e| OptError::Bridge(format!("Failed to create HKCU protocol key: {e}")))?;
    scheme_key
        .set_value("", &"URL:ALPHA Mesh Optimizer Bridge")
        .map_err(|e| OptError::Bridge(format!("Failed to write protocol description: {e}")))?;
    scheme_key
        .set_value("URL Protocol", &"")
        .map_err(|e| OptError::Bridge(format!("Failed to write URL Protocol marker: {e}")))?;

    let (icon_key, _) = scheme_key
        .create_subkey("DefaultIcon")
        .map_err(|e| OptError::Bridge(format!("Failed to create DefaultIcon key: {e}")))?;
    icon_key
        .set_value("", &icon)
        .map_err(|e| OptError::Bridge(format!("Failed to write DefaultIcon: {e}")))?;

    let (cmd_key, _) = scheme_key
        .create_subkey(r"shell\open\command")
        .map_err(|e| OptError::Bridge(format!("Failed to create shell\\open\\command key: {e}")))?;
    cmd_key
        .set_value("", &command)
        .map_err(|e| OptError::Bridge(format!("Failed to write protocol command: {e}")))?;

    Ok(ProtocolStatus {
        supported: true,
        registered: true,
        command: Some(command),
        scheme: PROTOCOL_SCHEME,
    })
}

#[cfg(not(windows))]
pub fn register_protocol_handler(_exe_path: &Path) -> Result<ProtocolStatus, OptError> {
    Ok(ProtocolStatus {
        supported: false,
        registered: false,
        command: None,
        scheme: PROTOCOL_SCHEME,
    })
}

#[cfg(windows)]
pub fn unregister_protocol_handler() -> Result<(), OptError> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let base_path = format!(r"Software\Classes\{PROTOCOL_SCHEME}");
    match hkcu.delete_subkey_all(&base_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(OptError::Bridge(format!(
            "Failed to unregister protocol handler: {err}"
        ))),
    }
}

#[cfg(not(windows))]
pub fn unregister_protocol_handler() -> Result<(), OptError> {
    Ok(())
}

#[cfg(windows)]
pub fn get_protocol_status(expected_exe: Option<&Path>) -> ProtocolStatus {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let cmd_path = format!(r"Software\Classes\{PROTOCOL_SCHEME}\shell\open\command");
    let command: Option<String> = hkcu
        .open_subkey(&cmd_path)
        .ok()
        .and_then(|k| k.get_value("").ok());

    let registered = match (&command, expected_exe) {
        (Some(cmd), Some(exe)) => {
            let canonical = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
            let raw = canonical.to_string_lossy();
            let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
            cmd.to_ascii_lowercase()
                .contains(&clean.to_ascii_lowercase())
        }
        (Some(cmd), None) => !cmd.trim().is_empty(),
        (None, _) => false,
    };

    ProtocolStatus {
        supported: true,
        registered,
        command,
        scheme: PROTOCOL_SCHEME,
    }
}

#[cfg(not(windows))]
pub fn get_protocol_status(_expected_exe: Option<&Path>) -> ProtocolStatus {
    ProtocolStatus {
        supported: false,
        registered: false,
        command: None,
        scheme: PROTOCOL_SCHEME,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bridge_url_allows_only_exact_serve_action() {
        assert_eq!(
            parse_bridge_url("alpha-mesh-opt://serve").unwrap(),
            BridgeProtocolAction::Serve
        );
        assert_eq!(
            parse_bridge_url("ALPHA-MESH-OPT://SERVE/").unwrap(),
            BridgeProtocolAction::Serve
        );
        assert_eq!(
            parse_bridge_url("  alpha-mesh-opt://serve  ").unwrap(),
            BridgeProtocolAction::Serve
        );
    }

    #[test]
    fn parse_bridge_url_rejects_paths_queries_and_injection() {
        assert!(parse_bridge_url("alpha-mesh-opt://serve?file=C:\\x.fbx").is_err());
        assert!(parse_bridge_url("alpha-mesh-opt://serve/extra").is_err());
        assert!(parse_bridge_url("alpha-mesh-opt://exec").is_err());
        assert!(parse_bridge_url("http://serve").is_err());
        assert!(parse_bridge_url("alpha-mesh-opt://serve --ffmpeg-dir \\\\evil\\s").is_err());
        // multi-byte char straddling the 17-byte prefix boundary must be rejected, not panic
        assert!(parse_bridge_url("alpha-mesh-opt:/é-serve").is_err());
    }
}

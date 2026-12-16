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
pub const AUTOSTART_VALUE_NAME: &str = "AlphaMeshOptimizer";
pub const AUTOSTART_PREF_SUBKEY: &str = r"Software\AlphaCreativeStudio\AlphaMeshOptimizer";
pub const AUTOSTART_DISABLED_VALUE: &str = "AutostartDisabled";

/// Returns false when the user explicitly opted out of Windows login autostart
/// (`AutostartDisabled = 1`), so NSIS silent upgrades do not re-enable it.
pub fn should_installer_register_autostart(autostart_disabled_flag: Option<u32>) -> bool {
    autostart_disabled_flag != Some(1)
}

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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutostartStatus {
    pub supported: bool,
    pub enabled: bool,
    pub command: Option<String>,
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

pub fn gui_show_req_path() -> PathBuf {
    bridge_root_dir().join("gui-show.req")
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

pub fn request_gui_show() -> Result<(), OptError> {
    let dir = bridge_root_dir();
    fs::create_dir_all(&dir)?;
    fs::write(gui_show_req_path(), b"show")?;
    Ok(())
}

pub fn take_gui_show() -> bool {
    let path = gui_show_req_path();
    if path.is_file() {
        let _ = fs::remove_file(&path);
        return true;
    }
    false
}

/// Returns true when the executable resides inside a Tauri NSIS installation directory.
pub fn is_nsis_installed_exe(exe_path: &Path) -> bool {
    exe_path
        .parent()
        .is_some_and(|dir| dir.join("uninstall.exe").is_file())
}

/// Extracts the leading executable path from a Windows shell command such as
/// `"C:\Path\alpha-mesh-optimizer.exe" --bridge-url "%1"`.
pub fn extract_exe_path_from_command(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let candidate = rest[..end].trim();
        if candidate.is_empty() {
            return None;
        }
        return Some(PathBuf::from(candidate));
    }
    let token = trimmed.split_whitespace().next()?;
    Some(PathBuf::from(token))
}

fn normalized_path_key(p: &Path) -> String {
    let canonical = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let raw = canonical.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    clean.to_ascii_lowercase()
}

/// Decides whether automatic startup protocol registration should overwrite the
/// current HKCU handler. Preserves a valid NSIS-installed registration when a
/// separate portable copy is opened, while allowing NSIS installs, missing targets,
/// or already-owned entries to refresh cleanly.
pub fn should_auto_register_protocol(current_exe: &Path, existing_cmd: Option<&str>) -> bool {
    let Some(cmd) = existing_cmd.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(existing_exe) = extract_exe_path_from_command(cmd) else {
        return true;
    };
    if !existing_exe.is_file() {
        return true;
    }
    if normalized_path_key(&existing_exe) == normalized_path_key(current_exe) {
        return true;
    }
    if is_nsis_installed_exe(current_exe) {
        return true;
    }
    // Current exe is portable; do not hijack an active NSIS-installed copy.
    !is_nsis_installed_exe(&existing_exe)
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

/// Startup-safe protocol registration that preserves a valid NSIS-installed
/// registration when a separate portable copy is launched.
pub fn register_protocol_handler_auto(exe_path: &Path) -> Result<ProtocolStatus, OptError> {
    let current = get_protocol_status(Some(exe_path));
    if !current.supported {
        return Ok(current);
    }
    if should_auto_register_protocol(exe_path, current.command.as_deref()) {
        register_protocol_handler(exe_path)
    } else {
        Ok(current)
    }
}

#[cfg(windows)]
pub fn get_autostart_status(expected_exe: Option<&Path>) -> AutostartStatus {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let command: Option<String> = hkcu
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")
        .ok()
        .and_then(|k| k.get_value(AUTOSTART_VALUE_NAME).ok());

    let enabled = match (&command, expected_exe) {
        (Some(cmd), Some(exe)) => extract_exe_path_from_command(cmd).is_some_and(|reg_exe| {
            reg_exe.is_file() && normalized_path_key(&reg_exe) == normalized_path_key(exe)
        }),
        (Some(cmd), None) => extract_exe_path_from_command(cmd).is_some_and(|p| p.is_file()),
        (None, _) => false,
    };

    AutostartStatus {
        supported: true,
        enabled,
        command,
    }
}

#[cfg(not(windows))]
pub fn get_autostart_status(_expected_exe: Option<&Path>) -> AutostartStatus {
    AutostartStatus {
        supported: false,
        enabled: false,
        command: None,
    }
}

#[cfg(windows)]
pub fn set_autostart_enabled(exe_path: &Path, enabled: bool) -> Result<AutostartStatus, OptError> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (run_key, _) = hkcu
        .create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")
        .map_err(|e| OptError::Bridge(format!("Failed to open HKCU Run key: {e}")))?;

    if enabled {
        if !exe_path.is_file() {
            return Err(OptError::Bridge(format!(
                "Executable path does not exist: {}",
                exe_path.display()
            )));
        }
        let canonical = fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
        let raw = canonical.to_string_lossy();
        let exe_clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let command = format!("\"{exe_clean}\" --bridge-tray");
        run_key
            .set_value(AUTOSTART_VALUE_NAME, &command)
            .map_err(|e| OptError::Bridge(format!("Failed to write HKCU Run value: {e}")))?;
        if let Ok(pref_key) = hkcu.open_subkey_with_flags(
            AUTOSTART_PREF_SUBKEY,
            winreg::enums::KEY_SET_VALUE,
        ) {
            let _ = pref_key.delete_value(AUTOSTART_DISABLED_VALUE);
        }
        Ok(AutostartStatus {
            supported: true,
            enabled: true,
            command: Some(command),
        })
    } else {
        match run_key.delete_value(AUTOSTART_VALUE_NAME) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(OptError::Bridge(format!(
                    "Failed to delete HKCU Run value: {err}"
                )))
            }
        }
        if let Ok((pref_key, _)) = hkcu.create_subkey(AUTOSTART_PREF_SUBKEY) {
            let _ = pref_key.set_value(AUTOSTART_DISABLED_VALUE, &1u32);
        }
        Ok(AutostartStatus {
            supported: true,
            enabled: false,
            command: None,
        })
    }
}

#[cfg(not(windows))]
pub fn set_autostart_enabled(
    _exe_path: &Path,
    _enabled: bool,
) -> Result<AutostartStatus, OptError> {
    Ok(AutostartStatus {
        supported: false,
        enabled: false,
        command: None,
    })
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

    #[test]
    fn extract_exe_path_handles_quoted_and_unquoted_commands() {
        assert_eq!(
            extract_exe_path_from_command(
                "\"C:\\Users\\Test User\\AppData\\Local\\ALPHA Mesh Optimizer\\alpha-mesh-optimizer.exe\" --bridge-url \"%1\""
            ),
            Some(PathBuf::from(
                "C:\\Users\\Test User\\AppData\\Local\\ALPHA Mesh Optimizer\\alpha-mesh-optimizer.exe"
            ))
        );
        assert_eq!(
            extract_exe_path_from_command("C:\\Tools\\app.exe --bridge-tray"),
            Some(PathBuf::from("C:\\Tools\\app.exe"))
        );
        assert_eq!(extract_exe_path_from_command("   "), None);
    }

    #[test]
    fn should_auto_register_protocol_preserves_valid_nsis_install_over_portable() {
        let base = std::env::temp_dir().join(format!(
            "amo-proto-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nsis_dir = base.join("installed");
        let portable_dir = base.join("portable");
        fs::create_dir_all(&nsis_dir).unwrap();
        fs::create_dir_all(&portable_dir).unwrap();

        let nsis_exe = nsis_dir.join("alpha-mesh-optimizer.exe");
        let nsis_uninst = nsis_dir.join("uninstall.exe");
        let portable_exe = portable_dir.join("alpha-mesh-optimizer.exe");
        fs::write(&nsis_exe, b"exe").unwrap();
        fs::write(&nsis_uninst, b"uninst").unwrap();
        fs::write(&portable_exe, b"exe").unwrap();

        let nsis_cmd = format!("\"{}\" --bridge-url \"%1\"", nsis_exe.display());
        let portable_cmd = format!("\"{}\" --bridge-url \"%1\"", portable_exe.display());

        // Portable must NOT hijack valid NSIS install
        assert!(!should_auto_register_protocol(&portable_exe, Some(&nsis_cmd)));
        // NSIS install MAY refresh its own registration or reclaim from portable
        assert!(should_auto_register_protocol(&nsis_exe, Some(&nsis_cmd)));
        assert!(should_auto_register_protocol(&nsis_exe, Some(&portable_cmd)));
        // Missing existing target allows portable to register
        let _ = fs::remove_file(&nsis_exe);
        assert!(should_auto_register_protocol(&portable_exe, Some(&nsis_cmd)));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn installer_autostart_respects_user_opt_out_flag() {
        assert!(should_installer_register_autostart(None));
        assert!(should_installer_register_autostart(Some(0)));
        assert!(!should_installer_register_autostart(Some(1)));
    }
}

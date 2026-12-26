use mesh_opt_core::bridge::{
    is_bridge_alive_sync, spawn_bridge, BridgeConfig, BridgeHandle, BridgeStatusSnapshot,
    DEFAULT_BRIDGE_PORT,
};
use mesh_opt_core::pipeline::{analyze_file_with_password, optimize_file};
use mesh_opt_core::protocol::{
    get_autostart_status, get_protocol_status, parse_bridge_url, register_protocol_handler,
    set_autostart_enabled, AutostartStatus, ProtocolStatus,
};
#[cfg(windows)]
use mesh_opt_core::protocol::register_protocol_handler_auto;
use mesh_opt_core::types::{
    AnalysisReport, JobConfig, JobOwner, JobSlot, OptimizationReport, ProgressEvent,
};
use mesh_opt_core::video::{
    analyze_video_file, detect_ffmpeg, optimize_video_file, FfmpegStatus, VideoAnalysisReport,
    VideoCodec, VideoJobConfig, VideoOptimizationReport,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::ipc::Channel;
use tauri::menu::{CheckMenuItem, CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, State, WindowEvent};

const LED_STUDIO_WEB_BRIDGE_URL: &str =
    "https://giaiphapsangtao.com/studio/led-studio/app?bridge=ready";

mod updater;

#[derive(Debug, Default)]
struct PendingOpenFile {
    frontend_ready: bool,
    path: Option<String>,
}

impl PendingOpenFile {
    fn new(initial_file: Option<String>) -> Self {
        Self {
            frontend_ready: false,
            path: initial_file,
        }
    }

    fn queue_or_emit(&mut self, path: String) -> Option<String> {
        if self.frontend_ready {
            Some(path)
        } else {
            self.path = Some(path);
            None
        }
    }

    fn mark_ready_and_take(&mut self) -> Option<String> {
        self.frontend_ready = true;
        self.path.take()
    }
}

pub struct AppState {
    pub job_slot: JobSlot,
    pub bridge_handle: Arc<Mutex<Option<BridgeHandle>>>,
    pub autostart_menu: Mutex<Option<CheckMenuItem<tauri::Wry>>>,
    pending_open_file: Mutex<PendingOpenFile>,
    pub started_by_bridge_url: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub version: &'static str,
    pub supported_extensions: Vec<&'static str>,
    pub supported_video_extensions: Vec<&'static str>,
    pub cpu_threads: usize,
    pub initial_file: Option<String>,
    pub started_by_bridge_url: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoOptimizeRequest {
    pub input_path: String,
    pub output_path: String,
    #[serde(default = "default_video_max_height")]
    pub max_height: u32,
    #[serde(default = "default_video_max_fps")]
    pub max_fps: u32,
    #[serde(default = "default_video_crf")]
    pub crf: u8,
    #[serde(default)]
    pub codec: VideoCodec,
    #[serde(default)]
    pub strip_audio: bool,
    #[serde(default = "default_video_audio_kbps")]
    pub audio_kbps: u32,
    #[serde(default)]
    pub target_size_mb: Option<f64>,
    #[serde(default = "default_true_ipc")]
    pub hw_accel: bool,
    #[serde(default)]
    pub ffmpeg_dir: Option<String>,
}

fn default_video_max_height() -> u32 {
    1080
}
fn default_video_max_fps() -> u32 {
    30
}
fn default_video_crf() -> u8 {
    24
}
fn default_video_audio_kbps() -> u32 {
    128
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizeRequest {
    pub input_path: String,
    pub output_path: String,
    #[serde(default)]
    pub ratio: Option<f32>,
    #[serde(default)]
    pub target_error: Option<f32>,
    #[serde(default)]
    pub max_tex_size: Option<u32>,
    #[serde(default)]
    pub webp_quality: Option<f32>,
    #[serde(default)]
    pub strip_textures: Option<bool>,
    #[serde(default)]
    pub merge_static_by_material: Option<bool>,
    #[serde(default)]
    pub preserve_instances: Option<bool>,
    #[serde(default)]
    pub instance_min_count: Option<usize>,
    #[serde(default)]
    pub fit_web_budget: Option<bool>,
    #[serde(default)]
    pub export_compat: Option<mesh_opt_core::types::ExportCompatMode>,
    #[serde(default)]
    pub shape_first: Option<bool>,
    #[serde(default)]
    pub drop_meshes: Vec<usize>,
    #[serde(default)]
    pub locked_meshes: Vec<usize>,
    #[serde(default)]
    pub use_auto_locks: Option<bool>,
    pub memory_limit_mb: Option<usize>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub optimize_characters: bool,
    #[serde(default)]
    pub optimize_videos: bool,
    #[serde(default)]
    pub video_config: Option<VideoJobConfig>,
}

impl OptimizeRequest {
    pub fn into_job_config(self) -> JobConfig {
        let mut cfg = JobConfig::web_profile();
        if let Some(v) = self.ratio {
            cfg.ratio = v;
        }
        if let Some(v) = self.target_error {
            cfg.target_error = v;
        }
        if let Some(v) = self.max_tex_size {
            cfg.max_tex_size = v;
        }
        if let Some(v) = self.webp_quality {
            cfg.webp_quality = v;
        }
        if let Some(v) = self.strip_textures {
            cfg.strip_textures = v;
        }
        if let Some(v) = self.use_auto_locks {
            cfg.use_auto_locks = v;
        }
        if let Some(v) = self.merge_static_by_material {
            cfg.merge_static_by_material = v;
        }
        if let Some(v) = self.preserve_instances {
            cfg.preserve_instances = v;
        }
        if let Some(v) = self.instance_min_count {
            cfg.instance_min_count = v.max(2);
        }
        if let Some(v) = self.fit_web_budget {
            cfg.fit_web_budget = v;
        }
        if let Some(v) = self.export_compat {
            cfg.export_compat = v;
        }
        if let Some(v) = self.shape_first {
            cfg.shape_first = v;
        }
        cfg.drop_meshes = self.drop_meshes.into_iter().collect::<HashSet<_>>();
        cfg.locked_meshes = self.locked_meshes.into_iter().collect::<HashSet<_>>();
        cfg.memory_limit_bytes = self
            .memory_limit_mb
            .unwrap_or(2048)
            .saturating_mul(1024 * 1024);
        cfg.password = self.password;
        cfg.optimize_characters = self.optimize_characters;
        cfg.optimize_videos = self.optimize_videos;
        cfg.video_config = self.video_config;
        cfg
    }
}

impl std::fmt::Debug for OptimizeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OptimizeRequest")
            .field("input_path", &self.input_path)
            .field("output_path", &self.output_path)
            .field("ratio", &self.ratio)
            .field("target_error", &self.target_error)
            .field("max_tex_size", &self.max_tex_size)
            .field("webp_quality", &self.webp_quality)
            .field("strip_textures", &self.strip_textures)
            .field("merge_static_by_material", &self.merge_static_by_material)
            .field("preserve_instances", &self.preserve_instances)
            .field("instance_min_count", &self.instance_min_count)
            .field("fit_web_budget", &self.fit_web_budget)
            .field("export_compat", &self.export_compat)
            .field("shape_first", &self.shape_first)
            .field("drop_meshes", &self.drop_meshes)
            .field("locked_meshes", &self.locked_meshes)
            .field("use_auto_locks", &self.use_auto_locks)
            .field("memory_limit_mb", &self.memory_limit_mb)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("optimize_characters", &self.optimize_characters)
            .field("optimize_videos", &self.optimize_videos)
            .field("video_config", &self.video_config)
            .finish()
    }
}

fn default_true_ipc() -> bool {
    true
}

fn acquire_gui_slot(
    slot: &JobSlot,
    kind: &str,
    filename: &str,
) -> Result<(mesh_opt_core::types::CancelToken, mesh_opt_core::types::ActiveJobGuard), String> {
    let job_id = format!("gui-{}", std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0));
    slot.acquire(job_id, JobOwner::Gui, kind, filename)
        .map_err(|existing| match existing {
            Some(info) if info.owner == JobOwner::Bridge => format!(
                "Web Bridge is currently optimizing '{}' ({}). Wait or cancel it first.",
                info.filename, info.kind
            ),
            _ => "Another analysis or optimization job is already running.".to_string(),
        })
}

fn current_exe_opt() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

fn build_bridge_status(
    bridge_handle: &Arc<Mutex<Option<BridgeHandle>>>,
    slot: &JobSlot,
) -> BridgeStatusSnapshot {
    let exe = current_exe_opt();
    if let Ok(guard) = bridge_handle.lock() {
        if let Some(handle) = guard.as_ref() {
            return handle.status(exe.as_deref());
        }
    }
    let proto = get_protocol_status(exe.as_deref());
    // Cached: detect_ffmpeg skips its own cache when ALPHA_FFMPEG_DIR is set, and this runs per 1.8 s poll.
    static FFMPEG_AVAILABLE: OnceLock<bool> = OnceLock::new();
    let ffmpeg_available =
        *FFMPEG_AVAILABLE.get_or_init(|| detect_ffmpeg(None).ffmpeg_path.is_some());
    BridgeStatusSnapshot {
        running: false,
        port: DEFAULT_BRIDGE_PORT,
        active_job: slot.snapshot(),
        completed_jobs: 0,
        protocol_supported: proto.supported,
        protocol_registered: proto.registered,
        ffmpeg_available,
    }
}

async fn start_bridge_internal(
    bridge_handle: &Arc<Mutex<Option<BridgeHandle>>>,
    slot: &JobSlot,
    port: Option<u16>,
) -> Result<BridgeStatusSnapshot, String> {
    let exe = current_exe_opt();
    if let Ok(guard) = bridge_handle.lock() {
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.status(exe.as_deref()));
        }
    }
    let cfg = BridgeConfig {
        port: port.unwrap_or(DEFAULT_BRIDGE_PORT),
        ..Default::default()
    };
    let handle = spawn_bridge(cfg, slot.clone())
        .await
        .map_err(|e| e.to_string())?;
    let status = handle.status(exe.as_deref());
    if let Ok(mut guard) = bridge_handle.lock() {
        if guard.is_none() {
            *guard = Some(handle);
        }
    }
    Ok(status)
}

#[tauri::command]
fn get_web_profile() -> mesh_opt_core::types::WebProfileInfo {
    mesh_opt_core::types::WebProfileInfo::current()
}

#[tauri::command]
fn get_capabilities(state: State<'_, AppState>) -> Capabilities {
    let cpu_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let initial_file = state
        .pending_open_file
        .lock()
        .ok()
        .and_then(|mut pending| pending.mark_ready_and_take());
    Capabilities {
        version: mesh_opt_core::core_version(),
        supported_extensions: vec![".glb", ".gltf", ".fbx", ".obj", ".ledstudio"],
        supported_video_extensions: vec![".mp4", ".mov", ".webm", ".mkv", ".m4v", ".avi", ".m2ts"],
        cpu_threads,
        initial_file,
        started_by_bridge_url: state.started_by_bridge_url,
    }
}

#[tauri::command]
async fn get_bridge_status(state: State<'_, AppState>) -> Result<BridgeStatusSnapshot, String> {
    let handle = Arc::clone(&state.bridge_handle);
    let slot = state.job_slot.clone();
    tauri::async_runtime::spawn_blocking(move || build_bridge_status(&handle, &slot))
        .await
        .map_err(|e| format!("Bridge status task panicked: {e}"))
}

#[tauri::command]
async fn start_web_bridge(
    port: Option<u16>,
    state: State<'_, AppState>,
) -> Result<BridgeStatusSnapshot, String> {
    start_bridge_internal(&state.bridge_handle, &state.job_slot, port).await
}

#[tauri::command]
fn stop_web_bridge(state: State<'_, AppState>) -> Result<BridgeStatusSnapshot, String> {
    if let Ok(mut guard) = state.bridge_handle.lock() {
        if let Some(handle) = guard.take() {
            handle.stop();
        }
    }
    Ok(build_bridge_status(&state.bridge_handle, &state.job_slot))
}

#[tauri::command]
fn cancel_bridge_job(state: State<'_, AppState>) -> bool {
    state.job_slot.cancel_by_owner(JobOwner::Bridge)
}

#[tauri::command]
fn register_bridge_protocol() -> Result<ProtocolStatus, String> {
    let exe = current_exe_opt().ok_or_else(|| "Unable to resolve executable path.".to_string())?;
    register_protocol_handler(&exe).map_err(|e| e.to_string())
}

#[tauri::command]
fn get_autostart_status_cmd() -> AutostartStatus {
    let exe = current_exe_opt();
    get_autostart_status(exe.as_deref())
}

#[tauri::command]
fn set_autostart_enabled_cmd(
    enabled: bool,
    state: State<'_, AppState>,
) -> Result<AutostartStatus, String> {
    let exe = current_exe_opt().ok_or_else(|| "Unable to resolve executable path.".to_string())?;
    let status = set_autostart_enabled(&exe, enabled).map_err(|e| e.to_string())?;
    if let Ok(guard) = state.autostart_menu.lock() {
        if let Some(item) = guard.as_ref() {
            let _ = item.set_checked(status.enabled);
        }
    }
    Ok(status)
}

fn validate_external_https_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") || trimmed.len() <= "https://".len() {
        return Err("Only https:// external URLs are allowed.".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("External URL contains invalid whitespace or control characters.".to_string());
    }
    Ok(trimmed)
}

fn open_external_url(url: &str) -> Result<(), String> {
    let validated = validate_external_https_url(url)?;
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr;

        const SW_SHOWNORMAL: i32 = 1;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut core::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        let op: Vec<u16> = OsStr::new("open")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let target: Vec<u16> = OsStr::new(validated)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: Both `op` and `target` are valid NUL-terminated UTF-16 buffers alive across the call.
        let rc = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc <= 32 {
            return Err(format!("Cannot open URL (ShellExecuteW code {rc})."));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open")
            .arg(validated)
            .spawn()
            .map_err(|e| format!("Cannot open URL: {e}"))?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(validated)
            .spawn()
            .map_err(|e| format!("Cannot open URL: {e}"))?;
        Ok(())
    }
}

#[tauri::command]
fn open_led_studio_web() -> Result<(), String> {
    open_external_url(LED_STUDIO_WEB_BRIDGE_URL)
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        if win.is_minimized().unwrap_or(false) {
            let _ = win.unminimize();
        }
        let _ = win.set_focus();
    }
}

#[tauri::command]
async fn get_ffmpeg_status() -> Result<FfmpegStatus, String> {
    tauri::async_runtime::spawn_blocking(|| detect_ffmpeg(None))
        .await
        .map_err(|e| format!("FFmpeg detection task panicked: {e}"))
}

#[tauri::command]
async fn analyze_stage(
    path: String,
    mem_limit_mb: Option<usize>,
    password: Option<String>,
    state: State<'_, AppState>,
) -> Result<AnalysisReport, String> {
    let fname = PathBuf::from(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("stage")
        .to_string();
    let (cancel, _job_guard) = acquire_gui_slot(&state.job_slot, "analyze", &fname)?;
    let mem_bytes = mem_limit_mb.unwrap_or(2048).saturating_mul(1024 * 1024);

    tauri::async_runtime::spawn_blocking(move || {
        analyze_file_with_password(&PathBuf::from(path), mem_bytes, password.as_deref(), &cancel)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Worker task panicked: {e}"))?
}

#[tauri::command]
async fn optimize_stage(
    req: OptimizeRequest,
    on_progress: Channel<ProgressEvent>,
    state: State<'_, AppState>,
) -> Result<OptimizationReport, String> {
    let fname = PathBuf::from(&req.input_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("stage")
        .to_string();
    let (cancel, _job_guard) = acquire_gui_slot(&state.job_slot, "mesh", &fname)?;
    let in_path = PathBuf::from(&req.input_path);
    let out_path = PathBuf::from(&req.output_path);
    let cfg = req.into_job_config();

    tauri::async_runtime::spawn_blocking(move || {
        optimize_file(&in_path, &out_path, &cfg, &cancel, |ev| {
            let _ = on_progress.send(ev);
        })
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Worker task panicked: {e}"))?
}

#[tauri::command]
async fn analyze_video(
    path: String,
    ffmpeg_dir: Option<String>,
    state: State<'_, AppState>,
) -> Result<VideoAnalysisReport, String> {
    let fname = PathBuf::from(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("video")
        .to_string();
    let (cancel, _job_guard) = acquire_gui_slot(&state.job_slot, "video-analyze", &fname)?;
    tauri::async_runtime::spawn_blocking(move || {
        analyze_video_file(&PathBuf::from(path), ffmpeg_dir.as_deref(), &cancel)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Worker task panicked: {e}"))?
}

#[tauri::command]
async fn optimize_video(
    req: VideoOptimizeRequest,
    on_progress: Channel<ProgressEvent>,
    state: State<'_, AppState>,
) -> Result<VideoOptimizationReport, String> {
    let fname = PathBuf::from(&req.input_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("video")
        .to_string();
    let (cancel, _job_guard) = acquire_gui_slot(&state.job_slot, "video", &fname)?;
    let in_path = PathBuf::from(req.input_path);
    let out_path = PathBuf::from(req.output_path);
    let cfg = VideoJobConfig {
        max_height: req.max_height,
        max_fps: req.max_fps,
        crf: req.crf,
        codec: req.codec,
        strip_audio: req.strip_audio,
        audio_kbps: req.audio_kbps,
        target_size_mb: req
            .target_size_mb
            .filter(|v| v.is_finite() && *v >= 1.0)
            .map(|v| v.clamp(1.0, 2000.0)),
        hw_accel: req.hw_accel,
        ffmpeg_dir: req.ffmpeg_dir,
    };

    tauri::async_runtime::spawn_blocking(move || {
        optimize_video_file(&in_path, &out_path, &cfg, &cancel, |ev| {
            let _ = on_progress.send(ev);
        })
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Worker task panicked: {e}"))?
}

#[tauri::command]
fn cancel_optimization(state: State<'_, AppState>) -> bool {
    state.job_slot.cancel_by_owner(JobOwner::Gui)
}

fn clean_windows_path(p: &std::path::Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else {
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
        }
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

fn validate_safe_open_media_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("File path is empty.".into());
    }
    // Canonicalize FIRST so symlinks (e.g. clip.mp4 -> payload.bat) cannot bypass the extension allowlist.
    let canonical = PathBuf::from(trimmed)
        .canonicalize()
        .map_err(|_| format!("File not found: {trimmed}"))?;
    if !canonical.is_file() {
        return Err(format!("Path is not a file: {}", canonical.display()));
    }
    let ext = canonical
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(
        ext.as_str(),
        "mp4" | "webm" | "mov" | "mkv" | "m4v" | "avi" | "glb" | "gltf" | "fbx" | "obj" | "ledstudio"
    ) {
        return Err(format!(
            "Refusing to launch unsupported file type '.{ext}'."
        ));
    }
    Ok(canonical)
}

#[tauri::command]
fn reveal_in_folder(path: String) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Path is empty.".into());
    }
    let canonical = PathBuf::from(trimmed)
        .canonicalize()
        .map_err(|_| format!("Path does not exist: {trimmed}"))?;
    let clean = clean_windows_path(&canonical);

    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .args(["/select,", &clean])
            .spawn()
            .map_err(|e| format!("Failed to open Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open")
            .args(["-R", &clean])
            .spawn()
            .map_err(|e| format!("Failed to reveal in Finder: {e}"))?;
        Ok(())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let dir = canonical
            .parent()
            .map(clean_windows_path)
            .unwrap_or(clean);
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
        Ok(())
    }
}

#[tauri::command]
fn open_local_file(path: String) -> Result<(), String> {
    let canonical = validate_safe_open_media_path(&path)?;
    let clean = clean_windows_path(&canonical);

    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(&clean)
            .spawn()
            .map_err(|e| format!("Failed to open file: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open")
            .arg(&clean)
            .spawn()
            .map_err(|e| format!("Failed to open file: {e}"))?;
        Ok(())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&clean)
            .spawn()
            .map_err(|e| format!("Failed to open file: {e}"))?;
        Ok(())
    }
}

#[tauri::command]
async fn check_update() -> Result<updater::UpdateInfo, String> {
    tauri::async_runtime::spawn_blocking(updater::check)
        .await
        .map_err(|e| format!("Worker task panicked: {e}"))?
}

fn is_update_job_active(slot: &JobSlot) -> bool {
    slot.snapshot()
        .is_some_and(|j| j.owner == JobOwner::Gui && j.kind == "update")
}

#[tauri::command]
async fn install_update(
    app: tauri::AppHandle,
    on_progress: Channel<updater::UpdateProgressEvent>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let (cancel, _job_guard) = acquire_gui_slot(&state.job_slot, "update", "update")?;
        tauri::async_runtime::spawn_blocking(move || {
            updater::download_and_stage(&cancel, move |ev| {
                let _ = on_progress.send(ev);
            })
        })
        .await
        .map_err(|e| format!("Worker task panicked: {e}"))??;
        // Stop Local Bridge only after download/verify/stage succeeds so cancel/error keeps it alive.
        if let Ok(mut guard) = state.bridge_handle.lock() {
            if let Some(handle) = guard.take() {
                handle.stop();
            }
        }
        // Let app.exit(0) -> cleanup_before_exit() drop the single-instance lock on the main thread.
        app.exit(0);
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (&app, &on_progress, &state);
        tauri::async_runtime::spawn_blocking(updater::open_release_page)
            .await
            .map_err(|e| format!("Worker task panicked: {e}"))?
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (&app, &on_progress, &state);
        Err("Update install is only supported on Windows and macOS.".into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LaunchArgs {
    initial_file: Option<String>,
    started_by_bridge_url: bool,
    started_in_tray: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SecondInstanceAction {
    ShowWindow { open_file: Option<String> },
    WakeBridgeOnly,
}

fn parse_launch_args(args: &[String], cwd: Option<&str>) -> LaunchArgs {
    let mut initial_file = None;
    let mut bridge_url = None;
    let mut started_in_tray = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--bridge-tray" {
            started_in_tray = true;
            i += 1;
            continue;
        }
        if args[i] == "--bridge-url" && i + 1 < args.len() {
            bridge_url = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        if args[i].to_ascii_lowercase().starts_with("alpha-mesh-opt://") {
            bridge_url = Some(args[i].clone());
            i += 1;
            continue;
        }
        if initial_file.is_none() && !args[i].starts_with('-') {
            let candidate = PathBuf::from(&args[i]);
            let resolved = if candidate.is_relative() {
                cwd.filter(|d| !d.is_empty())
                    .map(|d| PathBuf::from(d).join(&candidate))
                    .unwrap_or(candidate)
            } else {
                candidate
            };
            if resolved.is_file() {
                initial_file = Some(resolved.to_string_lossy().into_owned());
            }
        }
        i += 1;
    }
    let started_by_bridge_url = bridge_url
        .as_deref()
        .is_some_and(|raw| parse_bridge_url(raw).is_ok());
    LaunchArgs {
        initial_file,
        started_by_bridge_url,
        started_in_tray,
    }
}

fn classify_second_instance(args: &[String], cwd: &str) -> SecondInstanceAction {
    let parsed = parse_launch_args(args.get(1..).unwrap_or(&[]), Some(cwd));
    if parsed.initial_file.is_none()
        && (parsed.started_by_bridge_url || parsed.started_in_tray)
    {
        SecondInstanceAction::WakeBridgeOnly
    } else {
        SecondInstanceAction::ShowWindow {
            open_file: parsed.initial_file,
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let launch = parse_launch_args(&raw_args, None);

    // Fast exit when woken solely for the background bridge (e.g. alpha-mesh-opt://serve or
    // --bridge-tray) and the bridge port is already served by an active GUI or CLI instance.
    if launch.initial_file.is_none()
        && (launch.started_by_bridge_url || launch.started_in_tray)
        && is_bridge_alive_sync(DEFAULT_BRIDGE_PORT)
    {
        return;
    }

    let job_slot = JobSlot::new();
    let bridge_handle: Arc<Mutex<Option<BridgeHandle>>> = Arc::new(Mutex::new(None));

    let wake_handle = Arc::clone(&bridge_handle);
    let wake_slot = job_slot.clone();
    let auto_start_bridge = launch.started_by_bridge_url || launch.started_in_tray;
    let started_in_tray = launch.started_in_tray;

    let app_state = AppState {
        job_slot,
        bridge_handle,
        autostart_menu: Mutex::new(None),
        pending_open_file: Mutex::new(PendingOpenFile::new(launch.initial_file)),
        started_by_bridge_url: auto_start_bridge,
    };

    tauri::Builder::default()
        .manage(app_state)
        // Register single-instance first so secondary launches hand off args and exit before any window/tray setup.
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            match classify_second_instance(&args, &cwd) {
                SecondInstanceAction::WakeBridgeOnly => {
                    let st = app.state::<AppState>();
                    let h = Arc::clone(&st.bridge_handle);
                    let s = st.job_slot.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = start_bridge_internal(&h, &s, None).await;
                    });
                }
                SecondInstanceAction::ShowWindow { open_file } => {
                    show_main_window(app);
                    if let Some(path) = open_file {
                        let emit_now = app
                            .state::<AppState>()
                            .pending_open_file
                            .lock()
                            .ok()
                            .and_then(|mut pending| pending.queue_or_emit(path));
                        if let Some(path) = emit_now {
                            let _ = app.emit("open-file", path);
                        }
                    }
                }
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let st = window.app_handle().state::<AppState>();
                if is_update_job_active(&st.job_slot) {
                    api.prevent_close();
                    return;
                }
                let bridge_running = st
                    .bridge_handle
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false);
                if bridge_running {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(move |app| {
            // Best-effort refresh Windows HKCU alpha-mesh-opt:// handler path without hijacking an active NSIS install
            #[cfg(windows)]
            if let Some(exe) = current_exe_opt() {
                let _ = register_protocol_handler_auto(&exe);
            }

            if started_in_tray {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            }

            // Build native System Tray icon & menu
            let show_item = MenuItemBuilder::with_id("tray_show", "Mở ALPHA Mesh Optimizer / Open").build(app)?;
            let web_item = MenuItemBuilder::with_id("tray_web", "Mở Alpha LED Studio Web").build(app)?;
            let bridge_item = MenuItemBuilder::with_id("tray_toggle_bridge", "Bật / Tắt Web Bridge (127.0.0.1:47821)").build(app)?;
            let autostart_initial = current_exe_opt()
                .map(|exe| get_autostart_status(Some(&exe)).enabled)
                .unwrap_or(false);
            let autostart_item = CheckMenuItemBuilder::with_id("tray_autostart", "Khởi động nền cùng Windows")
                .checked(autostart_initial)
                .enabled(cfg!(windows))
                .build(app)?;
            let quit_item = MenuItemBuilder::with_id("tray_quit", "Thoát hoàn toàn / Quit").build(app)?;
            let tray_menu = MenuBuilder::new(app)
                .item(&show_item)
                .item(&web_item)
                .separator()
                .item(&bridge_item)
                .item(&autostart_item)
                .separator()
                .item(&quit_item)
                .build()?;

            let autostart_menu_handle = autostart_item.clone();
            if let Ok(mut guard) = app.state::<AppState>().autostart_menu.lock() {
                *guard = Some(autostart_item.clone());
            }
            let mut tray_builder = TrayIconBuilder::with_id("alpha-mesh-tray")
                .tooltip("ALPHA Mesh Optimizer — Local Bridge (127.0.0.1:47821)")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app_handle, ev| match ev.id().as_ref() {
                    "tray_show" => show_main_window(app_handle),
                    "tray_web" => {
                        let _ = open_external_url(LED_STUDIO_WEB_BRIDGE_URL);
                    }
                    "tray_toggle_bridge" => {
                        let st = app_handle.state::<AppState>();
                        let was_running = st
                            .bridge_handle
                            .lock()
                            .map(|mut g| g.take().map(|h| h.stop()).is_some())
                            .unwrap_or(false);
                        if !was_running {
                            let h = Arc::clone(&st.bridge_handle);
                            let s = st.job_slot.clone();
                            tauri::async_runtime::spawn(async move {
                                let _ = start_bridge_internal(&h, &s, None).await;
                            });
                        }
                    }
                    "tray_autostart" => {
                        if let Some(exe) = current_exe_opt() {
                            let cur = get_autostart_status(Some(&exe)).enabled;
                            match set_autostart_enabled(&exe, !cur) {
                                Ok(next) => {
                                    let _ = autostart_menu_handle.set_checked(next.enabled);
                                    let _ = app_handle.emit("autostart-changed", &next);
                                }
                                Err(_) => {
                                    let _ = autostart_menu_handle.set_checked(cur);
                                }
                            }
                        } else {
                            let _ = autostart_menu_handle.set_checked(false);
                        }
                    }
                    "tray_quit" => {
                        let st = app_handle.state::<AppState>();
                        if is_update_job_active(&st.job_slot) {
                            show_main_window(app_handle);
                            return;
                        }
                        if let Ok(mut guard) = st.bridge_handle.lock() {
                            if let Some(handle) = guard.take() {
                                handle.stop();
                            }
                        }
                        app_handle.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                    | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            let _ = tray_builder.build(app)?;

            // Auto-start Web Bridge if woken via alpha-mesh-opt://serve or --bridge-tray
            if auto_start_bridge {
                let h = Arc::clone(&wake_handle);
                let s = wake_slot.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = start_bridge_internal(&h, &s, None).await;
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_capabilities,
            get_web_profile,
            get_bridge_status,
            start_web_bridge,
            stop_web_bridge,
            cancel_bridge_job,
            register_bridge_protocol,
            get_autostart_status_cmd,
            set_autostart_enabled_cmd,
            open_led_studio_web,
            get_ffmpeg_status,
            analyze_stage,
            optimize_stage,
            analyze_video,
            optimize_video,
            cancel_optimization,
            reveal_in_folder,
            open_local_file,
            check_update,
            install_update
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            match event {
                #[cfg(target_os = "macos")]
                tauri::RunEvent::Reopen { .. } => {
                    show_main_window(app_handle);
                }
                tauri::RunEvent::Exit => {
                    let st = app_handle.state::<AppState>();
                    if let Ok(mut guard) = st.bridge_handle.lock() {
                        if let Some(handle) = guard.take() {
                            handle.stop();
                        }
                    };
                }
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_external_https_url_accepts_https_and_rejects_unsafe_schemes() {
        assert_eq!(
            validate_external_https_url(LED_STUDIO_WEB_BRIDGE_URL).unwrap(),
            LED_STUDIO_WEB_BRIDGE_URL
        );
        assert_eq!(
            validate_external_https_url("https://example.com/a?x=1&y=2").unwrap(),
            "https://example.com/a?x=1&y=2"
        );
        assert!(validate_external_https_url("http://example.com").is_err());
        assert!(validate_external_https_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_external_https_url("javascript:alert(1)").is_err());
        assert!(validate_external_https_url("https://example.com/a b").is_err());
        assert!(validate_external_https_url("https://example.com/\nwhoami").is_err());
        assert!(validate_external_https_url("https://").is_err());
    }

    #[test]
    fn classify_second_instance_shows_window_and_ignores_exe_argv0() {
        let dir = std::env::temp_dir().join(format!(
            "amo-si-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_exe = dir.join("alpha-mesh-optimizer.exe");
        let fake_glb = dir.join("stage.glb");
        std::fs::write(&fake_exe, b"exe").unwrap();
        std::fs::write(&fake_glb, b"glb").unwrap();

        let exe_s = fake_exe.to_string_lossy().into_owned();
        let cwd_s = dir.to_string_lossy().into_owned();

        // Normal relaunch (shortcut / exe click): must show window and NOT treat argv[0] as open_file
        assert_eq!(
            classify_second_instance(std::slice::from_ref(&exe_s), &cwd_s),
            SecondInstanceAction::ShowWindow { open_file: None }
        );

        // Relaunch with relative file path: resolves against secondary instance's cwd
        assert_eq!(
            classify_second_instance(&[exe_s.clone(), "stage.glb".into()], &cwd_s),
            SecondInstanceAction::ShowWindow {
                open_file: Some(fake_glb.to_string_lossy().into_owned()),
            }
        );

        // Relaunch with --bridge-tray or valid alpha-mesh-opt://serve: wake bridge without stealing focus
        assert_eq!(
            classify_second_instance(&[exe_s.clone(), "--bridge-tray".into()], &cwd_s),
            SecondInstanceAction::WakeBridgeOnly
        );
        assert_eq!(
            classify_second_instance(
                &[
                    exe_s.clone(),
                    "--bridge-url".into(),
                    "alpha-mesh-opt://serve".into(),
                ],
                &cwd_s
            ),
            SecondInstanceAction::WakeBridgeOnly
        );
        assert_eq!(
            classify_second_instance(
                &[exe_s.clone(), "alpha-mesh-opt://serve".into()],
                &cwd_s
            ),
            SecondInstanceAction::WakeBridgeOnly
        );

        // Invalid protocol action falls back to harmless window focus
        assert_eq!(
            classify_second_instance(
                &[
                    exe_s,
                    "--bridge-url".into(),
                    "alpha-mesh-opt://exec".into(),
                ],
                &cwd_s
            ),
            SecondInstanceAction::ShowWindow { open_file: None }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_open_file_buffers_cold_start_and_emits_when_ready() {
        let mut slot = PendingOpenFile::new(Some("first.glb".into()));

        // Cold-start second instance before frontend calls get_capabilities: buffers latest path.
        assert_eq!(slot.queue_or_emit("second.glb".into()), None);
        assert_eq!(slot.mark_ready_and_take().as_deref(), Some("second.glb"));
        assert_eq!(slot.mark_ready_and_take(), None);

        // Warm-start second instance after frontend is ready: emits immediately without buffering.
        assert_eq!(
            slot.queue_or_emit("third.glb".into()).as_deref(),
            Some("third.glb")
        );
        assert_eq!(slot.mark_ready_and_take(), None);
    }

    #[test]
    fn validate_safe_open_media_path_blocks_executables_and_missing_files() {
        let dir = std::env::temp_dir().join(format!(
            "amo-open-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mp4 = dir.join("clip.mp4");
        let bat = dir.join("danger.bat");
        std::fs::write(&mp4, b"mp4").unwrap();
        std::fs::write(&bat, b"@echo hi").unwrap();

        assert!(validate_safe_open_media_path(mp4.to_str().unwrap()).is_ok());
        assert!(validate_safe_open_media_path(bat.to_str().unwrap()).is_err());
        assert!(validate_safe_open_media_path(dir.join("missing.mp4").to_str().unwrap()).is_err());
        #[cfg(windows)]
        {
            assert_eq!(
                clean_windows_path(std::path::Path::new(r"\\?\C:\My Clips\out.mp4")),
                r"C:\My Clips\out.mp4"
            );
            assert_eq!(
                clean_windows_path(std::path::Path::new(r"\\?\UNC\server\share\out.mp4")),
                r"\\server\share\out.mp4"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_update_job_active_matches_only_gui_update_slot() {
        let slot = JobSlot::default();
        assert!(!is_update_job_active(&slot));

        {
            let (_c, _g) = slot
                .acquire("j1", JobOwner::Gui, "optimize", "a.glb")
                .unwrap();
            assert!(!is_update_job_active(&slot));
        }
        {
            let (_c, _g) = slot
                .acquire("j2", JobOwner::Bridge, "update", "update")
                .unwrap();
            assert!(!is_update_job_active(&slot));
        }
        {
            let (_c, _g) = slot
                .acquire("j3", JobOwner::Gui, "update", "update")
                .unwrap();
            assert!(is_update_job_active(&slot));
        }
        assert!(!is_update_job_active(&slot));
    }

    #[test]
    fn get_web_profile_returns_core_profile_and_version() {
        let info = get_web_profile();
        assert_eq!(info.version, mesh_opt_core::types::WEB_PROFILE_VERSION);
        assert_eq!(info.profile, JobConfig::web_profile().to_profile());
    }

    #[test]
    fn optimize_request_missing_fields_fall_back_to_web_profile_never_false() {
        let req: OptimizeRequest =
            serde_json::from_str(r#"{"inputPath":"in.glb","outputPath":"out.glb"}"#).unwrap();
        assert_eq!(req.into_job_config(), JobConfig::web_profile());
    }

    #[test]
    fn optimize_request_respects_explicit_user_unlock() {
        let req: OptimizeRequest = serde_json::from_str(
            r#"{"inputPath":"in.glb","outputPath":"out.glb","useAutoLocks":false,"lockedMeshes":[2]}"#,
        )
        .unwrap();
        let cfg = req.into_job_config();
        assert!(!cfg.use_auto_locks);
        assert_eq!(cfg.locked_meshes, [2usize].into_iter().collect());
    }

    fn build_instanced_stage_glb() -> Vec<u8> {
        let mut bin = Vec::<u8>::new();
        let mut bvs = Vec::new();
        let mut accs = Vec::new();
        let mut push_raw = |raw: &[u8],
                            comp: u32,
                            ty: &str,
                            count: usize,
                            min_max: Option<([f32; 3], [f32; 3])>|
         -> usize {
            let off = bin.len();
            bin.extend_from_slice(raw);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let bv_idx = bvs.len();
            bvs.push(
                serde_json::json!({ "buffer": 0, "byteOffset": off, "byteLength": raw.len() }),
            );
            let acc_idx = accs.len();
            let mut acc = serde_json::json!({
                "bufferView": bv_idx,
                "componentType": comp,
                "count": count,
                "type": ty
            });
            if let Some((mn, mx)) = min_max {
                acc["min"] = serde_json::json!(mn);
                acc["max"] = serde_json::json!(mx);
            }
            accs.push(acc);
            acc_idx
        };

        type SphereMesh = (Vec<f32>, Vec<f32>, Vec<u32>, [f32; 3], [f32; 3]);
        let make_sphere = |lat: usize, lon: usize| -> SphereMesh {
                let mut pos = Vec::new();
                let mut nrm = Vec::new();
                let mut idx = Vec::new();
                let mut mn = [f32::INFINITY; 3];
                let mut mx = [f32::NEG_INFINITY; 3];
                for i in 0..=lat {
                    for j in 0..=lon {
                        let th = (i as f32 / lat as f32) * std::f32::consts::PI;
                        let ph = (j as f32 / lon as f32) * std::f32::consts::TAU;
                        let x = th.sin() * ph.cos();
                        let y = th.cos() + 1.0;
                        let z = th.sin() * ph.sin();
                        let p = [x, y, z];
                        for k in 0..3 {
                            mn[k] = mn[k].min(p[k]);
                            mx[k] = mx[k].max(p[k]);
                        }
                        pos.extend_from_slice(&p);
                        nrm.extend_from_slice(&[x, th.cos(), z]);
                    }
                }
                let stride = lon + 1;
                for i in 0..lat {
                    for j in 0..lon {
                        let a = (i * stride + j) as u32;
                        let b = a + 1;
                        let c = a + stride as u32;
                        let d = c + 1;
                        idx.extend_from_slice(&[a, b, d, a, d, c]);
                    }
                }
                (pos, nrm, idx, mn, mx)
            };

        let (p0, n0, i0, mn0, mx0) = make_sphere(10, 14);
        let (p1, n1, i1, mn1, mx1) = make_sphere(4, 6);
        let to_bytes_f32 =
            |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|f| f.to_le_bytes()).collect() };
        let to_bytes_u32 =
            |v: &[u32]| -> Vec<u8> { v.iter().flat_map(|u| u.to_le_bytes()).collect() };

        let chair_pos = push_raw(&to_bytes_f32(&p0), 5126, "VEC3", p0.len() / 3, Some((mn0, mx0)));
        let chair_nrm = push_raw(&to_bytes_f32(&n0), 5126, "VEC3", n0.len() / 3, None);
        let chair_idx = push_raw(&to_bytes_u32(&i0), 5125, "SCALAR", i0.len(), None);

        let prop_pos = push_raw(&to_bytes_f32(&p1), 5126, "VEC3", p1.len() / 3, Some((mn1, mx1)));
        let prop_nrm = push_raw(&to_bytes_f32(&n1), 5126, "VEC3", n1.len() / 3, None);
        let prop_idx = push_raw(&to_bytes_u32(&i1), 5125, "SCALAR", i1.len(), None);

        let mut nodes = Vec::new();
        for i in 0..6 {
            nodes.push(serde_json::json!({
                "name": format!("Chair_{i}"),
                "mesh": 0,
                "translation": [i as f32 * 2.0, 0.0, 0.0]
            }));
        }
        nodes.push(serde_json::json!({ "name": "PropA", "mesh": 1, "translation": [0.0, 0.0, 4.0] }));
        nodes.push(serde_json::json!({ "name": "PropB", "mesh": 1, "translation": [3.0, 0.0, 4.0] }));

        let doc = serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": (0..nodes.len()).collect::<Vec<_>>() }],
            "nodes": nodes,
            "meshes": [
                {
                    "name": "ChairProto",
                    "primitives": [{ "attributes": { "POSITION": chair_pos, "NORMAL": chair_nrm }, "indices": chair_idx, "material": 0 }]
                },
                {
                    "name": "PropProto",
                    "primitives": [{ "attributes": { "POSITION": prop_pos, "NORMAL": prop_nrm }, "indices": prop_idx, "material": 1 }]
                }
            ],
            "materials": [
                { "name": "ChairMat", "pbrMetallicRoughness": { "baseColorFactor": [0.8, 0.3, 0.2, 1.0] } },
                { "name": "PropMat", "pbrMetallicRoughness": { "baseColorFactor": [0.4, 0.6, 0.8, 1.0] } }
            ],
            "accessors": accs,
            "bufferViews": bvs,
            "buffers": [{ "byteLength": bin.len() }]
        });
        let mut json_bytes = serde_json::to_vec(&doc).unwrap();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&0x46546C67u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x4E4F534Au32.to_le_bytes());
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x004E4942u32.to_le_bytes());
        out.extend_from_slice(&bin);
        out
    }

    #[test]
    fn bug_10_app_dto_and_bridge_produce_identical_config_and_glb() {
        let dir = std::env::temp_dir().join(format!(
            "amo-bug10-app-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let in_path = dir.join("stage.glb");
        let out_app = dir.join("out_app.glb");
        let out_bridge = dir.join("out_bridge.glb");
        std::fs::write(&in_path, build_instanced_stage_glb()).unwrap();

        let wp = get_web_profile().profile;
        let app_json = serde_json::json!({
            "inputPath": in_path.to_string_lossy(),
            "outputPath": out_app.to_string_lossy(),
            "ratio": wp.ratio,
            "maxTexSize": wp.max_tex_size,
            "webpQuality": wp.webp_quality,
            "stripTextures": wp.strip_textures,
            "mergeStaticByMaterial": wp.merge_static_by_material,
            "preserveInstances": wp.preserve_instances,
            "instanceMinCount": wp.instance_min_count,
            "fitWebBudget": wp.fit_web_budget,
            "exportCompat": wp.export_compat,
            "lockedMeshes": [],
            "useAutoLocks": wp.use_auto_locks,
            "memoryLimitMb": 2048
        });
        let app_req: OptimizeRequest = serde_json::from_value(app_json).unwrap();
        let cfg_app = app_req.into_job_config();

        let bridge_dto: mesh_opt_core::bridge::BridgeMeshOptions =
            serde_json::from_str(r#"{"kind":"stage"}"#).unwrap();
        let cfg_bridge = bridge_dto.into_job_config(2048).unwrap();

        assert_eq!(cfg_app, cfg_bridge);
        assert_eq!(cfg_app, JobConfig::web_profile());

        let cancel = mesh_opt_core::types::CancelToken::new();
        let rep_app = optimize_file(&in_path, &out_app, &cfg_app, &cancel, |_| {}).unwrap();
        let rep_bridge = optimize_file(&in_path, &out_bridge, &cfg_bridge, &cancel, |_| {}).unwrap();

        assert!(rep_app.preserved_instances);
        assert_eq!(rep_app.profile_version, mesh_opt_core::types::WEB_PROFILE_VERSION);
        assert_eq!(rep_app.effective_config, rep_bridge.effective_config);
        assert_eq!(std::fs::read(&out_app).unwrap(), std::fs::read(&out_bridge).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

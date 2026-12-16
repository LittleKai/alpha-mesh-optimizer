use mesh_opt_core::bridge::{
    is_bridge_alive_sync, spawn_bridge, BridgeConfig, BridgeHandle, BridgeStatusSnapshot,
    DEFAULT_BRIDGE_PORT,
};
use mesh_opt_core::pipeline::{analyze_file_with_password, optimize_file};
use mesh_opt_core::protocol::{
    get_protocol_status, parse_bridge_url, read_running_gui_pid, register_protocol_handler,
    remove_gui_pid, request_gui_bridge_wake, take_gui_bridge_wake, write_gui_pid, ProtocolStatus,
};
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
use std::time::Duration;
use tauri::ipc::Channel;
use tauri::{Manager, State};

mod updater;

pub struct AppState {
    pub job_slot: JobSlot,
    pub bridge_handle: Arc<Mutex<Option<BridgeHandle>>>,
    pub initial_file: Option<String>,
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
fn default_instance_min_count_ipc() -> usize {
    mesh_opt_core::types::DEFAULT_INSTANCE_MIN_COUNT
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizeRequest {
    pub input_path: String,
    pub output_path: String,
    pub ratio: f32,
    pub target_error: f32,
    pub max_tex_size: u32,
    pub webp_quality: f32,
    pub strip_textures: bool,
    #[serde(default)]
    pub merge_static_by_material: bool,
    #[serde(default)]
    pub preserve_instances: bool,
    #[serde(default = "default_instance_min_count_ipc")]
    pub instance_min_count: usize,
    #[serde(default = "default_true_ipc")]
    pub fit_web_budget: bool,
    #[serde(default)]
    pub export_compat: mesh_opt_core::types::ExportCompatMode,
    pub locked_meshes: Vec<usize>,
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
            .field("locked_meshes", &self.locked_meshes)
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
fn get_capabilities(state: State<'_, AppState>) -> Capabilities {
    let cpu_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    Capabilities {
        version: mesh_opt_core::core_version(),
        supported_extensions: vec![".glb", ".gltf", ".fbx", ".obj", ".ledstudio"],
        supported_video_extensions: vec![".mp4", ".mov", ".webm", ".mkv", ".m4v", ".avi"],
        cpu_threads,
        initial_file: state.initial_file.clone(),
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
    let mem_bytes = req
        .memory_limit_mb
        .unwrap_or(2048)
        .saturating_mul(1024 * 1024);

    let cfg = JobConfig {
        ratio: req.ratio,
        target_error: req.target_error,
        max_tex_size: req.max_tex_size,
        webp_quality: req.webp_quality,
        strip_textures: req.strip_textures,
        use_auto_locks: false, // UI passes explicit final lock set
        merge_static_by_material: req.merge_static_by_material,
        preserve_instances: req.preserve_instances,
        instance_min_count: req.instance_min_count.max(2),
        fit_web_budget: req.fit_web_budget,
        export_compat: req.export_compat,
        locked_meshes: req.locked_meshes.into_iter().collect::<HashSet<_>>(),
        memory_limit_bytes: mem_bytes,
        password: req.password,
        optimize_characters: req.optimize_characters,
        optimize_videos: req.optimize_videos,
        video_config: req.video_config,
    };

    let in_path = PathBuf::from(req.input_path);
    let out_path = PathBuf::from(req.output_path);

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

#[tauri::command]
async fn check_update() -> Result<updater::UpdateInfo, String> {
    tauri::async_runtime::spawn_blocking(updater::check)
        .await
        .map_err(|e| format!("Worker task panicked: {e}"))?
}

#[tauri::command]
async fn install_update(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    #[cfg(windows)]
    {
        let (_cancel, _job_guard) = acquire_gui_slot(&state.job_slot, "update", "update")?;
        if let Ok(mut guard) = state.bridge_handle.lock() {
            if let Some(handle) = guard.take() {
                handle.stop();
            }
        }
        tauri::async_runtime::spawn_blocking(updater::download_and_stage)
            .await
            .map_err(|e| format!("Worker task panicked: {e}"))??;
        remove_gui_pid();
        app.exit(0);
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (&app, &state);
        tauri::async_runtime::spawn_blocking(updater::open_release_page)
            .await
            .map_err(|e| format!("Worker task panicked: {e}"))?
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (&app, &state);
        Err("Update install is only supported on Windows and macOS.".into())
    }
}

fn parse_startup_args() -> (Option<String>, bool) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut initial_file = None;
    let mut bridge_url = None;
    let mut i = 0;
    while i < args.len() {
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
        if initial_file.is_none() && PathBuf::from(&args[i]).is_file() {
            initial_file = Some(args[i].clone());
        }
        i += 1;
    }
    let started_by_bridge_url = bridge_url
        .as_deref()
        .is_some_and(|raw| parse_bridge_url(raw).is_ok());
    (initial_file, started_by_bridge_url)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let (initial_file, started_by_bridge_url) = parse_startup_args();

    // Prevent duplicate GUI window when woken via alpha-mesh-opt://serve
    if started_by_bridge_url {
        if is_bridge_alive_sync(DEFAULT_BRIDGE_PORT) {
            return;
        }
        if read_running_gui_pid().is_some() && request_gui_bridge_wake().is_ok() {
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(200));
                if is_bridge_alive_sync(DEFAULT_BRIDGE_PORT) {
                    return;
                }
            }
            // Wake consumed => live GUI is still binding its bridge: don't open a second window.
            // Still pending => stale gui.pid (crash + PID reuse): drop it and launch normally.
            if !take_gui_bridge_wake() {
                return;
            }
        }
    }

    // Best-effort refresh Windows HKCU alpha-mesh-opt:// handler path (no Admin required)
    #[cfg(windows)]
    if let Some(exe) = current_exe_opt() {
        let _ = register_protocol_handler(&exe);
    }

    // A wake left over from a crashed instance must not auto-start the bridge here.
    // Clear it before publishing our PID so a real wake aimed at us is never swallowed.
    let _ = take_gui_bridge_wake();
    let _ = write_gui_pid();
    let job_slot = JobSlot::new();
    let bridge_handle: Arc<Mutex<Option<BridgeHandle>>> = Arc::new(Mutex::new(None));

    let wake_handle = Arc::clone(&bridge_handle);
    let wake_slot = job_slot.clone();
    let auto_start_bridge = started_by_bridge_url;

    let app_state = AppState {
        job_slot,
        bridge_handle,
        initial_file,
        started_by_bridge_url,
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .setup(move |_app| {
            // Auto-start Web Bridge if woken via alpha-mesh-opt://serve
            if auto_start_bridge {
                let h = Arc::clone(&wake_handle);
                let s = wake_slot.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = start_bridge_internal(&h, &s, None).await;
                });
            }
            // Lightweight watcher to wake Web Bridge in this existing instance if protocol is triggered while Bridge is OFF
            let wh = Arc::clone(&wake_handle);
            let ws = wake_slot.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_millis(300));
                if take_gui_bridge_wake() {
                    let h = Arc::clone(&wh);
                    let s = ws.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = start_bridge_internal(&h, &s, None).await;
                    });
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_capabilities,
            get_bridge_status,
            start_web_bridge,
            stop_web_bridge,
            cancel_bridge_job,
            register_bridge_protocol,
            get_ffmpeg_status,
            analyze_stage,
            optimize_stage,
            analyze_video,
            optimize_video,
            cancel_optimization,
            check_update,
            install_update
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                let st = app_handle.state::<AppState>();
                if let Ok(mut guard) = st.bridge_handle.lock() {
                    if let Some(handle) = guard.take() {
                        handle.stop();
                    }
                }
                remove_gui_pid();
            }
        });
}

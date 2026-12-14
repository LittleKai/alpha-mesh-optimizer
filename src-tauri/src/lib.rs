use mesh_opt_core::pipeline::{analyze_file_with_password, optimize_file};
use mesh_opt_core::types::{
    AnalysisReport, CancelToken, JobConfig, OptimizationReport, ProgressEvent,
};
use mesh_opt_core::video::{
    analyze_video_file, detect_ffmpeg, optimize_video_file, FfmpegStatus, VideoAnalysisReport,
    VideoCodec, VideoJobConfig, VideoOptimizationReport,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::Channel;
use tauri::State;

mod updater;

pub struct AppState {
    pub active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    pub initial_file: Option<String>,
}

struct ActiveJobGuard {
    slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            *guard = None;
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub version: &'static str,
    pub supported_extensions: Vec<&'static str>,
    pub supported_video_extensions: Vec<&'static str>,
    pub cpu_threads: usize,
    pub initial_file: Option<String>,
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

fn acquire_job_slot(
    slot: &Arc<Mutex<Option<Arc<AtomicBool>>>>,
) -> Result<(CancelToken, ActiveJobGuard), String> {
    let mut guard = slot
        .lock()
        .map_err(|_| "Internal job lock poisoned.".to_string())?;
    if guard.is_some() {
        return Err("Another analysis or optimization job is already running.".to_string());
    }
    let cancel = CancelToken::new();
    *guard = Some(cancel.arc());
    Ok((
        cancel,
        ActiveJobGuard {
            slot: Arc::clone(slot),
        },
    ))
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
    let (cancel, _job_guard) = acquire_job_slot(&state.active_cancel)?;
    let mem_bytes = mem_limit_mb.unwrap_or(2048).saturating_mul(1024 * 1024);

    let res = tauri::async_runtime::spawn_blocking(move || {
        analyze_file_with_password(&PathBuf::from(path), mem_bytes, password.as_deref(), &cancel)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Worker task panicked: {e}"))?;

    res
}

#[tauri::command]
async fn optimize_stage(
    req: OptimizeRequest,
    on_progress: Channel<ProgressEvent>,
    state: State<'_, AppState>,
) -> Result<OptimizationReport, String> {
    let (cancel, _job_guard) = acquire_job_slot(&state.active_cancel)?;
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

    let res = tauri::async_runtime::spawn_blocking(move || {
        optimize_file(&in_path, &out_path, &cfg, &cancel, |ev| {
            let _ = on_progress.send(ev);
        })
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Worker task panicked: {e}"))?;

    res
}

#[tauri::command]
async fn analyze_video(
    path: String,
    ffmpeg_dir: Option<String>,
    state: State<'_, AppState>,
) -> Result<VideoAnalysisReport, String> {
    let (cancel, _job_guard) = acquire_job_slot(&state.active_cancel)?;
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
    let (cancel, _job_guard) = acquire_job_slot(&state.active_cancel)?;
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
    if let Ok(guard) = state.active_cancel.lock() {
        if let Some(flag) = guard.as_ref() {
            flag.store(true, Ordering::SeqCst);
            return true;
        }
    }
    false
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
        // Hold the job slot so no optimization starts while the update is staged.
        let (_cancel, _job_guard) = acquire_job_slot(&state.active_cancel)?;
        tauri::async_runtime::spawn_blocking(updater::download_and_stage)
            .await
            .map_err(|e| format!("Worker task panicked: {e}"))??;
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

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let initial_file = std::env::args()
        .nth(1)
        .filter(|p| PathBuf::from(p).is_file());

    let app_state = AppState {
        active_cancel: Arc::new(Mutex::new(None)),
        initial_file,
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            get_capabilities,
            get_ffmpeg_status,
            analyze_stage,
            optimize_stage,
            analyze_video,
            optimize_video,
            cancel_optimization,
            check_update,
            install_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

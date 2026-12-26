//! Local Loopback HTTP/1.1 + SSE Bridge (`127.0.0.1:47821`) shared between `mesh-opt-cli serve`
//! and `alpha-mesh-optimizer` Tauri Desktop GUI.
//!
//! Security guarantees:
//! - Strictly binds `127.0.0.1` only (never `0.0.0.0`).
//! - Validates `Host` (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`) on EVERY route.
//! - Validates `Origin` on EVERY route; `Origin: null` is REJECTED by default (only allowed for
//!   dev `file://` when both `--allow-null-origin` AND `--token` are explicitly set).
//! - Default Origin allowlist pins exact owned domains (`https://giaiphapsangtao.com`,
//!   `https://www.giaiphapsangtao.com`) + loopback only (never wildcard Vercel previews).
//! - Requires `X-Alpha-Opt-Client: lumistage` on all `POST`/`DELETE` routes (forces CORS preflight).
//! - Deserializes request config strictly into `#[serde(deny_unknown_fields)]` DTOs — never
//!   accepts `ffmpeg_dir`, `memory_limit_bytes`, `video_config`, or filesystem paths from HTTP.

use crate::pipeline::optimize_file;
use crate::protocol::{bridge_root_dir, get_protocol_status, PROTOCOL_SCHEME};
use crate::types::{
    ActiveJobInfo, CancelToken, ExportCompatMode, JobConfig, JobOwner, JobSlot, OptError,
    ProgressEvent,
};
use crate::video::{detect_ffmpeg, optimize_video_file, VideoCodec, VideoJobConfig};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;

pub const DEFAULT_BRIDGE_PORT: u16 = 47821;
pub const DEFAULT_MAX_UPLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GiB
pub const DEFAULT_MIN_FREE_DISK_MARGIN_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB
pub const DEFAULT_JOB_TTL_SECS: u64 = 300; // 5 min
pub const BRIDGE_CLIENT_HEADER: &str = "x-alpha-opt-client";
pub const BRIDGE_CLIENT_VALUE: &str = "lumistage";
pub const BRIDGE_TOKEN_HEADER: &str = "x-alpha-opt-token";
pub const BRIDGE_FILENAME_HEADER: &str = "x-alpha-opt-filename";
pub const BRIDGE_CONFIG_HEADER: &str = "x-alpha-opt-config";

const ALLOWED_MESH_EXTS: &[&str] = &["glb", "gltf", "fbx", "obj"];
const ALLOWED_VIDEO_EXTS: &[&str] = &[
    "mp4", "mov", "webm", "mkv", "m4v", "avi", "ogv", "ts", "m2ts", "flv", "wmv",
];
const MAX_CONFIG_HEADER_BYTES: usize = 8192;
const OUTPUT_STREAM_CHUNK_BYTES: usize = 64 * 1024;

type RespBody = BoxBody<Bytes, std::io::Error>;

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub port: u16,
    pub token: Option<String>,
    pub allow_null_origin: bool,
    pub extra_origins: Vec<String>,
    pub default_mem_limit_mb: usize,
    pub ffmpeg_dir: Option<String>,
    pub max_upload_bytes: u64,
    pub min_free_disk_margin_bytes: u64,
    pub job_ttl_secs: u64,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_BRIDGE_PORT,
            token: None,
            allow_null_origin: false,
            extra_origins: Vec::new(),
            default_mem_limit_mb: 2048,
            ffmpeg_dir: None,
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            min_free_disk_margin_bytes: DEFAULT_MIN_FREE_DISK_MARGIN_BYTES,
            job_ttl_secs: DEFAULT_JOB_TTL_SECS,
        }
    }
}

impl BridgeConfig {
    pub fn validate(&self) -> Result<(), OptError> {
        if self.allow_null_origin && self.token.as_deref().unwrap_or("").trim().is_empty() {
            return Err(OptError::Bridge(
                "--allow-null-origin requires an explicit non-empty --token (dev-only safeguard)."
                    .into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeStatusSnapshot {
    pub running: bool,
    pub port: u16,
    pub active_job: Option<ActiveJobInfo>,
    pub completed_jobs: u64,
    pub protocol_supported: bool,
    pub protocol_registered: bool,
    pub ffmpeg_available: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BridgeMeshOptions {
    pub ratio: Option<f32>,
    pub target_error: Option<f32>,
    pub max_tex_size: Option<u32>,
    pub webp_quality: Option<f32>,
    pub strip_textures: Option<bool>,
    pub use_auto_locks: Option<bool>,
    pub merge_static_by_material: Option<bool>,
    pub preserve_instances: Option<bool>,
    pub instance_min_count: Option<usize>,
    pub fit_web_budget: Option<bool>,
    pub export_compat: Option<ExportCompatMode>,
    pub shape_first: Option<bool>,
    pub drop_meshes: Option<Vec<usize>>,
    pub kind: Option<String>,
}

impl BridgeMeshOptions {
    pub fn into_job_config(self, mem_limit_mb: usize) -> Result<JobConfig, String> {
        if let Some(ref k) = self.kind {
            if k != "stage" && k != "prop" {
                return Err(format!("Invalid mesh kind '{k}' (expected 'stage' or 'prop')."));
            }
        }
        let mut cfg = JobConfig::web_profile();
        if let Some(v) = self.ratio {
            // Live pre-v3 Web clients send the full legacy defaults including `targetError` and
            // `ratio: 0.5`. Under v3 `ratio` scales the Web budget, so forwarding `0.5` would halve
            // their budget. New Web clients send overrides only and never send `targetError`.
            let is_legacy_default_ratio =
                self.target_error.is_some() && (v - 0.5).abs() <= 1e-6;
            cfg.ratio = if is_legacy_default_ratio { 1.0 } else { v };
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
            cfg.instance_min_count = v;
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
        if let Some(v) = self.drop_meshes {
            cfg.drop_meshes = v.into_iter().collect();
        }
        cfg.ratio = cfg.ratio.clamp(0.05, 1.0);
        cfg.target_error = cfg.target_error.clamp(0.001, 0.25);
        cfg.max_tex_size = cfg.max_tex_size.min(4096);
        cfg.webp_quality = cfg.webp_quality.clamp(0.1, 1.0);
        cfg.instance_min_count = cfg.instance_min_count.clamp(2, 100);
        cfg.memory_limit_bytes = mem_limit_mb.max(256).saturating_mul(1024 * 1024);
        Ok(cfg)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BridgeVideoOptions {
    pub max_height: Option<u32>,
    pub max_fps: Option<u32>,
    pub crf: Option<u8>,
    pub codec: Option<VideoCodec>,
    pub strip_audio: Option<bool>,
    pub audio_kbps: Option<u32>,
    pub target_size_mb: Option<f64>,
    pub hw_accel: Option<bool>,
}

impl Default for BridgeVideoOptions {
    fn default() -> Self {
        Self {
            max_height: Some(1080),
            max_fps: Some(30),
            crf: Some(24),
            codec: Some(VideoCodec::H264),
            strip_audio: Some(false),
            audio_kbps: Some(128),
            target_size_mb: None,
            hw_accel: Some(true),
        }
    }
}

impl BridgeVideoOptions {
    pub fn into_video_config(self, server_ffmpeg_dir: Option<String>) -> VideoJobConfig {
        let max_height = match self.max_height.unwrap_or(1080) {
            0 => 0,
            h => h.clamp(360, 2160),
        };
        let max_fps = match self.max_fps.unwrap_or(30) {
            0 => 0,
            f => f.clamp(15, 60),
        };
        let target_size_mb = self
            .target_size_mb
            .filter(|v| v.is_finite() && *v >= 1.0)
            .map(|v| v.clamp(1.0, 2000.0));
        VideoJobConfig {
            max_height,
            max_fps,
            crf: self.crf.unwrap_or(24).clamp(18, 38),
            codec: self.codec.unwrap_or(VideoCodec::H264),
            strip_audio: self.strip_audio.unwrap_or(false),
            audio_kbps: self.audio_kbps.unwrap_or(128).clamp(48, 320),
            target_size_mb,
            hw_accel: self.hw_accel.unwrap_or(true),
            ffmpeg_dir: server_ffmpeg_dir,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeJobSummary {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub phase: String,
    pub done: usize,
    pub total: usize,
    pub percent: u8,
    pub message: String,
    pub input_filename: String,
    pub input_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct BridgeJobRecord {
    summary: BridgeJobSummary,
    job_dir: PathBuf,
    output_path: Option<PathBuf>,
    finished_at: Option<Instant>,
    events: broadcast::Sender<BridgeJobSummary>,
}

struct BridgeState {
    cfg: BridgeConfig,
    bound_port: u16,
    slot: JobSlot,
    jobs: Mutex<HashMap<String, BridgeJobRecord>>,
    completed_count: Mutex<u64>,
    ffmpeg_available: bool,
    /// Set on stop: kept-alive connections outlive the accept loop, so they must refuse new work.
    stopped: AtomicBool,
}

impl BridgeState {
    fn new(cfg: BridgeConfig, bound_port: u16, slot: JobSlot) -> Self {
        let ffmpeg_available = detect_ffmpeg(cfg.ffmpeg_dir.as_deref()).ffmpeg_path.is_some();
        Self {
            cfg,
            bound_port,
            slot,
            jobs: Mutex::new(HashMap::new()),
            completed_count: Mutex::new(0),
            ffmpeg_available,
            stopped: AtomicBool::new(false),
        }
    }

    /// Refuse further requests and cancel the in-flight bridge job (GUI jobs are untouched).
    fn shut_down(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.slot.cancel_by_owner(JobOwner::Bridge);
    }

    fn snapshot(&self, running: bool, expected_exe: Option<&Path>) -> BridgeStatusSnapshot {
        let proto = get_protocol_status(expected_exe);
        let completed_jobs = self.completed_count.lock().map(|g| *g).unwrap_or(0);
        BridgeStatusSnapshot {
            running,
            port: self.bound_port,
            active_job: self.slot.snapshot(),
            completed_jobs,
            protocol_supported: proto.supported,
            protocol_registered: proto.registered,
            ffmpeg_available: self.ffmpeg_available,
        }
    }

    fn evict_other_completed_jobs(&self, keep_id: &str) {
        let dirs_to_remove: Vec<PathBuf> = {
            let Ok(mut map) = self.jobs.lock() else {
                return;
            };
            let stale_ids: Vec<String> = map
                .iter()
                .filter(|(id, rec)| id.as_str() != keep_id && rec.finished_at.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            let mut dirs = Vec::new();
            for id in stale_ids {
                if let Some(rec) = map.remove(&id) {
                    dirs.push(rec.job_dir);
                }
            }
            dirs
        };
        for dir in dirs_to_remove {
            let _ = fs::remove_dir_all(dir);
        }
    }

    fn reap_expired_jobs(&self) {
        let ttl = Duration::from_secs(self.cfg.job_ttl_secs.max(30));
        let now = Instant::now();
        let dirs_to_remove: Vec<PathBuf> = {
            let Ok(mut map) = self.jobs.lock() else {
                return;
            };
            let expired: Vec<String> = map
                .iter()
                .filter(|(_, rec)| {
                    rec.finished_at
                        .is_some_and(|t| now.saturating_duration_since(t) >= ttl)
                })
                .map(|(id, _)| id.clone())
                .collect();
            let mut dirs = Vec::new();
            for id in expired {
                if let Some(rec) = map.remove(&id) {
                    dirs.push(rec.job_dir);
                }
            }
            dirs
        };
        for dir in dirs_to_remove {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Handle returned by [`bind_and_prepare`] / [`spawn_on_current_runtime`] to query status or stop.
pub struct BridgeHandle {
    pub addr: SocketAddr,
    state: Arc<BridgeState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl BridgeHandle {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn status(&self, expected_exe: Option<&Path>) -> BridgeStatusSnapshot {
        self.state.snapshot(true, expected_exe)
    }

    pub fn stop(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        // Best-effort cleanup of completed job temp dirs on explicit stop
        self.state.evict_other_completed_jobs("");
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.state.shut_down();
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Bind `127.0.0.1:<port>` on the current Tokio runtime and spawn the HTTP/1.1 server loop.
/// Works seamlessly on both `tauri::async_runtime` and `mesh-opt-cli`'s Tokio runtime.
pub async fn spawn_bridge(cfg: BridgeConfig, slot: JobSlot) -> Result<BridgeHandle, OptError> {
    cfg.validate()?;
    sweep_stale_temp_dirs();
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), cfg.port);
    let listener = TcpListener::bind(bind_addr).await.map_err(|e| {
        OptError::Bridge(format!(
            "Failed to bind Local Bridge on 127.0.0.1:{}: {e}",
            cfg.port
        ))
    })?;
    let local_addr = listener.local_addr()?;
    let state = Arc::new(BridgeState::new(cfg, local_addr.port(), slot));
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    let serve_state = Arc::clone(&state);
    tokio::spawn(async move {
        run_accept_loop(listener, serve_state, shutdown_rx).await;
    });

    Ok(BridgeHandle {
        addr: local_addr,
        state,
        shutdown_tx: Some(shutdown_tx),
    })
}

/// Pure async server entry point for callers that manage their own shutdown future.
pub async fn serve(
    cfg: BridgeConfig,
    slot: JobSlot,
    shutdown: oneshot::Receiver<()>,
) -> Result<(), OptError> {
    cfg.validate()?;
    sweep_stale_temp_dirs();
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), cfg.port);
    let listener = TcpListener::bind(bind_addr).await.map_err(|e| {
        OptError::Bridge(format!(
            "Failed to bind Local Bridge on 127.0.0.1:{}: {e}",
            cfg.port
        ))
    })?;
    let local_addr = listener.local_addr()?;
    let state = Arc::new(BridgeState::new(cfg, local_addr.port(), slot));
    run_accept_loop(listener, state, shutdown).await;
    Ok(())
}

async fn run_accept_loop(
    listener: TcpListener,
    state: Arc<BridgeState>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let reaper_state = Arc::clone(&state);
    let reaper = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            reaper_state.reap_expired_jobs();
        }
    });

    loop {
        let next = std::future::poll_fn(|cx| {
            if Pin::new(&mut shutdown).poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            match listener.poll_accept(cx) {
                Poll::Ready(res) => Poll::Ready(Some(res)),
                Poll::Pending => Poll::Pending,
            }
        })
        .await;

        let Some(accepted) = next else {
            break;
        };
        let Ok((stream, _peer)) = accepted else {
            continue;
        };
        let conn_state = Arc::clone(&state);
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req| {
                let req_state = Arc::clone(&conn_state);
                async move {
                    Ok::<Response<RespBody>, std::convert::Infallible>(
                        handle_request(req, req_state).await,
                    )
                }
            });
            let _ = http1::Builder::new()
                .keep_alive(true)
                .serve_connection(io, svc)
                .await;
        });
    }
    reaper.abort();
    state.shut_down();
    state.evict_other_completed_jobs("");
}

/// Fast synchronous probe used during startup to detect whether a bridge is already listening.
pub fn is_bridge_alive_sync(port: u16) -> bool {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    let req = format!(
        "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 512];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => {
            let text = String::from_utf8_lossy(&buf[..n]);
            text.contains("200 OK") && text.contains("alpha-mesh-optimizer")
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Security validation helpers (B1, B2, M3)
// ---------------------------------------------------------------------------

pub fn validate_host_header(host: Option<&str>, bound_port: u16) -> bool {
    let Some(raw) = host else {
        return false;
    };
    let h = raw.trim().to_ascii_lowercase();
    let expected_v4 = format!("127.0.0.1:{bound_port}");
    let expected_lh = format!("localhost:{bound_port}");
    let expected_v6 = format!("[::1]:{bound_port}");
    h == expected_v4 || h == expected_lh || h == expected_v6
}

pub fn is_allowed_origin(
    origin: &str,
    allow_null_with_token: bool,
    extra_origins: &[String],
) -> bool {
    let raw = origin.trim();
    if raw.is_empty() {
        return false;
    }
    if raw.eq_ignore_ascii_case("null") {
        return allow_null_with_token;
    }
    let lower = raw.to_ascii_lowercase();
    if lower == "https://giaiphapsangtao.com" || lower == "https://www.giaiphapsangtao.com" {
        return true;
    }
    if is_loopback_origin(&lower) {
        return true;
    }
    for extra in extra_origins {
        let clean = extra.trim().trim_end_matches('/').to_ascii_lowercase();
        if !clean.is_empty() && lower == clean {
            return true;
        }
    }
    false
}

fn is_loopback_origin(lower: &str) -> bool {
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    if rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return false;
    }
    if let Some(port_part) = rest.strip_prefix("[::1]") {
        return port_part.is_empty() || is_valid_colon_port(port_part);
    }
    let (host, port_part) = match rest.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    if host != "localhost" && host != "127.0.0.1" {
        return false;
    }
    match port_part {
        None => true,
        Some(p) => !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n > 0),
    }
}

fn is_valid_colon_port(port_part: &str) -> bool {
    let Some(p) = port_part.strip_prefix(':') else {
        return false;
    };
    !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n > 0)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn sanitize_filename_and_ext(
    raw: Option<&str>,
    allowed_exts: &[&str],
) -> Result<(String, String), String> {
    let decoded = percent_decode_utf8(raw.unwrap_or(""));
    let base = decoded
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\'' | '<' | '>' | '|' | '*' | '?' | ':'))
        .collect::<String>();
    let clean = base.trim().trim_matches('.');
    if clean.is_empty() || clean.len() > 200 {
        return Err("Missing or invalid X-Alpha-Opt-Filename header.".into());
    }
    let ext = Path::new(clean)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !allowed_exts.iter().any(|allowed| *allowed == ext) {
        return Err(format!(
            "Unsupported file extension '.{ext}' for this endpoint (allowed: {}).",
            allowed_exts.join(", ")
        ));
    }
    Ok((clean.to_string(), ext))
}

// ---------------------------------------------------------------------------
// Free disk space check (zero external crates) & RAII TempDirGuard
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available_to_caller: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut avail: u64 = 0;
    let mut total: u64 = 0;
    let mut free: u64 = 0;
    // SAFETY: Valid NUL-terminated UTF-16 path and valid stack pointers.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok != 0 {
        Some(avail)
    } else {
        None
    }
}

#[cfg(unix)]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: Valid NUL-terminated path and zeroed statvfs struct.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0 {
        #[allow(clippy::unnecessary_cast)]
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    } else {
        None
    }
}

#[cfg(not(any(windows, unix)))]
fn available_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

struct TempDirGuard {
    dir: Option<PathBuf>,
}

impl TempDirGuard {
    fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn disarm(&mut self) -> PathBuf {
        self.dir.take().unwrap_or_default()
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn sweep_stale_temp_dirs() {
    let root = bridge_root_dir();
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(3600))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t < cutoff)
            .unwrap_or(true);
        if stale {
            let _ = fs::remove_dir_all(path);
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming Body helper (zero futures crate dependency)
// ---------------------------------------------------------------------------

struct ReceiverBody {
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
}

impl Body for ReceiverBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.rx.poll_recv(cx)
    }
}

fn empty_body() -> RespBody {
    Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed()
}

fn json_body(value: &impl Serialize) -> RespBody {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed()
}

fn attach_cors_headers(resp: &mut Response<RespBody>, allowed_origin: Option<&str>) {
    let headers = resp.headers_mut();
    headers.insert("vary", HeaderValue::from_static("Origin"));
    headers.insert(
        "cache-control",
        HeaderValue::from_static("no-store, no-cache"),
    );
    if let Some(origin) = allowed_origin {
        if let Ok(val) = HeaderValue::from_str(origin) {
            headers.insert("access-control-allow-origin", val);
            headers.insert(
                "access-control-allow-private-network",
                HeaderValue::from_static("true"),
            );
            headers.insert(
                "access-control-expose-headers",
                HeaderValue::from_static("X-Alpha-Opt-Filename, Content-Length, Content-Type"),
            );
        }
    }
}

fn make_json_response(
    status: StatusCode,
    payload: &impl Serialize,
    allowed_origin: Option<&str>,
) -> Response<RespBody> {
    let mut resp = Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8")
        .body(json_body(payload))
        .unwrap();
    attach_cors_headers(&mut resp, allowed_origin);
    resp
}

fn make_error(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
    allowed_origin: Option<&str>,
) -> Response<RespBody> {
    let payload = serde_json::json!({
        "ok": false,
        "code": code,
        "error": message.into(),
    });
    make_json_response(status, &payload, allowed_origin)
}

// ---------------------------------------------------------------------------
// Request router
// ---------------------------------------------------------------------------

async fn handle_request(req: Request<Incoming>, state: Arc<BridgeState>) -> Response<RespBody> {
    // 0. Stopped bridge: refuse work on kept-alive connections and make hyper close them
    if state.stopped.load(Ordering::SeqCst) {
        let mut resp = make_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "BRIDGE_STOPPED",
            "Local Bridge has been stopped.",
            None,
        );
        resp.headers_mut()
            .insert("connection", HeaderValue::from_static("close"));
        return resp;
    }

    // 1. Validate Host header on EVERY route (anti DNS-rebinding)
    let host = header_str(req.headers(), "host");
    if !validate_host_header(host, state.bound_port) {
        return make_error(
            StatusCode::FORBIDDEN,
            "FORBIDDEN_HOST",
            "Host header must be loopback (127.0.0.1 / localhost / [::1]).",
            None,
        );
    }

    // 2. Validate Origin header on EVERY route when present
    let origin_opt = header_str(req.headers(), "origin").map(str::to_string);
    let allow_null_with_token =
        state.cfg.allow_null_origin && state.cfg.token.as_deref().is_some_and(|t| !t.is_empty());
    let matched_origin: Option<String> = match origin_opt.as_deref() {
        Some(origin) => {
            if !is_allowed_origin(origin, allow_null_with_token, &state.cfg.extra_origins) {
                return make_error(
                    StatusCode::FORBIDDEN,
                    "FORBIDDEN_ORIGIN",
                    "Origin is not in the ALPHA Mesh Optimizer Bridge allowlist.",
                    None,
                );
            }
            Some(origin.to_string())
        }
        None => None,
    };
    let origin_ref = matched_origin.as_deref();

    // 3. CORS + Private Network Access preflight
    if req.method() == Method::OPTIONS {
        if origin_ref.is_none() {
            return make_error(
                StatusCode::FORBIDDEN,
                "MISSING_ORIGIN",
                "CORS preflight requires an allowed Origin header.",
                None,
            );
        }
        let mut resp = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("access-control-allow-methods", "GET, POST, DELETE, OPTIONS")
            .header(
                "access-control-allow-headers",
                "Content-Type, X-Alpha-Opt-Client, X-Alpha-Opt-Token, X-Alpha-Opt-Filename, X-Alpha-Opt-Config",
            )
            .header("access-control-max-age", "600")
            .body(empty_body())
            .unwrap();
        attach_cors_headers(&mut resp, origin_ref);
        return resp;
    }

    // 4. Optional token check (mandatory when --token or --allow-null-origin is configured)
    if let Some(expected_tok) = state.cfg.token.as_deref().filter(|t| !t.is_empty()) {
        let provided = header_str(req.headers(), BRIDGE_TOKEN_HEADER).unwrap_or("");
        if !constant_time_eq(provided.as_bytes(), expected_tok.as_bytes()) {
            return make_error(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED_TOKEN",
                "Missing or invalid X-Alpha-Opt-Token header.",
                origin_ref,
            );
        }
    }

    // 5. Require custom client header on all mutating routes (forces CORS preflight)
    if matches!(*req.method(), Method::POST | Method::DELETE) {
        let client_hdr = header_str(req.headers(), BRIDGE_CLIENT_HEADER).unwrap_or("");
        if client_hdr != BRIDGE_CLIENT_VALUE {
            return make_error(
                StatusCode::FORBIDDEN,
                "MISSING_CLIENT_HEADER",
                "Missing or invalid X-Alpha-Opt-Client header.",
                origin_ref,
            );
        }
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match (method, path.as_str()) {
        (Method::GET, "/api/v1/health") => handle_health(&state, origin_ref),
        (Method::POST, "/api/v1/jobs/mesh") => handle_create_mesh_job(req, state, origin_ref).await,
        (Method::POST, "/api/v1/jobs/video") => {
            handle_create_video_job(req, state, origin_ref).await
        }
        _ => {
            if let Some(rest) = path.strip_prefix("/api/v1/jobs/") {
                let parts: Vec<&str> = rest.split('/').collect();
                match (req.method(), parts.as_slice()) {
                    (&Method::GET, [job_id]) if is_valid_job_id(job_id) => {
                        handle_get_job(&state, job_id, origin_ref)
                    }
                    (&Method::GET, [job_id, "events"]) if is_valid_job_id(job_id) => {
                        handle_job_events(&state, job_id, origin_ref)
                    }
                    (&Method::POST, [job_id, "cancel"]) if is_valid_job_id(job_id) => {
                        handle_cancel_job(&state, job_id, origin_ref)
                    }
                    (&Method::GET, [job_id, "output"]) if is_valid_job_id(job_id) => {
                        handle_download_output(&state, job_id, origin_ref).await
                    }
                    (&Method::DELETE, [job_id]) if is_valid_job_id(job_id) => {
                        handle_delete_job(&state, job_id, origin_ref)
                    }
                    _ => make_error(StatusCode::NOT_FOUND, "NOT_FOUND", "Unknown endpoint.", origin_ref),
                }
            } else {
                make_error(StatusCode::NOT_FOUND, "NOT_FOUND", "Unknown endpoint.", origin_ref)
            }
        }
    }
}

fn is_valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn handle_health(state: &BridgeState, origin: Option<&str>) -> Response<RespBody> {
    let active = state.slot.snapshot();
    let payload = serde_json::json!({
        "ok": true,
        "app": "alpha-mesh-optimizer",
        "version": crate::core_version(),
        "port": state.bound_port,
        "busy": active.is_some(),
        "activeJob": active,
        "ffmpegAvailable": state.ffmpeg_available,
        "protocol": PROTOCOL_SCHEME,
        "capabilities": {
            "mesh": true,
            "meshProfileVersion": crate::types::WEB_PROFILE_VERSION,
            "meshExtensions": ALLOWED_MESH_EXTS,
            "video": state.ffmpeg_available,
            "videoExtensions": ALLOWED_VIDEO_EXTS,
            "maxUploadBytes": state.cfg.max_upload_bytes
        }
    });
    make_json_response(StatusCode::OK, &payload, origin)
}

async fn stream_request_body_to_file(
    mut body: Incoming,
    dest: &Path,
    expected_len: u64,
    max_bytes: u64,
) -> Result<u64, (StatusCode, &'static str, String)> {
    let mut file = tokio::fs::File::create(dest).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "IO_ERROR",
            format!("Failed to create temp input file: {e}"),
        )
    })?;
    let mut written: u64 = 0;
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                "UPLOAD_ABORTED",
                format!("Upload stream interrupted: {e}"),
            )
        })?;
        if let Some(chunk) = frame.data_ref() {
            written = written.saturating_add(chunk.len() as u64);
            if written > max_bytes || written > expected_len {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "PAYLOAD_TOO_LARGE",
                    "Upload stream exceeded declared Content-Length or server upload cap.".into(),
                ));
            }
            file.write_all(chunk).await.map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "IO_ERROR",
                    format!("Failed while writing upload to temp file: {e}"),
                )
            })?;
        }
    }
    file.flush().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "IO_ERROR",
            format!("Failed to flush upload temp file: {e}"),
        )
    })?;
    if written == 0 || written != expected_len {
        return Err((
            StatusCode::BAD_REQUEST,
            "INCOMPLETE_UPLOAD",
            format!("Incomplete upload ({written} of {expected_len} bytes received)."),
        ));
    }
    Ok(written)
}

fn validate_upload_preconditions(
    headers: &HeaderMap,
    state: &BridgeState,
) -> Result<u64, (StatusCode, &'static str, String)> {
    let cl_raw = header_str(headers, "content-length").ok_or((
        StatusCode::LENGTH_REQUIRED,
        "LENGTH_REQUIRED",
        "Content-Length header is required for streaming uploads.".into(),
    ))?;
    let content_len: u64 = cl_raw.trim().parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "INVALID_CONTENT_LENGTH",
            "Invalid Content-Length header.".into(),
        )
    })?;
    if content_len == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "EMPTY_BODY",
            "Upload body cannot be empty.".into(),
        ));
    }
    if content_len > state.cfg.max_upload_bytes {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "PAYLOAD_TOO_LARGE",
            format!(
                "Upload size ({content_len} bytes) exceeds limit ({} bytes).",
                state.cfg.max_upload_bytes
            ),
        ));
    }

    let root = bridge_root_dir();
    let _ = fs::create_dir_all(&root);
    if let Some(avail) = available_disk_bytes(&root) {
        let required = content_len
            .saturating_mul(2)
            .saturating_add(state.cfg.min_free_disk_margin_bytes);
        if avail < required {
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                "INSUFFICIENT_DISK_SPACE",
                format!(
                    "Insufficient free disk space in temp directory ({} MiB available, {} MiB required).",
                    avail / (1024 * 1024),
                    required / (1024 * 1024)
                ),
            ));
        }
    }

    Ok(content_len)
}

fn parse_config_dto<T: for<'de> Deserialize<'de> + Default>(
    headers: &HeaderMap,
) -> Result<T, (StatusCode, &'static str, String)> {
    let Some(raw) = header_str(headers, BRIDGE_CONFIG_HEADER) else {
        return Ok(T::default());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(T::default());
    }
    if trimmed.len() > MAX_CONFIG_HEADER_BYTES {
        return Err((
            StatusCode::BAD_REQUEST,
            "CONFIG_TOO_LARGE",
            "X-Alpha-Opt-Config header exceeds maximum allowed length.".into(),
        ));
    }
    serde_json::from_str::<T>(trimmed).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            "INVALID_CONFIG",
            format!("Invalid X-Alpha-Opt-Config JSON: {e}"),
        )
    })
}

async fn handle_create_mesh_job(
    req: Request<Incoming>,
    state: Arc<BridgeState>,
    origin: Option<&str>,
) -> Response<RespBody> {
    let (safe_name, ext) = match sanitize_filename_and_ext(
        header_str(req.headers(), BRIDGE_FILENAME_HEADER),
        ALLOWED_MESH_EXTS,
    ) {
        Ok(v) => v,
        Err(msg) => return make_error(StatusCode::BAD_REQUEST, "INVALID_FILENAME", msg, origin),
    };

    let dto: BridgeMeshOptions = match parse_config_dto(req.headers()) {
        Ok(d) => d,
        Err((st, code, msg)) => return make_error(st, code, msg, origin),
    };
    let job_cfg = match dto.into_job_config(state.cfg.default_mem_limit_mb) {
        Ok(c) => c,
        Err(msg) => return make_error(StatusCode::BAD_REQUEST, "INVALID_CONFIG", msg, origin),
    };

    let content_len = match validate_upload_preconditions(req.headers(), &state) {
        Ok(n) => n,
        Err((st, code, msg)) => return make_error(st, code, msg, origin),
    };

    // Acquire JobSlot BEFORE reading body so concurrent callers receive 409 immediately
    let job_id = Uuid::new_v4().to_string();
    let (cancel, job_guard) = match state.slot.acquire(&job_id, JobOwner::Bridge, "mesh", &safe_name)
    {
        Ok(pair) => pair,
        Err(active) => {
            let payload = serde_json::json!({
                "ok": false,
                "code": "BUSY",
                "error": "Another optimization job is currently running.",
                "activeJob": active
            });
            return make_json_response(StatusCode::CONFLICT, &payload, origin);
        }
    };

    let job_dir = bridge_root_dir().join(&job_id);
    if let Err(e) = fs::create_dir_all(&job_dir) {
        return make_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "IO_ERROR",
            format!("Failed to create job directory: {e}"),
            origin,
        );
    }
    let mut temp_guard = TempDirGuard::new(job_dir.clone());
    let input_path = job_dir.join(format!("input.{ext}"));
    let stem = Path::new(&safe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("stage");
    let out_filename = format!("{stem}-optimized.glb");
    let output_path = job_dir.join("output.glb");

    let input_bytes = match stream_request_body_to_file(
        req.into_body(),
        &input_path,
        content_len,
        state.cfg.max_upload_bytes,
    )
    .await
    {
        Ok(n) => n,
        Err((st, code, msg)) => return make_error(st, code, msg, origin),
    };

    let job_dir_owned = temp_guard.disarm();
    let (tx, _rx) = broadcast::channel::<BridgeJobSummary>(64);
    let initial = BridgeJobSummary {
        id: job_id.clone(),
        kind: "mesh".into(),
        status: "running".into(),
        phase: "queued".into(),
        done: 0,
        total: 100,
        percent: 0,
        message: "Starting native mesh optimization...".into(),
        input_filename: safe_name.clone(),
        input_bytes,
        output_filename: None,
        output_bytes: None,
        output_mime: None,
        report: None,
        error: None,
    };

    if let Ok(mut map) = state.jobs.lock() {
        map.insert(
            job_id.clone(),
            BridgeJobRecord {
                summary: initial.clone(),
                job_dir: job_dir_owned.clone(),
                output_path: None,
                finished_at: None,
                events: tx.clone(),
            },
        );
    }

    let bg_state = Arc::clone(&state);
    let bg_id = job_id.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = job_guard;
        run_mesh_job_blocking(
            bg_state,
            bg_id,
            input_path,
            output_path,
            out_filename,
            job_dir_owned,
            job_cfg,
            cancel,
            tx,
        );
    });

    make_json_response(
        StatusCode::ACCEPTED,
        &serde_json::json!({
            "ok": true,
            "jobId": job_id,
            "status": "running",
            "inputFilename": safe_name,
            "inputBytes": input_bytes
        }),
        origin,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_mesh_job_blocking(
    state: Arc<BridgeState>,
    job_id: String,
    input_path: PathBuf,
    output_path: PathBuf,
    out_filename: String,
    job_dir: PathBuf,
    cfg: JobConfig,
    cancel: CancelToken,
    tx: broadcast::Sender<BridgeJobSummary>,
) {
    let result = catch_worker_panic(|| optimize_file(&input_path, &output_path, &cfg, &cancel, |ev: ProgressEvent| {
        let pct = compute_percent(ev.done, ev.total);
        if let Ok(mut map) = state.jobs.lock() {
            if let Some(rec) = map.get_mut(&job_id) {
                rec.summary.phase = ev.phase;
                rec.summary.done = ev.done;
                rec.summary.total = ev.total;
                rec.summary.percent = pct;
                rec.summary.message = ev.message;
                let _ = tx.send(rec.summary.clone());
            }
        }
    }));

    // Always delete the potentially huge raw input immediately when optimization finishes
    let _ = fs::remove_file(&input_path);

    match result {
        Ok(report) => {
            let out_bytes = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(report.output_bytes);
            let report_json = serde_json::to_value(&report).ok();
            let final_summary = {
                let mut map = match state.jobs.lock() {
                    Ok(m) => m,
                    Err(_) => return,
                };
                if let Some(rec) = map.get_mut(&job_id) {
                    rec.summary.status = "done".into();
                    rec.summary.phase = "done".into();
                    rec.summary.percent = 100;
                    rec.summary.message = "Optimization complete.".into();
                    rec.summary.output_filename = Some(out_filename);
                    rec.summary.output_bytes = Some(out_bytes);
                    rec.summary.output_mime = Some("model/gltf-binary".into());
                    rec.summary.report = report_json;
                    rec.output_path = Some(output_path);
                    rec.finished_at = Some(Instant::now());
                    Some(rec.summary.clone())
                } else {
                    None
                }
            };
            if let Ok(mut cnt) = state.completed_count.lock() {
                *cnt = cnt.saturating_add(1);
            }
            // Retain at most 1 completed output on disk
            state.evict_other_completed_jobs(&job_id);
            if let Some(summary) = final_summary {
                let _ = tx.send(summary);
            }
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&job_dir);
            let is_cancel = matches!(err, OptError::Cancelled);
            let final_summary = {
                let mut map = match state.jobs.lock() {
                    Ok(m) => m,
                    Err(_) => return,
                };
                if let Some(rec) = map.get_mut(&job_id) {
                    rec.summary.status = if is_cancel { "cancelled" } else { "error" }.into();
                    rec.summary.phase = rec.summary.status.clone();
                    rec.summary.error = Some(err.to_string());
                    rec.summary.message = err.to_string();
                    rec.finished_at = Some(Instant::now());
                    Some(rec.summary.clone())
                } else {
                    None
                }
            };
            if let Some(summary) = final_summary {
                let _ = tx.send(summary);
            }
        }
    }
}

async fn handle_create_video_job(
    req: Request<Incoming>,
    state: Arc<BridgeState>,
    origin: Option<&str>,
) -> Response<RespBody> {
    if !state.ffmpeg_available {
        return make_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "FFMPEG_UNAVAILABLE",
            "Bundled FFmpeg was not detected on this host.",
            origin,
        );
    }

    let (safe_name, ext) = match sanitize_filename_and_ext(
        header_str(req.headers(), BRIDGE_FILENAME_HEADER),
        ALLOWED_VIDEO_EXTS,
    ) {
        Ok(v) => v,
        Err(msg) => return make_error(StatusCode::BAD_REQUEST, "INVALID_FILENAME", msg, origin),
    };

    let dto: BridgeVideoOptions = match parse_config_dto(req.headers()) {
        Ok(d) => d,
        Err((st, code, msg)) => return make_error(st, code, msg, origin),
    };
    let vcfg = dto.into_video_config(state.cfg.ffmpeg_dir.clone());
    let out_ext = vcfg.codec.container_ext();
    let out_mime = vcfg.codec.mime_type().to_string();

    let content_len = match validate_upload_preconditions(req.headers(), &state) {
        Ok(n) => n,
        Err((st, code, msg)) => return make_error(st, code, msg, origin),
    };

    let job_id = Uuid::new_v4().to_string();
    let (cancel, job_guard) =
        match state.slot.acquire(&job_id, JobOwner::Bridge, "video", &safe_name) {
            Ok(pair) => pair,
            Err(active) => {
                let payload = serde_json::json!({
                    "ok": false,
                    "code": "BUSY",
                    "error": "Another optimization job is currently running.",
                    "activeJob": active
                });
                return make_json_response(StatusCode::CONFLICT, &payload, origin);
            }
        };

    let job_dir = bridge_root_dir().join(&job_id);
    if let Err(e) = fs::create_dir_all(&job_dir) {
        return make_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "IO_ERROR",
            format!("Failed to create job directory: {e}"),
            origin,
        );
    }
    let mut temp_guard = TempDirGuard::new(job_dir.clone());
    let input_path = job_dir.join(format!("input.{ext}"));
    let stem = Path::new(&safe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("video");
    let out_filename = format!("{stem}-optimized.{out_ext}");
    let output_path = job_dir.join(format!("output.{out_ext}"));

    let input_bytes = match stream_request_body_to_file(
        req.into_body(),
        &input_path,
        content_len,
        state.cfg.max_upload_bytes,
    )
    .await
    {
        Ok(n) => n,
        Err((st, code, msg)) => return make_error(st, code, msg, origin),
    };

    let job_dir_owned = temp_guard.disarm();
    let (tx, _rx) = broadcast::channel::<BridgeJobSummary>(64);
    let initial = BridgeJobSummary {
        id: job_id.clone(),
        kind: "video".into(),
        status: "running".into(),
        phase: "queued".into(),
        done: 0,
        total: 100,
        percent: 0,
        message: "Starting native FFmpeg video compression...".into(),
        input_filename: safe_name.clone(),
        input_bytes,
        output_filename: None,
        output_bytes: None,
        output_mime: None,
        report: None,
        error: None,
    };

    if let Ok(mut map) = state.jobs.lock() {
        map.insert(
            job_id.clone(),
            BridgeJobRecord {
                summary: initial,
                job_dir: job_dir_owned.clone(),
                output_path: None,
                finished_at: None,
                events: tx.clone(),
            },
        );
    }

    let bg_state = Arc::clone(&state);
    let bg_id = job_id.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = job_guard;
        run_video_job_blocking(
            bg_state,
            bg_id,
            input_path,
            output_path,
            out_filename,
            out_mime,
            job_dir_owned,
            vcfg,
            cancel,
            tx,
        );
    });

    make_json_response(
        StatusCode::ACCEPTED,
        &serde_json::json!({
            "ok": true,
            "jobId": job_id,
            "status": "running",
            "inputFilename": safe_name,
            "inputBytes": input_bytes
        }),
        origin,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_video_job_blocking(
    state: Arc<BridgeState>,
    job_id: String,
    input_path: PathBuf,
    output_path: PathBuf,
    out_filename: String,
    out_mime: String,
    job_dir: PathBuf,
    vcfg: VideoJobConfig,
    cancel: CancelToken,
    tx: broadcast::Sender<BridgeJobSummary>,
) {
    let result = catch_worker_panic(|| optimize_video_file(&input_path, &output_path, &vcfg, &cancel, |ev: ProgressEvent| {
        let pct = compute_percent(ev.done, ev.total);
        if let Ok(mut map) = state.jobs.lock() {
            if let Some(rec) = map.get_mut(&job_id) {
                rec.summary.phase = ev.phase;
                rec.summary.done = ev.done;
                rec.summary.total = ev.total;
                rec.summary.percent = pct;
                rec.summary.message = ev.message;
                let _ = tx.send(rec.summary.clone());
            }
        }
    }));

    let _ = fs::remove_file(&input_path);

    match result {
        Ok(report) => {
            let out_bytes = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(report.output_bytes);
            let report_json = serde_json::to_value(&report).ok();
            let final_summary = {
                let mut map = match state.jobs.lock() {
                    Ok(m) => m,
                    Err(_) => return,
                };
                if let Some(rec) = map.get_mut(&job_id) {
                    rec.summary.status = "done".into();
                    rec.summary.phase = "done".into();
                    rec.summary.percent = 100;
                    rec.summary.message = "Video optimization complete.".into();
                    rec.summary.output_filename = Some(out_filename);
                    rec.summary.output_bytes = Some(out_bytes);
                    rec.summary.output_mime = Some(out_mime);
                    rec.summary.report = report_json;
                    rec.output_path = Some(output_path);
                    rec.finished_at = Some(Instant::now());
                    Some(rec.summary.clone())
                } else {
                    None
                }
            };
            if let Ok(mut cnt) = state.completed_count.lock() {
                *cnt = cnt.saturating_add(1);
            }
            state.evict_other_completed_jobs(&job_id);
            if let Some(summary) = final_summary {
                let _ = tx.send(summary);
            }
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&job_dir);
            let is_cancel = matches!(err, OptError::Cancelled);
            let final_summary = {
                let mut map = match state.jobs.lock() {
                    Ok(m) => m,
                    Err(_) => return,
                };
                if let Some(rec) = map.get_mut(&job_id) {
                    rec.summary.status = if is_cancel { "cancelled" } else { "error" }.into();
                    rec.summary.phase = rec.summary.status.clone();
                    rec.summary.error = Some(err.to_string());
                    rec.summary.message = err.to_string();
                    rec.finished_at = Some(Instant::now());
                    Some(rec.summary.clone())
                } else {
                    None
                }
            };
            if let Some(summary) = final_summary {
                let _ = tx.send(summary);
            }
        }
    }
}

/// A panicking pipeline must still reach a terminal state, or the record stays "running"
/// forever (never reaped, SSE never ends) and the upload leaks in temp.
fn catch_worker_panic<T>(job: impl FnOnce() -> Result<T, OptError>) -> Result<T, OptError> {
    catch_unwind(AssertUnwindSafe(job))
        .unwrap_or_else(|_| Err(OptError::Bridge("Optimization worker panicked.".into())))
}

fn compute_percent(done: usize, total: usize) -> u8 {
    if total == 0 {
        return 0;
    }
    ((done.saturating_mul(100)) / total).min(100) as u8
}

fn handle_get_job(state: &BridgeState, job_id: &str, origin: Option<&str>) -> Response<RespBody> {
    let summary = state
        .jobs
        .lock()
        .ok()
        .and_then(|map| map.get(job_id).map(|r| r.summary.clone()));
    match summary {
        Some(s) => make_json_response(StatusCode::OK, &s, origin),
        None => make_error(StatusCode::NOT_FOUND, "JOB_NOT_FOUND", "Job not found.", origin),
    }
}

fn handle_job_events(state: &BridgeState, job_id: &str, origin: Option<&str>) -> Response<RespBody> {
    let (initial, mut rx) = {
        let Ok(map) = state.jobs.lock() else {
            return make_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "LOCK_ERROR",
                "Job registry unavailable.",
                origin,
            );
        };
        let Some(rec) = map.get(job_id) else {
            return make_error(StatusCode::NOT_FOUND, "JOB_NOT_FOUND", "Job not found.", origin);
        };
        (rec.summary.clone(), rec.events.subscribe())
    };

    let (tx, body_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
    tokio::spawn(async move {
        let first_evt = format_sse(&initial);
        if tx.send(Ok(Frame::data(Bytes::from(first_evt)))).await.is_err() {
            return;
        }
        if is_terminal_status(&initial.status) {
            return;
        }
        loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
                Ok(Ok(ev)) => {
                    let terminal = is_terminal_status(&ev.status);
                    let chunk = format_sse(&ev);
                    if tx.send(Ok(Frame::data(Bytes::from(chunk)))).await.is_err() {
                        break;
                    }
                    if terminal {
                        break;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Err(_) => {
                    if tx
                        .send(Ok(Frame::data(Bytes::from_static(b": keep-alive\n\n"))))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("x-accel-buffering", "no")
        .body(ReceiverBody { rx: body_rx }.boxed())
        .unwrap();
    attach_cors_headers(&mut resp, origin);
    resp
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "done" | "error" | "cancelled")
}

fn format_sse(summary: &BridgeJobSummary) -> String {
    let data = serde_json::to_string(summary).unwrap_or_else(|_| "{}".into());
    format!("event: {}\ndata: {}\n\n", summary.status, data)
}

fn handle_cancel_job(
    state: &BridgeState,
    job_id: &str,
    origin: Option<&str>,
) -> Response<RespBody> {
    let cancelled = state.slot.cancel_by_id(job_id, JobOwner::Bridge);
    make_json_response(
        StatusCode::OK,
        &serde_json::json!({ "ok": true, "jobId": job_id, "cancelled": cancelled }),
        origin,
    )
}

async fn handle_download_output(
    state: &BridgeState,
    job_id: &str,
    origin: Option<&str>,
) -> Response<RespBody> {
    let meta = {
        let Ok(map) = state.jobs.lock() else {
            return make_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "LOCK_ERROR",
                "Job registry unavailable.",
                origin,
            );
        };
        let Some(rec) = map.get(job_id) else {
            return make_error(StatusCode::NOT_FOUND, "JOB_NOT_FOUND", "Job not found.", origin);
        };
        if rec.summary.status != "done" {
            return make_error(
                StatusCode::CONFLICT,
                "JOB_NOT_READY",
                format!("Job is in state '{}', output not ready.", rec.summary.status),
                origin,
            );
        }
        let Some(path) = rec.output_path.clone() else {
            return make_error(
                StatusCode::NOT_FOUND,
                "OUTPUT_MISSING",
                "Job output file is no longer available.",
                origin,
            );
        };
        (
            path,
            rec.summary
                .output_filename
                .clone()
                .unwrap_or_else(|| "output.glb".into()),
            rec.summary
                .output_mime
                .clone()
                .unwrap_or_else(|| "application/octet-stream".into()),
        )
    };

    let (path, out_name, out_mime) = meta;
    let file_len = match tokio::fs::metadata(&path).await {
        Ok(m) => m.len(),
        Err(_) => {
            return make_error(
                StatusCode::NOT_FOUND,
                "OUTPUT_MISSING",
                "Job output file was removed.",
                origin,
            );
        }
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            return make_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "IO_ERROR",
                format!("Failed to open job output: {e}"),
                origin,
            );
        }
    };

    let (tx, body_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; OUTPUT_STREAM_CHUNK_BYTES];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if tx
                        .send(Ok(Frame::data(Bytes::copy_from_slice(&buf[..n]))))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });

    let safe_ascii_name: String = out_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", out_mime)
        .header("content-length", file_len.to_string())
        .header(
            "content-disposition",
            format!("attachment; filename=\"{safe_ascii_name}\""),
        )
        .header("x-alpha-opt-filename", safe_ascii_name)
        .body(ReceiverBody { rx: body_rx }.boxed())
        .unwrap();
    attach_cors_headers(&mut resp, origin);
    resp
}

fn handle_delete_job(
    state: &BridgeState,
    job_id: &str,
    origin: Option<&str>,
) -> Response<RespBody> {
    if state
        .slot
        .snapshot()
        .is_some_and(|a| a.id == job_id && a.owner == JobOwner::Bridge)
    {
        return make_error(
            StatusCode::CONFLICT,
            "JOB_RUNNING",
            "Cancel the running job before deleting it.",
            origin,
        );
    }
    let removed_dir = state
        .jobs
        .lock()
        .ok()
        .and_then(|mut map| map.remove(job_id).map(|r| r.job_dir));
    if let Some(dir) = removed_dir {
        let _ = fs::remove_dir_all(dir);
    }
    make_json_response(
        StatusCode::OK,
        &serde_json::json!({ "ok": true, "deleted": true }),
        origin,
    )
}

// ---------------------------------------------------------------------------
// Integration & security tests (B1, B2, H3, M1, M2, M4)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn run_async<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    async fn raw_http(port: u16, raw_req: &[u8]) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(raw_req).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    fn build_minimal_valid_glb() -> Vec<u8> {
        let mut bin: Vec<u8> = Vec::new();
        // 3 vertices (1 triangle)
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        for v in positions {
            bin.extend_from_slice(&v.to_le_bytes());
        }
        let pos_bytes = bin.len();
        let indices: [u16; 3] = [0, 1, 2];
        for idx in indices {
            bin.extend_from_slice(&idx.to_le_bytes());
        }
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let json = serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "mesh": 0, "name": "TestTri" }],
            "meshes": [{
                "name": "TestTri",
                "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }]
            }],
            "accessors": [
                {
                    "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                    "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]
                },
                {
                    "bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"
                }
            ],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": pos_bytes, "target": 34962 },
                { "buffer": 0, "byteOffset": pos_bytes, "byteLength": 6, "target": 34963 }
            ],
            "buffers": [{ "byteLength": bin.len() }]
        });
        let mut json_bytes = serde_json::to_vec(&json).unwrap();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total_len);
        glb.extend_from_slice(&0x46546C67u32.to_le_bytes()); // glTF
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total_len as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x4E4F534Au32.to_le_bytes()); // JSON
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(&0x004E4942u32.to_le_bytes()); // BIN
        glb.extend_from_slice(&bin);
        glb
    }

    #[test]
    fn origin_allowlist_pins_owned_domains_and_blocks_vercel_previews_and_null() {
        assert!(is_allowed_origin("https://giaiphapsangtao.com", false, &[]));
        assert!(is_allowed_origin("https://www.giaiphapsangtao.com", false, &[]));
        assert!(is_allowed_origin("http://localhost:5173", false, &[]));
        assert!(is_allowed_origin("http://127.0.0.1:8080", false, &[]));
        assert!(is_allowed_origin("http://[::1]:3000", false, &[]));

        // Must reject Origin: null by default
        assert!(!is_allowed_origin("null", false, &[]));
        // Must allow Origin: null ONLY when allow_null_with_token is true
        assert!(is_allowed_origin("null", true, &[]));

        // Must reject arbitrary Vercel previews & hostile domains
        assert!(!is_allowed_origin("https://alpha-studio-evil.vercel.app", false, &[]));
        assert!(!is_allowed_origin("https://alpha-studio.vercel.app", false, &[]));
        assert!(!is_allowed_origin("https://evil.com", false, &[]));
        assert!(!is_allowed_origin("http://giaiphapsangtao.com", false, &[]));
        assert!(!is_allowed_origin("https://giaiphapsangtao.com.evil.com", false, &[]));

        // Explicit --allow-origin works
        assert!(is_allowed_origin(
            "https://preview.example.com",
            false,
            &["https://preview.example.com".into()]
        ));
    }

    #[test]
    fn config_requires_token_when_allow_null_origin_is_enabled() {
        let cfg = BridgeConfig {
            allow_null_origin: true,
            token: None,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        let ok_cfg = BridgeConfig {
            allow_null_origin: true,
            token: Some("dev-secret".into()),
            ..Default::default()
        };
        assert!(ok_cfg.validate().is_ok());
    }

    #[test]
    fn dto_rejects_ffmpeg_dir_and_unknown_fields() {
        let bad_video = serde_json::from_str::<BridgeVideoOptions>(
            r#"{"maxHeight":1080,"ffmpegDir":"\\\\attacker\\share"}"#,
        );
        assert!(bad_video.is_err());

        let bad_mesh = serde_json::from_str::<BridgeMeshOptions>(
            r#"{"ratio":0.5,"videoConfig":{"ffmpegDir":"C:\\evil"}}"#,
        );
        assert!(bad_mesh.is_err());

        let bad_mem = serde_json::from_str::<BridgeMeshOptions>(
            r#"{"ratio":0.5,"memoryLimitBytes":99999999999}"#,
        );
        assert!(bad_mem.is_err());
    }

    #[test]
    fn rejects_bad_host_bad_origin_and_config_rce_over_http() {
        run_async(async {
        let handle = spawn_bridge(
            BridgeConfig {
                port: 0,
                ..Default::default()
            },
            JobSlot::new(),
        )
        .await
        .unwrap();
        let port = handle.port();

        // DNS rebinding Host check on GET
        let bad_host = raw_http(
            port,
            b"GET /api/v1/health HTTP/1.1\r\nHost: evil.com:47821\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(bad_host.starts_with("HTTP/1.1 403"));

        // Origin: null rejected by default
        let null_origin = raw_http(
            port,
            format!(
                "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: null\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        assert!(null_origin.starts_with("HTTP/1.1 403"));

        // Vercel preview rejected by default
        let vercel_evil = raw_http(
            port,
            format!(
                "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://alpha-studio-evil.vercel.app\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        assert!(vercel_evil.starts_with("HTTP/1.1 403"));

        // Config RCE attempt rejected with 400
        let rce_attempt = raw_http(
            port,
            format!(
                "POST /api/v1/jobs/mesh HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nX-Alpha-Opt-Client: lumistage\r\nX-Alpha-Opt-Filename: stage.glb\r\nX-Alpha-Opt-Config: {{\"ffmpegDir\":\"\\\\\\\\evil\\\\s\"}}\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd"
            )
            .as_bytes(),
        )
        .await;
        assert!(rce_attempt.starts_with("HTTP/1.1 400"));

        // .ledstudio rejected on /jobs/mesh
        let bad_ext = raw_http(
            port,
            format!(
                "POST /api/v1/jobs/mesh HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nX-Alpha-Opt-Client: lumistage\r\nX-Alpha-Opt-Filename: show.ledstudio\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd"
            )
            .as_bytes(),
        )
        .await;
        assert!(bad_ext.starts_with("HTTP/1.1 400"));

        handle.stop();
        });
    }

    #[test]
    fn returns_409_early_when_job_slot_is_busy_and_cleans_up_partial_abort() {
        run_async(async {
        let slot = JobSlot::new();
        let handle = spawn_bridge(
            BridgeConfig {
                port: 0,
                ..Default::default()
            },
            slot.clone(),
        )
        .await
        .unwrap();
        let port = handle.port();

        // Hold GUI job slot
        let (_cancel, guard) = slot.acquire("gui-1", JobOwner::Gui, "mesh", "gui.fbx").unwrap();

        // Send headers claiming 100 MiB body — server MUST return 409 immediately without waiting for body!
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let hdrs = format!(
            "POST /api/v1/jobs/mesh HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nX-Alpha-Opt-Client: lumistage\r\nX-Alpha-Opt-Filename: huge.glb\r\nContent-Length: 104857600\r\nConnection: close\r\n\r\n"
        );
        s.write_all(hdrs.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
            .await
            .expect("409 should return immediately before reading body")
            .unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.starts_with("HTTP/1.1 409"), "got: {resp}");
        drop(s);

        // Release GUI slot, then simulate aborted partial upload
        drop(guard);
        let before_dirs: HashSet<PathBuf> = fs::read_dir(bridge_root_dir())
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();

        let mut s2 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let partial = format!(
            "POST /api/v1/jobs/mesh HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nX-Alpha-Opt-Client: lumistage\r\nX-Alpha-Opt-Filename: aborted.glb\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n1234"
        );
        s2.write_all(partial.as_bytes()).await.unwrap();
        s2.shutdown().await.unwrap();
        let mut resp2 = Vec::new();
        let _ = s2.read_to_end(&mut resp2).await;
        assert!(String::from_utf8_lossy(&resp2).starts_with("HTTP/1.1 400"));

        // Give server a moment to drop TempDirGuard, then verify no leaked dir remains
        tokio::time::sleep(Duration::from_millis(80)).await;
        let after_dirs: HashSet<PathBuf> = fs::read_dir(bridge_root_dir())
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        let leaked: Vec<_> = after_dirs.difference(&before_dirs).collect();
        assert!(leaked.is_empty(), "Leaked temp dirs after partial abort: {leaked:?}");

        handle.stop();
        });
    }

    #[test]
    fn worker_panic_becomes_terminal_error() {
        let res = catch_worker_panic::<()>(|| panic!("boom"));
        assert!(matches!(res, Err(OptError::Bridge(_))));
    }

    #[test]
    fn stop_cancels_bridge_job_and_refuses_kept_alive_connections() {
        run_async(async {
        let slot = JobSlot::new();
        let handle = spawn_bridge(
            BridgeConfig {
                port: 0,
                ..Default::default()
            },
            slot.clone(),
        )
        .await
        .unwrap();
        let port = handle.port();
        let (cancel, _guard) = slot.acquire("bridge-1", JobOwner::Bridge, "mesh", "a.glb").unwrap();

        let health = format!("GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut buf = vec![0u8; 4096];
        s.write_all(health.as_bytes()).await.unwrap();
        let n = s.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));

        handle.stop();
        assert!(cancel.is_cancelled(), "stop must cancel the in-flight bridge job");

        // Same kept-alive socket: must not keep serving the stopped bridge
        s.write_all(health.as_bytes()).await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 503"));
        });
    }

    #[test]
    fn roundtrip_mesh_upload_sse_download_and_delete() {
        run_async(async {
        let handle = spawn_bridge(
            BridgeConfig {
                port: 0,
                ..Default::default()
            },
            JobSlot::new(),
        )
        .await
        .unwrap();
        let port = handle.port();
        let glb = build_minimal_valid_glb();

        // OPTIONS preflight checks PNA header
        let opt_resp = raw_http(
            port,
            format!(
                "OPTIONS /api/v1/jobs/mesh HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Private-Network: true\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        assert!(opt_resp.starts_with("HTTP/1.1 204"));
        assert!(opt_resp
            .to_ascii_lowercase()
            .contains("access-control-allow-private-network: true"));

        // POST /api/v1/jobs/mesh
        let mut req = format!(
            "POST /api/v1/jobs/mesh HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nX-Alpha-Opt-Client: lumistage\r\nX-Alpha-Opt-Filename: stage.glb\r\nX-Alpha-Opt-Config: {{\"fitWebBudget\":true,\"preserveInstances\":true}}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            glb.len()
        )
        .into_bytes();
        req.extend_from_slice(&glb);
        let post_resp = raw_http(port, &req).await;
        assert!(post_resp.starts_with("HTTP/1.1 202"), "got: {post_resp}");
        let body_str = post_resp.split("\r\n\r\n").nth(1).unwrap();
        let post_json: serde_json::Value = serde_json::from_str(body_str).unwrap();
        let job_id = post_json["jobId"].as_str().unwrap().to_string();

        // Subscribe to SSE /events until terminal done event
        let sse_resp = raw_http(
            port,
            format!(
                "GET /api/v1/jobs/{job_id}/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        assert!(sse_resp.starts_with("HTTP/1.1 200"));
        assert!(sse_resp.contains("event: done"), "sse was: {sse_resp}");

        // Verify input.glb was deleted immediately after optimization finished
        let job_dir = bridge_root_dir().join(&job_id);
        assert!(!job_dir.join("input.glb").exists(), "raw input should be deleted immediately");
        assert!(job_dir.join("output.glb").exists(), "output.glb should exist");

        // Download output GLB and check glTF magic bytes
        let mut dl = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let dl_req = format!(
            "GET /api/v1/jobs/{job_id}/output HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nConnection: close\r\n\r\n"
        );
        dl.write_all(dl_req.as_bytes()).await.unwrap();
        let mut dl_bytes = Vec::new();
        dl.read_to_end(&mut dl_bytes).await.unwrap();
        let sep = dl_bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap();
        let out_glb = &dl_bytes[sep + 4..];
        assert!(out_glb.len() >= 12 && &out_glb[0..4] == b"glTF");

        // DELETE cleans up temp dir immediately
        let del_resp = raw_http(
            port,
            format!(
                "DELETE /api/v1/jobs/{job_id} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://giaiphapsangtao.com\r\nX-Alpha-Opt-Client: lumistage\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        assert!(del_resp.starts_with("HTTP/1.1 200"));
        assert!(!job_dir.exists(), "job temp dir should be deleted on DELETE");

        handle.stop();
        });
    }

    #[test]
    fn bug_10_bridge_mesh_options_uses_web_profile_and_health_reports_version() {
        let from_kind: BridgeMeshOptions = serde_json::from_str(r#"{"kind":"stage"}"#).unwrap();
        let cfg_from_kind = from_kind.into_job_config(2048).unwrap();
        let cfg_default = BridgeMeshOptions::default().into_job_config(2048).unwrap();
        assert_eq!(cfg_from_kind, JobConfig::web_profile());
        assert_eq!(cfg_default, JobConfig::web_profile());

        let clamped: BridgeMeshOptions = serde_json::from_str(
            r#"{"kind":"prop","ratio":0.01,"targetError":9.0,"maxTexSize":99999,"webpQuality":0.0,"instanceMinCount":1}"#,
        )
        .unwrap();
        let cfg_clamped = clamped.into_job_config(64).unwrap();
        assert_eq!(cfg_clamped.ratio, 0.05);
        assert_eq!(cfg_clamped.target_error, 0.25);
        assert_eq!(cfg_clamped.max_tex_size, 4096);
        assert_eq!(cfg_clamped.webp_quality, 0.1);
        assert_eq!(cfg_clamped.instance_min_count, 2);
        assert_eq!(cfg_clamped.memory_limit_bytes, 256 * 1024 * 1024);

        let full_ratio: BridgeMeshOptions = serde_json::from_str(r#"{"ratio":1.0}"#).unwrap();
        assert_eq!(full_ratio.into_job_config(2048).unwrap().ratio, 1.0);
        assert_eq!(crate::types::WEB_PROFILE_VERSION, 4);
        assert_eq!(cfg_default.simplify_engine, crate::types::SimplifyEngine::WorldError);

        // Old live Web client sends full legacy payload with ratio=0.5 + targetError=0.02:
        // treat ratio as legacy default -> 1.0 so geometry config matches new Web requests.
        let old_web: BridgeMeshOptions = serde_json::from_str(
            r#"{"kind":"stage","ratio":0.5,"targetError":0.02,"maxTexSize":2048,"webpQuality":0.8,"stripTextures":false,"useAutoLocks":true,"mergeStaticByMaterial":true,"preserveInstances":true,"instanceMinCount":3,"fitWebBudget":true,"exportCompat":"auto"}"#,
        )
        .unwrap();
        let cfg_old_web = old_web.into_job_config(2048).unwrap();
        assert_eq!(cfg_old_web.ratio, 1.0);
        assert_eq!(cfg_old_web.simplify_engine, cfg_default.simplify_engine);
        assert_eq!(cfg_old_web.fit_web_budget, cfg_default.fit_web_budget);
        assert_eq!(cfg_old_web.preserve_instances, cfg_default.preserve_instances);
        assert_eq!(cfg_old_web.merge_static_by_material, cfg_default.merge_static_by_material);
        assert_eq!(cfg_old_web.max_tex_size, cfg_default.max_tex_size);
        assert_eq!(cfg_old_web.export_compat, cfg_default.export_compat);

        // New Web client omitting targetError keeps explicit ratio=0.5 intact.
        let new_half: BridgeMeshOptions = serde_json::from_str(r#"{"ratio":0.5}"#).unwrap();
        assert_eq!(new_half.into_job_config(2048).unwrap().ratio, 0.5);

        // Explicit non-0.5 ratio with targetError is also preserved.
        let explicit_third: BridgeMeshOptions =
            serde_json::from_str(r#"{"ratio":0.3,"targetError":0.02}"#).unwrap();
        assert_eq!(explicit_third.into_job_config(2048).unwrap().ratio, 0.3);

        run_async(async {
            let handle = spawn_bridge(
                BridgeConfig {
                    port: 0,
                    ..Default::default()
                },
                JobSlot::new(),
            )
            .await
            .unwrap();
            let port = handle.port();
            let health_resp = raw_http(
                port,
                format!(
                    "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await;
            assert!(health_resp.starts_with("HTTP/1.1 200"));
            let body = health_resp.split("\r\n\r\n").nth(1).unwrap();
            let json: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                json["capabilities"]["meshProfileVersion"].as_u64(),
                Some(crate::types::WEB_PROFILE_VERSION as u64)
            );
            handle.stop();
        });
    }
}

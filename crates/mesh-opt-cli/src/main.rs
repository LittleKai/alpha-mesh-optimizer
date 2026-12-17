use clap::{Parser, Subcommand, ValueEnum};
use mesh_opt_core::bridge::{serve as serve_bridge, BridgeConfig, DEFAULT_BRIDGE_PORT};
use mesh_opt_core::pipeline::{analyze_file_with_password, optimize_file};
use mesh_opt_core::protocol::{
    register_protocol_handler, unregister_protocol_handler, PROTOCOL_SCHEME,
};
use mesh_opt_core::types::{CancelToken, ExportCompatMode, JobConfig, JobSlot};
use mesh_opt_core::video::{
    analyze_video_file, optimize_video_file, VideoCodec, VideoJobConfig,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Clone, Copy, ValueEnum)]
enum CliExportCompat {
    Auto,
    Universal,
    Meshopt,
}

impl From<CliExportCompat> for ExportCompatMode {
    fn from(v: CliExportCompat) -> Self {
        match v {
            CliExportCompat::Auto => ExportCompatMode::Auto,
            CliExportCompat::Universal => ExportCompatMode::Universal,
            CliExportCompat::Meshopt => ExportCompatMode::Meshopt,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliVideoCodec {
    H264,
    Vp9,
}

impl From<CliVideoCodec> for VideoCodec {
    fn from(v: CliVideoCodec) -> Self {
        match v {
            CliVideoCodec::H264 => VideoCodec::H264,
            CliVideoCodec::Vp9 => VideoCodec::Vp9,
        }
    }
}

#[derive(Parser)]
#[command(name = "mesh-opt-cli", version, about = "ALPHA Mesh Optimizer headless CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Analyze stage file (.glb/.gltf/.fbx/.obj/.ledstudio) and emit JSON spatial/density report
    Analyze {
        input: PathBuf,
        #[arg(long, default_value_t = 2048)]
        mem_limit_mb: usize,
        #[arg(long)]
        password: Option<String>,
    },
    /// Optimize stage file and write EXT_meshopt_compression GLB or repacked .ledstudio
    Optimize {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value_t = 0.5)]
        ratio: f32,
        #[arg(long, default_value_t = 0.02)]
        error: f32,
        #[arg(long, default_value_t = 2048)]
        max_tex: u32,
        #[arg(long, default_value_t = 0.80)]
        webp_quality: f32,
        #[arg(long, default_value_t = false)]
        keep_textures: bool,
        #[arg(long, default_value_t = false)]
        strip_textures: bool,
        #[arg(long = "lock-mesh")]
        lock_meshes: Vec<usize>,
        #[arg(long, default_value_t = false)]
        unlock_auto: bool,
        #[arg(long, default_value_t = false)]
        merge_static: bool,
        #[arg(long, default_value_t = false)]
        preserve_instances: bool,
        #[arg(long, default_value_t = 3)]
        instance_min_count: usize,
        #[arg(long, default_value_t = false)]
        fit_web: bool,
        #[arg(long, value_enum, default_value_t = CliExportCompat::Auto)]
        compat: CliExportCompat,
        #[arg(long, default_value_t = false)]
        optimize_characters: bool,
        #[arg(long, default_value_t = false)]
        optimize_videos: bool,
        #[arg(long, default_value_t = 1080)]
        video_max_height: u32,
        #[arg(long, default_value_t = 30)]
        video_max_fps: u32,
        #[arg(long, default_value_t = 24)]
        video_crf: u8,
        #[arg(long, value_enum, default_value_t = CliVideoCodec::H264)]
        video_codec: CliVideoCodec,
        #[arg(long, default_value_t = false)]
        video_strip_audio: bool,
        #[arg(long, default_value_t = false)]
        video_no_hw_accel: bool,
        #[arg(long)]
        ffmpeg_dir: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long, default_value_t = 2048)]
        mem_limit_mb: usize,
    },
    /// Analyze standalone video file (.mp4/.mov/.webm/.mkv) and emit JSON WebGL2 readiness report
    VideoAnalyze {
        input: PathBuf,
        #[arg(long)]
        ffmpeg_dir: Option<String>,
    },
    /// Optimize standalone video file for ALPHA LED Studio WebGL2 playback
    VideoOptimize {
        input: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value_t = 1080)]
        max_height: u32,
        #[arg(long, default_value_t = 30)]
        max_fps: u32,
        #[arg(long, default_value_t = 24)]
        crf: u8,
        #[arg(long, value_enum, default_value_t = CliVideoCodec::H264)]
        codec: CliVideoCodec,
        #[arg(long, default_value_t = false)]
        strip_audio: bool,
        #[arg(long, default_value_t = 128)]
        audio_kbps: u32,
        /// Target output file size in MiB (e.g. --target-size-mb 24 for <25 MB web limit)
        #[arg(long)]
        target_size_mb: Option<f64>,
        #[arg(long, default_value_t = false)]
        no_hw_accel: bool,
        #[arg(long)]
        ffmpeg_dir: Option<String>,
    },
    /// Run local loopback HTTP/SSE Bridge (127.0.0.1) for ALPHA LED Studio Web integration
    Serve {
        #[arg(long, default_value_t = DEFAULT_BRIDGE_PORT)]
        port: u16,
        /// Optional shared secret required in X-Alpha-Opt-Token (mandatory with --allow-null-origin)
        #[arg(long)]
        token: Option<String>,
        /// Dev-only: allow Origin: null (file://) when paired with an explicit --token
        #[arg(long, default_value_t = false)]
        allow_null_origin: bool,
        /// Additional exact origins allowed to call the bridge (e.g. preview deployments)
        #[arg(long = "allow-origin")]
        allow_origins: Vec<String>,
        #[arg(long, default_value_t = 2048)]
        mem_limit_mb: usize,
        #[arg(long)]
        ffmpeg_dir: Option<String>,
    },
    /// Register or unregister the alpha-mesh-opt:// OS URL protocol (Windows HKCU, no Admin needed)
    RegisterProtocol {
        /// Path to alpha-mesh-optimizer.exe (defaults to sibling executable next to mesh-opt-cli)
        #[arg(long)]
        exe: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        unregister: bool,
    },
}

fn resolve_password(cli_pw: Option<String>) -> Option<String> {
    cli_pw
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("LEDSTUDIO_PASSWORD").ok().filter(|s| !s.is_empty()))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cancel = CancelToken::new();

    match cli.command {
        Commands::Analyze {
            input,
            mem_limit_mb,
            password,
        } => {
            let mem_bytes = mem_limit_mb.saturating_mul(1024 * 1024);
            let resolved_pw = resolve_password(password);
            match analyze_file_with_password(&input, mem_bytes, resolved_pw.as_deref(), &cancel) {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Optimize {
            input,
            output,
            ratio,
            error,
            max_tex,
            webp_quality,
            keep_textures,
            strip_textures,
            lock_meshes,
            unlock_auto,
            merge_static,
            preserve_instances,
            instance_min_count,
            fit_web,
            compat,
            optimize_characters,
            optimize_videos,
            video_max_height,
            video_max_fps,
            video_crf,
            video_codec,
            video_strip_audio,
            video_no_hw_accel,
            ffmpeg_dir,
            password,
            mem_limit_mb,
        } => {
            let resolved_pw = resolve_password(password);
            let video_config = if optimize_videos {
                Some(VideoJobConfig {
                    max_height: video_max_height,
                    max_fps: video_max_fps,
                    crf: video_crf,
                    codec: video_codec.into(),
                    strip_audio: video_strip_audio,
                    audio_kbps: 128,
                    target_size_mb: None,
                    hw_accel: !video_no_hw_accel,
                    ffmpeg_dir,
                })
            } else {
                None
            };
            let cfg = JobConfig {
                ratio,
                target_error: error,
                max_tex_size: if keep_textures { 0 } else { max_tex },
                webp_quality,
                strip_textures,
                use_auto_locks: !unlock_auto,
                merge_static_by_material: merge_static,
                preserve_instances,
                instance_min_count: instance_min_count.max(2),
                fit_web_budget: fit_web,
                export_compat: compat.into(),
                locked_meshes: lock_meshes.into_iter().collect::<HashSet<_>>(),
                memory_limit_bytes: mem_limit_mb.saturating_mul(1024 * 1024),
                password: resolved_pw,
                optimize_characters,
                optimize_videos,
                video_config,
            };
            match optimize_file(&input, &output, &cfg, &cancel, |_| {}) {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::VideoAnalyze { input, ffmpeg_dir } => {
            match analyze_video_file(&input, ffmpeg_dir.as_deref(), &cancel) {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::VideoOptimize {
            input,
            output,
            max_height,
            max_fps,
            crf,
            codec,
            strip_audio,
            audio_kbps,
            target_size_mb,
            no_hw_accel,
            ffmpeg_dir,
        } => {
            let vcfg = VideoJobConfig {
                max_height,
                max_fps,
                crf,
                codec: codec.into(),
                strip_audio,
                audio_kbps,
                target_size_mb,
                hw_accel: !no_hw_accel,
                ffmpeg_dir,
            };
            match optimize_video_file(&input, &output, &vcfg, &cancel, |_| {}) {
                Ok(report) => {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Serve {
            port,
            token,
            allow_null_origin,
            allow_origins,
            mem_limit_mb,
            ffmpeg_dir,
        } => {
            let bridge_cfg = BridgeConfig {
                port,
                token: token.filter(|s| !s.trim().is_empty()),
                allow_null_origin,
                extra_origins: allow_origins,
                default_mem_limit_mb: mem_limit_mb,
                ffmpeg_dir,
                ..Default::default()
            };
            if let Err(err) = bridge_cfg.validate() {
                eprintln!("Error: {err}");
                return ExitCode::FAILURE;
            }
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    eprintln!("Error initializing async runtime: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let res = rt.block_on(async move {
                let (tx, rx) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        let _ = tx.send(());
                    }
                });
                eprintln!(
                    "ALPHA Mesh Optimizer Local Bridge listening on http://127.0.0.1:{} (token: {}, press Ctrl+C to stop)",
                    bridge_cfg.port,
                    if bridge_cfg.token.is_some() { "enabled" } else { "off" }
                );
                serve_bridge(bridge_cfg, JobSlot::new(), rx).await
            });
            // serve() cancelled the bridge job on stop; bound the wait for its blocking worker.
            rt.shutdown_timeout(std::time::Duration::from_secs(10));
            match res {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("Error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::RegisterProtocol { exe, unregister } => {
            if unregister {
                match unregister_protocol_handler() {
                    Ok(()) => {
                        println!(
                            "{}",
                            serde_json::json!({ "ok": true, "scheme": PROTOCOL_SCHEME, "registered": false })
                        );
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("Error: {err}");
                        ExitCode::FAILURE
                    }
                }
            } else {
                // Only the GUI handles `--bridge-url`; never fall back to registering this CLI.
                let target_exe = exe.or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .map(|cur| cur.with_file_name("alpha-mesh-optimizer.exe"))
                        .filter(|sibling| sibling.is_file())
                });
                let Some(path) = target_exe else {
                    eprintln!("Error: alpha-mesh-optimizer.exe not found next to mesh-opt-cli; pass --exe <path to GUI>.");
                    return ExitCode::FAILURE;
                };
                match register_protocol_handler(&path) {
                    Ok(status) => {
                        println!("{}", serde_json::to_string_pretty(&status).unwrap());
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("Error: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
        }
    }
}

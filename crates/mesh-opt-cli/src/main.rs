use clap::{Parser, Subcommand, ValueEnum};
use mesh_opt_core::pipeline::{analyze_file_with_password, optimize_file};
use mesh_opt_core::types::{CancelToken, ExportCompatMode, JobConfig};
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
#[command(name = "mesh-opt-cli", about = "ALPHA Mesh Optimizer headless CLI")]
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
        #[arg(long, default_value_t = false)]
        no_hw_accel: bool,
        #[arg(long)]
        ffmpeg_dir: Option<String>,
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
    }
}

use clap::{Parser, Subcommand};
use mesh_opt_core::pipeline::{analyze_file_with_password, optimize_file};
use mesh_opt_core::types::{CancelToken, JobConfig};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::ExitCode;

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
        fit_web: bool,
        #[arg(long, default_value_t = false)]
        optimize_characters: bool,
        #[arg(long)]
        password: Option<String>,
        #[arg(long, default_value_t = 2048)]
        mem_limit_mb: usize,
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
            fit_web,
            optimize_characters,
            password,
            mem_limit_mb,
        } => {
            let resolved_pw = resolve_password(password);
            let cfg = JobConfig {
                ratio,
                target_error: error,
                max_tex_size: if keep_textures { 0 } else { max_tex },
                webp_quality,
                strip_textures,
                use_auto_locks: !unlock_auto,
                merge_static_by_material: merge_static,
                fit_web_budget: fit_web,
                locked_meshes: lock_meshes.into_iter().collect::<HashSet<_>>(),
                memory_limit_bytes: mem_limit_mb.saturating_mul(1024 * 1024),
                password: resolved_pw,
                optimize_characters,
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
    }
}

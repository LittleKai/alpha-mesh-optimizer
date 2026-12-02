use clap::{Parser, Subcommand};
use mesh_opt_core::pipeline::{analyze_file, optimize_file};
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
    /// Analyze stage file and emit JSON spatial/density report
    Analyze {
        input: PathBuf,
        #[arg(long, default_value_t = 2048)]
        mem_limit_mb: usize,
    },
    /// Optimize stage file and write EXT_meshopt_compression GLB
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
        #[arg(long, default_value_t = 2048)]
        mem_limit_mb: usize,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cancel = CancelToken::new();

    match cli.command {
        Commands::Analyze {
            input,
            mem_limit_mb,
        } => {
            let mem_bytes = mem_limit_mb.saturating_mul(1024 * 1024);
            match analyze_file(&input, mem_bytes, &cancel) {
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
            mem_limit_mb,
        } => {
            let cfg = JobConfig {
                ratio,
                target_error: error,
                max_tex_size: if keep_textures { 0 } else { max_tex },
                webp_quality,
                strip_textures,
                use_auto_locks: !unlock_auto,
                merge_static_by_material: merge_static,
                locked_meshes: lock_meshes.into_iter().collect::<HashSet<_>>(),
                memory_limit_bytes: mem_limit_mb.saturating_mul(1024 * 1024),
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

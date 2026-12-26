use clap::{Parser, Subcommand, ValueEnum};
use mesh_opt_core::bridge::{serve as serve_bridge, BridgeConfig, DEFAULT_BRIDGE_PORT};
use mesh_opt_core::pipeline::{analyze_file_with_password, optimize_file};
use mesh_opt_core::protocol::{
    register_protocol_handler, unregister_protocol_handler, PROTOCOL_SCHEME,
};
use mesh_opt_core::types::{CancelToken, ExportCompatMode, JobConfig, JobSlot, SimplifyEngine};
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

#[derive(Clone, Copy, ValueEnum)]
enum CliSimplifyEngine {
    Legacy,
    WorldError,
}

impl From<CliSimplifyEngine> for SimplifyEngine {
    fn from(v: CliSimplifyEngine) -> Self {
        match v {
            CliSimplifyEngine::Legacy => SimplifyEngine::Legacy,
            CliSimplifyEngine::WorldError => SimplifyEngine::WorldError,
        }
    }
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
    Optimize(OptimizeArgs),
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

#[derive(clap::Args)]
struct OptimizeArgs {
    input: PathBuf,
    #[arg(short, long)]
    output: PathBuf,
    #[arg(long)]
    ratio: Option<f32>,
    #[arg(long)]
    error: Option<f32>,
    #[arg(long)]
    max_tex: Option<u32>,
    #[arg(long)]
    webp_quality: Option<f32>,
    #[arg(long, default_value_t = false)]
    keep_textures: bool,
    #[arg(long, default_value_t = false)]
    strip_textures: bool,
    #[arg(long = "lock-mesh")]
    lock_meshes: Vec<usize>,
    #[arg(long, default_value_t = false)]
    unlock_auto: bool,
    #[arg(long, default_value_t = false, conflicts_with = "no_merge_static")]
    merge_static: bool,
    #[arg(long, default_value_t = false)]
    no_merge_static: bool,
    #[arg(long, default_value_t = false, conflicts_with = "no_preserve_instances")]
    preserve_instances: bool,
    #[arg(long, default_value_t = false)]
    no_preserve_instances: bool,
    #[arg(long)]
    instance_min_count: Option<usize>,
    #[arg(long, default_value_t = false)]
    fit_web: bool,
    #[arg(long, default_value_t = false)]
    shape_first: bool,
    #[arg(long = "drop-mesh")]
    drop_meshes: Vec<usize>,
    #[arg(long, value_enum)]
    compat: Option<CliExportCompat>,
    /// Simplification engine (default: world-error; legacy kept for comparison)
    #[arg(long, value_enum)]
    engine: Option<CliSimplifyEngine>,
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
}

impl OptimizeArgs {
    fn to_job_config(&self, resolved_pw: Option<String>) -> JobConfig {
        let mut cfg = if self.fit_web {
            JobConfig::web_profile()
        } else {
            JobConfig::default()
        };
        if let Some(v) = self.ratio {
            cfg.ratio = v;
        }
        if let Some(v) = self.error {
            cfg.target_error = v;
        }
        if self.keep_textures {
            cfg.max_tex_size = 0;
        } else if let Some(v) = self.max_tex {
            cfg.max_tex_size = v;
        }
        if let Some(v) = self.webp_quality {
            cfg.webp_quality = v;
        }
        if self.strip_textures {
            cfg.strip_textures = true;
        }
        if self.unlock_auto {
            cfg.use_auto_locks = false;
        }
        if self.merge_static {
            cfg.merge_static_by_material = true;
        } else if self.no_merge_static {
            cfg.merge_static_by_material = false;
        }
        if self.preserve_instances {
            cfg.preserve_instances = true;
        } else if self.no_preserve_instances {
            cfg.preserve_instances = false;
        }
        if let Some(v) = self.instance_min_count {
            cfg.instance_min_count = v.max(2);
        }
        cfg.fit_web_budget = self.fit_web;
        cfg.shape_first = self.shape_first;
        cfg.drop_meshes = self.drop_meshes.iter().copied().collect::<HashSet<_>>();
        if let Some(c) = self.compat {
            cfg.export_compat = c.into();
        }
        if let Some(e) = self.engine {
            cfg.simplify_engine = e.into();
        }
        if cfg.simplify_engine == SimplifyEngine::Legacy && self.ratio.is_none() && self.fit_web {
            // Preserve byte-identical Legacy BIN parity against pre-3c baseline (ratio 0.5).
            cfg.ratio = 0.5;
        }
        cfg.locked_meshes = self.lock_meshes.iter().copied().collect::<HashSet<_>>();
        cfg.memory_limit_bytes = self.mem_limit_mb.saturating_mul(1024 * 1024);
        cfg.password = resolved_pw;
        cfg.optimize_characters = self.optimize_characters;
        cfg.optimize_videos = self.optimize_videos;
        cfg.video_config = if self.optimize_videos {
            Some(VideoJobConfig {
                max_height: self.video_max_height,
                max_fps: self.video_max_fps,
                crf: self.video_crf,
                codec: self.video_codec.into(),
                strip_audio: self.video_strip_audio,
                audio_kbps: 128,
                target_size_mb: None,
                hw_accel: !self.video_no_hw_accel,
                ffmpeg_dir: self.ffmpeg_dir.clone(),
            })
        } else {
            None
        };
        cfg
    }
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
        Commands::Optimize(args) => {
            let resolved_pw = resolve_password(args.password.clone());
            let cfg = args.to_job_config(resolved_pw);
            match optimize_file(&args.input, &args.output, &cfg, &cancel, |_| {}) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_opt_core::bridge::BridgeMeshOptions;
    use mesh_opt_core::types::WEB_PROFILE_VERSION;
    use std::fs;

    fn parse_optimize_cfg(extra: &[&str]) -> JobConfig {
        let mut argv = vec!["mesh-opt-cli", "optimize", "in.glb", "-o", "out.glb"];
        argv.extend_from_slice(extra);
        let cli = Cli::try_parse_from(argv).expect("CLI parse should succeed");
        match cli.command {
            Commands::Optimize(args) => args.to_job_config(None),
            _ => panic!("expected Optimize"),
        }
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
    fn cli_fit_web_and_legacy_defaults() {
        assert_eq!(parse_optimize_cfg(&[]), JobConfig::default());
        assert_eq!(parse_optimize_cfg(&["--fit-web"]), JobConfig::web_profile());

        let no_inst = parse_optimize_cfg(&["--fit-web", "--no-preserve-instances"]);
        assert!(!no_inst.preserve_instances);
        assert!(no_inst.merge_static_by_material);
        assert!(no_inst.fit_web_budget);

        let no_merge = parse_optimize_cfg(&["--fit-web", "--no-merge-static"]);
        assert!(!no_merge.merge_static_by_material);
        assert!(no_merge.preserve_instances);

        let custom_ratio = parse_optimize_cfg(&["--fit-web", "--ratio", "0.35"]);
        assert_eq!(custom_ratio.ratio, 0.35);
        assert!(custom_ratio.preserve_instances);
        assert!(custom_ratio.merge_static_by_material);

        let we_fit = parse_optimize_cfg(&["--fit-web"]);
        assert_eq!(we_fit.simplify_engine, SimplifyEngine::WorldError);
        assert_eq!(we_fit.ratio, 1.0);

        let legacy_fit = parse_optimize_cfg(&["--fit-web", "--engine", "legacy"]);
        assert_eq!(legacy_fit.simplify_engine, SimplifyEngine::Legacy);
        assert_eq!(legacy_fit.ratio, 0.5);

        let legacy_fit_custom =
            parse_optimize_cfg(&["--fit-web", "--engine", "legacy", "--ratio", "0.4"]);
        assert_eq!(legacy_fit_custom.simplify_engine, SimplifyEngine::Legacy);
        assert_eq!(legacy_fit_custom.ratio, 0.4);
    }

    #[test]
    fn bug_10_cli_fit_web_and_bridge_produce_identical_glb() {
        let dir = std::env::temp_dir().join(format!(
            "amo-bug10-cli-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let in_path = dir.join("stage.glb");
        let out_cli = dir.join("out_cli.glb");
        let out_bridge = dir.join("out_bridge.glb");
        fs::write(&in_path, build_instanced_stage_glb()).unwrap();

        let cfg_cli = parse_optimize_cfg(&["--fit-web"]);
        let bridge_dto: BridgeMeshOptions = serde_json::from_str(r#"{"kind":"stage"}"#).unwrap();
        let cfg_bridge = bridge_dto.into_job_config(2048).unwrap();
        assert_eq!(cfg_cli, cfg_bridge);
        assert_eq!(cfg_cli, JobConfig::web_profile());

        let cancel = CancelToken::new();
        let rep_cli = optimize_file(&in_path, &out_cli, &cfg_cli, &cancel, |_| {}).unwrap();
        let rep_bridge = optimize_file(&in_path, &out_bridge, &cfg_bridge, &cancel, |_| {}).unwrap();

        assert!(rep_cli.preserved_instances);
        assert_eq!(rep_cli.profile_version, WEB_PROFILE_VERSION);
        assert_eq!(rep_cli.effective_config, rep_bridge.effective_config);
        assert_eq!(fs::read(&out_cli).unwrap(), fs::read(&out_bridge).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }
}

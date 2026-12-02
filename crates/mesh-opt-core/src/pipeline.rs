use crate::analyze::{analyze_scene, classify_mesh_lock};
use crate::glb_writer::{encode_scene_glb, write_glb_atomic};
use crate::ingest::load_stage_scene;
use crate::meshopt_facade::{
    init_meshopt_once, optimize_cache_and_fetch, simplify_with_attributes_checked,
};
use crate::texture::process_textures;
use crate::types::{
    AnalysisReport, CancelToken, JobConfig, MeshOptResultItem, OptError, OptimizationReport,
    ProgressEvent, StageMesh, StageScene, WEB_IMPORT_MAX_TRIS,
};
use crate::weld::weld_mesh;
use rayon::prelude::*;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

pub(crate) fn is_ledstudio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ledstudio"))
}

pub(crate) fn ensure_distinct_paths(in_path: &Path, out_path: &Path) -> Result<(), OptError> {
    let in_canon = in_path.canonicalize().map_err(OptError::Io)?;
    if let Ok(out_canon) = out_path.canonicalize() {
        if in_canon == out_canon {
            return Err(OptError::SameInputOutputPath);
        }
    } else if let (Some(in_parent), Some(out_parent), Some(in_name), Some(out_name)) = (
        in_path.parent().and_then(|p| p.canonicalize().ok()),
        out_path.parent().and_then(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".").canonicalize().ok()
            } else {
                p.canonicalize().ok()
            }
        }),
        in_path.file_name().and_then(|s| s.to_str()),
        out_path.file_name().and_then(|s| s.to_str()),
    ) {
        if in_parent == out_parent && in_name.eq_ignore_ascii_case(out_name) {
            return Err(OptError::SameInputOutputPath);
        }
    }
    Ok(())
}

pub fn analyze_file(
    path: &Path,
    memory_limit_bytes: usize,
    cancel: &CancelToken,
) -> Result<AnalysisReport, OptError> {
    analyze_file_with_password(path, memory_limit_bytes, None, cancel)
}

pub fn analyze_file_with_password(
    path: &Path,
    memory_limit_bytes: usize,
    password: Option<&str>,
    cancel: &CancelToken,
) -> Result<AnalysisReport, OptError> {
    if is_ledstudio_path(path) {
        return crate::ledstudio::analyze_ledstudio_file(path, memory_limit_bytes, password, cancel);
    }
    let file_bytes = fs::metadata(path)?.len();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("model")
        .to_string();
    let scene = load_stage_scene(path, memory_limit_bytes, cancel)?;
    let report = analyze_scene(&scene, &file_name, file_bytes);
    drop(scene);
    Ok(report)
}

pub(crate) struct OptimizedSceneOutput {
    pub glb_bytes: Vec<u8>,
    pub before_tris: usize,
    pub after_tris: usize,
    pub before_mesh_count: usize,
    pub mesh_count: usize,
    pub texture_count: usize,
    pub exceeds_web_tri_cap: bool,
    pub post_heavy: bool,
    pub post_reasons: Vec<String>,
    pub warnings: Vec<String>,
    pub mesh_results: Vec<MeshOptResultItem>,
}

pub(crate) fn optimize_loaded_scene<F>(
    mut scene: StageScene,
    display_name: &str,
    input_bytes_for_analysis: u64,
    extra_auto_locks: &HashSet<usize>,
    config: &JobConfig,
    cancel: &CancelToken,
    on_progress: &mut F,
) -> Result<OptimizedSceneOutput, OptError>
where
    F: FnMut(ProgressEvent) + Send,
{
    init_meshopt_once();
    cancel.check()?;

    let pre_analysis = analyze_scene(&scene, display_name, input_bytes_for_analysis);

    let mut animated_mesh_flags = vec![false; scene.meshes.len()];
    for nd in &scene.nodes {
        if nd.is_animated {
            if let Some(mi) = nd.mesh_index {
                if mi < animated_mesh_flags.len() {
                    animated_mesh_flags[mi] = true;
                }
            }
        }
    }

    let mut locked_set: HashSet<usize> = config.locked_meshes.clone();
    for (idx, m) in scene.meshes.iter().enumerate() {
        let (hard, auto, _) = classify_mesh_lock(m, animated_mesh_flags[idx]);
        if hard || (config.use_auto_locks && (auto || extra_auto_locks.contains(&idx))) {
            locked_set.insert(idx);
        }
    }

    let ratio = config.ratio.clamp(0.05, 0.95);
    let target_error = config.target_error.clamp(0.001, 0.25);
    let total_meshes = scene.meshes.len();
    let completed = AtomicUsize::new(0);

    on_progress(ProgressEvent {
        phase: "simplify".to_string(),
        done: 0,
        total: total_meshes,
        message: format!("Optimizing {total_meshes} mesh(es)..."),
    });

    let mesh_outcomes: Result<Vec<(StageMesh, MeshOptResultItem)>, OptError> = scene
        .meshes
        .par_iter()
        .enumerate()
        .map(|(idx, mesh)| {
            cancel.check()?;
            let before_tris = mesh.tri_count();
            let (hard, _, hard_reason) = classify_mesh_lock(mesh, animated_mesh_flags[idx]);
            let is_locked = hard || locked_set.contains(&idx);
            let welded = weld_mesh(mesh, 1e-4)?;

            let mut after_tris = before_tris;
            let mut actual_error = 0.0f32;
            let mut skipped = true;
            let mut reason = if hard {
                hard_reason.to_string()
            } else if is_locked {
                "locked".to_string()
            } else {
                "target_not_smaller".to_string()
            };

            let (final_pos, final_nrm, final_uv, final_idx) = if !is_locked {
                let target_tris = ((before_tris as f32) * ratio).round().max(4.0) as usize;
                let target_idx = target_tris * 3;
                if target_idx < welded.indices.len() {
                    match simplify_with_attributes_checked(
                        &welded.positions,
                        &welded.normals,
                        &welded.uvs,
                        &welded.indices,
                        None,
                        target_idx,
                        target_error,
                        true,
                    )? {
                        Some(sim) => {
                            after_tris = sim.indices.len() / 3;
                            actual_error = sim.actual_error;
                            skipped = false;
                            reason = "simplified".to_string();
                            (sim.positions, sim.normals, sim.uvs, sim.indices)
                        }
                        None => {
                            reason = "no_reduction".to_string();
                            optimize_cache_and_fetch(
                                &welded.positions,
                                &welded.normals,
                                &welded.uvs,
                                &welded.indices,
                            )?
                        }
                    }
                } else {
                    optimize_cache_and_fetch(
                        &welded.positions,
                        &welded.normals,
                        &welded.uvs,
                        &welded.indices,
                    )?
                }
            } else {
                optimize_cache_and_fetch(
                    &welded.positions,
                    &welded.normals,
                    &welded.uvs,
                    &welded.indices,
                )?
            };

            let out_mesh = StageMesh {
                id: mesh.id,
                name: mesh.name.clone(),
                positions: final_pos,
                normals: final_nrm,
                uvs: final_uv,
                indices: final_idx,
                material_index: mesh.material_index,
                has_skin_or_morph: mesh.has_skin_or_morph,
            };
            let item = MeshOptResultItem {
                index: idx,
                name: mesh.name.clone(),
                before_tris,
                after_tris,
                actual_error,
                skipped,
                reason,
            };
            completed.fetch_add(1, Ordering::Relaxed);
            Ok((out_mesh, item))
        })
        .collect();

    let pairs = mesh_outcomes?;
    cancel.check()?;
    on_progress(ProgressEvent {
        phase: "simplify".to_string(),
        done: total_meshes,
        total: total_meshes,
        message: format!("Simplified {total_meshes}/{total_meshes} meshes."),
    });

    let mut next_meshes = Vec::with_capacity(pairs.len());
    let mut mesh_results = Vec::with_capacity(pairs.len());
    for (m, r) in pairs {
        next_meshes.push(m);
        mesh_results.push(r);
    }
    scene.meshes = next_meshes;

    if config.merge_static_by_material {
        on_progress(ProgressEvent {
            phase: "merge".to_string(),
            done: 0,
            total: 1,
            message: "Merging static meshes by material...".to_string(),
        });
        let merged = crate::merge::merge_static_by_material(&mut scene, &locked_set, cancel)?;
        cancel.check()?;
        on_progress(ProgressEvent {
            phase: "merge".to_string(),
            done: 1,
            total: 1,
            message: format!("Merged {merged} static mesh instance(s)."),
        });
    }

    let tex_total = scene.textures.len();
    on_progress(ProgressEvent {
        phase: "textures".to_string(),
        done: 0,
        total: tex_total.max(1),
        message: format!("Processing {tex_total} texture(s)..."),
    });
    let encoded_textures = process_textures(
        &scene.textures,
        config.max_tex_size,
        config.webp_quality,
        config.strip_textures,
        cancel,
        |done, total| {
            on_progress(ProgressEvent {
                phase: "textures".to_string(),
                done,
                total,
                message: format!("Encoded texture {done}/{total}"),
            });
        },
    )?;

    cancel.check()?;
    on_progress(ProgressEvent {
        phase: "encode_glb".to_string(),
        done: 0,
        total: 1,
        message: "Packing EXT_meshopt_compression GLB...".to_string(),
    });
    let glb_bytes = encode_scene_glb(&scene, &encoded_textures)?;
    let glb_len = glb_bytes.len() as u64;

    if config.strip_textures {
        scene.textures.clear();
    } else {
        for (tex, enc_opt) in scene.textures.iter_mut().zip(encoded_textures.iter()) {
            if let Some(enc) = enc_opt {
                tex.width = enc.width;
                tex.height = enc.height;
            } else {
                tex.width = 0;
                tex.height = 0;
            }
        }
    }

    let post_analysis = analyze_scene(&scene, "optimized.glb", glb_len);
    let before_tris = pre_analysis.total_tris;
    let after_tris = post_analysis.total_tris;

    let mut warnings = scene.warnings;
    let exceeds_web_tri_cap = after_tris > WEB_IMPORT_MAX_TRIS;
    if exceeds_web_tri_cap {
        warnings.push(format!(
            "Output still has {after_tris} triangles (> {WEB_IMPORT_MAX_TRIS} web import cap in ALPHA LED Studio). Try a lower ratio."
        ));
    }

    Ok(OptimizedSceneOutput {
        glb_bytes,
        before_tris,
        after_tris,
        before_mesh_count: pre_analysis.mesh_count,
        mesh_count: post_analysis.mesh_count,
        texture_count: encoded_textures.iter().filter(|t| t.is_some()).count(),
        exceeds_web_tri_cap,
        post_heavy: post_analysis.heavy,
        post_reasons: post_analysis.reasons,
        warnings,
        mesh_results,
    })
}

pub fn optimize_file<F>(
    in_path: &Path,
    out_path: &Path,
    config: &JobConfig,
    cancel: &CancelToken,
    mut on_progress: F,
) -> Result<OptimizationReport, OptError>
where
    F: FnMut(ProgressEvent) + Send,
{
    ensure_distinct_paths(in_path, out_path)?;
    if is_ledstudio_path(in_path) {
        return crate::ledstudio::optimize_ledstudio_file(
            in_path,
            out_path,
            config,
            cancel,
            &mut on_progress,
        );
    }

    let started = Instant::now();
    init_meshopt_once();

    let input_bytes = fs::metadata(in_path)?.len();
    on_progress(ProgressEvent {
        phase: "ingest".to_string(),
        done: 0,
        total: 1,
        message: "Loading 3D stage scene...".to_string(),
    });
    let scene = load_stage_scene(in_path, config.memory_limit_bytes, cancel)?;
    cancel.check()?;

    let in_name = in_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("model");
    let empty_locks = HashSet::new();
    let out = optimize_loaded_scene(
        scene,
        in_name,
        input_bytes,
        &empty_locks,
        config,
        cancel,
        &mut on_progress,
    )?;

    let output_bytes = out.glb_bytes.len() as u64;
    write_glb_atomic(out_path, &out.glb_bytes)?;

    let byte_savings_pct = if input_bytes > 0 {
        ((1.0 - (output_bytes as f64 / input_bytes as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let tri_savings_pct = if out.before_tris > 0 {
        ((1.0 - (out.after_tris as f64 / out.before_tris as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    on_progress(ProgressEvent {
        phase: "done".to_string(),
        done: 1,
        total: 1,
        message: "Done".to_string(),
    });

    Ok(OptimizationReport {
        input_path: in_path.to_string_lossy().into_owned(),
        output_path: out_path.to_string_lossy().into_owned(),
        input_bytes,
        output_bytes,
        byte_savings_pct,
        before_tris: out.before_tris,
        after_tris: out.after_tris,
        tri_savings_pct,
        before_mesh_count: out.before_mesh_count,
        mesh_count: out.mesh_count,
        texture_count: out.texture_count,
        elapsed_ms: started.elapsed().as_millis() as u64,
        exceeds_web_tri_cap: out.exceeds_web_tri_cap,
        post_heavy: out.post_heavy,
        post_reasons: out.post_reasons,
        warnings: out.warnings,
        mesh_results: out.mesh_results,
        is_ledstudio: false,
        output_kind: "glb".to_string(),
        characters_optimized: 0,
        character_bytes_before: 0,
        character_bytes_after: 0,
    })
}

pub fn run_quick_cancel_smoke(scene: &StageScene, cancel: &CancelToken) -> Result<(), OptError> {
    cancel.cancel();
    scene.meshes.par_iter().try_for_each(|_| cancel.check())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StageNode;

    #[test]
    fn pipeline_refuses_in_place_overwrite() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_inplace");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("stage.obj");
        fs::write(&file, "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n").unwrap();

        let err = optimize_file(&file, &file, &JobConfig::default(), &CancelToken::new(), |_| {})
            .unwrap_err();
        assert!(matches!(err, OptError::SameInputOutputPath));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipeline_cancel_token_aborts_immediately() {
        let scene = StageScene {
            name: "CancelTest".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "N".to_string(),
                matrix: [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
            }],
            meshes: vec![StageMesh {
                id: 0,
                name: "M".to_string(),
                positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                normals: vec![[0.0, 0.0, 1.0]; 3],
                uvs: vec![[0.0, 0.0]; 3],
                indices: vec![0, 1, 2],
                material_index: Some(0),
                has_skin_or_morph: false,
            }],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let t0 = Instant::now();
        let err = run_quick_cancel_smoke(&scene, &CancelToken::new()).unwrap_err();
        assert!(matches!(err, OptError::Cancelled));
        assert!(t0.elapsed().as_millis() < 500);
    }

    #[test]
    fn pipeline_merge_static_reduces_mesh_count_and_reports_post_status() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_pipeline_merge");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let in_obj = dir.join("multi.obj");
        let out_glb = dir.join("multi-opt.glb");

        let obj = "\
mtllib none
o TrussPart_1
v 0 0 0
v 1 0 0
v 1 1 0
v 0 1 0
f 1 2 3
f 1 3 4
o TrussPart_2
v 3 0 0
v 4 0 0
v 4 1 0
v 3 1 0
f 5 6 7
f 5 7 8
o Main_LED
v 0 2 0
v 2 2 0
v 2 4 0
v 0 4 0
f 9 10 11
f 9 11 12
";
        fs::write(&in_obj, obj).unwrap();

        let cfg = JobConfig {
            merge_static_by_material: true,
            ..Default::default()
        };
        let report = optimize_file(&in_obj, &out_glb, &cfg, &CancelToken::new(), |_| {}).unwrap();

        assert_eq!(report.before_mesh_count, 3);
        assert_eq!(report.mesh_count, 2); // TrussPart_1 + TrussPart_2 merged, Main_LED kept separate
        assert_eq!(report.before_tris, 6);
        assert_eq!(report.after_tris, 6);
        assert!(!report.post_heavy);
        assert!(report.post_reasons.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}

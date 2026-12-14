use crate::analyze::{
    analyze_scene, classify_mesh_lock_for_nodes, collect_mesh_node_metadata,
    estimate_encoded_texture_vram_bytes, estimate_texture_vram_bytes, evaluate_web_hard_block,
};
use crate::glb_writer::{encode_scene_glb_with_stamp, write_glb_atomic};
use crate::ingest::load_stage_scene;
use crate::meshopt_facade::{
    init_meshopt_once, optimize_cache_and_fetch, simplify_sloppy_checked,
    simplify_with_attributes_checked,
};
use crate::texture::process_textures;
use crate::types::{
    AlphaOptimizerStamp, AnalysisReport, CancelToken, JobConfig, MeshOptResultItem, OptError,
    OptimizationReport, ProgressEvent, StageMesh, StageScene, WEB_IMPORT_MAX_TRIS,
    WEB_STAGE_MAX_BYTES, WEB_STAGE_MAX_MESHES, WEB_STAGE_MAX_TEX_VRAM_BYTES, WEB_STAGE_MAX_TRIS,
    WEB_STAGE_TARGET_TRIS,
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
    pub web_ready: bool,
    pub web_blocking_reasons: Vec<String>,
    pub decoded_meshopt_bytes: usize,
    pub passes_run: u32,
    pub warnings: Vec<String>,
    pub mesh_results: Vec<MeshOptResultItem>,
}

fn should_adopt_texture_retry(
    cur_bytes: usize,
    retry_bytes: usize,
    cur_vram: u64,
    retry_vram: u64,
) -> bool {
    let bytes_over = (cur_bytes as u64) > WEB_STAGE_MAX_BYTES;
    let vram_over = cur_vram > WEB_STAGE_MAX_TEX_VRAM_BYTES;
    let improves_vram = vram_over
        && retry_vram < cur_vram
        && ((retry_bytes as u64) <= WEB_STAGE_MAX_BYTES || retry_bytes <= cur_bytes);
    let improves_bytes = bytes_over && retry_bytes < cur_bytes;
    improves_vram || improves_bytes
}

fn expanded_tris_breakdown(
    scene: &StageScene,
    inst_counts: &[usize],
    animated_flags: &[bool],
    locked_set: &HashSet<usize>,
) -> (usize, usize, usize) {
    let mut total = 0usize;
    let mut locked = 0usize;
    let mut reducible = 0usize;
    for (idx, m) in scene.meshes.iter().enumerate() {
        let count = inst_counts.get(idx).copied().unwrap_or(0);
        if count == 0 {
            continue;
        }
        let m_tris = m.tri_count();
        let exp = m_tris.saturating_mul(count);
        total = total.saturating_add(exp);
        if locked_set.contains(&idx)
            || animated_flags.get(idx).copied().unwrap_or(false)
            || m_tris < 24
            || m.has_skin_or_morph
        {
            locked = locked.saturating_add(exp);
        } else {
            reducible = reducible.saturating_add(exp);
        }
    }
    (total, locked, reducible)
}

#[allow(clippy::too_many_arguments)]
fn run_qem_convergence_pass(
    scene: &mut StageScene,
    mesh_results: &mut [MeshOptResultItem],
    locked_set: &HashSet<usize>,
    animated_flags: &[bool],
    inst_counts: &[usize],
    ratio: f32,
    target_error: f32,
    lock_border: bool,
    cancel: &CancelToken,
) -> Result<bool, OptError> {
    let ratio = ratio.clamp(0.03, 0.92);
    let outcomes: Result<Vec<(StageMesh, Option<f32>)>, OptError> = scene
        .meshes
        .par_iter()
        .enumerate()
        .map(|(idx, mesh)| {
            cancel.check()?;
            let before_tris = mesh.tri_count();
            let is_locked = locked_set.contains(&idx)
                || animated_flags.get(idx).copied().unwrap_or(false)
                || mesh.has_skin_or_morph
                || before_tris < 24
                || inst_counts.get(idx).copied().unwrap_or(0) == 0;
            if is_locked {
                return Ok((mesh.clone(), None));
            }
            let target_tris = ((before_tris as f32) * ratio).round().max(4.0) as usize;
            let target_idx = target_tris * 3;
            if target_idx >= mesh.indices.len() {
                return Ok((mesh.clone(), None));
            }
            let welded = weld_mesh(mesh, 1e-4)?;
            match simplify_with_attributes_checked(
                &welded.positions,
                &welded.normals,
                &welded.uvs,
                &welded.indices,
                None,
                target_idx,
                target_error,
                lock_border,
            )? {
                Some(sim) if sim.indices.len() < mesh.indices.len() => Ok((
                    StageMesh {
                        id: mesh.id,
                        name: mesh.name.clone(),
                        positions: sim.positions,
                        normals: sim.normals,
                        uvs: sim.uvs,
                        indices: sim.indices,
                        material_index: mesh.material_index,
                        has_skin_or_morph: mesh.has_skin_or_morph,
                    },
                    Some(sim.actual_error),
                )),
                _ => Ok((mesh.clone(), None)),
            }
        })
        .collect();

    let pairs = outcomes?;
    let mut changed = false;
    let mut next = Vec::with_capacity(pairs.len());
    for (idx, (m, err_opt)) in pairs.into_iter().enumerate() {
        if let Some(err) = err_opt {
            changed = true;
            if let Some(res) = mesh_results.get_mut(idx) {
                res.after_tris = m.tri_count();
                res.actual_error = res.actual_error.max(err);
                res.skipped = false;
                res.reason = "simplified_web_fit".to_string();
            }
        }
        next.push(m);
    }
    scene.meshes = next;
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
fn run_sloppy_convergence_pass(
    scene: &mut StageScene,
    mesh_results: &mut [MeshOptResultItem],
    locked_set: &HashSet<usize>,
    animated_flags: &[bool],
    inst_counts: &[usize],
    target_total_tris: usize,
    target_error: f32,
    cancel: &CancelToken,
) -> Result<bool, OptError> {
    let (mut current_total, locked_tris, reducible_tris) =
        expanded_tris_breakdown(scene, inst_counts, animated_flags, locked_set);
    if current_total <= target_total_tris || reducible_tris == 0 {
        return Ok(false);
    }

    let desired_reducible = target_total_tris.saturating_sub(locked_tris);
    let base_ratio = ((desired_reducible as f32) / (reducible_tris as f32)).clamp(0.04, 0.85);

    // Sort candidate meshes by expanded triangle weight (heaviest first) so light details stay crisp
    let mut candidates: Vec<(usize, usize)> = scene
        .meshes
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| {
            let cnt = inst_counts.get(idx).copied().unwrap_or(0);
            let is_locked = locked_set.contains(&idx)
                || animated_flags.get(idx).copied().unwrap_or(false)
                || m.has_skin_or_morph
                || m.tri_count() < 24
                || cnt == 0;
            if is_locked {
                None
            } else {
                Some((idx, m.tri_count().saturating_mul(cnt)))
            }
        })
        .collect();
    candidates.sort_by_key(|&(_, w)| std::cmp::Reverse(w));

    let mut changed = false;
    for (idx, _) in candidates {
        cancel.check()?;
        if current_total <= target_total_tris {
            break;
        }
        let mesh = &scene.meshes[idx];
        let cnt = inst_counts.get(idx).copied().unwrap_or(1);
        let before_tris = mesh.tri_count();
        let target_tris = ((before_tris as f32) * base_ratio).round().max(4.0) as usize;
        let target_idx = target_tris * 3;
        if target_idx >= mesh.indices.len() {
            continue;
        }
        let welded = weld_mesh(mesh, 1e-4)?;
        if let Some(sim) = simplify_sloppy_checked(
            &welded.positions,
            &welded.normals,
            &welded.uvs,
            &welded.indices,
            target_idx,
            target_error,
        )? {
            let after_tris = sim.indices.len() / 3;
            if after_tris < before_tris {
                let saved = (before_tris - after_tris).saturating_mul(cnt);
                current_total = current_total.saturating_sub(saved);
                scene.meshes[idx] = StageMesh {
                    id: mesh.id,
                    name: mesh.name.clone(),
                    positions: sim.positions,
                    normals: sim.normals,
                    uvs: sim.uvs,
                    indices: sim.indices,
                    material_index: mesh.material_index,
                    has_skin_or_morph: mesh.has_skin_or_morph,
                };
                if let Some(res) = mesh_results.get_mut(idx) {
                    res.after_tris = after_tris;
                    res.actual_error = res.actual_error.max(sim.actual_error);
                    res.skipped = false;
                    res.reason = "simplified_sloppy".to_string();
                }
                changed = true;
            }
        }
    }
    Ok(changed)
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

    let (animated_mesh_flags, mesh_node_names, _) = collect_mesh_node_metadata(&scene);

    let mut locked_set: HashSet<usize> = config.locked_meshes.clone();
    for (idx, m) in scene.meshes.iter().enumerate() {
        let mat = m.material_index.and_then(|mi| scene.materials.get(mi));
        let (hard, auto, _) =
            classify_mesh_lock_for_nodes(m, &mesh_node_names[idx], mat, animated_mesh_flags[idx]);
        if hard || (config.use_auto_locks && (auto || extra_auto_locks.contains(&idx))) {
            locked_set.insert(idx);
        }
    }

    let mut ratio = config.ratio.clamp(0.05, 0.95);
    let mut target_error = config.target_error.clamp(0.001, 0.25);
    if config.fit_web_budget && pre_analysis.total_tris > WEB_STAGE_TARGET_TRIS {
        let rec_ratio = (pre_analysis.recommended_ratio_pct as f32 / 100.0).clamp(0.10, 0.95);
        if rec_ratio < ratio {
            ratio = rec_ratio;
        }
        if pre_analysis.recommended_target_error > target_error {
            target_error = pre_analysis.recommended_target_error;
        }
    }
    let total_meshes = scene.meshes.len();
    let completed = AtomicUsize::new(0);
    let mut passes_run: u32 = 1;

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
            let mat = mesh.material_index.and_then(|mi| scene.materials.get(mi));
            let (hard, _, hard_reason) = classify_mesh_lock_for_nodes(
                mesh,
                &mesh_node_names[idx],
                mat,
                animated_mesh_flags[idx],
            );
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

    let should_merge = config.merge_static_by_material
        || (config.fit_web_budget && pre_analysis.mesh_count > WEB_STAGE_MAX_MESHES);
    if should_merge {
        on_progress(ProgressEvent {
            phase: "merge".to_string(),
            done: 0,
            total: 1,
            message: "Merging static meshes by material...".to_string(),
        });
        let (merged, remapped_locked) =
            crate::merge::merge_static_by_material_with_remap(&mut scene, &locked_set, cancel)?;
        locked_set = remapped_locked;
        if merged > 0 {
            mesh_results = scene
                .meshes
                .iter()
                .enumerate()
                .map(|(idx, m)| {
                    let tris = m.tri_count();
                    let is_locked = locked_set.contains(&idx);
                    MeshOptResultItem {
                        index: idx,
                        name: m.name.clone(),
                        before_tris: tris,
                        after_tris: tris,
                        actual_error: 0.0,
                        skipped: is_locked,
                        reason: if is_locked {
                            "locked".to_string()
                        } else {
                            "merged".to_string()
                        },
                    }
                })
                .collect();
        }
        cancel.check()?;
        on_progress(ProgressEvent {
            phase: "merge".to_string(),
            done: 1,
            total: 1,
            message: format!("Merged {merged} static mesh instance(s)."),
        });
    }

    // Budget-convergent Web auto-fit loop (passes 2..4) when fit_web_budget is active
    if config.fit_web_budget {
        let (post_anim_flags, _, post_inst_counts) = collect_mesh_node_metadata(&scene);
        let (mut cur_tris, cur_locked_tris, cur_reducible_tris) =
            expanded_tris_breakdown(&scene, &post_inst_counts, &post_anim_flags, &locked_set);

        if cur_tris > WEB_STAGE_MAX_TRIS && cur_reducible_tris > 0 {
            let desired_red = WEB_STAGE_TARGET_TRIS.saturating_sub(cur_locked_tris);
            let pass2_ratio =
                ((desired_red as f32) / (cur_reducible_tris as f32) * 0.92).clamp(0.05, 0.90);
            on_progress(ProgressEvent {
                phase: "simplify".to_string(),
                done: total_meshes,
                total: total_meshes,
                message: format!(
                    "Auto-fitting Web budget (pass 2: {cur_tris} -> <= {WEB_STAGE_MAX_TRIS} tris)..."
                ),
            });
            let _ = run_qem_convergence_pass(
                &mut scene,
                &mut mesh_results,
                &locked_set,
                &post_anim_flags,
                &post_inst_counts,
                pass2_ratio,
                0.08,
                true,
                cancel,
            )?;
            passes_run += 1;
            let (next_tris, next_locked, next_red) =
                expanded_tris_breakdown(&scene, &post_inst_counts, &post_anim_flags, &locked_set);
            cur_tris = next_tris;

            if cur_tris > WEB_STAGE_MAX_TRIS && next_red > 0 {
                let pass3_ratio = ((WEB_STAGE_TARGET_TRIS.saturating_sub(next_locked) as f32)
                    / (next_red as f32)
                    * 0.90)
                    .clamp(0.04, 0.88);
                on_progress(ProgressEvent {
                    phase: "simplify".to_string(),
                    done: total_meshes,
                    total: total_meshes,
                    message: format!(
                        "Auto-fitting Web budget (pass 3 unlocked borders: {cur_tris} tris)..."
                    ),
                });
                let _ = run_qem_convergence_pass(
                    &mut scene,
                    &mut mesh_results,
                    &locked_set,
                    &post_anim_flags,
                    &post_inst_counts,
                    pass3_ratio,
                    0.18,
                    false,
                    cancel,
                )?;
                passes_run += 1;
                let (next_tris3, _, next_red3) = expanded_tris_breakdown(
                    &scene,
                    &post_inst_counts,
                    &post_anim_flags,
                    &locked_set,
                );
                cur_tris = next_tris3;

                if cur_tris > WEB_STAGE_MAX_TRIS && next_red3 > 0 {
                    on_progress(ProgressEvent {
                        phase: "simplify".to_string(),
                        done: total_meshes,
                        total: total_meshes,
                        message: format!(
                            "Auto-fitting Web budget (pass 4 sloppy fallback: {cur_tris} tris)..."
                        ),
                    });
                    let _ = run_sloppy_convergence_pass(
                        &mut scene,
                        &mut mesh_results,
                        &locked_set,
                        &post_anim_flags,
                        &post_inst_counts,
                        WEB_STAGE_TARGET_TRIS,
                        0.35,
                        cancel,
                    )?;
                    passes_run += 1;
                }
            }
        }
    }

    let tex_total = scene.textures.len();
    on_progress(ProgressEvent {
        phase: "textures".to_string(),
        done: 0,
        total: tex_total.max(1),
        message: format!("Processing {tex_total} texture(s)..."),
    });
    let effective_max_tex = if config.fit_web_budget && config.max_tex_size == 0 {
        2048
    } else if config.fit_web_budget {
        config.max_tex_size.min(2048)
    } else {
        config.max_tex_size
    };
    let mut encoded_textures = process_textures(
        &scene.textures,
        effective_max_tex,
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

    // Preliminary encode to measure exact byte size, texture VRAM, & Meshopt decoded bytes
    let (mut glb_bytes, mut decoded_meshopt_bytes) =
        encode_scene_glb_with_stamp(&scene, &encoded_textures, None)?;
    let mut cur_tex_vram = estimate_texture_vram_bytes(&scene.textures);

    // If fit_web_budget is active and file exceeds 30 MB or texture VRAM exceeds 128 MiB,
    // downscale textures (1024px @ 0.65, then 512px @ 0.65 only if VRAM still exceeds cap)
    // and adopt retry outputs only when they strictly improve the violated cap.
    if config.fit_web_budget && !config.strip_textures && !scene.textures.is_empty() {
        let retry_quality = config.webp_quality.min(0.65);
        let mut last_tried_cap: Option<u32> = None;
        for (step_idx, cap) in [1024u32, 512u32].into_iter().enumerate() {
            let bytes_over = (glb_bytes.len() as u64) > WEB_STAGE_MAX_BYTES;
            let vram_over = cur_tex_vram > WEB_STAGE_MAX_TEX_VRAM_BYTES;
            if step_idx == 0 && !bytes_over && !vram_over {
                break;
            }
            if step_idx > 0 && !vram_over {
                break;
            }
            let retry_tex_cap = if effective_max_tex == 0 {
                cap
            } else {
                effective_max_tex.min(cap)
            };
            if last_tried_cap == Some(retry_tex_cap) {
                continue;
            }
            last_tried_cap = Some(retry_tex_cap);

            let retry_textures = process_textures(
                &scene.textures,
                retry_tex_cap,
                retry_quality,
                false,
                cancel,
                |done, total| {
                    on_progress(ProgressEvent {
                        phase: "textures".to_string(),
                        done,
                        total,
                        message: format!(
                            "Compressing texture ({retry_tex_cap}px) for Web cap {done}/{total}"
                        ),
                    });
                },
            )?;
            let retry_vram = estimate_encoded_texture_vram_bytes(&retry_textures);
            let (retry_bytes, retry_decoded) =
                encode_scene_glb_with_stamp(&scene, &retry_textures, None)?;

            if should_adopt_texture_retry(
                glb_bytes.len(),
                retry_bytes.len(),
                cur_tex_vram,
                retry_vram,
            ) {
                encoded_textures = retry_textures;
                for (tex, enc_opt) in scene.textures.iter_mut().zip(encoded_textures.iter()) {
                    if let Some(enc) = enc_opt {
                        tex.width = enc.width;
                        tex.height = enc.height;
                    } else {
                        tex.width = 0;
                        tex.height = 0;
                    }
                }
                glb_bytes = retry_bytes;
                decoded_meshopt_bytes = retry_decoded;
                cur_tex_vram = retry_vram;
            }
        }
    }

    let post_analysis = analyze_scene(&scene, "optimized.glb", glb_bytes.len() as u64);
    let web_blocking_reasons = evaluate_web_hard_block(&post_analysis, decoded_meshopt_bytes);
    let web_ready = web_blocking_reasons.is_empty();

    let mut stamp = AlphaOptimizerStamp {
        schema: 1,
        tool_version: crate::core_version().to_string(),
        web_ready,
        fit_web_budget: config.fit_web_budget,
        expanded_tris: post_analysis.total_tris,
        draw_calls: post_analysis.mesh_count,
        decoded_meshopt_bytes,
        max_tex_dim: post_analysis.max_tex_dim,
    };
    let (mut stamped_bytes, mut stamped_decoded) =
        encode_scene_glb_with_stamp(&scene, &encoded_textures, Some(&stamp))?;
    let mut final_analysis = analyze_scene(&scene, "optimized.glb", stamped_bytes.len() as u64);
    let mut final_blocking_reasons = evaluate_web_hard_block(&final_analysis, stamped_decoded);
    let mut final_web_ready = final_blocking_reasons.is_empty();
    if final_web_ready != stamp.web_ready {
        stamp.web_ready = final_web_ready;
        let (re_bytes, re_decoded) =
            encode_scene_glb_with_stamp(&scene, &encoded_textures, Some(&stamp))?;
        stamped_bytes = re_bytes;
        stamped_decoded = re_decoded;
        final_analysis = analyze_scene(&scene, "optimized.glb", stamped_bytes.len() as u64);
        final_blocking_reasons = evaluate_web_hard_block(&final_analysis, stamped_decoded);
        final_web_ready = final_blocking_reasons.is_empty();
    }
    glb_bytes = stamped_bytes;
    decoded_meshopt_bytes = stamped_decoded;
    let before_tris = pre_analysis.total_tris;
    let after_tris = final_analysis.total_tris;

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
        mesh_count: final_analysis.mesh_count,
        texture_count: encoded_textures.iter().filter(|t| t.is_some()).count(),
        exceeds_web_tri_cap,
        post_heavy: final_analysis.heavy,
        post_reasons: final_analysis.reasons,
        web_ready: final_web_ready,
        web_blocking_reasons: final_blocking_reasons,
        decoded_meshopt_bytes,
        passes_run,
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
        videos_optimized: 0,
        video_bytes_before: 0,
        video_bytes_after: 0,
        crops_rescaled: 0,
        web_ready: out.web_ready,
        web_blocking_reasons: out.web_blocking_reasons,
        decoded_meshopt_bytes: out.decoded_meshopt_bytes,
        passes_run: out.passes_run,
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
        assert!(report.web_ready);
        assert!(report.web_blocking_reasons.is_empty());

        // Verify asset.extras.alphaMeshOptimizer stamp is embedded in output GLB
        let raw = fs::read(&out_glb).unwrap();
        let json_len = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) as usize;
        let root: serde_json::Value =
            serde_json::from_slice(&raw[20..20 + json_len]).unwrap();
        let stamp = &root["asset"]["extras"]["alphaMeshOptimizer"];
        assert_eq!(stamp["schema"].as_u64(), Some(1));
        assert_eq!(stamp["webReady"].as_bool(), Some(true));
        assert_eq!(stamp["drawCalls"].as_u64(), Some(2));

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_solid_png_bytes(w: u32, h: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([r, g, b, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    fn make_grid_mesh(id: usize, name: &str, segs: usize, scale: f32) -> StageMesh {
        let mut positions = Vec::with_capacity((segs + 1) * (segs + 1));
        let mut normals = Vec::with_capacity((segs + 1) * (segs + 1));
        let mut uvs = Vec::with_capacity((segs + 1) * (segs + 1));
        for y in 0..=segs {
            for x in 0..=segs {
                let fx = x as f32 / segs as f32;
                let fy = y as f32 / segs as f32;
                let z = 0.04 * (fx * std::f32::consts::PI * 2.0).sin() * (fy * std::f32::consts::PI * 2.0).cos();
                positions.push([fx * scale, fy * scale, z]);
                normals.push([0.0, 0.0, 1.0]);
                uvs.push([fx, fy]);
            }
        }
        let mut indices = Vec::with_capacity(segs * segs * 6);
        let stride = (segs + 1) as u32;
        for y in 0..segs as u32 {
            for x in 0..segs as u32 {
                let a = y * stride + x;
                let b = a + 1;
                let c = a + stride;
                let d = c + 1;
                indices.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }
        StageMesh {
            id,
            name: name.to_string(),
            positions,
            normals,
            uvs,
            indices,
            material_index: Some(0),
            has_skin_or_morph: false,
        }
    }

    #[test]
    fn f1_and_f2_fit_web_downscales_high_vram_textures_without_regressing_retry() {
        use crate::types::{fnv1a_64, StageMaterial, TexturePayload};

        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        // 7 distinct 2048x2048 textures => ~149 MiB VRAM (> 128 MiB Web cap), < 1 MB GLB on disk
        let textures: Vec<TexturePayload> = (0..7u8)
            .map(|i| {
                let raw = make_solid_png_bytes(2048, 2048, i * 30, 80, 160);
                let hash = fnv1a_64(&raw);
                TexturePayload {
                    name: format!("mat_tex_{i}"),
                    mime_type: "image/png".to_string(),
                    raw_bytes: raw,
                    width: 2048,
                    height: 2048,
                    content_hash: hash,
                }
            })
            .collect();
        let materials: Vec<StageMaterial> = (0..7)
            .map(|i| StageMaterial {
                name: format!("mat_{i}"),
                base_color_texture: Some(i),
                ..Default::default()
            })
            .collect();
        let scene = StageScene {
            name: "HighVramStage".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "StageFloor".to_string(),
                matrix: identity,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
            }],
            meshes: vec![make_grid_mesh(0, "StageFloor", 2, 10.0)],
            materials,
            textures,
            has_animations: false,
            warnings: vec![],
        };

        let cfg = JobConfig {
            fit_web_budget: true,
            max_tex_size: 2048,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "high_vram.glb",
            512 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        assert!(
            out.web_ready,
            "Expected fit_web_budget to downscale high-VRAM textures to pass 128 MiB cap, blocking: {:?}",
            out.web_blocking_reasons
        );
        let json_len = u32::from_le_bytes([
            out.glb_bytes[12],
            out.glb_bytes[13],
            out.glb_bytes[14],
            out.glb_bytes[15],
        ]) as usize;
        let root: serde_json::Value =
            serde_json::from_slice(&out.glb_bytes[20..20 + json_len]).unwrap();
        let stamp = &root["asset"]["extras"]["alphaMeshOptimizer"];
        assert_eq!(stamp["webReady"].as_bool(), Some(true));
        assert_eq!(stamp["maxTexDim"].as_u64(), Some(1024));

        // F1 adoption predicate: never overwrite textures when retry fails to improve
        assert!(!should_adopt_texture_retry(
            32 * 1024 * 1024,
            32 * 1024 * 1024,
            10 * 1024 * 1024,
            10 * 1024 * 1024
        ));
        assert!(!should_adopt_texture_retry(
            32 * 1024 * 1024,
            33 * 1024 * 1024,
            10 * 1024 * 1024,
            10 * 1024 * 1024
        ));
        assert!(should_adopt_texture_retry(
            32 * 1024 * 1024,
            28 * 1024 * 1024,
            10 * 1024 * 1024,
            10 * 1024 * 1024
        ));
        assert!(should_adopt_texture_retry(
            5 * 1024 * 1024,
            5 * 1024 * 1024 + 512,
            150 * 1024 * 1024,
            40 * 1024 * 1024
        ));
        assert!(!should_adopt_texture_retry(
            5 * 1024 * 1024,
            35 * 1024 * 1024,
            150 * 1024 * 1024,
            40 * 1024 * 1024
        ));
    }

    fn make_border_heavy_strips(id: usize, name: &str, quad_count: usize) -> StageMesh {
        // Disconnected 1x1 quads: all vertices lie on open borders so border-locked QEM
        // stalls in passes 1-2, forcing pass 3 (unlocked borders) / pass 4 (sloppy) to run.
        let mut positions = Vec::with_capacity(quad_count * 4);
        let mut normals = Vec::with_capacity(quad_count * 4);
        let mut uvs = Vec::with_capacity(quad_count * 4);
        let mut indices = Vec::with_capacity(quad_count * 6);
        for s in 0..quad_count {
            let base = (s * 4) as u32;
            let ox = (s % 40) as f32 * 0.12;
            let oy = (s / 40) as f32 * 0.12;
            positions.extend_from_slice(&[
                [ox, oy, 0.0],
                [ox + 0.1, oy, 0.0],
                [ox + 0.1, oy + 0.1, 0.01],
                [ox, oy + 0.1, 0.0],
            ]);
            normals.extend_from_slice(&[[0.0, 0.0, 1.0]; 4]);
            uvs.extend_from_slice(&[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]);
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        StageMesh {
            id,
            name: name.to_string(),
            positions,
            normals,
            uvs,
            indices,
            material_index: Some(0),
            has_skin_or_morph: false,
        }
    }

    #[test]
    fn f5_and_f6_fit_web_convergence_updates_mesh_results_and_protects_untextured_led() {
        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        // Mesh 0: 1,000 disconnected quads (2,000 tris, border-locked) x 140 instances = 280,000 tris
        //         (passes 1-2 stall > 250k, forcing pass 3/4 convergence)
        // Mesh 1: 16x16 grid (512 tris) x 60 instances = 30,720 tris
        // Mesh 2: 4x4 grid (32 tris) x 40 instances = 1,280 tris (drops < 24 tris in pass 1/2)
        // Mesh 3: untextured planar LED_BACK_SCREEN (32 tris) => must stay locked at 32 tris
        let mut nodes = Vec::new();
        let mut root_nodes = Vec::new();
        for i in 0..140 {
            let mut m = identity;
            m[12] = (i % 14) as f32 * 6.0;
            m[14] = (i / 14) as f32 * 6.0;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Border_Part_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
            });
        }
        for i in 0..60 {
            let mut m = identity;
            m[12] = (i % 10) as f32 * 3.0;
            m[14] = (i / 10) as f32 * 3.0;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Heavy_Part_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
            });
        }
        for i in 0..40 {
            let mut m = identity;
            m[12] = (i % 10) as f32 * 0.5;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Med_Part_{i}"),
                matrix: m,
                mesh_index: Some(2),
                children: vec![],
                is_animated: false,
            });
        }
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "LED_BACK_SCREEN".to_string(),
            matrix: identity,
            mesh_index: Some(3),
            children: vec![],
            is_animated: false,
        });

        let scene = StageScene {
            name: "ConvergenceStage".to_string(),
            root_nodes,
            nodes,
            meshes: vec![
                make_border_heavy_strips(0, "Border_Part", 1000),
                make_grid_mesh(1, "Heavy_Part", 16, 2.0),
                make_grid_mesh(2, "Med_Part", 4, 1.0),
                make_grid_mesh(3, "LED_BACK_SCREEN", 4, 8.0),
            ],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let cfg = JobConfig {
            ratio: 0.90,
            target_error: 0.005,
            fit_web_budget: true,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "converge.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        assert!(
            out.passes_run >= 2,
            "Expected multi-pass convergence (passes_run >= 2), got {}",
            out.passes_run
        );
        assert!(
            out.after_tris <= WEB_STAGE_MAX_TRIS,
            "Expected convergence <= {WEB_STAGE_MAX_TRIS}, got {}",
            out.after_tris
        );
        assert!(out.web_ready, "Expected web_ready, blocking: {:?}", out.web_blocking_reasons);
        // LED_BACK_SCREEN (mesh 3) must retain all 32 triangles
        let led_res = out.mesh_results.iter().find(|r| r.name == "LED_BACK_SCREEN").unwrap();
        assert_eq!(led_res.after_tris, 32);
        // Expanded sum from mesh_results must match out.after_tris (no stale pass-1 counts)
        let border_res = out.mesh_results.iter().find(|r| r.name == "Border_Part").unwrap();
        let heavy_res = out.mesh_results.iter().find(|r| r.name == "Heavy_Part").unwrap();
        let med_res = out.mesh_results.iter().find(|r| r.name == "Med_Part").unwrap();
        let recomputed_after = border_res.after_tris * 140
            + heavy_res.after_tris * 60
            + med_res.after_tris * 40
            + led_res.after_tris;
        assert_eq!(recomputed_after, out.after_tris);
    }
}

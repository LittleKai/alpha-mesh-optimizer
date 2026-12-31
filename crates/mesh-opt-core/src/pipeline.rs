use crate::analyze::{
    analyze_scene, classify_mesh_lock_for_nodes, collect_mesh_node_metadata,
    collect_mesh_world_scales, estimate_encoded_texture_vram_bytes, estimate_texture_vram_bytes,
    evaluate_post_weight_instanced, evaluate_web_hard_block, evaluate_web_hard_block_instanced,
};
use crate::glb_writer::{encode_scene_glb_with_options, write_glb_atomic};
use crate::ingest::load_stage_scene;
use crate::meshopt_facade::{
    compute_indexed_aabb_extents, compute_surface_area, count_structural_components,
    init_meshopt_once, optimize_cache_and_fetch_ext, preserves_ref_bounds_and_area,
    simplify_sloppy_with_guard_ext, simplify_with_options_ext, CompactOptimizedMesh,
    SIMPLIFY_ERROR_ABSOLUTE, SIMPLIFY_LOCK_BORDER, SIMPLIFY_PERMISSIVE, SIMPLIFY_PRUNE,
};
use crate::quality::{build_quality_report, measure_meshes_parallel, MeasureSpec};
use crate::texture::process_textures_with_format;
use crate::types::{
    AlphaOptimizerStamp, AnalysisReport, CancelToken, ExportCompatMode, JobConfig,
    MeshOptResultItem, MeshProfile, MeshQualityItem, OptError, OptimizationReport, ProgressEvent,
    PrunedMeshInfo, QualityReport, QualityStatus, SimplifyEngine, StageMaterial, StageMesh,
    StageScene, QUALITY_PRUNED_LIMIT_MM, WEB_IMPORT_MAX_TRIS, WEB_PROFILE_VERSION,
    WEB_STAGE_MAX_BYTES, WEB_STAGE_MAX_MESHES,
    WEB_STAGE_MAX_RENDERED_TRIS, WEB_STAGE_MAX_TEX_VRAM_BYTES, WEB_STAGE_MAX_TRIS,
    WEB_STAGE_SMOOTH_RENDERED_TRIS, WEB_STAGE_STAMPED_SAFE_TRIS, WEB_STAGE_STAMPED_TARGET_TRIS,
    WEB_STAGE_TARGET_RENDERED_TRIS, WEB_STAGE_TARGET_TRIS,
};
use crate::weld::weld_mesh;
use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

pub(crate) fn is_ledstudio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("ledstudio"))
}

fn is_glb_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("glb"))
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
    pub used_meshopt: bool,
    pub preserved_instances: bool,
    pub unique_tris: usize,
    pub draw_calls: usize,
    pub instanced_groups: usize,
    pub total_instances: usize,
    pub instance_vram_bytes: u64,
    pub effective_config: MeshProfile,
    pub config_adjustments: Vec<String>,
    pub warnings: Vec<String>,
    pub mesh_results: Vec<MeshOptResultItem>,
    pub quality: QualityReport,
    pub simplify_engine: SimplifyEngine,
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

fn infer_meters_per_unit(report: &AnalysisReport) -> f32 {
    let ext = if report.bulk_max_extent_m > 0.0 {
        report.bulk_max_extent_m
    } else {
        report.max_extent_m
    };
    if report.scale_anomaly.as_deref() == Some("too_large") {
        if ext > 5_000.0 {
            0.001
        } else {
            0.01
        }
    } else {
        1.0
    }
}

fn mesh_world_extent_m(mesh: &StageMesh, world_scale: f32, meters_per_unit: f32) -> f32 {
    let ext = compute_indexed_aabb_extents(&mesh.positions, &mesh.indices);
    let local_max = ext[0].max(ext[1]).max(ext[2]);
    let world_m = local_max * world_scale * meters_per_unit;
    if world_m.is_finite() && world_m > 1e-4 {
        world_m
    } else {
        1e-4
    }
}

/// Returns `true` for visible full-height multi-bar structural frames (e.g. tubular chair frames,
/// truss bays, railings) that break into needle-like shards if voxelized by `simplifySloppy` or
/// starved below ~8 tris per structural bar.
fn is_structural_frame_mesh(
    orig_tris: usize,
    world_extent_m: f32,
    world_area_m2: f64,
    structural_comps: usize,
) -> bool {
    structural_comps >= 6 && world_extent_m >= 0.65 && world_area_m2 >= 0.35 && orig_tris >= 500
}

/// Returns `true` for repeated sub-2cm invisible micro-hardware (e.g. under-seat bolts/screws,
/// floor plastic foot caps) that may be pruned when an extreme-instance scene still exceeds
/// Web triangle caps after normal QEM.
fn is_cullable_micro_hardware(
    inst_count: usize,
    world_extent_m: f32,
    world_area_m2: f64,
) -> bool {
    inst_count >= 100 && world_area_m2 < 0.025 && world_extent_m <= 0.65
}

/// Complete minimum-triangle floor partition so prototypes never collapse into missing shards.
fn min_prototype_tris(
    orig_tris: usize,
    inst_count: usize,
    world_extent_m: f32,
    world_area_m2: f64,
    structural_comps: usize,
) -> usize {
    if orig_tris < 24 {
        return orig_tris;
    }
    if inst_count <= 1 {
        return (orig_tris / 16).clamp(24, 64).min(orig_tris);
    }
    if is_structural_frame_mesh(orig_tris, world_extent_m, world_area_m2, structural_comps) {
        // Reserve ~8 tris per 3D structural bar so tubular legs/rails/crossbars remain solid prisms.
        return (structural_comps * 8).clamp(48, 180).min(orig_tris);
    }
    if world_extent_m < 0.65 && orig_tris <= 300 {
        // Closed-box floor (12 tris) for tiny repeated hardware/sub-parts (bolts, hinges, cushions)
        return 12.min(orig_tris);
    }
    (orig_tris / 100).clamp(16, 40).min(orig_tris)
}

/// Removes pruned meshes cleanly from `scene.meshes` and updates `scene.nodes[*].mesh_index`,
/// `locked_set`, and `mesh_results` so no empty 0-triangle mesh reaches merge or GLB encoding.
fn compact_pruned_meshes(
    scene: &mut StageScene,
    locked_set: &mut HashSet<usize>,
    pruned: &[bool],
) {
    if !pruned.iter().any(|&p| p) {
        return;
    }
    let mut index_remap: Vec<Option<usize>> = vec![None; scene.meshes.len()];
    let mut kept_meshes = Vec::with_capacity(scene.meshes.len());
    let mut next_locked = HashSet::new();
    for (old_idx, mut mesh) in scene.meshes.drain(..).enumerate() {
        if pruned.get(old_idx).copied().unwrap_or(false) {
            continue;
        }
        let new_idx = kept_meshes.len();
        index_remap[old_idx] = Some(new_idx);
        mesh.id = new_idx;
        if locked_set.contains(&old_idx) {
            next_locked.insert(new_idx);
        }
        kept_meshes.push(mesh);
    }
    scene.meshes = kept_meshes;
    *locked_set = next_locked;
    for node in &mut scene.nodes {
        if let Some(old_mi) = node.mesh_index {
            node.mesh_index = index_remap.get(old_mi).copied().flatten();
        }
    }
}

/// Caps relative `target_error` by a physical world-meter limit so large 50–75 m architecture
/// never receives multi-meter simplification error.
fn capped_relative_error(pass_rel: f32, cap_m: f32, world_extent_m: f32) -> f32 {
    pass_rel.min((cap_m / world_extent_m.max(1e-4)).max(1e-4))
}

fn material_has_texture(scene: &StageScene, material_index: Option<usize>) -> bool {
    material_index
        .and_then(|mi| scene.materials.get(mi))
        .is_some_and(StageMaterial::has_any_texture)
}

/// Syncs `is_linear_data` flags on `scene.textures` from material slot semantics and prunes
/// truly unreferenced orphan images across all 5 PBR slots before texture encoding & GLB packing.
fn prune_orphan_textures_and_tag_linear_data(scene: &mut StageScene) {
    if scene.textures.is_empty() {
        return;
    }
    let tex_len = scene.textures.len();
    let mut referenced: BTreeSet<usize> = BTreeSet::new();
    for mat in &scene.materials {
        for slot in mat.texture_slots().into_iter().flatten() {
            if slot.image_index < tex_len {
                referenced.insert(slot.image_index);
            }
        }
        for slot in mat.linear_data_slots().into_iter().flatten() {
            if let Some(tex) = scene.textures.get_mut(slot.image_index) {
                tex.is_linear_data = true;
            }
        }
    }
    if referenced.len() == tex_len {
        return;
    }
    let mut remap: HashMap<usize, usize> = HashMap::with_capacity(referenced.len());
    let mut kept = Vec::with_capacity(referenced.len());
    for old_idx in referenced {
        if let Some(tex) = scene.textures.get(old_idx) {
            remap.insert(old_idx, kept.len());
            kept.push(tex.clone());
        }
    }
    scene.textures = kept;
    for mat in &mut scene.materials {
        for slot_opt in mat.texture_slots_mut() {
            if let Some(slot) = slot_opt {
                if let Some(&new_idx) = remap.get(&slot.image_index) {
                    slot.image_index = new_idx;
                } else {
                    *slot_opt = None;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_simplify_with_half_retry(
    welded: &crate::weld::WeldedMesh,
    cur_tris: usize,
    target_tris: usize,
    floor_tris: usize,
    target_error: f32,
    options: u32,
    protect_uv_seams: bool,
    bounds_guard: Option<(f32, f64)>,
    orig_ref: Option<([f32; 3], f64)>,
) -> Result<Option<CompactOptimizedMesh>, OptError> {
    let clamped_target = target_tris.max(floor_tris);
    if clamped_target >= cur_tris {
        return Ok(None);
    }
    let passes_orig = |sim: &CompactOptimizedMesh| -> bool {
        match (bounds_guard, orig_ref) {
            (Some((min_ext, min_area)), Some((oe, oa))) => {
                preserves_ref_bounds_and_area(oe, oa, &sim.positions, &sim.indices, min_ext, min_area)
            }
            _ => true,
        }
    };
    if let Some(sim) = simplify_with_options_ext(
        &welded.positions,
        &welded.normals,
        &welded.uvs,
        &welded.uvs_1,
        &welded.tangents,
        &welded.colors,
        &welded.indices,
        None,
        clamped_target * 3,
        target_error,
        options,
        protect_uv_seams,
        bounds_guard,
    )? {
        if sim.indices.len() / 3 >= floor_tris
            && sim.indices.len() / 3 < cur_tris
            && passes_orig(&sim)
        {
            return Ok(Some(sim));
        }
    }
    // Retry once at half the requested reduction if bounds/area guard or floor rejected the full cut
    let mid_tris = cur_tris
        .saturating_add(clamped_target)
        .div_ceil(2)
        .max(floor_tris);
    if mid_tris < cur_tris && mid_tris > clamped_target {
        if let Some(sim) = simplify_with_options_ext(
            &welded.positions,
            &welded.normals,
            &welded.uvs,
            &welded.uvs_1,
            &welded.tangents,
            &welded.colors,
            &welded.indices,
            None,
            mid_tris * 3,
            target_error,
            options,
            protect_uv_seams,
            bounds_guard,
        )? {
            if sim.indices.len() / 3 >= floor_tris
                && sim.indices.len() / 3 < cur_tris
                && passes_orig(&sim)
            {
                return Ok(Some(sim));
            }
        }
    }
    Ok(None)
}

/// Computes `(total_expanded_tris, reducible_headroom_above_floors)` ignoring locked, animated,
/// skinned, unreferenced, stalled, or at-floor meshes.
fn expanded_tris_headroom(
    scene: &StageScene,
    inst_counts: &[usize],
    animated_flags: &[bool],
    locked_set: &HashSet<usize>,
    floors: &[usize],
    stalled: &[bool],
) -> (usize, usize) {
    let mut total = 0usize;
    let mut headroom = 0usize;
    for (idx, m) in scene.meshes.iter().enumerate() {
        let count = inst_counts.get(idx).copied().unwrap_or(0);
        if count == 0 {
            continue;
        }
        let m_tris = m.tri_count();
        total = total.saturating_add(m_tris.saturating_mul(count));
        let floor = floors.get(idx).copied().unwrap_or(m_tris);
        let is_locked = locked_set.contains(&idx)
            || animated_flags.get(idx).copied().unwrap_or(false)
            || m.has_skin_or_morph
            || stalled.get(idx).copied().unwrap_or(false)
            || m_tris <= floor;
        if !is_locked {
            headroom = headroom.saturating_add((m_tris - floor).saturating_mul(count));
        }
    }
    (total, headroom)
}

#[allow(clippy::too_many_arguments)]
fn run_local_qem_convergence_pass(
    scene: &mut StageScene,
    mesh_results: &mut [MeshOptResultItem],
    locked_set: &HashSet<usize>,
    animated_flags: &[bool],
    inst_counts: &[usize],
    world_extents_m: &[f32],
    world_areas_m2: &[f64],
    orig_refs: &[([f32; 3], f64)],
    structural_frame_flags: &[bool],
    floors: &[usize],
    stalled: &mut [bool],
    target_total_tris: usize,
    pass_rel_error: f32,
    cap_m: f32,
    options: u32,
    bounds_guard: (f32, f64),
    heaviest_first: bool,
    cancel: &CancelToken,
) -> Result<bool, OptError> {
    let (mut cur_total, mut rem_headroom) =
        expanded_tris_headroom(scene, inst_counts, animated_flags, locked_set, floors, stalled);
    if cur_total <= target_total_tris || rem_headroom == 0 {
        return Ok(false);
    }

    if !heaviest_first {
        let deficit = cur_total.saturating_sub(target_total_tris);
        let cut_frac = ((deficit as f32) / (rem_headroom as f32) * 1.05).clamp(0.05, 0.95);
        let tex_flags: Vec<bool> = scene
            .meshes
            .iter()
            .map(|m| material_has_texture(scene, m.material_index))
            .collect();
        let outcomes: Result<Vec<(StageMesh, Option<f32>, bool)>, OptError> = scene
            .meshes
            .par_iter()
            .enumerate()
            .map(|(idx, mesh)| {
                cancel.check()?;
                let cnt = inst_counts.get(idx).copied().unwrap_or(0);
                let cur_tris = mesh.tri_count();
                let floor = floors.get(idx).copied().unwrap_or(cur_tris);
                let is_locked = locked_set.contains(&idx)
                    || animated_flags.get(idx).copied().unwrap_or(false)
                    || mesh.has_skin_or_morph
                    || stalled.get(idx).copied().unwrap_or(false)
                    || cur_tris <= floor
                    || cnt == 0;
                if is_locked {
                    return Ok((mesh.clone(), None, false));
                }
                let cut = (((cur_tris - floor) as f32) * cut_frac).round().max(1.0) as usize;
                let target_tris = cur_tris.saturating_sub(cut).max(floor);
                let world_ext = world_extents_m.get(idx).copied().unwrap_or(1.0);
                let is_struct_frame = structural_frame_flags.get(idx).copied().unwrap_or(false);
                let (eff_rel, eff_cap, eff_guard) = if is_struct_frame {
                    (pass_rel_error.min(0.055), cap_m.min(0.048), (0.80f32, 0.70f64))
                } else {
                    (pass_rel_error, cap_m, bounds_guard)
                };
                let err = capped_relative_error(eff_rel, eff_cap, world_ext);
                let welded = weld_mesh(mesh, 1e-4)?;
                match try_simplify_with_half_retry(
                    &welded,
                    cur_tris,
                    target_tris,
                    floor,
                    err,
                    options,
                    tex_flags[idx],
                    Some(eff_guard),
                    orig_refs.get(idx).copied(),
                )? {
                    Some(sim) => Ok((
                        StageMesh {
                            id: mesh.id,
                            name: mesh.name.clone(),
                            positions: sim.positions,
                            normals: sim.normals,
                            uvs: sim.uvs,
                            uvs_1: sim.uvs_1,
                            tangents: sim.tangents,
                            colors: sim.colors,
                            indices: sim.indices,
                            material_index: mesh.material_index,
                            has_skin_or_morph: mesh.has_skin_or_morph,
                        },
                        Some(sim.actual_error),
                        false,
                    )),
                    None => Ok((mesh.clone(), None, true)),
                }
            })
            .collect();

        let pairs = outcomes?;
        let mut changed = false;
        let mut next = Vec::with_capacity(pairs.len());
        for (idx, (m, err_opt, _rejected)) in pairs.into_iter().enumerate() {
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
        return Ok(changed);
    }

    // Heaviest-first sequential convergence with early stop so instanced props absorb cuts
    // before single-instance stadium architecture is touched.
    let mut candidates: Vec<(usize, usize)> = scene
        .meshes
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| {
            let cnt = inst_counts.get(idx).copied().unwrap_or(0);
            let cur_tris = m.tri_count();
            let floor = floors.get(idx).copied().unwrap_or(cur_tris);
            let is_locked = locked_set.contains(&idx)
                || animated_flags.get(idx).copied().unwrap_or(false)
                || m.has_skin_or_morph
                || stalled.get(idx).copied().unwrap_or(false)
                || cur_tris <= floor
                || cnt == 0;
            if is_locked {
                None
            } else {
                Some((idx, (cur_tris - floor).saturating_mul(cnt)))
            }
        })
        .collect();
    // Heaviest-first sequential convergence with early stop: simplify non-structural props
    // (cushions, brackets, hinges) before touching protected multi-bar structural frames so
    // hero furniture retains maximum bar fidelity within the scene budget.
    candidates.sort_by_key(|&(idx, w)| {
        let is_struct = structural_frame_flags.get(idx).copied().unwrap_or(false);
        (is_struct, std::cmp::Reverse(w))
    });

    let mut non_struct_rem_headroom: usize = candidates
        .iter()
        .filter(|&&(idx, _)| !structural_frame_flags.get(idx).copied().unwrap_or(false))
        .map(|&(_, w)| w)
        .sum();

    let mut changed = false;
    for (idx, mesh_headroom) in candidates {
        cancel.check()?;
        if cur_total <= target_total_tris || rem_headroom == 0 {
            break;
        }
        let is_struct_frame = structural_frame_flags.get(idx).copied().unwrap_or(false);
        let denom_headroom = if !is_struct_frame && non_struct_rem_headroom > 0 {
            non_struct_rem_headroom
        } else {
            rem_headroom
        };
        let deficit = cur_total.saturating_sub(target_total_tris);
        let cut_frac = ((deficit as f32) / (denom_headroom as f32) * 1.05).clamp(0.08, 0.96);
        let protect_uv = material_has_texture(scene, scene.meshes[idx].material_index);
        let mesh = &scene.meshes[idx];
        let cnt = inst_counts.get(idx).copied().unwrap_or(1);
        let cur_tris = mesh.tri_count();
        let floor = floors.get(idx).copied().unwrap_or(cur_tris);
        let cut = (((cur_tris - floor) as f32) * cut_frac).round().max(1.0) as usize;
        let target_tris = cur_tris.saturating_sub(cut).max(floor);
        let world_ext = world_extents_m.get(idx).copied().unwrap_or(1.0);
        let world_area = world_areas_m2.get(idx).copied().unwrap_or(1.0);
        let is_micro_hw = !is_struct_frame && cnt >= 50 && world_area < 0.05 && world_ext <= 0.65;
        let (eff_rel, eff_cap, eff_options, eff_guard) = if is_struct_frame {
            // Keep physical error tight on multi-bar tubular furniture/truss frames so 3 cm bars
            // remain solid 3D tubes and never collapse into 2-triangle needles.
            (0.055f32, 0.048f32, options, Some((0.80f32, 0.70f64)))
        } else if is_micro_hw {
            (
                pass_rel_error.max(0.25),
                cap_m.max(0.10),
                options | SIMPLIFY_PRUNE,
                None,
            )
        } else if cnt >= 100 && world_ext <= 0.65 {
            // Compact repeated sub-parts (e.g. 5 cm seat pillows or under-seat brackets): allow
            // thin-axis flattening (5 cm -> 3 cm) while preserving >= 40% of original surface area.
            (
                pass_rel_error.max(0.18),
                cap_m.max(0.10),
                options,
                Some((0.52f32, 0.40f64)),
            )
        } else if cnt >= 50 && world_ext <= 2.0 {
            (
                pass_rel_error.max(0.18),
                cap_m.max(0.10),
                options,
                Some(bounds_guard),
            )
        } else {
            (pass_rel_error, cap_m, options, Some(bounds_guard))
        };
        let err = capped_relative_error(eff_rel, eff_cap, world_ext);
        let welded = weld_mesh(mesh, 1e-4)?;
        if let Some(sim) = try_simplify_with_half_retry(
            &welded,
            cur_tris,
            target_tris,
            floor,
            err,
            eff_options,
            protect_uv,
            eff_guard,
            orig_refs.get(idx).copied(),
        )? {
            let after_tris = sim.indices.len() / 3;
            let saved = cur_tris.saturating_sub(after_tris).saturating_mul(cnt);
            cur_total = cur_total.saturating_sub(saved);
            scene.meshes[idx] = StageMesh {
                id: mesh.id,
                name: mesh.name.clone(),
                positions: sim.positions,
                normals: sim.normals,
                uvs: sim.uvs,
                uvs_1: sim.uvs_1,
                tangents: sim.tangents,
                colors: sim.colors,
                indices: sim.indices,
                material_index: mesh.material_index,
                has_skin_or_morph: mesh.has_skin_or_morph,
            };
            if let Some(res) = mesh_results.get_mut(idx) {
                res.after_tris = after_tris;
                res.actual_error = res.actual_error.max(sim.actual_error);
                res.skipped = false;
                res.reason = "simplified_web_fit".to_string();
            }
            changed = true;
        } else {
            stalled[idx] = true;
        }
        rem_headroom = rem_headroom.saturating_sub(mesh_headroom);
        if !is_struct_frame {
            non_struct_rem_headroom = non_struct_rem_headroom.saturating_sub(mesh_headroom);
        }
    }
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
fn run_bounded_local_sloppy_pass(
    scene: &mut StageScene,
    mesh_results: &mut [MeshOptResultItem],
    locked_set: &HashSet<usize>,
    animated_flags: &[bool],
    inst_counts: &[usize],
    world_extents_m: &[f32],
    world_areas_m2: &[f64],
    orig_refs: &[([f32; 3], f64)],
    structural_frame_flags: &[bool],
    floors: &[usize],
    target_total_tris: usize,
    target_error: f32,
    cancel: &CancelToken,
) -> Result<bool, OptError> {
    const MAX_SLOPPY_WORLD_EXTENT_M: f32 = 10.0;
    let mut cur_total: usize = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(i, m)| m.tri_count().saturating_mul(inst_counts.get(i).copied().unwrap_or(0)))
        .sum();
    if cur_total <= target_total_tris {
        return Ok(false);
    }

    // Only bounded local props/hardware (world extent <= 10 m) qualify for sloppy fallback;
    // large architectural meshes AND multi-bar tubular structural frames are never voxelized.
    let mut candidates: Vec<(usize, usize)> = scene
        .meshes
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| {
            let cnt = inst_counts.get(idx).copied().unwrap_or(0);
            let cur_tris = m.tri_count();
            let floor = floors.get(idx).copied().unwrap_or(cur_tris);
            let world_ext = world_extents_m.get(idx).copied().unwrap_or(0.0);
            let is_locked = locked_set.contains(&idx)
                || animated_flags.get(idx).copied().unwrap_or(false)
                || m.has_skin_or_morph
                || structural_frame_flags.get(idx).copied().unwrap_or(false)
                || cur_tris <= floor
                || cnt == 0
                || world_ext > MAX_SLOPPY_WORLD_EXTENT_M;
            if is_locked {
                None
            } else {
                Some((idx, (cur_tris - floor).saturating_mul(cnt)))
            }
        })
        .collect();
    if candidates.is_empty() {
        return Ok(false);
    }
    // Heaviest-first sequential convergence with early stop: simplify non-structural props
    // (cushions, brackets, hinges) before touching protected multi-bar structural frames so
    // hero furniture retains maximum bar fidelity within the scene budget.
    candidates.sort_by_key(|&(idx, w)| {
        let is_struct = structural_frame_flags.get(idx).copied().unwrap_or(false);
        (is_struct, std::cmp::Reverse(w))
    });
    let mut rem_headroom: usize = candidates.iter().map(|&(_, w)| w).sum();

    let safe_err = if target_error.is_finite() {
        target_error.clamp(0.001, 0.10)
    } else {
        0.10
    };
    let mut changed = false;
    for (idx, mesh_headroom) in candidates {
        cancel.check()?;
        if cur_total <= target_total_tris || rem_headroom == 0 {
            break;
        }
        let deficit = cur_total.saturating_sub(target_total_tris);
        let cut_frac = ((deficit as f32) / (rem_headroom as f32) * 1.05).clamp(0.08, 0.96);
        let mesh = &scene.meshes[idx];
        let cnt = inst_counts.get(idx).copied().unwrap_or(1);
        let cur_tris = mesh.tri_count();
        let floor = floors.get(idx).copied().unwrap_or(cur_tris);
        let world_ext = world_extents_m.get(idx).copied().unwrap_or(1.0);
        let world_area = world_areas_m2.get(idx).copied().unwrap_or(1.0);
        let sloppy_guard = if cnt >= 50 && world_area < 0.05 && world_ext <= 0.65 {
            (0.50, 0.15)
        } else if cnt >= 100 && world_ext <= 0.65 {
            (0.52, 0.38)
        } else {
            (0.65, 0.45)
        };
        let orig_ref = orig_refs.get(idx).copied();
        let passes_orig = |sim: &CompactOptimizedMesh| -> bool {
            orig_ref.is_none_or(|(oe, oa)| {
                preserves_ref_bounds_and_area(
                    oe,
                    oa,
                    &sim.positions,
                    &sim.indices,
                    sloppy_guard.0,
                    sloppy_guard.1,
                )
            })
        };
        let cut = (((cur_tris - floor) as f32) * cut_frac).round().max(1.0) as usize;
        let target_tris = cur_tris.saturating_sub(cut).max(floor);
        let welded = weld_mesh(mesh, 1e-4)?;

        let mut adopted = None;
        if let Some(sim) = simplify_sloppy_with_guard_ext(
            &welded.positions,
            &welded.normals,
            &welded.uvs,
            &welded.uvs_1,
            &welded.tangents,
            &welded.colors,
            &welded.indices,
            target_tris * 3,
            safe_err,
            sloppy_guard,
        )? {
            let after_tris = sim.indices.len() / 3;
            if after_tris >= floor && after_tris < cur_tris && passes_orig(&sim) {
                adopted = Some(sim);
            }
        }
        if adopted.is_none() {
            let mid_tris = cur_tris.saturating_add(target_tris).div_ceil(2).max(floor);
            if mid_tris < cur_tris && mid_tris > target_tris {
                if let Some(sim) = simplify_sloppy_with_guard_ext(
                    &welded.positions,
                    &welded.normals,
                    &welded.uvs,
                    &welded.uvs_1,
                    &welded.tangents,
                    &welded.colors,
                    &welded.indices,
                    mid_tris * 3,
                    safe_err,
                    sloppy_guard,
                )? {
                    let after_tris = sim.indices.len() / 3;
                    if after_tris >= floor && after_tris < cur_tris && passes_orig(&sim) {
                        adopted = Some(sim);
                    }
                }
            }
        }

        if let Some(sim) = adopted {
            let after_tris = sim.indices.len() / 3;
            let saved = cur_tris.saturating_sub(after_tris).saturating_mul(cnt);
            cur_total = cur_total.saturating_sub(saved);
            scene.meshes[idx] = StageMesh {
                id: mesh.id,
                name: mesh.name.clone(),
                positions: sim.positions,
                normals: sim.normals,
                uvs: sim.uvs,
                uvs_1: sim.uvs_1,
                tangents: sim.tangents,
                colors: sim.colors,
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
        rem_headroom = rem_headroom.saturating_sub(mesh_headroom);
    }
    Ok(changed)
}

/// Safe post-merge absolute-error fallback (no `simplifySloppy`): only runs when a post-merge
/// scene still exceeds `WEB_STAGE_MAX_TRIS` (e.g. hundreds of `< 24`-tri unique fragments merged
/// into larger chunks). Uses `SIMPLIFY_ERROR_ABSOLUTE` (physical meters converted to scene units)
/// and strict AABB (`>= 0.92`) + surface-area (`>= 0.85`) preservation.
#[allow(clippy::too_many_arguments)]
fn run_post_merge_absolute_qem_pass(
    scene: &mut StageScene,
    mesh_results: &mut [MeshOptResultItem],
    locked_set: &HashSet<usize>,
    animated_flags: &[bool],
    inst_counts: &[usize],
    target_total_tris: usize,
    meters_per_unit: f32,
    cancel: &CancelToken,
) -> Result<bool, OptError> {
    let post_world_scales = collect_mesh_world_scales(scene);
    let mut cur_total: usize = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(i, m)| m.tri_count().saturating_mul(inst_counts.get(i).copied().unwrap_or(0)))
        .sum();
    if cur_total <= target_total_tris {
        return Ok(false);
    }

    let mut candidates: Vec<(usize, usize, usize)> = scene
        .meshes
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| {
            let cnt = inst_counts.get(idx).copied().unwrap_or(0);
            let cur_tris = m.tri_count();
            let floor = (cur_tris / 4).max(24).min(cur_tris);
            let is_locked = locked_set.contains(&idx)
                || animated_flags.get(idx).copied().unwrap_or(false)
                || m.has_skin_or_morph
                || cur_tris <= floor
                || cnt == 0;
            if is_locked {
                None
            } else {
                Some((idx, (cur_tris - floor).saturating_mul(cnt), floor))
            }
        })
        .collect();
    if candidates.is_empty() {
        return Ok(false);
    }
    candidates.sort_by_key(|&(_, w, _)| std::cmp::Reverse(w));
    let mut rem_headroom: usize = candidates.iter().map(|&(_, w, _)| w).sum();

    let mut changed = false;
    for (idx, mesh_headroom, floor) in candidates {
        cancel.check()?;
        if cur_total <= target_total_tris || rem_headroom == 0 {
            break;
        }
        let deficit = cur_total.saturating_sub(target_total_tris);
        let cut_frac = ((deficit as f32) / (rem_headroom as f32) * 1.05).clamp(0.08, 0.90);
        let protect_uv = material_has_texture(scene, scene.meshes[idx].material_index);
        let mesh = &scene.meshes[idx];
        let cnt = inst_counts.get(idx).copied().unwrap_or(1);
        let cur_tris = mesh.tri_count();
        let cut = (((cur_tris - floor) as f32) * cut_frac).round().max(1.0) as usize;
        let target_tris = cur_tris.saturating_sub(cut).max(floor);
        let mesh_scale = post_world_scales.get(idx).copied().unwrap_or(1.0);
        let abs_error_units = 0.02f32 / (meters_per_unit * mesh_scale).max(1e-4);
        let welded = weld_mesh(mesh, 1e-4)?;
        if let Some(sim) = try_simplify_with_half_retry(
            &welded,
            cur_tris,
            target_tris,
            floor,
            abs_error_units,
            SIMPLIFY_ERROR_ABSOLUTE | SIMPLIFY_PERMISSIVE,
            protect_uv,
            Some((0.92, 0.85)),
            None,
        )? {
            let after_tris = sim.indices.len() / 3;
            let saved = cur_tris.saturating_sub(after_tris).saturating_mul(cnt);
            cur_total = cur_total.saturating_sub(saved);
            scene.meshes[idx] = StageMesh {
                id: mesh.id,
                name: mesh.name.clone(),
                positions: sim.positions,
                normals: sim.normals,
                uvs: sim.uvs,
                uvs_1: sim.uvs_1,
                tangents: sim.tangents,
                colors: sim.colors,
                indices: sim.indices,
                material_index: mesh.material_index,
                has_skin_or_morph: mesh.has_skin_or_morph,
            };
            if let Some(res) = mesh_results.get_mut(idx) {
                res.after_tris = after_tris;
                res.actual_error = res.actual_error.max(sim.actual_error);
                res.skipped = false;
                res.reason = "simplified_web_fit".to_string();
            }
            changed = true;
        }
        rem_headroom = rem_headroom.saturating_sub(mesh_headroom);
    }
    Ok(changed)
}

fn compute_pre_merge_max_p95_by_material(
    meshes: &[StageMesh],
    orig_index_map: &[usize],
    measured_pre_merge: &[MeshQualityItem],
) -> HashMap<Option<usize>, f32> {
    let by_orig_idx: HashMap<usize, &MeshQualityItem> =
        measured_pre_merge.iter().map(|it| (it.index, it)).collect();
    let mut map: HashMap<Option<usize>, f32> = HashMap::new();
    for (local_idx, m) in meshes.iter().enumerate() {
        let Some(&orig_idx) = orig_index_map.get(local_idx) else {
            continue;
        };
        let Some(item) = by_orig_idx.get(&orig_idx) else {
            continue;
        };
        let eff_p95 = item
            .p95_mm
            .max(item.edge_p95_mm / crate::types::QUALITY_EDGE_P95_FACTOR);
        if !item.restored_original && eff_p95.is_finite() {
            let entry = map.entry(m.material_index).or_insert(0.0);
            *entry = (*entry).max(eff_p95.max(0.0));
        }
    }
    map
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

    let pre_analysis_raw = analyze_scene(&scene, display_name, input_bytes_for_analysis);
    let orig_before_tris = pre_analysis_raw.total_tris;
    let orig_before_mesh_count = pre_analysis_raw.mesh_count;
    let meters_per_unit = infer_meters_per_unit(&pre_analysis_raw);

    let pre_drop_mesh_count = scene.meshes.len();
    let mut pruned_infos: Vec<PrunedMeshInfo> = Vec::new();
    let mut orig_index_map: Vec<usize> = (0..scene.meshes.len()).collect();
    let mut remapped_cfg_locks: HashSet<usize> = config.locked_meshes.clone();
    let mut remapped_extra_locks: HashSet<usize> = extra_auto_locks.clone();
    let pre_analysis = if !config.drop_meshes.is_empty() {
        let drop_flags: Vec<bool> = (0..scene.meshes.len())
            .map(|i| config.drop_meshes.contains(&i))
            .collect();
        let kept_count = drop_flags.iter().filter(|&&d| !d).count();
        if kept_count == 0 {
            return Err(OptError::InvalidGeometry(
                "Cannot drop all meshes from the scene.".to_string(),
            ));
        }
        if drop_flags.iter().any(|&d| d) {
            let pre_drop_scales = collect_mesh_world_scales(&scene);
            let (_, _, pre_drop_inst_counts) = collect_mesh_node_metadata(&scene);
            let mut next_orig_map = Vec::with_capacity(kept_count);
            let mut next_extra = HashSet::new();
            for (old_idx, &dropped) in drop_flags.iter().enumerate() {
                if dropped {
                    let ext_m = mesh_world_extent_m(
                        &scene.meshes[old_idx],
                        pre_drop_scales.get(old_idx).copied().unwrap_or(1.0),
                        meters_per_unit,
                    );
                    pruned_infos.push(PrunedMeshInfo {
                        index: old_idx,
                        name: scene.meshes[old_idx].name.clone(),
                        orig_tris: scene.meshes[old_idx].tri_count(),
                        reason: "dropped_by_user".to_string(),
                        world_extent_m: ext_m,
                        instance_count: pre_drop_inst_counts.get(old_idx).copied().unwrap_or(0),
                        degraded: false,
                    });
                } else {
                    let new_idx = next_orig_map.len();
                    next_orig_map.push(old_idx);
                    if remapped_extra_locks.contains(&old_idx) {
                        next_extra.insert(new_idx);
                    }
                }
            }
            compact_pruned_meshes(&mut scene, &mut remapped_cfg_locks, &drop_flags);
            orig_index_map = next_orig_map;
            remapped_extra_locks = next_extra;
            analyze_scene(&scene, display_name, input_bytes_for_analysis)
        } else {
            pre_analysis_raw
        }
    } else {
        pre_analysis_raw
    };

    let (animated_mesh_flags, mesh_node_names, mut pre_inst_counts) =
        collect_mesh_node_metadata(&scene);
    let orig_inst_counts = pre_inst_counts.clone();
    let mesh_world_scales = collect_mesh_world_scales(&scene);
    let pre_world_extents_m: Vec<f32> = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            mesh_world_extent_m(
                m,
                mesh_world_scales.get(idx).copied().unwrap_or(1.0),
                meters_per_unit,
            )
        })
        .collect();
    let pre_orig_refs: Vec<([f32; 3], f64)> = scene
        .meshes
        .iter()
        .map(|m| {
            (
                compute_indexed_aabb_extents(&m.positions, &m.indices),
                compute_surface_area(&m.positions, &m.indices),
            )
        })
        .collect();
    let pre_world_areas_m2: Vec<f64> = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(idx, _)| {
            let sc = (mesh_world_scales.get(idx).copied().unwrap_or(1.0) * meters_per_unit) as f64;
            pre_orig_refs[idx].1 * sc * sc
        })
        .collect();
    let pre_structural_comps: Vec<usize> = scene
        .meshes
        .par_iter()
        .enumerate()
        .map(|(idx, m)| {
            let cnt = pre_inst_counts.get(idx).copied().unwrap_or(0);
            // Only compute connected components for instanced multi-triangle prototypes that
            // could qualify as multi-bar structural frames (avoids unnecessary work on huge unique shells).
            if cnt > 1 && m.tri_count() >= 500 && pre_world_extents_m[idx] >= 0.65 && pre_world_areas_m2[idx] >= 0.35 {
                let sc = mesh_world_scales.get(idx).copied().unwrap_or(1.0) * meters_per_unit;
                count_structural_components(&m.positions, &m.indices, sc, 6, 0.01).1
            } else {
                0
            }
        })
        .collect();
    let pre_structural_frames: Vec<bool> = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            is_structural_frame_mesh(
                m.tri_count(),
                pre_world_extents_m[idx],
                pre_world_areas_m2[idx],
                pre_structural_comps[idx],
            )
        })
        .collect();
    let pre_floors: Vec<usize> = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            min_prototype_tris(
                m.tri_count(),
                pre_inst_counts.get(idx).copied().unwrap_or(0),
                pre_world_extents_m[idx],
                pre_world_areas_m2[idx],
                pre_structural_comps[idx],
            )
        })
        .collect();

    let mut locked_set: HashSet<usize> = remapped_cfg_locks;
    for (idx, m) in scene.meshes.iter().enumerate() {
        let mat = m.material_index.and_then(|mi| scene.materials.get(mi));
        let (hard, auto, _) =
            classify_mesh_lock_for_nodes(m, &mesh_node_names[idx], mat, animated_mesh_flags[idx]);
        if hard || (config.use_auto_locks && (auto || remapped_extra_locks.contains(&idx))) {
            locked_set.insert(idx);
        }
    }

    let mut effective_config = config.to_profile();
    let mut config_adjustments: Vec<String> = Vec::new();
    let total_meshes = scene.meshes.len();
    let mut passes_run: u32 = 1;
    let mut effective_max_tris = WEB_STAGE_MAX_TRIS;
    let mut effective_target_tris = WEB_STAGE_TARGET_TRIS;
    let mut mesh_results: Vec<MeshOptResultItem>;
    let mut pruned_meshes: Vec<bool>;
    let mut all_quality_items: Vec<MeshQualityItem> = Vec::with_capacity(scene.meshes.len());
    let mut measure_ms_total: u64;

    if config.simplify_engine == SimplifyEngine::WorldError {
        let eff_ratio = if config.ratio.is_finite() {
            config.ratio.clamp(0.05, 1.0)
        } else {
            1.0
        };
        if !config.ratio.is_finite() || (eff_ratio - config.ratio).abs() > 1e-4 {
            effective_config.ratio = eff_ratio;
            config_adjustments.push(format!(
                "ratio {:.0}% -> {:.0}% (clamped)",
                config.ratio.clamp(0.0, 9.99) * 100.0,
                eff_ratio * 100.0
            ));
        }
        let (mut anim_now, mut inst_counts_now) =
            (animated_mesh_flags.clone(), orig_inst_counts.clone());
        let mut world_scales_now = mesh_world_scales.clone();
        let mut world_extents_now = pre_world_extents_m.clone();
        let mut dedup_err_map: HashMap<usize, f32> = HashMap::new();
        if config.preserve_instances {
            let min_inst = config.instance_min_count.max(3);
            let dedup = crate::instancing::deduplicate_baked_subparts(
                &mut scene,
                &locked_set,
                &anim_now,
                meters_per_unit,
                min_inst,
                cancel,
            )?;
            if dedup.groups_created > 0 {
                let (a2, node_names_now, ic2) = collect_mesh_node_metadata(&scene);
                anim_now = a2;
                inst_counts_now = ic2;
                world_scales_now = collect_mesh_world_scales(&scene);
                world_extents_now = scene
                    .meshes
                    .iter()
                    .enumerate()
                    .map(|(idx, m)| {
                        mesh_world_extent_m(
                            m,
                            world_scales_now.get(idx).copied().unwrap_or(1.0),
                            meters_per_unit,
                        )
                    })
                    .collect();
                let mut next_locked = HashSet::new();
                for (idx, m) in scene.meshes.iter().enumerate() {
                    if locked_set.contains(&idx) && m.tri_count() > 0 {
                        next_locked.insert(idx);
                    }
                    let mat = m.material_index.and_then(|mi| scene.materials.get(mi));
                    let (hard, auto, _) =
                        classify_mesh_lock_for_nodes(m, &node_names_now[idx], mat, anim_now[idx]);
                    if hard || (config.use_auto_locks && auto) {
                        next_locked.insert(idx);
                    }
                }
                locked_set = next_locked;
                dedup_err_map = dedup.prototype_err_mm;
                scene.warnings.push(format!(
                    "Deduplicated {} baked sub-part group(s) into {} GPU instances (saved {} unique tris, max vertex error {:.4} mm).",
                    dedup.groups_created,
                    dedup.instances_created,
                    dedup.tris_deduped,
                    dedup.max_match_err_mm
                ));
            }
        }
        let we_out = crate::world_error::simplify_scene_world_error(
            &mut scene,
            &locked_set,
            &world_scales_now,
            meters_per_unit,
            &world_extents_now,
            config,
            cancel,
            on_progress,
        )?;
        passes_run = we_out.passes_run;
        mesh_results = we_out.mesh_results;
        pruned_meshes = we_out.pruned_meshes;
        measure_ms_total = we_out.measure_ms;
        for (local_idx, mut q) in we_out.quality_items.into_iter().enumerate() {
            let mapped_idx = orig_index_map.get(local_idx).copied().unwrap_or_else(|| {
                pre_drop_mesh_count + (local_idx - orig_index_map.len())
            });
            q.index = mapped_idx;
            if let Some(&err_mm) = dedup_err_map.get(&local_idx) {
                if err_mm > q.prior_p95_mm {
                    q.prior_p95_mm = err_mm;
                }
                if err_mm > q.max_mm {
                    q.max_mm = err_mm;
                }
            }
            if pruned_meshes[local_idx] {
                let ext_m = world_extents_now.get(local_idx).copied().unwrap_or(0.0);
                pruned_infos.push(PrunedMeshInfo {
                    index: mapped_idx,
                    name: q.name.clone(),
                    orig_tris: q.orig_tris,
                    reason: "pruned_tiny_sub_2cm".to_string(),
                    world_extent_m: ext_m,
                    instance_count: inst_counts_now.get(local_idx).copied().unwrap_or(0),
                    degraded: false,
                });
            } else {
                all_quality_items.push(q);
            }
        }
    } else {
    let mut ratio = config.ratio.clamp(0.05, 0.95);
    let mut target_error = config.target_error.clamp(0.001, 0.25);
    if config.fit_web_budget {
        if config.preserve_instances {
            if pre_analysis.unique_tris > WEB_STAGE_TARGET_TRIS
                || pre_analysis.total_tris > WEB_STAGE_SMOOTH_RENDERED_TRIS
            {
                let rendered_ratio = (WEB_STAGE_TARGET_RENDERED_TRIS as f32
                    / pre_analysis.total_tris.max(1) as f32)
                    .clamp(0.15, 0.95);
                let unique_ratio = (WEB_STAGE_TARGET_TRIS as f32
                    / pre_analysis.unique_tris.max(1) as f32)
                    .clamp(0.15, 0.95);
                let rec_ratio = rendered_ratio.min(unique_ratio);
                if rec_ratio < ratio {
                    ratio = rec_ratio;
                }
                if pre_analysis.recommended_target_error > target_error {
                    target_error = pre_analysis.recommended_target_error.min(0.03);
                }
            }
        } else if pre_analysis.total_tris > WEB_STAGE_TARGET_TRIS {
            let rec_ratio = (pre_analysis.recommended_ratio_pct as f32 / 100.0).clamp(0.10, 0.95);
            if rec_ratio < ratio {
                ratio = rec_ratio;
            }
            if pre_analysis.recommended_target_error > target_error {
                target_error = pre_analysis.recommended_target_error;
            }
        }
    }
    if (ratio - config.ratio).abs() > 1e-4 {
        config_adjustments.push(format!(
            "ratio {:.0}% -> {:.0}% ({})",
            config.ratio * 100.0,
            ratio * 100.0,
            if config.fit_web_budget {
                "fitWebBudget"
            } else {
                "clamped"
            }
        ));
    }
    if (target_error - config.target_error).abs() > 1e-5 {
        config_adjustments.push(format!(
            "targetError {:.3} -> {:.3} ({})",
            config.target_error,
            target_error,
            if config.fit_web_budget {
                "fitWebBudget"
            } else {
                "clamped"
            }
        ));
    }
    effective_config.ratio = ratio;
    effective_config.target_error = target_error;
    let completed = AtomicUsize::new(0);

    on_progress(ProgressEvent {
        phase: "simplify".to_string(),
        done: 0,
        total: total_meshes,
        message: format!("Optimizing {total_meshes} mesh(es)..."),
    });

    // Snapshot original meshes (post-drop, pre-Pass-1) for bidirectional quality measurement
    // and shapeFirst restoration.
    let orig_meshes: Vec<StageMesh> = scene.meshes.clone();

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

            let (final_pos, final_nrm, final_uv, final_uv1, final_tan, final_col, final_idx) = if !is_locked {
                let floor = if config.fit_web_budget {
                    pre_floors[idx]
                } else {
                    4
                };
                let target_tris = ((before_tris as f32) * ratio)
                    .round()
                    .max(floor as f32) as usize;
                let target_idx = target_tris * 3;
                if target_idx < welded.indices.len() {
                    let sim_opt = if config.fit_web_budget {
                        let is_struct_frame = pre_structural_frames[idx];
                        let pass1_err = capped_relative_error(
                            if is_struct_frame {
                                target_error.min(0.055)
                            } else {
                                target_error
                            },
                            0.025,
                            pre_world_extents_m[idx],
                        );
                        let pass1_guard = if is_struct_frame {
                            (0.80, 0.70)
                        } else {
                            (0.70, 0.65)
                        };
                        let protect_uv = mat.is_some_and(StageMaterial::has_any_texture);
                        try_simplify_with_half_retry(
                            &welded,
                            before_tris,
                            target_tris,
                            floor,
                            pass1_err,
                            SIMPLIFY_LOCK_BORDER,
                            protect_uv,
                            Some(pass1_guard),
                            Some(pre_orig_refs[idx]),
                        )?
                    } else {
                        simplify_with_options_ext(
                            &welded.positions,
                            &welded.normals,
                            &welded.uvs,
                            &welded.uvs_1,
                            &welded.tangents,
                            &welded.colors,
                            &welded.indices,
                            None,
                            target_idx,
                            target_error,
                            SIMPLIFY_LOCK_BORDER,
                            true,
                            None,
                        )?
                    };
                    match sim_opt {
                        Some(sim) => {
                            after_tris = sim.indices.len() / 3;
                            actual_error = sim.actual_error;
                            skipped = false;
                            reason = "simplified".to_string();
                            (
                                sim.positions,
                                sim.normals,
                                sim.uvs,
                                sim.uvs_1,
                                sim.tangents,
                                sim.colors,
                                sim.indices,
                            )
                        }
                        None => {
                            reason = "no_reduction".to_string();
                            optimize_cache_and_fetch_ext(
                                &welded.positions,
                                &welded.normals,
                                &welded.uvs,
                                &welded.uvs_1,
                                &welded.tangents,
                                &welded.colors,
                                &welded.indices,
                            )?
                        }
                    }
                } else {
                    optimize_cache_and_fetch_ext(
                        &welded.positions,
                        &welded.normals,
                        &welded.uvs,
                        &welded.uvs_1,
                        &welded.tangents,
                        &welded.colors,
                        &welded.indices,
                    )?
                }
            } else {
                optimize_cache_and_fetch_ext(
                    &welded.positions,
                    &welded.normals,
                    &welded.uvs,
                    &welded.uvs_1,
                    &welded.tangents,
                    &welded.colors,
                    &welded.indices,
                )?
            };

            let out_mesh = StageMesh {
                id: mesh.id,
                name: mesh.name.clone(),
                positions: final_pos,
                normals: final_nrm,
                uvs: final_uv,
                uvs_1: final_uv1,
                tangents: final_tan,
                colors: final_col,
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
    mesh_results = Vec::with_capacity(pairs.len());
    for (m, r) in pairs {
        next_meshes.push(m);
        mesh_results.push(r);
    }
    scene.meshes = next_meshes;

    // Budget-convergent Web auto-fit loop (passes 2..4) runs in LOCAL SPACE BEFORE static merge
    // so instanced prototypes simplify uniformly without giant merged-AABB error blow-up.
    pruned_meshes = vec![false; scene.meshes.len()];
    if config.fit_web_budget {
        if config.preserve_instances {
            // Dual GPU-instancing budget (Web Phase 1): keep rendered tris <= 2.5M smooth target
            // (well below 4M hard cap) and unique GPU tris <= 250k so repeated hero prototypes
            // retain high visual fidelity (~250-500 tris/chair) instead of being crushed.
            effective_max_tris = WEB_STAGE_SMOOTH_RENDERED_TRIS;
            effective_target_tris = WEB_STAGE_TARGET_RENDERED_TRIS;
        } else {
            // When irreducible structural geometry floors (excluding cullable sub-2cm micro-hardware)
            // already exceed 250k tris (e.g. a stadium with 7,000+ multi-bar chairs), converge cleanly
            // into LumiStage's stamped safety ceiling (<= 575k tris) rather than shredding furniture
            // chasing an unreachable 235k target.
            let irreducible_floor_tris: usize = scene
                .meshes
                .iter()
                .enumerate()
                .map(|(idx, m)| {
                    let cnt = pre_inst_counts.get(idx).copied().unwrap_or(0);
                    if cnt == 0 {
                        return 0;
                    }
                    let is_locked = locked_set.contains(&idx)
                        || animated_mesh_flags.get(idx).copied().unwrap_or(false)
                        || m.has_skin_or_morph;
                    if is_locked {
                        return m.tri_count().saturating_mul(cnt);
                    }
                    if is_cullable_micro_hardware(cnt, pre_world_extents_m[idx], pre_world_areas_m2[idx]) {
                        return 0;
                    }
                    pre_floors[idx].min(m.tri_count()).saturating_mul(cnt)
                })
                .sum();
            if irreducible_floor_tris > WEB_STAGE_MAX_TRIS {
                effective_max_tris = WEB_STAGE_STAMPED_SAFE_TRIS;
                effective_target_tris = WEB_STAGE_STAMPED_TARGET_TRIS;
            }
        }

        let mut stalled = vec![false; scene.meshes.len()];
        let (mut cur_tris, mut cur_headroom) = expanded_tris_headroom(
            &scene,
            &pre_inst_counts,
            &animated_mesh_flags,
            &locked_set,
            &pre_floors,
            &stalled,
        );

        if cur_tris > effective_max_tris && cur_headroom > 0 {
            on_progress(ProgressEvent {
                phase: "simplify".to_string(),
                done: total_meshes,
                total: total_meshes,
                message: format!(
                    "Auto-fitting Web budget (pass 2 permissive local: {cur_tris} -> <= {effective_max_tris} tris)..."
                ),
            });
            let _ = run_local_qem_convergence_pass(
                &mut scene,
                &mut mesh_results,
                &locked_set,
                &animated_mesh_flags,
                &pre_inst_counts,
                &pre_world_extents_m,
                &pre_world_areas_m2,
                &pre_orig_refs,
                &pre_structural_frames,
                &pre_floors,
                &mut stalled,
                effective_target_tris,
                0.06,
                0.035,
                SIMPLIFY_PERMISSIVE | SIMPLIFY_LOCK_BORDER,
                (0.68, 0.62),
                false,
                cancel,
            )?;
            passes_run += 1;
            let (next_tris, next_headroom) = expanded_tris_headroom(
                &scene,
                &pre_inst_counts,
                &animated_mesh_flags,
                &locked_set,
                &pre_floors,
                &stalled,
            );
            cur_tris = next_tris;
            cur_headroom = next_headroom;
        }

        // Before escalating to aggressive Pass 3/4 (and even when cur_headroom == 0 after Pass 1),
        // prune invisible sub-2cm micro-hardware (bolts/foot caps repeated >= 100x with < 0.025 m²
        // surface area) so triangle budget stays with visible hero furniture and architecture.
        if cur_tris > effective_max_tris && !config.shape_first {
            let mut micro_candidates: Vec<(usize, usize)> = scene
                .meshes
                .iter()
                .enumerate()
                .filter_map(|(idx, m)| {
                    let cnt = pre_inst_counts.get(idx).copied().unwrap_or(0);
                    let is_locked = locked_set.contains(&idx)
                        || animated_mesh_flags.get(idx).copied().unwrap_or(false)
                        || m.has_skin_or_morph;
                    if !is_locked
                        && !pre_structural_frames[idx]
                        && is_cullable_micro_hardware(
                            cnt,
                            pre_world_extents_m[idx],
                            pre_world_areas_m2[idx],
                        )
                    {
                        Some((idx, m.tri_count().saturating_mul(cnt)))
                    } else {
                        None
                    }
                })
                .collect();
            let mut remaining_referenced: usize = pre_inst_counts.iter().filter(|&&c| c > 0).count();
            micro_candidates.sort_by_key(|&(_, exp)| std::cmp::Reverse(exp));
            for (idx, exp_tris) in micro_candidates {
                if cur_tris <= effective_target_tris || remaining_referenced <= 1 {
                    break;
                }
                pruned_meshes[idx] = true;
                pre_inst_counts[idx] = 0;
                cur_tris = cur_tris.saturating_sub(exp_tris);
                remaining_referenced -= 1;
                if let Some(res) = mesh_results.get_mut(idx) {
                    res.after_tris = 0;
                    res.skipped = false;
                    res.reason = "pruned_micro_hardware".to_string();
                }
            }
            let (post_prune_tris, post_prune_headroom) = expanded_tris_headroom(
                &scene,
                &pre_inst_counts,
                &animated_mesh_flags,
                &locked_set,
                &pre_floors,
                &stalled,
            );
            cur_tris = post_prune_tris;
            cur_headroom = post_prune_headroom;
        }

        if cur_tris > effective_max_tris && cur_headroom > 0 {
            on_progress(ProgressEvent {
                phase: "simplify".to_string(),
                done: total_meshes,
                total: total_meshes,
                message: format!(
                    "Auto-fitting Web budget (pass 3 unlocked permissive local: {cur_tris} tris)..."
                ),
            });
            let _ = run_local_qem_convergence_pass(
                &mut scene,
                &mut mesh_results,
                &locked_set,
                &animated_mesh_flags,
                &pre_inst_counts,
                &pre_world_extents_m,
                &pre_world_areas_m2,
                &pre_orig_refs,
                &pre_structural_frames,
                &pre_floors,
                &mut stalled,
                effective_target_tris,
                0.12,
                0.08,
                SIMPLIFY_PERMISSIVE,
                (0.65, 0.45),
                true,
                cancel,
            )?;
            passes_run += 1;
            // Do not filter Pass 4 by Pass 3's QEM `stalled` flags: bounded local sloppy
            // exists specifically to simplify props that stalled under edge-collapse QEM.
            let (next_tris3, next_headroom3) = expanded_tris_headroom(
                &scene,
                &pre_inst_counts,
                &animated_mesh_flags,
                &locked_set,
                &pre_floors,
                &[],
            );
            cur_tris = next_tris3;
            cur_headroom = next_headroom3;

            if cur_tris > effective_max_tris && cur_headroom > 0 {
                on_progress(ProgressEvent {
                    phase: "simplify".to_string(),
                    done: total_meshes,
                    total: total_meshes,
                    message: format!(
                        "Auto-fitting Web budget (pass 4 bounded local sloppy: {cur_tris} tris)..."
                    ),
                });
                let _ = run_bounded_local_sloppy_pass(
                    &mut scene,
                    &mut mesh_results,
                    &locked_set,
                    &animated_mesh_flags,
                    &pre_inst_counts,
                    &pre_world_extents_m,
                    &pre_world_areas_m2,
                    &pre_orig_refs,
                    &pre_structural_frames,
                    &pre_floors,
                    effective_target_tris,
                    0.10,
                    cancel,
                )?;
                passes_run += 1;
            }
        }

        // Dual-budget unique-GPU-tris enforcement when preserving instances: if unique referenced
        // geometry still exceeds 250k tris (e.g. a dense unique shell alongside instanced chairs),
        // converge unique triangles using unit weights per referenced prototype.
        if config.preserve_instances {
            let unit_inst_counts: Vec<usize> = pre_inst_counts
                .iter()
                .map(|&c| usize::from(c > 0))
                .collect();
            let mut unique_stalled = vec![false; scene.meshes.len()];
            let (cur_unique, unique_headroom) = expanded_tris_headroom(
                &scene,
                &unit_inst_counts,
                &animated_mesh_flags,
                &locked_set,
                &pre_floors,
                &unique_stalled,
            );
            if cur_unique > WEB_STAGE_MAX_TRIS && unique_headroom > 0 {
                let changed = run_local_qem_convergence_pass(
                    &mut scene,
                    &mut mesh_results,
                    &locked_set,
                    &animated_mesh_flags,
                    &unit_inst_counts,
                    &pre_world_extents_m,
                    &pre_world_areas_m2,
                    &pre_orig_refs,
                    &pre_structural_frames,
                    &pre_floors,
                    &mut unique_stalled,
                    WEB_STAGE_TARGET_TRIS,
                    0.08,
                    0.04,
                    SIMPLIFY_PERMISSIVE,
                    (0.70, 0.60),
                    true,
                    cancel,
                )?;
                if changed {
                    passes_run += 1;
                }
            }
        }
    }

    let quality_started = Instant::now();
    let tex_has_flags: Vec<bool> = scene
        .meshes
        .iter()
        .map(|m| material_has_texture(&scene, m.material_index))
        .collect();
    let mut measure_specs: Vec<MeasureSpec<'_>> = Vec::with_capacity(scene.meshes.len());
    for (idx, m) in scene.meshes.iter().enumerate() {
        if pruned_meshes[idx] {
            let ext_m = pre_world_extents_m[idx];
            pruned_infos.push(PrunedMeshInfo {
                index: orig_index_map[idx],
                name: orig_meshes[idx].name.clone(),
                orig_tris: orig_meshes[idx].tri_count(),
                reason: "pruned_micro_hardware".to_string(),
                world_extent_m: ext_m,
                instance_count: orig_inst_counts.get(idx).copied().unwrap_or(0),
                degraded: ext_m * 1000.0 > QUALITY_PRUNED_LIMIT_MM,
            });
            continue;
        }
        let res_skipped = mesh_results.get(idx).is_some_and(|r| r.skipped);
        let same_geom = m.indices.len() == orig_meshes[idx].indices.len()
            && m.positions.len() == orig_meshes[idx].positions.len()
            && m.positions == orig_meshes[idx].positions
            && m.indices == orig_meshes[idx].indices;
        measure_specs.push(MeasureSpec {
            index: orig_index_map[idx],
            orig: &orig_meshes[idx],
            opt: m,
            world_scale: mesh_world_scales.get(idx).copied().unwrap_or(1.0),
            meters_per_unit,
            world_extent_m: pre_world_extents_m[idx],
            has_texture: tex_has_flags[idx],
            unchanged: res_skipped || same_geom,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
    }
    let mut measured_pre_merge = measure_meshes_parallel(&measure_specs, cancel)?;
    if config.shape_first {
        let orig_to_local: HashMap<usize, usize> = orig_index_map
            .iter()
            .enumerate()
            .map(|(local, &orig)| (orig, local))
            .collect();
        for item in &mut measured_pre_merge {
            if item.degraded {
                if let Some(&local_idx) = orig_to_local.get(&item.index) {
                    scene.meshes[local_idx] = orig_meshes[local_idx].clone();
                    locked_set.insert(local_idx);
                    if let Some(res) = mesh_results.get_mut(local_idx) {
                        res.after_tris = orig_meshes[local_idx].tri_count();
                        res.actual_error = 0.0;
                        res.skipped = false;
                        res.reason = "restored_shape_first".to_string();
                    }
                    item.opt_tris = item.orig_tris;
                    item.p50_mm = 0.0;
                    item.p95_mm = 0.0;
                    item.p99_mm = 0.0;
                    item.max_mm = 0.0;
                    item.fwd_p95_mm = 0.0;
                    item.rev_p95_mm = 0.0;
                    item.normal_p95_deg = 0.0;
                    item.edge_p95_mm = 0.0;
                    item.edge_normal_p95_deg = 0.0;
                    item.uv_p95 = None;
                    item.lost_components = 0;
                    item.lost_minor_components = 0;
                    item.degraded = false;
                    item.restored_original = true;
                }
            }
        }
    }
    all_quality_items.extend(measured_pre_merge);
    measure_ms_total = quality_started.elapsed().as_millis() as u64;
    drop(orig_meshes);
    } // end Legacy simplification branch

    let pre_merge_max_p95_by_mat =
        compute_pre_merge_max_p95_by_material(&scene.meshes, &orig_index_map, &all_quality_items);

    let structural_frame_materials: HashSet<Option<usize>> = scene
        .meshes
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| {
            if pre_structural_frames.get(idx).copied().unwrap_or(false) {
                Some(m.material_index)
            } else {
                None
            }
        })
        .collect();

    compact_pruned_meshes(&mut scene, &mut locked_set, &pruned_meshes);

    let min_inst = config.instance_min_count.max(2);
    if min_inst != config.instance_min_count {
        effective_config.instance_min_count = min_inst;
        config_adjustments.push(format!(
            "instanceMinCount {} -> {} (min 2)",
            config.instance_min_count, min_inst
        ));
    }
    let should_merge = config.merge_static_by_material
        || (config.fit_web_budget
            && (pre_analysis.mesh_count > WEB_STAGE_MAX_MESHES || config.preserve_instances));
    if should_merge != config.merge_static_by_material {
        effective_config.merge_static_by_material = should_merge;
        config_adjustments.push("mergeStaticByMaterial -> true (fitWebBudget)".to_string());
    }
    if config.preserve_instances && !should_merge && !scene.nodes.is_empty() {
        let (_, _, live_inst_counts) = collect_mesh_node_metadata(&scene);
        let orphan_flags: Vec<bool> = live_inst_counts.iter().map(|&c| c == 0).collect();
        if orphan_flags.iter().any(|&f| f) {
            compact_pruned_meshes(&mut scene, &mut locked_set, &orphan_flags);
            let mut kept_results = Vec::with_capacity(scene.meshes.len());
            for (old_idx, mut res) in mesh_results.into_iter().enumerate() {
                if !orphan_flags.get(old_idx).copied().unwrap_or(false) {
                    res.index = kept_results.len();
                    kept_results.push(res);
                }
            }
            mesh_results = kept_results;
        }
    }
    let mut merged_count = 0usize;
    if should_merge {
        on_progress(ProgressEvent {
            phase: "merge".to_string(),
            done: 0,
            total: 1,
            message: if config.preserve_instances {
                "Selective merge (preserving GPU instances & pruning orphans)...".to_string()
            } else {
                "Merging static meshes by material...".to_string()
            },
        });
        let pre_merge_mesh_count = scene.meshes.len();
        let (merged, remapped_locked) = crate::merge::merge_static_by_material_selective(
            &mut scene,
            &locked_set,
            if config.preserve_instances {
                Some(min_inst)
            } else {
                None
            },
            cancel,
        )?;
        merged_count = merged;
        locked_set = remapped_locked;
        if merged > 0 || scene.meshes.len() != pre_merge_mesh_count {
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
                        } else if merged > 0 {
                            "merged".to_string()
                        } else {
                            "preserved".to_string()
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

    // Safe post-merge absolute-error fallback (never simplifySloppy) only when merged chunks
    // still exceed effective_max_tris (e.g., many <24-tri unique fragments merged together).
    // WorldError skips this pass because it simplifies strictly from original meshes.
    if config.simplify_engine == SimplifyEngine::Legacy && config.fit_web_budget && merged_count > 0 {
        let (post_anim_flags, _, post_inst_counts) = collect_mesh_node_metadata(&scene);
        let post_tris: usize = scene
            .meshes
            .iter()
            .enumerate()
            .map(|(i, m)| m.tri_count().saturating_mul(post_inst_counts.get(i).copied().unwrap_or(0)))
            .sum();
        if post_tris > effective_max_tris {
            // Never allow post-merge QEM to re-chew merged multi-bar structural frame chunks
            // below their local per-bar floor.
            let mut post_locked = locked_set.clone();
            for (idx, m) in scene.meshes.iter().enumerate() {
                if structural_frame_materials.contains(&m.material_index) {
                    post_locked.insert(idx);
                }
            }
            let pre_post_merge_meshes = scene.meshes.clone();
            let post_world_scales = collect_mesh_world_scales(&scene);
            let changed = run_post_merge_absolute_qem_pass(
                &mut scene,
                &mut mesh_results,
                &post_locked,
                &post_anim_flags,
                &post_inst_counts,
                effective_target_tris,
                meters_per_unit,
                cancel,
            )?;
            if changed {
                passes_run += 1;
                let pm_started = Instant::now();
                let pm_specs: Vec<MeasureSpec<'_>> = scene
                    .meshes
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, m)| {
                        let before = &pre_post_merge_meshes[idx];
                        if m.indices.len() == before.indices.len()
                            && m.positions.len() == before.positions.len()
                        {
                            return None;
                        }
                        let sc = post_world_scales.get(idx).copied().unwrap_or(1.0);
                        let ext_m = mesh_world_extent_m(before, sc, meters_per_unit);
                        Some(MeasureSpec {
                            index: idx,
                            orig: before,
                            opt: m,
                            world_scale: sc,
                            meters_per_unit,
                            world_extent_m: ext_m,
                            has_texture: material_has_texture(&scene, m.material_index),
                            unchanged: false,
                            post_merge: true,
                            prior_p95_mm: pre_merge_max_p95_by_mat
                                .get(&m.material_index)
                                .copied()
                                .unwrap_or(0.0),
                        })
                    })
                    .collect();
                if !pm_specs.is_empty() {
                    let mut pm_items = measure_meshes_parallel(&pm_specs, cancel)?;
                    if config.shape_first {
                        for item in &mut pm_items {
                            if item.degraded {
                                let idx = item.index;
                                scene.meshes[idx] = pre_post_merge_meshes[idx].clone();
                                if let Some(res) = mesh_results.get_mut(idx) {
                                    res.after_tris = pre_post_merge_meshes[idx].tri_count();
                                    res.actual_error = 0.0;
                                    res.skipped = false;
                                    res.reason = "restored_shape_first".to_string();
                                }
                                item.opt_tris = item.orig_tris;
                                item.p50_mm = 0.0;
                                item.p95_mm = 0.0;
                                item.p99_mm = 0.0;
                                item.max_mm = 0.0;
                                item.fwd_p95_mm = 0.0;
                                item.rev_p95_mm = 0.0;
                                item.normal_p95_deg = 0.0;
                                item.uv_p95 = None;
                                item.lost_components = 0;
                                item.lost_minor_components = 0;
                                item.prior_p95_mm = 0.0;
                                item.unchecked_components = 0;
                                item.degraded = false;
                                item.restored_original = true;
                            }
                        }
                    }
                    all_quality_items.extend(pm_items);
                }
                measure_ms_total =
                    measure_ms_total.saturating_add(pm_started.elapsed().as_millis() as u64);
            }
        }
    }

    prune_orphan_textures_and_tag_linear_data(&mut scene);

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
    if !config.strip_textures && effective_max_tex != config.max_tex_size {
        effective_config.max_tex_size = effective_max_tex;
        config_adjustments.push(format!(
            "maxTexSize {} -> {}px (fitWebBudget)",
            config.max_tex_size, effective_max_tex
        ));
    }
    let mut adopted_tex_cap: u32 = effective_max_tex;
    let mut adopted_tex_quality: f32 = config.webp_quality;
    let mut use_meshopt = matches!(config.export_compat, ExportCompatMode::Meshopt);
    let mut use_webp = use_meshopt;
    let mut auto_switched_to_meshopt = false;

    let mut encoded_textures = process_textures_with_format(
        &scene.textures,
        effective_max_tex,
        config.webp_quality,
        config.strip_textures,
        use_webp,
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
        message: if use_meshopt {
            "Packing EXT_meshopt_compression GLB...".to_string()
        } else {
            "Packing Universal glTF 2.0 GLB...".to_string()
        },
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
        encode_scene_glb_with_options(&scene, &encoded_textures, None, use_meshopt)?;
    let mut cur_tex_vram = estimate_texture_vram_bytes(&scene.textures);
    let initial_tex_max_dim = scene
        .textures
        .iter()
        .map(|t| t.width.max(t.height))
        .max()
        .unwrap_or(effective_max_tex);

    // If fit_web_budget is active and file exceeds 30 MB or texture VRAM exceeds 128 MiB,
    // downscale textures (1024px @ 0.65, then 512px @ 0.65 only if VRAM still exceeds cap)
    // and adopt retry outputs only when they strictly improve the violated cap.
    let mut active_tex_quality = config.webp_quality;
    let mut vram_forced_cap: Option<u32> = None;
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

            let retry_textures = process_textures_with_format(
                &scene.textures,
                retry_tex_cap,
                retry_quality,
                false,
                use_webp,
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
                encode_scene_glb_with_options(&scene, &retry_textures, None, use_meshopt)?;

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
                active_tex_quality = retry_quality;
                adopted_tex_cap = retry_tex_cap;
                adopted_tex_quality = retry_quality;
                if vram_over {
                    vram_forced_cap = Some(retry_tex_cap);
                }
            }
        }
    }

    // Smart Auto fallback: if Pure glTF 2.0 still exceeds 30 MB Web budget, switch to
    // EXT_meshopt_compression + EXT_texture_webp to stay light for Web/LumiStage.
    // Preserve user resolution/quality when initial VRAM was already <= 128 MiB and Meshopt+WebP
    // fits within 30 MB, falling back to the downscaled texture cap only if still > 30 MB.
    if config.export_compat == ExportCompatMode::Auto
        && !use_meshopt
        && (glb_bytes.len() as u64) > WEB_STAGE_MAX_BYTES
    {
        on_progress(ProgressEvent {
            phase: "encode_glb".to_string(),
            done: 0,
            total: 1,
            message: "Auto-switching to EXT_meshopt_compression (<= 30 MB Web target)...".to_string(),
        });
        let preferred_cap = if let Some(vcap) = vram_forced_cap {
            vcap
        } else if effective_max_tex > 0 {
            effective_max_tex
        } else {
            initial_tex_max_dim
        };
        let preferred_quality = if vram_forced_cap.is_some() {
            active_tex_quality
        } else {
            config.webp_quality
        };
        let fallback_cap = scene
            .textures
            .iter()
            .map(|t| t.width.max(t.height))
            .max()
            .unwrap_or(preferred_cap);
        let mut tex_candidates = vec![(preferred_cap, preferred_quality)];
        if fallback_cap != preferred_cap || (active_tex_quality - preferred_quality).abs() > 1e-4 {
            tex_candidates.push((fallback_cap, active_tex_quality));
        }

        type MeshoptCandidate = (
            Vec<Option<crate::types::EncodedTexture>>,
            Vec<u8>,
            usize,
            u32,
            f32,
        );
        let mut best_meshopt: Option<MeshoptCandidate> = None;
        for (try_cap, try_quality) in tex_candidates {
            let meshopt_textures = if !config.strip_textures && !scene.textures.is_empty() {
                process_textures_with_format(
                    &scene.textures,
                    try_cap,
                    try_quality,
                    false,
                    true,
                    cancel,
                    |_, _| {},
                )?
            } else {
                encoded_textures.clone()
            };
            if let Ok((mo_bytes, mo_decoded)) =
                encode_scene_glb_with_options(&scene, &meshopt_textures, None, true)
            {
                let fits_web = (mo_bytes.len() as u64) <= WEB_STAGE_MAX_BYTES;
                if best_meshopt
                    .as_ref()
                    .is_none_or(|(_, prev, _, _, _)| mo_bytes.len() < prev.len())
                {
                    best_meshopt = Some((
                        meshopt_textures,
                        mo_bytes,
                        mo_decoded,
                        try_cap,
                        try_quality,
                    ));
                }
                if fits_web {
                    break;
                }
            }
            if config.strip_textures || scene.textures.is_empty() {
                break;
            }
        }
        if let Some((mo_textures, mo_bytes, mo_decoded, mo_cap, mo_quality)) = best_meshopt {
            if mo_bytes.len() < glb_bytes.len() {
                encoded_textures = mo_textures;
                if !config.strip_textures {
                    for (tex, enc_opt) in scene.textures.iter_mut().zip(encoded_textures.iter()) {
                        if let Some(enc) = enc_opt {
                            tex.width = enc.width;
                            tex.height = enc.height;
                        } else {
                            tex.width = 0;
                            tex.height = 0;
                        }
                    }
                    adopted_tex_cap = mo_cap;
                    adopted_tex_quality = mo_quality;
                }
                glb_bytes = mo_bytes;
                decoded_meshopt_bytes = mo_decoded;
                use_meshopt = true;
                use_webp = true;
                auto_switched_to_meshopt = true;
            }
        }
    }
    if !config.strip_textures
        && (adopted_tex_cap != effective_config.max_tex_size
            || (adopted_tex_quality - effective_config.webp_quality).abs() > 1e-4)
    {
        effective_config.max_tex_size = adopted_tex_cap;
        effective_config.webp_quality = adopted_tex_quality;
        config_adjustments.push(format!(
            "textures -> {}px @ {:.2} (fitWebBudget <= 30 MB / 128 MiB VRAM)",
            adopted_tex_cap, adopted_tex_quality
        ));
    }
    if auto_switched_to_meshopt {
        effective_config.export_compat = ExportCompatMode::Meshopt;
        config_adjustments.push("exportCompat auto -> meshopt (> 30 MB Web budget)".to_string());
    }
    let _ = use_webp;

    let post_analysis = analyze_scene(&scene, "optimized.glb", glb_bytes.len() as u64);
    let inst_stats = crate::merge::compute_instancing_stats(&scene, min_inst);
    let web_blocking_reasons = if config.preserve_instances {
        evaluate_web_hard_block_instanced(
            &post_analysis,
            decoded_meshopt_bytes,
            inst_stats.unique_tris,
            inst_stats.rendered_tris,
            inst_stats.draw_calls,
            inst_stats.total_instances,
            inst_stats.instance_vram_bytes,
        )
    } else {
        evaluate_web_hard_block(&post_analysis, decoded_meshopt_bytes)
    };
    let quality = build_quality_report(all_quality_items, pruned_infos, measure_ms_total);
    let quality_ok = quality.status == QualityStatus::Ok;
    let web_ready = web_blocking_reasons.is_empty() && quality_ok;

    let mut stamp = if config.preserve_instances {
        AlphaOptimizerStamp {
            schema: 2,
            tool_version: crate::core_version().to_string(),
            web_ready,
            fit_web_budget: config.fit_web_budget,
            expanded_tris: inst_stats.rendered_tris,
            draw_calls: inst_stats.draw_calls,
            decoded_meshopt_bytes,
            max_tex_dim: post_analysis.max_tex_dim,
            preserve_instances: Some(true),
            unique_tris: Some(inst_stats.unique_tris),
            rendered_tris: Some(inst_stats.rendered_tris),
            instanced_groups: Some(inst_stats.instanced_groups),
            total_instances: Some(inst_stats.total_instances),
            instance_vram_bytes: Some(inst_stats.instance_vram_bytes),
            quality_status: Some(quality.status),
        }
    } else {
        AlphaOptimizerStamp {
            schema: 1,
            tool_version: crate::core_version().to_string(),
            web_ready,
            fit_web_budget: config.fit_web_budget,
            expanded_tris: post_analysis.total_tris,
            draw_calls: post_analysis.mesh_count,
            decoded_meshopt_bytes,
            max_tex_dim: post_analysis.max_tex_dim,
            preserve_instances: None,
            unique_tris: None,
            rendered_tris: None,
            instanced_groups: None,
            total_instances: None,
            instance_vram_bytes: None,
            quality_status: Some(quality.status),
        }
    };
    let (mut stamped_bytes, mut stamped_decoded) =
        encode_scene_glb_with_options(&scene, &encoded_textures, Some(&stamp), use_meshopt)?;
    let mut final_analysis = analyze_scene(&scene, "optimized.glb", stamped_bytes.len() as u64);
    let mut final_blocking_reasons = if config.preserve_instances {
        evaluate_web_hard_block_instanced(
            &final_analysis,
            stamped_decoded,
            inst_stats.unique_tris,
            inst_stats.rendered_tris,
            inst_stats.draw_calls,
            inst_stats.total_instances,
            inst_stats.instance_vram_bytes,
        )
    } else {
        evaluate_web_hard_block(&final_analysis, stamped_decoded)
    };
    let mut final_web_ready = final_blocking_reasons.is_empty() && quality_ok;
    if final_web_ready != stamp.web_ready {
        stamp.web_ready = final_web_ready;
        let (re_bytes, re_decoded) =
            encode_scene_glb_with_options(&scene, &encoded_textures, Some(&stamp), use_meshopt)?;
        stamped_bytes = re_bytes;
        stamped_decoded = re_decoded;
        final_analysis = analyze_scene(&scene, "optimized.glb", stamped_bytes.len() as u64);
        final_blocking_reasons = if config.preserve_instances {
            evaluate_web_hard_block_instanced(
                &final_analysis,
                stamped_decoded,
                inst_stats.unique_tris,
                inst_stats.rendered_tris,
                inst_stats.draw_calls,
                inst_stats.total_instances,
                inst_stats.instance_vram_bytes,
            )
        } else {
            evaluate_web_hard_block(&final_analysis, stamped_decoded)
        };
        final_web_ready = final_blocking_reasons.is_empty() && quality_ok;
    }
    glb_bytes = stamped_bytes;
    decoded_meshopt_bytes = stamped_decoded;
    let before_tris = orig_before_tris;
    let after_tris = final_analysis.total_tris;

    let mut warnings = scene.warnings;
    if auto_switched_to_meshopt {
        warnings.push(
            "Auto-switched to EXT_meshopt_compression to keep output <= 30 MB for Web (choose Universal mode for Blender / 3D Viewer).".to_string(),
        );
    }
    let exceeds_web_tri_cap = if config.preserve_instances {
        inst_stats.unique_tris > WEB_STAGE_MAX_TRIS
            || inst_stats.rendered_tris > WEB_STAGE_MAX_RENDERED_TRIS
    } else {
        if config.fit_web_budget && after_tris > WEB_STAGE_MAX_TRIS {
            warnings.push(format!(
                "Reached minimum simplification floor ({after_tris} tris > {WEB_STAGE_MAX_TRIS} smooth target); geometry may lose detail."
            ));
        }
        after_tris > WEB_IMPORT_MAX_TRIS
    };
    if exceeds_web_tri_cap {
        if config.preserve_instances {
            warnings.push(format!(
                "Output still exceeds Web instanced limits ({} unique tris / {} rendered tris). Try a lower ratio.",
                inst_stats.unique_tris, inst_stats.rendered_tris
            ));
        } else {
            warnings.push(format!(
                "Output still has {after_tris} triangles (> {WEB_IMPORT_MAX_TRIS} web import cap in ALPHA LED Studio). Try a lower ratio."
            ));
        }
    }

    let post_reasons = if config.preserve_instances {
        evaluate_post_weight_instanced(
            &final_analysis,
            inst_stats.unique_tris,
            inst_stats.rendered_tris,
            inst_stats.draw_calls,
            inst_stats.instanced_groups,
        )
    } else {
        final_analysis.reasons
    };
    let post_heavy = !post_reasons.is_empty();

    Ok(OptimizedSceneOutput {
        glb_bytes,
        before_tris,
        after_tris,
        before_mesh_count: orig_before_mesh_count,
        mesh_count: final_analysis.mesh_count,
        texture_count: encoded_textures.iter().filter(|t| t.is_some()).count(),
        exceeds_web_tri_cap,
        post_heavy,
        post_reasons,
        web_ready: final_web_ready,
        web_blocking_reasons: final_blocking_reasons,
        decoded_meshopt_bytes,
        passes_run,
        used_meshopt: use_meshopt,
        preserved_instances: config.preserve_instances,
        unique_tris: if config.preserve_instances {
            inst_stats.unique_tris
        } else {
            final_analysis.unique_tris
        },
        draw_calls: if config.preserve_instances {
            inst_stats.draw_calls
        } else {
            final_analysis.mesh_count
        },
        instanced_groups: if config.preserve_instances {
            inst_stats.instanced_groups
        } else {
            0
        },
        total_instances: if config.preserve_instances {
            inst_stats.total_instances
        } else {
            0
        },
        instance_vram_bytes: if config.preserve_instances {
            inst_stats.instance_vram_bytes
        } else {
            0
        },
        effective_config,
        config_adjustments,
        warnings,
        mesh_results,
        quality,
        simplify_engine: config.simplify_engine,
    })
}

#[allow(clippy::too_many_arguments)]
fn optimize_glb_preserving_rig<F>(
    in_path: &Path,
    out_path: &Path,
    mut scene: StageScene,
    input_bytes: u64,
    config: &JobConfig,
    started: Instant,
    cancel: &CancelToken,
    on_progress: &mut F,
) -> Result<OptimizationReport, OptError>
where
    F: FnMut(ProgressEvent) + Send,
{
    let in_name = in_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("model");
    let pre_analysis = analyze_scene(&scene, in_name, input_bytes);
    let raw_bytes = fs::read(in_path)?;
    cancel.check()?;

    let mut effective_config = config.to_profile();
    let mut config_adjustments: Vec<String> = Vec::new();
    if effective_config.merge_static_by_material {
        effective_config.merge_static_by_material = false;
        config_adjustments.push("mergeStaticByMaterial -> false (rig/animation preserved)".to_string());
    }
    if effective_config.preserve_instances {
        effective_config.preserve_instances = false;
        config_adjustments.push("preserveInstances -> false (rig/animation preserved)".to_string());
    }
    if effective_config.strip_textures {
        effective_config.strip_textures = false;
        config_adjustments.push("stripTextures -> false (rig/animation preserved)".to_string());
    }
    let effective_max_tex = if config.fit_web_budget && config.max_tex_size == 0 {
        2048
    } else if config.fit_web_budget {
        config.max_tex_size.min(2048)
    } else {
        config.max_tex_size
    };
    if effective_max_tex != config.max_tex_size {
        effective_config.max_tex_size = effective_max_tex;
        config_adjustments.push(format!(
            "maxTexSize {} -> {}px (fitWebBudget)",
            config.max_tex_size, effective_max_tex
        ));
    }

    on_progress(ProgressEvent {
        phase: "textures".to_string(),
        done: 0,
        total: scene.textures.len().max(1),
        message: "Optimizing textures/buffers while preserving skins & animations...".to_string(),
    });

    let use_meshopt = matches!(config.export_compat, ExportCompatMode::Meshopt);
    let use_webp = use_meshopt;
    let mut auto_switched_to_meshopt = false;

    let mut preserved = crate::ledstudio::optimize_glb_preserve_rig(
        &raw_bytes,
        effective_max_tex,
        config.webp_quality,
        use_webp,
        use_meshopt,
        None,
        cancel,
    )?;

    if config.export_compat == ExportCompatMode::Auto && !use_meshopt {
        let cur_len = preserved.as_ref().map_or(raw_bytes.len(), |r| r.bytes.len());
        if (cur_len as u64) > WEB_STAGE_MAX_BYTES {
            if let Some(mo_res) = crate::ledstudio::optimize_glb_preserve_rig(
                &raw_bytes,
                effective_max_tex,
                config.webp_quality,
                true,
                true,
                None,
                cancel,
            )? {
                if mo_res.bytes.len() < cur_len {
                    preserved = Some(mo_res);
                    auto_switched_to_meshopt = true;
                    effective_config.export_compat = ExportCompatMode::Meshopt;
                    config_adjustments
                        .push("exportCompat auto -> meshopt (> 30 MB Web budget)".to_string());
                }
            }
        }
    }

    let mut warnings: Vec<String> = std::mem::take(&mut scene.warnings)
        .into_iter()
        .filter(|w| {
            !w.starts_with("Input contains skins/animations/morph targets:")
                && !w.starts_with("Input uses glTF extension(s) not preserved on export")
        })
        .collect();
    let (mut out_bytes, final_used_meshopt, decoded_meshopt_bytes, was_optimized) =
        if let Some(res) = preserved {
            for (img_i, w, h) in res.image_dims {
                if let Some(tex) = scene.textures.get_mut(img_i) {
                    tex.width = w;
                    tex.height = h;
                }
            }
            warnings.push(
                "Input contains skins/animations/morph targets: preserved original hierarchy, skins, inverseBindMatrices, JOINTS_0/WEIGHTS_0, animation tracks, morph targets, and extras; skipped simplification and static merge (optimized textures/buffers in-place)."
                    .to_string(),
            );
            (
                res.bytes,
                res.used_meshopt,
                res.decoded_meshopt_bytes,
                true,
            )
        } else {
            let (orig_meshopt, orig_decoded) =
                crate::ledstudio::inspect_glb_meshopt_usage(&raw_bytes);
            warnings.push(
                "Input contains skins/animations/morph targets: preserved original GLB bytes untouched (no further texture/buffer savings under current settings)."
                    .to_string(),
            );
            (raw_bytes.clone(), orig_meshopt, orig_decoded, false)
        };
    if final_used_meshopt && effective_config.export_compat != ExportCompatMode::Meshopt {
        effective_config.export_compat = ExportCompatMode::Meshopt;
        config_adjustments.push(
            "exportCompat -> meshopt (existing EXT_meshopt_compression preserved with rig)"
                .to_string(),
        );
    }
    if auto_switched_to_meshopt {
        warnings.push(
            "Auto-switched to EXT_meshopt_compression to keep output <= 30 MB for Web (choose Universal mode for Blender / 3D Viewer)."
                .to_string(),
        );
    }

    let mut post_analysis = analyze_scene(&scene, "optimized.glb", out_bytes.len() as u64);
    let mut web_blocking_reasons = evaluate_web_hard_block(&post_analysis, decoded_meshopt_bytes);
    let mut web_ready = web_blocking_reasons.is_empty();

    if was_optimized {
        let mut stamp = AlphaOptimizerStamp {
            schema: 1,
            tool_version: crate::core_version().to_string(),
            web_ready,
            fit_web_budget: config.fit_web_budget,
            expanded_tris: post_analysis.total_tris,
            draw_calls: post_analysis.mesh_count,
            decoded_meshopt_bytes,
            max_tex_dim: post_analysis.max_tex_dim,
            preserve_instances: None,
            unique_tris: None,
            rendered_tris: None,
            instanced_groups: None,
            total_instances: None,
            instance_vram_bytes: None,
            quality_status: Some(QualityStatus::Ok),
        };
        if let Ok(mut stamped) = crate::ledstudio::stamp_glb_asset_extras(&out_bytes, &stamp) {
            if stamped.len() < raw_bytes.len() {
                let stamped_analysis =
                    analyze_scene(&scene, "optimized.glb", stamped.len() as u64);
                let stamped_blocking =
                    evaluate_web_hard_block(&stamped_analysis, decoded_meshopt_bytes);
                let stamped_ready = stamped_blocking.is_empty();
                if stamped_ready != stamp.web_ready {
                    stamp.web_ready = stamped_ready;
                    if let Ok(re_stamped) =
                        crate::ledstudio::stamp_glb_asset_extras(&out_bytes, &stamp)
                    {
                        if re_stamped.len() < raw_bytes.len() {
                            stamped = re_stamped;
                        }
                    }
                }
                post_analysis =
                    analyze_scene(&scene, "optimized.glb", stamped.len() as u64);
                web_blocking_reasons =
                    evaluate_web_hard_block(&post_analysis, decoded_meshopt_bytes);
                web_ready = web_blocking_reasons.is_empty();
                out_bytes = stamped;
            }
        }
    }

    let output_bytes = out_bytes.len() as u64;
    write_glb_atomic(out_path, &out_bytes)?;

    let byte_savings_pct = if input_bytes > 0 {
        ((1.0 - (output_bytes as f64 / input_bytes as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let mesh_results: Vec<MeshOptResultItem> = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let tris = m.tri_count();
            MeshOptResultItem {
                index: idx,
                name: m.name.clone(),
                before_tris: tris,
                after_tris: tris,
                actual_error: 0.0,
                skipped: true,
                reason: "rig_preserved".to_string(),
            }
        })
        .collect();
    let exceeds_web_tri_cap = post_analysis.total_tris > WEB_IMPORT_MAX_TRIS;
    let post_reasons = post_analysis.reasons;
    let post_heavy = !post_reasons.is_empty();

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
        before_tris: pre_analysis.total_tris,
        after_tris: post_analysis.total_tris,
        tri_savings_pct: 0.0,
        before_mesh_count: pre_analysis.mesh_count,
        mesh_count: post_analysis.mesh_count,
        texture_count: post_analysis.texture_count,
        elapsed_ms: started.elapsed().as_millis() as u64,
        exceeds_web_tri_cap,
        post_heavy,
        post_reasons,
        warnings,
        mesh_results,
        is_ledstudio: false,
        output_kind: "glb".to_string(),
        characters_optimized: 0,
        character_bytes_before: 0,
        character_bytes_after: 0,
        videos_optimized: 0,
        video_bytes_before: 0,
        video_bytes_after: 0,
        crops_rescaled: 0,
        web_ready,
        web_blocking_reasons,
        decoded_meshopt_bytes,
        passes_run: 1,
        used_meshopt: final_used_meshopt,
        preserved_instances: false,
        unique_tris: post_analysis.unique_tris,
        draw_calls: post_analysis.mesh_count,
        instanced_groups: 0,
        total_instances: 0,
        instance_vram_bytes: 0,
        effective_config,
        profile_version: WEB_PROFILE_VERSION,
        config_adjustments,
        quality: QualityReport {
            measured_mesh_count: scene.meshes.len(),
            ..Default::default()
        },
        simplify_engine: config.simplify_engine,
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

    if is_glb_path(in_path) && scene.has_animations {
        return optimize_glb_preserving_rig(
            in_path,
            out_path,
            scene,
            input_bytes,
            config,
            started,
            cancel,
            &mut on_progress,
        );
    }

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
        used_meshopt: out.used_meshopt,
        preserved_instances: out.preserved_instances,
        unique_tris: out.unique_tris,
        draw_calls: out.draw_calls,
        instanced_groups: out.instanced_groups,
        total_instances: out.total_instances,
        instance_vram_bytes: out.instance_vram_bytes,
        effective_config: out.effective_config,
        profile_version: WEB_PROFILE_VERSION,
        config_adjustments: out.config_adjustments,
        quality: out.quality,
        simplify_engine: out.simplify_engine,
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
                gpu_instances: vec![],
            }],
            meshes: vec![StageMesh {
                id: 0,
                name: "M".to_string(),
                positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                normals: vec![[0.0, 0.0, 1.0]; 3],
                uvs: vec![[0.0, 0.0]; 3],
                uvs_1: vec![],
                tangents: vec![],
                indices: vec![0, 1, 2],
                material_index: Some(0),
                has_skin_or_morph: false,
                colors: vec![],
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
            ..Default::default()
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
                    is_linear_data: false,
                }
            })
            .collect();
        let materials: Vec<StageMaterial> = (0..7)
            .map(|i| StageMaterial {
                name: format!("mat_{i}"),
                base_color_texture: Some(crate::types::TextureSlotInfo::new(i)),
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
                gpu_instances: vec![],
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
            ..Default::default()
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
                gpu_instances: vec![],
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
                gpu_instances: vec![],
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
                gpu_instances: vec![],
            });
        }
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "LED_BACK_SCREEN".to_string(),
            matrix: identity,
            mesh_index: Some(3),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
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
        // f5_and_f6 tests budget convergence; Border_Part (#0, 4.78 m, 2000->1581 tris) genuinely
        // exceeds the strict 30 mm per-mesh gate (measured p95 = 510.2 mm, max = 720.0 mm).
        assert!(
            out.web_blocking_reasons.is_empty(),
            "Expected empty web_blocking_reasons, got {:?}",
            out.web_blocking_reasons
        );
        assert_eq!(out.quality.status, QualityStatus::Degraded);
        assert!(!out.web_ready, "Degraded quality must force web_ready=false");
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

    fn make_flat_hardware_cluster(id: usize, name: &str, mat_idx: usize) -> StageMesh {
        // 4 flat-shaded cylinders (each 12 segs x 2 rings = 48 tris -> 192 tris, 3 verts/tri equivalent)
        // mimicking chair bolts/hinges that stall standard non-permissive QEM.
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        let segs = 12usize;
        let rings = 2usize;
        let radius = 0.05f32;
        let height = 0.35f32;
        let offsets = [
            [-0.18f32, 0.0, -0.14],
            [0.18, 0.0, -0.14],
            [-0.18, 0.0, 0.14],
            [0.18, 0.0, 0.14],
        ];
        for [ox, oy, oz] in offsets {
            for r in 0..rings {
                let y0 = oy + (r as f32 / rings as f32) * height;
                let y1 = oy + ((r + 1) as f32 / rings as f32) * height;
                for s in 0..segs {
                    let a0 = (s as f32 / segs as f32) * std::f32::consts::TAU;
                    let a1 = ((s + 1) as f32 / segs as f32) * std::f32::consts::TAU;
                    let p00 = [ox + a0.cos() * radius, y0, oz + a0.sin() * radius];
                    let p10 = [ox + a1.cos() * radius, y0, oz + a1.sin() * radius];
                    let p11 = [ox + a1.cos() * radius, y1, oz + a1.sin() * radius];
                    let p01 = [ox + a0.cos() * radius, y1, oz + a0.sin() * radius];
                    let mid = 0.5 * (a0 + a1);
                    let fnrm = [mid.cos(), 0.0, mid.sin()];
                    let base = positions.len() as u32;
                    positions.extend_from_slice(&[p00, p10, p11, p01]);
                    normals.extend_from_slice(&[fnrm; 4]);
                    // Distinct per-face UVs simulating box-mapped untextured hardware
                    uvs.extend_from_slice(&[[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]]);
                    indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
                }
            }
        }
        StageMesh {
            id,
            name: name.to_string(),
            positions,
            normals,
            uvs,
            indices,
            material_index: Some(mat_idx),
            has_skin_or_morph: false,
            ..Default::default()
        }
    }

    fn make_stepped_bleacher_shell(id: usize, name: &str, mat_idx: usize) -> StageMesh {
        // 60 m wide stepped bleacher deck (10 tiers x 60 columns = 1,200 tris, world-sized in local space)
        let cols = 60usize;
        let tiers = 10usize;
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        for t in 0..tiers {
            let y = 1.0 + t as f32 * 0.45;
            let z0 = -25.0 + t as f32 * 1.1;
            let z1 = z0 + 1.05;
            for c in 0..cols {
                let x0 = -30.0 + c as f32;
                let x1 = x0 + 1.0;
                let base = positions.len() as u32;
                positions.extend_from_slice(&[
                    [x0, y, z0],
                    [x1, y, z0],
                    [x1, y, z1],
                    [x0, y, z1],
                ]);
                normals.extend_from_slice(&[[0.0, 1.0, 0.0]; 4]);
                uvs.extend_from_slice(&[[0.0, 0.0]; 4]);
                indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
            }
        }
        StageMesh {
            id,
            name: name.to_string(),
            positions,
            normals,
            uvs,
            indices,
            material_index: Some(mat_idx),
            has_skin_or_morph: false,
            ..Default::default()
        }
    }

    #[test]
    fn bug_7_high_instance_stadium_preserves_all_objects_and_bounds() {
        use crate::ingest::load_stage_scene;
        use crate::types::StageMaterial;

        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];

        // Tight-floor high-instance stadium scene:
        // - Mesh 0 (mat 0): 60 m stepped bleacher shell (1,200 tris, inst=1)
        // - Mesh 1 (mat 1): Smooth chair prototype (0.6 m, 512 tris) x 1,200 instances = 614,400 tris
        // - Mesh 2 (mat 2): Flat-shaded box-mapped hardware bolts (0.4 m, 192 tris) x 1,200 instances = 230,400 tris
        // - Mesh 3 (mat 3): Untextured planar LED_BACK_SCREEN (32 tris, inst=1, locked)
        let chair = StageMesh {
            material_index: Some(1),
            ..make_grid_mesh(1, "Chair_White", 16, 0.6)
        };
        let hardware = make_flat_hardware_cluster(2, "Chair_Bolts", 2);
        let bleacher = make_stepped_bleacher_shell(0, "Bleacher_Concrete", 0);
        let led = StageMesh {
            material_index: Some(3),
            ..make_grid_mesh(3, "LED_BACK_SCREEN", 4, 8.0)
        };

        let mut nodes = Vec::new();
        let mut root_nodes = Vec::new();
        // Single-instance architecture + LED
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "Bleacher_Concrete".to_string(),
            matrix: identity,
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "LED_BACK_SCREEN".to_string(),
            matrix: identity,
            mesh_index: Some(3),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });

        // 1,200 instanced chairs + 1,200 instanced hardware clusters distributed across all 4 quadrants [-24..24, -18..18]
        for i in 0..1200 {
            let col = (i % 40) as f32;
            let row = (i / 40) as f32;
            let mut m = identity;
            m[12] = -24.0 + col * 1.23;
            m[13] = 0.5;
            m[14] = -18.0 + row * 1.24;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Chair_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Bolts_{i}"),
                matrix: m,
                mesh_index: Some(2),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }

        let materials = vec![
            StageMaterial { name: "BleacherMat".to_string(), ..Default::default() },
            StageMaterial { name: "ChairMat".to_string(), ..Default::default() },
            StageMaterial { name: "HardwareMat".to_string(), ..Default::default() },
            StageMaterial { name: "LedMat".to_string(), ..Default::default() },
        ];
        let scene = StageScene {
            name: "StadiumBug7".to_string(),
            root_nodes,
            nodes,
            meshes: vec![bleacher, chair, hardware, led],
            materials,
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let cfg = JobConfig {
            fit_web_budget: true,
            simplify_engine: SimplifyEngine::Legacy,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "stadium_bug7.glb",
            8 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        assert!(
            out.after_tris <= WEB_STAGE_MAX_TRIS,
            "Expected stadium_bug7 to converge <= {WEB_STAGE_MAX_TRIS}, got {}",
            out.after_tris
        );
        assert!(
            out.mesh_count <= WEB_STAGE_MAX_MESHES,
            "Expected draw calls <= {WEB_STAGE_MAX_MESHES}, got {}",
            out.mesh_count
        );
        // bug_7 tests budget & object preservation; Chair_White (#1, 0.60 m, 512->70 tris) genuinely
        // exceeds the strict 2% (12.0 mm) per-mesh gate (measured p95 = 18.6 mm, max = 26.9 mm).
        assert!(
            out.web_blocking_reasons.is_empty(),
            "Expected empty web_blocking_reasons, got {:?}",
            out.web_blocking_reasons
        );
        assert_eq!(out.quality.status, QualityStatus::Degraded);
        assert!(!out.web_ready, "Degraded quality must force web_ready=false");

        // Re-ingest output GLB and verify actual decoded geometry per material (not mesh_results names)
        let dir = std::env::temp_dir().join(format!(
            "mesh_opt_bug7_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let out_glb = dir.join("stadium_bug7_out.glb");
        fs::write(&out_glb, &out.glb_bytes).unwrap();
        let decoded = load_stage_scene(&out_glb, 512 * 1024 * 1024, &CancelToken::new()).unwrap();
        let _ = fs::remove_dir_all(&dir);

        let mut chair_tris = 0usize;
        let mut hw_tris = 0usize;
        let mut bleacher_tris = 0usize;
        let mut led_tris = 0usize;
        let mut chair_quadrants = [0usize; 4];
        let mut chair_min = [f32::INFINITY; 3];
        let mut chair_max = [f32::NEG_INFINITY; 3];

        for m in &decoded.meshes {
            let mat_name = m
                .material_index
                .and_then(|i| decoded.materials.get(i))
                .map(|mat| mat.name.as_str())
                .unwrap_or("");
            match mat_name {
                "ChairMat" => {
                    chair_tris += m.tri_count();
                    for p in &m.positions {
                        for k in 0..3 {
                            chair_min[k] = chair_min[k].min(p[k]);
                            chair_max[k] = chair_max[k].max(p[k]);
                        }
                        let q = (usize::from(p[0] >= 0.0) << 1) | usize::from(p[2] >= 0.0);
                        chair_quadrants[q] += 1;
                    }
                }
                "HardwareMat" => hw_tris += m.tri_count(),
                "BleacherMat" => bleacher_tris += m.tri_count(),
                "LedMat" => led_tris += m.tri_count(),
                _ => {}
            }
        }

        // 1. LED_BACK_SCREEN untouched
        assert_eq!(led_tris, 32, "LED_BACK_SCREEN must remain locked at 32 tris");
        // 2. All 1,200 chairs retained at least >= 16 tris each (19,200+) and populate all 4 quadrants evenly
        assert!(
            chair_tris >= 1200 * 16,
            "Chairs were over-crushed: only {chair_tris} tris across 1,200 instances"
        );
        assert!(
            chair_quadrants.iter().all(|&q| q > 100),
            "Chairs vanished from one or more quadrants: {:?}",
            chair_quadrants
        );
        assert!(
            (chair_min[0] - (-24.0)).abs() < 1.0 && (chair_max[0] - 24.57).abs() < 1.0,
            "Chair X bounds drifted: [{}, {}]",
            chair_min[0],
            chair_max[0]
        );
        // 3. Flat-shaded hardware actually simplified via SIMPLIFY_PERMISSIVE (stopped once <= 235k)
        assert!(
            hw_tris < 230_400 * 3 / 4,
            "Flat-shaded hardware stalled: still {hw_tris} tris (started at 230,400)"
        );
        // 4. 60 m stepped bleacher shell survived with physical error cap (not voxelized)
        assert!(
            bleacher_tris >= 64,
            "Stepped bleacher shell was destroyed: only {bleacher_tris} tris left"
        );
    }

    #[test]
    fn pass4_sloppy_runs_when_all_bounded_props_stall_in_pass3() {
        use crate::types::StageMaterial;

        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];

        // Build a 1.6 m prop composed of 512 disconnected triangles (16x16 grid with 0.0005 m
        // seam gaps > 1e-4 weld tolerance): QEM edge-collapse passes 1..3 cannot bridge the
        // gaps so Pass 3 marks stalled[0] = true, whereas Pass 4 sloppy grid clustering bridges
        // them cleanly while preserving AABB and surface area.
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        let cells = 16usize;
        let step = 0.10f32;
        let gap = 0.0005f32;
        for y in 0..cells {
            for x in 0..cells {
                let x0 = x as f32 * step + gap;
                let y0 = y as f32 * step + gap;
                let x1 = (x + 1) as f32 * step - gap;
                let y1 = (y + 1) as f32 * step - gap;
                let b0 = positions.len() as u32;
                positions.extend_from_slice(&[[x0, y0, 0.0], [x1, y0, 0.0], [x1, y1, 0.0]]);
                normals.extend_from_slice(&[[0.0, 0.0, 1.0]; 3]);
                uvs.extend_from_slice(&[[0.0, 0.0]; 3]);
                indices.extend_from_slice(&[b0, b0 + 1, b0 + 2]);
                let b1 = positions.len() as u32;
                positions.extend_from_slice(&[[x0, y0, 0.0005], [x1, y1, 0.0005], [x0, y1, 0.0005]]);
                normals.extend_from_slice(&[[0.0, 0.0, 1.0]; 3]);
                uvs.extend_from_slice(&[[0.0, 0.0]; 3]);
                indices.extend_from_slice(&[b1, b1 + 1, b1 + 2]);
            }
        }
        let prop = StageMesh {
            id: 0,
            name: "DisjointProp".to_string(),
            positions,
            normals,
            uvs,
            indices,
            material_index: Some(0),
            has_skin_or_morph: false,
            ..Default::default()
        };
        assert_eq!(prop.tri_count(), 512);

        // 600 instances = 307,200 tris > WEB_STAGE_MAX_TRIS (250,000)
        let mut nodes = Vec::with_capacity(600);
        let mut root_nodes = Vec::with_capacity(600);
        for i in 0..600 {
            let mut m = identity;
            m[12] = (i % 30) as f32 * 2.0;
            m[14] = (i / 30) as f32 * 2.0;
            root_nodes.push(i);
            nodes.push(StageNode {
                name: format!("Prop_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }

        let scene = StageScene {
            name: "Pass4StallTest".to_string(),
            root_nodes,
            nodes,
            meshes: vec![prop],
            materials: vec![StageMaterial {
                name: "PropMat".to_string(),
                ..Default::default()
            }],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let cfg = JobConfig {
            fit_web_budget: true,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "pass4_stall.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        assert!(
            out.after_tris < out.before_tris,
            "Expected Pass 4 sloppy fallback to run after Pass 3 stalled; tris stayed at {}",
            out.after_tris
        );
        assert!(
            out.after_tris <= WEB_STAGE_MAX_TRIS,
            "Expected Pass 4 sloppy fallback to converge <= {WEB_STAGE_MAX_TRIS}, got {}",
            out.after_tris
        );
    }

    #[test]
    fn post_merge_absolute_qem_respects_per_mesh_world_scale() {
        // 1) Millimeter-authored curved dome (local 1000 x 1000 x 100, node world_scale = 0.001 -> 1.0 m physical).
        // Under a 0.02 m physical absolute error cap, local error must be 0.02 / 0.001 = 20.0 local units,
        // allowing clean simplification instead of stalling at 0.02 local (20 microns).
        let make_dome = |scale_local: f32, height_local: f32| {
            let nx = 24usize;
            let nz = 24usize;
            let mut positions = Vec::new();
            let mut normals = Vec::new();
            let mut uvs = Vec::new();
            let mut indices = Vec::new();
            for z in 0..=nz {
                for x in 0..=nx {
                    let fx = (x as f32 / nx as f32 - 0.5) * 2.0;
                    let fz = (z as f32 / nz as f32 - 0.5) * 2.0;
                    let r2 = (fx * fx + fz * fz).min(1.0);
                    let fy = (1.0 - r2) * height_local;
                    positions.push([fx * 0.5 * scale_local, fy, fz * 0.5 * scale_local]);
                    normals.push([0.0, 1.0, 0.0]);
                    uvs.push([0.0, 0.0]);
                }
            }
            let stride = (nx + 1) as u32;
            for z in 0..nz {
                for x in 0..nx {
                    let a = z as u32 * stride + x as u32;
                    let b = a + 1;
                    let c = a + stride;
                    let d = c + 1;
                    indices.extend_from_slice(&[a, c, b, b, c, d]);
                }
            }
            StageMesh {
                id: 0,
                name: "ScaledDome".to_string(),
                positions,
                normals,
                uvs,
                indices,
                material_index: None,
                has_skin_or_morph: false,
                ..Default::default()
            }
        };
        let make_scale = |s: f32| [
            s, 0.0, 0.0, 0.0,
            0.0, s, 0.0, 0.0,
            0.0, 0.0, s, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];

        let mm_mesh = make_dome(1000.0, 100.0);
        let orig_tris = mm_mesh.tri_count();
        let mut mm_scene = StageScene {
            name: "MmPostMerge".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "MmDomeNode".to_string(),
                matrix: make_scale(0.001),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![mm_mesh],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut mm_res = vec![MeshOptResultItem {
            index: 0,
            name: "ScaledDome".to_string(),
            before_tris: orig_tris,
            after_tris: orig_tris,
            actual_error: 0.0,
            skipped: true,
            reason: "merged".to_string(),
        }];
        let changed = run_post_merge_absolute_qem_pass(
            &mut mm_scene,
            &mut mm_res,
            &HashSet::new(),
            &[false],
            &[1],
            orig_tris / 2,
            1.0,
            &CancelToken::new(),
        )
        .unwrap();
        assert!(
            changed && mm_scene.meshes[0].tri_count() < orig_tris * 3 / 4,
            "Millimeter-scaled dome (world_scale=0.001) stalled in post-merge QEM: tris {} -> {}",
            orig_tris,
            mm_scene.meshes[0].tri_count()
        );

        // 2) Unit [0..1] curved dome placed at world_scale = 50.0 (50 m wide, 5 m tall):
        // 0.02 m physical cap = 0.0004 local units; world error must stay <= 0.03 m.
        let big_mesh = make_dome(1.0, 0.10);
        let mut big_scene = StageScene {
            name: "BigPostMerge".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "BigDomeNode".to_string(),
                matrix: make_scale(50.0),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![big_mesh],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut big_res = vec![MeshOptResultItem {
            index: 0,
            name: "ScaledDome".to_string(),
            before_tris: orig_tris,
            after_tris: orig_tris,
            actual_error: 0.0,
            skipped: true,
            reason: "merged".to_string(),
        }];
        let _ = run_post_merge_absolute_qem_pass(
            &mut big_scene,
            &mut big_res,
            &HashSet::new(),
            &[false],
            &[1],
            orig_tris / 3,
            1.0,
            &CancelToken::new(),
        )
        .unwrap();
        let world_err_m = big_res[0].actual_error * 50.0;
        assert!(
            world_err_m <= 0.03,
            "Scaled unmerged mesh (world_scale=50) exceeded 0.02 m physical cap: local err={} -> world err={} m",
            big_res[0].actual_error,
            world_err_m
        );
    }

    #[test]
    fn structural_chair_frame_survives_web_budget_and_prunes_micro_hardware() {
        use crate::types::StageMaterial;

        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];

        // Helper: appends a closed cylindrical tube along axis `axis` ('x', 'y', or 'z')
        let append_tube = |pos: &mut Vec<[f32; 3]>,
                           nrm: &mut Vec<[f32; 3]>,
                           uv: &mut Vec<[f32; 2]>,
                           idx: &mut Vec<u32>,
                           center: [f32; 3],
                           radius: f32,
                           length: f32,
                           axis: char,
                           segs: usize,
                           rings: usize| {
            let base = pos.len() as u32;
            for r in 0..=rings {
                let t = (r as f32 / rings as f32 - 0.5) * length;
                for s in 0..segs {
                    let a = (s as f32 / segs as f32) * std::f32::consts::TAU;
                    let (ca, sa) = (a.cos(), a.sin());
                    let (p, n) = match axis {
                        'y' => ([center[0] + radius * ca, center[1] + t, center[2] + radius * sa], [ca, 0.0, sa]),
                        'x' => ([center[0] + t, center[1] + radius * ca, center[2] + radius * sa], [0.0, ca, sa]),
                        _ => ([center[0] + radius * ca, center[1] + radius * sa, center[2] + t], [ca, sa, 0.0]),
                    };
                    pos.push(p);
                    nrm.push(n);
                    uv.push([0.0, 0.0]);
                }
            }
            for r in 0..rings {
                for s in 0..segs {
                    let ns = (s + 1) % segs;
                    let a = base + (r * segs + s) as u32;
                    let b = base + (r * segs + ns) as u32;
                    let c = base + ((r + 1) * segs + s) as u32;
                    let d = base + ((r + 1) * segs + ns) as u32;
                    idx.extend_from_slice(&[a, b, c, b, d, c]);
                }
            }
        };

        // Build a 12-bar tubular Tiffany-like chair frame (0.45 x 0.92 x 0.44 m, ~0.60 m², 12 bars x 128 tris = 1,536 tris)
        let (mut fp, mut fnrm, mut fuv, mut fi) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        // 4 legs (height 0.46 m) + 2 backrest uprights (height 0.48 m)
        for &(x, z) in &[(-0.20, -0.20), (0.20, -0.20), (-0.20, 0.20), (0.20, 0.20)] {
            append_tube(&mut fp, &mut fnrm, &mut fuv, &mut fi, [x, 0.23, z], 0.017, 0.46, 'y', 16, 4);
        }
        for &x in &[-0.20, 0.20] {
            append_tube(&mut fp, &mut fnrm, &mut fuv, &mut fi, [x, 0.68, -0.20], 0.017, 0.48, 'y', 16, 4);
        }
        // 3 backrest horizontal crossbars + 1 front seat rail + 2 side rails (6 horizontal bars)
        for &y in &[0.72, 0.82, 0.90] {
            append_tube(&mut fp, &mut fnrm, &mut fuv, &mut fi, [0.0, y, -0.20], 0.015, 0.36, 'x', 16, 4);
        }
        append_tube(&mut fp, &mut fnrm, &mut fuv, &mut fi, [0.0, 0.43, 0.20], 0.016, 0.36, 'x', 16, 4);
        for &x in &[-0.20, 0.20] {
            append_tube(&mut fp, &mut fnrm, &mut fuv, &mut fi, [x, 0.43, 0.0], 0.016, 0.36, 'z', 16, 4);
        }

        let orig_frame_area = compute_surface_area(&fp, &fi);
        let (tot_c, struct_c) = count_structural_components(&fp, &fi, 1.0, 6, 0.01);
        assert_eq!(tot_c, 12, "Expected 12 disconnected bars");
        assert_eq!(struct_c, 12, "All 12 bars should be classified as structural");

        let chair_frame = StageMesh {
            id: 0,
            name: "TiffanyFrame".to_string(),
            positions: fp,
            normals: fnrm,
            uvs: fuv,
            indices: fi,
            material_index: Some(0),
            has_skin_or_morph: false,
            ..Default::default()
        };

        // Tiny sub-2cm plastic floor foot-caps (4 caps x 32 tris = 128 tris, area ~0.006 m² < 0.025 m²)
        let (mut cp, mut cn, mut cu, mut ci) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for &(x, z) in &[(-0.20, -0.20), (0.20, -0.20), (-0.20, 0.20), (0.20, 0.20)] {
            append_tube(&mut cp, &mut cn, &mut cu, &mut ci, [x, 0.007, z], 0.012, 0.014, 'y', 8, 2);
        }
        let foot_caps = StageMesh {
            id: 1,
            name: "FootCaps".to_string(),
            positions: cp,
            normals: cn,
            uvs: cu,
            indices: ci,
            material_index: Some(1),
            has_skin_or_morph: false,
            ..Default::default()
        };

        // 2,400 Tiffany chairs -> 3,993,600 expanded tris (floor alone = 2,400 * 96 = 230,400 + overhead)
        // Use 2,800 chairs so irreducible structural floor = 2,800 * 96 = 268,800 > 250k!
        let n_chairs = 2800usize;
        let mut nodes = Vec::with_capacity(n_chairs * 2);
        let mut root_nodes = Vec::with_capacity(n_chairs * 2);
        for i in 0..n_chairs {
            let mut m = identity;
            m[12] = (i % 70) as f32 * 0.7;
            m[14] = (i / 70) as f32 * 0.8;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("ChairFrame_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("FootCap_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }

        let scene = StageScene {
            name: "TiffanyFrameTest".to_string(),
            root_nodes,
            nodes,
            meshes: vec![chair_frame, foot_caps],
            materials: vec![
                StageMaterial { name: "FrameMat".to_string(), ..Default::default() },
                StageMaterial { name: "CapMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let cfg = JobConfig {
            fit_web_budget: true,
            simplify_engine: SimplifyEngine::Legacy,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "tiffany_frames.glb",
            12 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        assert!(
            out.after_tris <= WEB_STAGE_STAMPED_SAFE_TRIS,
            "Expected stadium chairs to fit within stamped safe ceiling <= {WEB_STAGE_STAMPED_SAFE_TRIS}, got {}",
            out.after_tris
        );

        let dir = std::env::temp_dir().join(format!(
            "mesh_opt_tiffany_frame_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let out_glb = dir.join("tiffany_out.glb");
        fs::write(&out_glb, &out.glb_bytes).unwrap();
        let decoded = load_stage_scene(&out_glb, 512 * 1024 * 1024, &CancelToken::new()).unwrap();
        let _ = fs::remove_dir_all(&dir);

        let mut frame_tris = 0usize;
        let mut frame_area = 0.0f64;
        let mut cap_tris = 0usize;
        for m in &decoded.meshes {
            let mat = m
                .material_index
                .and_then(|i| decoded.materials.get(i))
                .map(|mt| mt.name.as_str())
                .unwrap_or("");
            if mat == "FrameMat" {
                frame_tris += m.tri_count();
                frame_area += compute_surface_area(&m.positions, &m.indices);
            } else if mat == "CapMat" {
                cap_tris += m.tri_count();
            }
        }
        let tris_per_chair = frame_tris / n_chairs;
        let area_ratio = frame_area / (orig_frame_area * n_chairs as f64);
        assert_eq!(cap_tris, 0, "Invisible sub-2cm foot caps should be pruned under extreme stadium budget");
        assert!(
            tris_per_chair >= 96,
            "Tiffany chair frame starved below 12*8=96 structural floor: {tris_per_chair} tris/chair"
        );
        assert!(
            area_ratio >= 0.70,
            "Tiffany chair frame lost too much surface area (cumulative erosion / sloppy): {:.1}%",
            area_ratio * 100.0
        );
    }

    #[test]
    fn review_s1_001_shared_accessor_unreferenced_vertices_do_not_stall_simplification() {
        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        // 0.5 m x 0.5 m grid (512 tris) sharing a 20 m POSITION accessor with sibling primitives
        let mut mesh = make_grid_mesh(0, "SharedPrim", 16, 0.5);
        mesh.positions.push([20.0, 0.0, 0.0]);
        mesh.normals.push([0.0, 1.0, 0.0]);
        mesh.uvs.push([0.0, 0.0]);
        mesh.positions.push([0.0, 20.0, 0.0]);
        mesh.normals.push([0.0, 1.0, 0.0]);
        mesh.uvs.push([0.0, 0.0]);

        let scene = StageScene {
            name: "SharedAccessor".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "PrimNode".to_string(),
                matrix: identity,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![mesh],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let cfg = JobConfig {
            ratio: 0.4,
            target_error: 0.03,
            fit_web_budget: true,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "shared_accessor.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(
            out.after_tris < out.before_tris,
            "Shared-accessor unreferenced vertices stalled simplification at {} tris",
            out.after_tris
        );
    }

    #[test]
    fn review_s1_002_prunes_floor_bound_micro_hardware_when_headroom_is_zero() {
        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        // Closed 48-tri sub-2cm cube (0.015 m side, area = 6 * 0.015^2 = 0.00135 m^2 < 0.025 m^2,
        // watertight with 0 border edges so Pass 1 simplifies cleanly 48 -> 12 tris = floor,
        // leaving cur_headroom == 0 while total tris > 250k).
        let make_subdivided_cube = |id: usize, name: &str, half: f32| {
            let mut positions = Vec::new();
            let mut normals = Vec::new();
            let mut uvs = Vec::new();
            let mut indices = Vec::new();
            let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
                ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
                ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
                ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
                ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
                ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
                ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
            ];
            for (n, u, v) in faces {
                let base = positions.len() as u32;
                for iy in 0..=2 {
                    let fv = (iy as f32 - 1.0) * half;
                    for ix in 0..=2 {
                        let fu = (ix as f32 - 1.0) * half;
                        positions.push([
                            n[0] * half + u[0] * fu + v[0] * fv,
                            n[1] * half + u[1] * fu + v[1] * fv,
                            n[2] * half + u[2] * fu + v[2] * fv,
                        ]);
                        normals.push(n);
                        uvs.push([ix as f32 * 0.5, iy as f32 * 0.5]);
                    }
                }
                for iy in 0..2u32 {
                    for ix in 0..2u32 {
                        let a = base + iy * 3 + ix;
                        let b = a + 1;
                        let c = a + 3;
                        let d = c + 1;
                        indices.extend_from_slice(&[a, b, d, a, d, c]);
                    }
                }
            }
            StageMesh {
                id,
                name: name.to_string(),
                positions,
                normals,
                uvs,
                indices,
                material_index: None,
                has_skin_or_morph: false,
                ..Default::default()
            }
        };
        let cap48 = make_subdivided_cube(0, "TinyCap", 0.0075);
        assert_eq!(cap48.tri_count(), 48);

        // Locked hero mesh: 36x35 grid -> 2,520 tris x 99 instances = 249,480 tris (<= 250k alone,
        // total nodes = 99 + 120 = 219 <= 250 so no merge, and 249,480 + 120*12 = 250,920 > 250k).
        let hero = make_grid_mesh(1, "LockedHero", 36, 10.0); // 2,592 tris x 96 = 248,832
        let hero_tris = hero.tri_count();
        let n_hero = 96usize;
        let n_caps = 120usize;
        assert!(hero_tris * n_hero <= WEB_STAGE_MAX_TRIS);
        assert!(hero_tris * n_hero + 12 * n_caps > WEB_STAGE_MAX_TRIS);

        let mut nodes = Vec::with_capacity(n_hero + n_caps);
        let mut root_nodes = Vec::with_capacity(n_hero + n_caps);
        for i in 0..n_caps {
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Cap_{i}"),
                matrix: identity,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        for i in 0..n_hero {
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Hero_{i}"),
                matrix: identity,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }

        let scene = StageScene {
            name: "ZeroHeadroomPrune".to_string(),
            root_nodes,
            nodes,
            meshes: vec![cap48, hero],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut locked = HashSet::new();
        locked.insert(1usize);
        let cfg = JobConfig {
            ratio: 0.25,
            target_error: 0.05,
            fit_web_budget: true,
            simplify_engine: SimplifyEngine::Legacy,
            locked_meshes: locked,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "zero_headroom_prune.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(
            out.after_tris <= WEB_STAGE_MAX_TRIS,
            "Micro-hardware at floor must still be pruned when cur_headroom == 0; got {} tris",
            out.after_tris
        );
        assert!(out.web_ready, "Expected web_ready after pruning micro-hardware");
        assert_eq!(out.mesh_results[0].reason, "pruned_micro_hardware");
    }

    #[test]
    fn review_s1_003_pass2_enforces_structural_frame_guard_monotonically() {
        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        // Grid whose current surface area is already 67% of orig_ref (inside [0.62, 0.70)):
        // Pass 2 (!heaviest_first) with bounds_guard=(0.68, 0.62) must NOT simplify a structural frame
        // below its (0.80, 0.70) invariant.
        let frame = make_grid_mesh(0, "StructFrame", 16, 1.0); // 512 tris, area = 1.0
        let cur_ext = compute_indexed_aabb_extents(&frame.positions, &frame.indices);
        let cur_area = compute_surface_area(&frame.positions, &frame.indices);
        let orig_refs = vec![(cur_ext, cur_area / 0.67)]; // current is 67% of original (< 70%, >= 62%)

        let mut scene = StageScene {
            name: "StructPass2".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "FrameNode".to_string(),
                matrix: identity,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![frame],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut results = vec![MeshOptResultItem {
            index: 0,
            name: "StructFrame".to_string(),
            before_tris: 512,
            after_tris: 512,
            actual_error: 0.0,
            skipped: false,
            reason: "simplified".to_string(),
        }];
        let mut stalled = vec![false];
        let changed = run_local_qem_convergence_pass(
            &mut scene,
            &mut results,
            &HashSet::new(),
            &[false],
            &[1000],
            &[1.0],
            &[1.0],
            &orig_refs,
            &[true], // structural_frame_flags = true
            &[96],
            &mut stalled,
            235_000,
            0.06,
            0.035,
            SIMPLIFY_PERMISSIVE | SIMPLIFY_LOCK_BORDER,
            (0.68, 0.62),
            false,
            &CancelToken::new(),
        )
        .unwrap();
        assert!(
            !changed,
            "Pass 2 must enforce structural-frame (0.80, 0.70) guard instead of eroding at (0.68, 0.62)"
        );
    }

    #[test]
    fn review_f_s2_01_auto_fallback_preserves_texture_resolution_when_vram_within_cap() {
        use crate::types::{fnv1a_64, StageMaterial, TexturePayload};
        use image::{ImageBuffer, ImageFormat, Rgba};
        use std::io::Cursor;

        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        // Locked 760x760 grid (~579k verts -> ~32.5 MB raw Pure glTF 2.0 > 30 MB even after 1024px retry,
        // while Meshopt+WebP compresses cleanly to < 8 MB)
        let mut big = make_grid_mesh(0, "BigLockedMesh", 760, 20.0);
        big.material_index = Some(0);

        // 2048x2048 opaque gradient texture (VRAM ~22 MiB <= 128 MiB)
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(2048, 2048, |x, y| {
            let r = ((x.wrapping_mul(37) ^ y.wrapping_mul(17)) & 0xff) as u8;
            let g = ((x.wrapping_mul(13) ^ y.wrapping_mul(53)) & 0xff) as u8;
            let b = ((x.wrapping_add(y)) & 0xff) as u8;
            Rgba([r, g, b, 255])
        });
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();
        let tex = TexturePayload {
            name: "StageBackdrop".to_string(),
            mime_type: "image/png".to_string(),
            width: 2048,
            height: 2048,
            raw_bytes: png_bytes.clone(),
            content_hash: fnv1a_64(&png_bytes),
            is_linear_data: false,
        };

        let scene = StageScene {
            name: "AutoFallbackTexPreserve".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "BigNode".to_string(),
                matrix: identity,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![big],
            materials: vec![StageMaterial {
                name: "BackdropMat".to_string(),
                base_color_texture: Some(crate::types::TextureSlotInfo::new(0)),
                ..Default::default()
            }],
            textures: vec![tex],
            has_animations: false,
            warnings: vec![],
        };

        let mut locked = HashSet::new();
        locked.insert(0usize);
        let cfg = JobConfig {
            ratio: 1.0,
            max_tex_size: 2048,
            webp_quality: 0.80,
            fit_web_budget: true,
            export_compat: ExportCompatMode::Auto,
            locked_meshes: locked,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "auto_fallback_tex.glb",
            32 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        assert!(out.used_meshopt, "Auto mode > 30 MB must switch to Meshopt");
        assert!(
            (out.glb_bytes.len() as u64) <= WEB_STAGE_MAX_BYTES,
            "Meshopt+WebP output should fit <= 30 MB, got {} bytes",
            out.glb_bytes.len()
        );
        // Inspect the embedded alphaMeshOptimizer stamp maxTexDim (synced from scene.textures)
        let json_len = u32::from_le_bytes(out.glb_bytes[12..16].try_into().unwrap()) as usize;
        let gltf: serde_json::Value =
            serde_json::from_slice(&out.glb_bytes[20..20 + json_len]).unwrap();
        let stamped_dim = gltf["asset"]["extras"]["alphaMeshOptimizer"]["maxTexDim"]
            .as_u64()
            .unwrap();
        assert_eq!(
            stamped_dim, 2048,
            "Auto->Meshopt fallback degraded texture to {stamped_dim}px despite VRAM <= 128 MiB"
        );
    }

    #[test]
    fn phase2_preserve_instances_keeps_repeated_groups_merges_singletons_prunes_orphans_and_stamps_schema2() {
        use crate::types::StageMaterial;

        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        let mirrored = [
            -1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        let non_affine = [
            1.0, 0.0, 0.0, 0.01,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];

        let make_grid = |id: usize, name: &str, segs: usize, size: f32, mat: usize| -> StageMesh {
            let mut positions = Vec::new();
            let mut normals = Vec::new();
            let mut uvs = Vec::new();
            let mut indices = Vec::new();
            for z in 0..=segs {
                for x in 0..=segs {
                    let fx = x as f32 / segs as f32;
                    let fz = z as f32 / segs as f32;
                    positions.push([fx * size, (fx * std::f32::consts::PI).sin() * 0.4 * size, fz * size]);
                    normals.push([0.0, 1.0, 0.0]);
                    uvs.push([fx, fz]);
                }
            }
            let s = (segs + 1) as u32;
            for z in 0..segs {
                for x in 0..segs {
                    let a = z as u32 * s + x as u32;
                    let b = a + 1;
                    let c = a + s;
                    let d = c + 1;
                    indices.extend_from_slice(&[a, c, b, b, c, d]);
                }
            }
            StageMesh {
                id,
                name: name.to_string(),
                positions,
                normals,
                uvs,
                indices,
                material_index: Some(mat),
                has_skin_or_morph: false,
                ..Default::default()
            }
        };

        // Mesh 0: repeated chair (8x8 grid = 128 tris) -> 10 positive + 4 mirrored + 1 animated + 1 non-affine
        let chair = make_grid(0, "ChairProto", 8, 0.5, 0);
        // Mesh 1 & 2: two singleton static walls sharing Material 1 -> must merge into 1 chunk
        let wall_a = make_grid(1, "WallA", 6, 4.0, 1);
        let wall_b = make_grid(2, "WallB", 6, 4.0, 1);
        // Mesh 3: LED display surface -> excluded from instancing & merge, stays locked
        let led = make_grid(3, "LED_MAIN_SCREEN", 4, 8.0, 2);
        // Mesh 4: orphan unreferenced mesh -> must be pruned cleanly
        let orphan = make_grid(4, "UnusedOrphan", 6, 2.0, 1);

        let mut nodes = Vec::new();
        let mut root_nodes = Vec::new();
        for i in 0..10 {
            let mut m = identity;
            m[12] = i as f32 * 1.0;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("ChairPos_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        for i in 0..4 {
            let mut m = mirrored;
            m[12] = i as f32 * 1.0;
            m[14] = 3.0;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("ChairMir_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "ChairAnim".to_string(),
            matrix: identity,
            mesh_index: Some(0),
            children: vec![],
            is_animated: true,
            gpu_instances: vec![],
        });
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "ChairNonAffine".to_string(),
            matrix: non_affine,
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "WallNodeA".to_string(),
            matrix: identity,
            mesh_index: Some(1),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        let mut wall_b_mat = identity;
        wall_b_mat[12] = 6.0;
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "WallNodeB".to_string(),
            matrix: wall_b_mat,
            mesh_index: Some(2),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        root_nodes.push(nodes.len());
        nodes.push(StageNode {
            name: "LED_MAIN_SCREEN".to_string(),
            matrix: identity,
            mesh_index: Some(3),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });

        let scene = StageScene {
            name: "Phase2Instancing".to_string(),
            root_nodes,
            nodes,
            meshes: vec![chair, wall_a, wall_b, led, orphan],
            materials: vec![
                StageMaterial { name: "ChairMat".to_string(), ..Default::default() },
                StageMaterial { name: "WallMat".to_string(), ..Default::default() },
                StageMaterial { name: "LedMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: true,
            warnings: vec![],
        };

        let cfg = JobConfig {
            ratio: 0.5,
            target_error: 0.02,
            fit_web_budget: true,
            preserve_instances: true,
            instance_min_count: 3,
            ..Default::default()
        };
        let out = optimize_loaded_scene(
            scene,
            "phase2_instancing.glb",
            512 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        assert!(out.preserved_instances);
        assert!(out.web_ready, "Expected web_ready, blocking: {:?}", out.web_blocking_reasons);
        assert!(!out.used_meshopt, "Small Pure glTF 2.0 instanced GLB should stay universal");
        // 2 instanced groups: 10 positive chairs + 4 mirrored chairs = 14 total instances
        assert_eq!(out.instanced_groups, 2, "Expected 2 instanced groups (pos + mirrored)");
        assert_eq!(out.total_instances, 14, "Expected 14 batched instances (10 pos + 4 mir)");
        assert_eq!(out.instance_vram_bytes, 14 * 64);
        // Draw calls: 2 instanced groups + 1 anim chair + 1 non-affine chair + 1 merged wall + 1 LED = 6
        assert_eq!(out.draw_calls, 6, "Expected 6 draw calls");

        let json_len = u32::from_le_bytes(out.glb_bytes[12..16].try_into().unwrap()) as usize;
        let gltf: serde_json::Value =
            serde_json::from_slice(&out.glb_bytes[20..20 + json_len]).unwrap();
        // Orphan pruned + WallA/WallB merged => exactly 3 unique glTF meshes (ChairProto, LED, Merged_WallMat)
        assert_eq!(
            gltf["meshes"].as_array().unwrap().len(),
            3,
            "Expected 3 unique glTF meshes (chair proto + LED + merged wall, orphan pruned)"
        );
        assert!(gltf.get("extensionsRequired").is_none());
        let stamp = &gltf["asset"]["extras"]["alphaMeshOptimizer"];
        assert_eq!(stamp["schema"].as_u64(), Some(2));
        assert_eq!(stamp["preserveInstances"].as_bool(), Some(true));
        assert_eq!(stamp["instancedGroups"].as_u64(), Some(2));
        assert_eq!(stamp["totalInstances"].as_u64(), Some(14));
        assert_eq!(stamp["drawCalls"].as_u64(), Some(6));
        assert_eq!(stamp["uniqueTris"].as_u64(), Some(out.unique_tris as u64));
        assert_eq!(stamp["renderedTris"].as_u64(), Some(out.after_tris as u64));
    }

    #[test]
    fn review_f04_orphan_only_prune_syncs_mesh_results_and_standalone_does_not_merge_singletons() {
        use crate::types::StageMaterial;

        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        let make_box = |id: usize, name: &str, mat: usize| -> StageMesh {
            StageMesh {
                id,
                name: name.to_string(),
                positions: vec![
                    [0.0, 0.0, 0.0],
                    [1.0, 0.0, 0.0],
                    [1.0, 1.0, 0.0],
                    [0.0, 1.0, 0.0],
                ],
                normals: vec![[0.0, 0.0, 1.0]; 4],
                uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                indices: vec![0, 1, 2, 0, 2, 3],
                material_index: Some(mat),
                has_skin_or_morph: false,
                ..Default::default()
            }
        };

        // Case A: orphan-only pruning with fit_web_budget=true & preserve_instances=true (zero singleton merges)
        let mut nodes_a = Vec::new();
        let mut roots_a = Vec::new();
        for i in 0..6 {
            let mut m = identity;
            m[12] = i as f32 * 2.0;
            roots_a.push(nodes_a.len());
            nodes_a.push(StageNode {
                name: format!("Chair_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        let scene_a = StageScene {
            name: "OrphanOnly".to_string(),
            root_nodes: roots_a,
            nodes: nodes_a,
            meshes: vec![make_box(0, "ChairProto", 0), make_box(1, "UnusedOrphan", 0)],
            materials: vec![StageMaterial { name: "ChairMat".to_string(), ..Default::default() }],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let out_a = optimize_loaded_scene(
            scene_a,
            "orphan_only.glb",
            64 * 1024,
            &HashSet::new(),
            &JobConfig {
                fit_web_budget: true,
                preserve_instances: true,
                instance_min_count: 3,
                ..Default::default()
            },
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_a.mesh_results.len(), 1, "mesh_results must drop pruned orphan mesh");
        assert_eq!(out_a.mesh_results[0].index, 0);
        assert_eq!(out_a.mesh_results[0].name, "ChairProto");

        // Case B: standalone preserve_instances=true (fit_web_budget=false, merge_static=false)
        // must prune orphans without unexpectedly merging singleton static walls
        let mut nodes_b = Vec::new();
        let mut roots_b = Vec::new();
        for i in 0..6 {
            let mut m = identity;
            m[12] = i as f32 * 2.0;
            roots_b.push(nodes_b.len());
            nodes_b.push(StageNode {
                name: format!("Chair_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        roots_b.push(nodes_b.len());
        nodes_b.push(StageNode {
            name: "WallNodeA".to_string(),
            matrix: identity,
            mesh_index: Some(1),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        let mut wb = identity;
        wb[12] = 5.0;
        roots_b.push(nodes_b.len());
        nodes_b.push(StageNode {
            name: "WallNodeB".to_string(),
            matrix: wb,
            mesh_index: Some(2),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        let scene_b = StageScene {
            name: "StandalonePreserve".to_string(),
            root_nodes: roots_b,
            nodes: nodes_b,
            meshes: vec![
                make_box(0, "ChairProto", 0),
                make_box(1, "WallA", 1),
                make_box(2, "WallB", 1),
                make_box(3, "UnusedOrphan", 1),
            ],
            materials: vec![
                StageMaterial { name: "ChairMat".to_string(), ..Default::default() },
                StageMaterial { name: "WallMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let out_b = optimize_loaded_scene(
            scene_b,
            "standalone.glb",
            64 * 1024,
            &HashSet::new(),
            &JobConfig {
                fit_web_budget: false,
                merge_static_by_material: false,
                preserve_instances: true,
                instance_min_count: 3,
                ..Default::default()
            },
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        let jl = u32::from_le_bytes(out_b.glb_bytes[12..16].try_into().unwrap()) as usize;
        let gltf: serde_json::Value = serde_json::from_slice(&out_b.glb_bytes[20..20 + jl]).unwrap();
        assert_eq!(
            gltf["meshes"].as_array().unwrap().len(),
            3,
            "Standalone --preserve-instances must prune orphan but NOT merge WallA+WallB"
        );
        assert_eq!(out_b.mesh_results.len(), 3);
        assert_eq!(
            out_b.mesh_results.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn full_pbr_roundtrip_preserves_slots_tangents_linear_maps_prunes_orphans_and_decodes_meshopt() {
        use crate::meshopt_facade::decode_gltf_buffer;
        use image::{ImageBuffer, ImageFormat, Rgba};
        use serde_json::{json, Value};
        use std::io::Cursor;

        let make_png = |rgba_fn: &dyn Fn(u32, u32) -> [u8; 4]| -> Vec<u8> {
            let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
                ImageBuffer::from_fn(16, 16, |x, y| Rgba(rgba_fn(x, y)));
            let mut buf = Vec::new();
            img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
                .unwrap();
            buf
        };

        // 0: baseColor (sRGB), 1: normal (linear), 2: packed ORM (linear), 3: emissive (sRGB), 4: ORPHAN
        let img_base = make_png(&|x, y| [(x * 15) as u8, (y * 15) as u8, 200, 255]);
        let img_normal = make_png(&|x, _y| [128u8.saturating_add((x * 4) as u8), 120, 245, 255]);
        let img_orm = make_png(&|x, y| [180, (80 + x * 6) as u8, (40 + y * 8) as u8, 255]);
        let img_emissive = make_png(&|x, _| [220, (x * 12) as u8, 30, 255]);
        let img_orphan = make_png(&|_, _| [10, 20, 30, 255]);

        // 12x12 curved grid (288 tris) with POSITION, NORMAL, TEXCOORD_0, TEXCOORD_1, TANGENT (mixed +-1 w)
        let segs = 12usize;
        let v_side = segs + 1;
        let v_count = v_side * v_side;
        let mut pos_bytes = Vec::with_capacity(v_count * 12);
        let mut nrm_bytes = Vec::with_capacity(v_count * 12);
        let mut uv0_bytes = Vec::with_capacity(v_count * 8);
        let mut uv1_bytes = Vec::with_capacity(v_count * 8);
        let mut tan_bytes = Vec::with_capacity(v_count * 16);
        for iy in 0..=segs {
            for ix in 0..=segs {
                let u = ix as f32 / segs as f32;
                let v = iy as f32 / segs as f32;
                let x = u * 4.0;
                let y = v * 4.0;
                let z = (u * std::f32::consts::PI).sin() * 0.4;
                for f in [x, y, z] {
                    pos_bytes.extend_from_slice(&f.to_le_bytes());
                }
                for f in [0.0f32, 0.0, 1.0] {
                    nrm_bytes.extend_from_slice(&f.to_le_bytes());
                }
                for f in [u, v] {
                    uv0_bytes.extend_from_slice(&f.to_le_bytes());
                }
                for f in [u * 0.5 + 0.25, v * 0.5 + 0.25] {
                    uv1_bytes.extend_from_slice(&f.to_le_bytes());
                }
                let w = if ix < segs / 2 { 1.0f32 } else { -1.0f32 };
                for f in [1.0f32, 0.0, 0.0, w] {
                    tan_bytes.extend_from_slice(&f.to_le_bytes());
                }
            }
        }
        let mut idx_bytes = Vec::new();
        for iy in 0..segs as u16 {
            for ix in 0..segs as u16 {
                let a = iy * v_side as u16 + ix;
                let b = a + 1;
                let c = a + v_side as u16;
                let d = c + 1;
                for i in [a, b, d, a, d, c] {
                    idx_bytes.extend_from_slice(&i.to_le_bytes());
                }
            }
        }

        let mut bin = Vec::new();
        let mut bvs = Vec::new();
        let mut push_bv = |bytes: &[u8]| -> usize {
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let off = bin.len();
            bin.extend_from_slice(bytes);
            let idx = bvs.len();
            bvs.push(json!({ "buffer": 0, "byteOffset": off, "byteLength": bytes.len() }));
            idx
        };

        let bv_pos = push_bv(&pos_bytes);
        let bv_nrm = push_bv(&nrm_bytes);
        let bv_uv0 = push_bv(&uv0_bytes);
        let bv_uv1 = push_bv(&uv1_bytes);
        let bv_tan = push_bv(&tan_bytes);
        let bv_idx = push_bv(&idx_bytes);
        let bv_img0 = push_bv(&img_base);
        let bv_img1 = push_bv(&img_normal);
        let bv_img2 = push_bv(&img_orm);
        let bv_img3 = push_bv(&img_emissive);
        let bv_img4 = push_bv(&img_orphan);

        let gltf_json = json!({
            "asset": { "version": "2.0" },
            "extensionsUsed": ["KHR_texture_transform"],
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "name": "PbrPanel", "mesh": 0 }],
            "meshes": [{
                "name": "PbrPanel",
                "primitives": [{
                    "attributes": {
                        "POSITION": 0,
                        "NORMAL": 1,
                        "TEXCOORD_0": 2,
                        "TEXCOORD_1": 3,
                        "TANGENT": 4
                    },
                    "indices": 5,
                    "material": 0
                }]
            }],
            "samplers": [
                { "magFilter": 9728, "minFilter": 9987, "wrapS": 33071, "wrapT": 33648 }
            ],
            "images": [
                { "bufferView": bv_img0, "mimeType": "image/png" },
                { "bufferView": bv_img1, "mimeType": "image/png" },
                { "bufferView": bv_img2, "mimeType": "image/png" },
                { "bufferView": bv_img3, "mimeType": "image/png" },
                { "bufferView": bv_img4, "mimeType": "image/png" }
            ],
            "textures": [
                { "source": 0, "sampler": 0 },
                { "source": 1 },
                { "source": 2 },
                { "source": 3 },
                { "source": 4 }
            ],
            "materials": [{
                "name": "BarrelStovePBR",
                "pbrMetallicRoughness": {
                    "baseColorFactor": [0.9, 0.85, 0.8, 1.0],
                    "metallicFactor": 1.0,
                    "roughnessFactor": 1.0,
                    "baseColorTexture": {
                        "index": 0,
                        "texCoord": 0,
                        "extensions": {
                            "KHR_texture_transform": {
                                "offset": [0.25, 0.5],
                                "rotation": 0.5,
                                "scale": [2.0, 3.0],
                                "texCoord": 0
                            }
                        }
                    },
                    "metallicRoughnessTexture": { "index": 2, "texCoord": 0 }
                },
                "normalTexture": { "index": 1, "texCoord": 1, "scale": 0.65 },
                "occlusionTexture": { "index": 2, "texCoord": 1, "strength": 0.75 },
                "emissiveTexture": { "index": 3, "texCoord": 0 },
                "emissiveFactor": [0.8, 0.4, 0.1]
            }],
            "accessors": [
                { "bufferView": bv_pos, "componentType": 5126, "count": v_count, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [4.0, 4.0, 0.4] },
                { "bufferView": bv_nrm, "componentType": 5126, "count": v_count, "type": "VEC3" },
                { "bufferView": bv_uv0, "componentType": 5126, "count": v_count, "type": "VEC2" },
                { "bufferView": bv_uv1, "componentType": 5126, "count": v_count, "type": "VEC2" },
                { "bufferView": bv_tan, "componentType": 5126, "count": v_count, "type": "VEC4" },
                { "bufferView": bv_idx, "componentType": 5123, "count": segs * segs * 6, "type": "SCALAR" }
            ],
            "bufferViews": bvs,
            "buffers": [{ "byteLength": bin.len() }]
        });

        let mut json_bytes = serde_json::to_vec(&gltf_json).unwrap();
        while !json_bytes.len().is_multiple_of(4) {
            json_bytes.push(b' ');
        }
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut glb_in = Vec::with_capacity(total_len);
        glb_in.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
        glb_in.extend_from_slice(&2u32.to_le_bytes());
        glb_in.extend_from_slice(&(total_len as u32).to_le_bytes());
        glb_in.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb_in.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        glb_in.extend_from_slice(&json_bytes);
        glb_in.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb_in.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        glb_in.extend_from_slice(&bin);

        let dir = std::env::temp_dir().join(format!(
            "mesh_opt_full_pbr_roundtrip_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let in_path = dir.join("pbr_in.glb");
        let out_meshopt = dir.join("pbr_out_meshopt.glb");
        let out_universal = dir.join("pbr_out_universal.glb");
        fs::write(&in_path, &glb_in).unwrap();

        let cfg_meshopt = JobConfig {
            ratio: 0.6,
            target_error: 0.03,
            max_tex_size: 2048,
            webp_quality: 0.80,
            export_compat: ExportCompatMode::Meshopt,
            ..Default::default()
        };
        let rep_mo =
            optimize_file(&in_path, &out_meshopt, &cfg_meshopt, &CancelToken::new(), |_| {})
                .unwrap();
        assert!(rep_mo.used_meshopt);
        assert_eq!(rep_mo.texture_count, 4, "Orphan image must be pruned");

        let mo_bytes = fs::read(&out_meshopt).unwrap();
        let j_len = u32::from_le_bytes(mo_bytes[12..16].try_into().unwrap()) as usize;
        let mo_json: Value = serde_json::from_slice(&mo_bytes[20..20 + j_len]).unwrap();
        let bin_hdr = 20 + j_len;
        let b_len = u32::from_le_bytes(mo_bytes[bin_hdr..bin_hdr + 4].try_into().unwrap()) as usize;
        let mo_bin = &mo_bytes[bin_hdr + 8..bin_hdr + 8 + b_len];

        assert_eq!(mo_json["images"].as_array().unwrap().len(), 4, "0 orphan images");
        let ext_used: Vec<&str> = mo_json["extensionsUsed"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(ext_used.contains(&"EXT_meshopt_compression"));
        assert!(ext_used.contains(&"EXT_texture_webp"));
        assert!(ext_used.contains(&"KHR_texture_transform"));

        let mat0 = &mo_json["materials"][0];
        let pbr0 = &mat0["pbrMetallicRoughness"];
        assert!(pbr0["baseColorTexture"]["extensions"]["KHR_texture_transform"].is_object());
        assert_eq!(
            pbr0["baseColorTexture"]["extensions"]["KHR_texture_transform"]["scale"],
            json!([2.0, 3.0])
        );
        assert_eq!(mat0["normalTexture"]["texCoord"], json!(1));
        assert!((mat0["normalTexture"]["scale"].as_f64().unwrap() - 0.65).abs() < 1e-4);
        assert_eq!(mat0["occlusionTexture"]["texCoord"], json!(1));
        assert!((mat0["occlusionTexture"]["strength"].as_f64().unwrap() - 0.75).abs() < 1e-4);
        assert!(pbr0["metallicRoughnessTexture"].is_object());
        assert!(mat0["emissiveTexture"].is_object());
        assert!((mat0["emissiveFactor"][0].as_f64().unwrap() - 0.8).abs() < 1e-4);
        assert_eq!(mo_json["samplers"].as_array().unwrap().len(), 1);
        assert_eq!(mo_json["samplers"][0]["magFilter"], json!(9728));
        assert_eq!(mo_json["samplers"][0]["wrapS"], json!(33071));

        // Verify packed ORM shares the same underlying image between metallicRoughness & occlusion
        let mr_tex = pbr0["metallicRoughnessTexture"]["index"].as_u64().unwrap() as usize;
        let occ_tex = mat0["occlusionTexture"]["index"].as_u64().unwrap() as usize;
        assert_eq!(
            mo_json["textures"][mr_tex]["extensions"]["EXT_texture_webp"]["source"],
            mo_json["textures"][occ_tex]["extensions"]["EXT_texture_webp"]["source"]
        );

        // Verify linear data maps (normal & ORM) decoded from WebP are bit-exact lossless
        let extract_img_bytes = |tex_idx: usize| -> Vec<u8> {
            let img_idx = mo_json["textures"][tex_idx]["extensions"]["EXT_texture_webp"]["source"]
                .as_u64()
                .unwrap() as usize;
            let bv_idx = mo_json["images"][img_idx]["bufferView"].as_u64().unwrap() as usize;
            let off = mo_json["bufferViews"][bv_idx]["byteOffset"].as_u64().unwrap() as usize;
            let len = mo_json["bufferViews"][bv_idx]["byteLength"].as_u64().unwrap() as usize;
            mo_bin[off..off + len].to_vec()
        };
        let nrm_tex_idx = mat0["normalTexture"]["index"].as_u64().unwrap() as usize;
        let decoded_nrm = image::load_from_memory(&extract_img_bytes(nrm_tex_idx))
            .unwrap()
            .to_rgba8();
        let expected_nrm = image::load_from_memory(&img_normal).unwrap().to_rgba8();
        assert_eq!(decoded_nrm, expected_nrm, "Normal map must stay bit-exact lossless in WebP");
        let decoded_orm = image::load_from_memory(&extract_img_bytes(mr_tex))
            .unwrap()
            .to_rgba8();
        let expected_orm = image::load_from_memory(&img_orm).unwrap().to_rgba8();
        assert_eq!(decoded_orm, expected_orm, "ORM map must stay bit-exact lossless in WebP");

        // Verify TANGENT & TEXCOORD_1 presence + Meshopt decode integrity
        let prim_attrs = &mo_json["meshes"][0]["primitives"][0]["attributes"];
        let tan_acc_idx = prim_attrs["TANGENT"].as_u64().unwrap() as usize;
        assert!(prim_attrs.get("TEXCOORD_1").is_some());
        let tan_bv_idx = mo_json["accessors"][tan_acc_idx]["bufferView"].as_u64().unwrap() as usize;
        let tan_ext = &mo_json["bufferViews"][tan_bv_idx]["extensions"]["EXT_meshopt_compression"];
        let tan_count = tan_ext["count"].as_u64().unwrap() as usize;
        let tan_off = tan_ext["byteOffset"].as_u64().unwrap() as usize;
        let tan_len = tan_ext["byteLength"].as_u64().unwrap() as usize;
        let dec_tan = decode_gltf_buffer(
            &mo_bin[tan_off..tan_off + tan_len],
            tan_count,
            16,
            "ATTRIBUTES",
            "NONE",
            1024 * 1024,
        )
        .unwrap();
        for chunk in dec_tan.as_chunks::<16>().0 {
            let tx = f32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let ty = f32::from_le_bytes(chunk[4..8].try_into().unwrap());
            let tz = f32::from_le_bytes(chunk[8..12].try_into().unwrap());
            let tw = f32::from_le_bytes(chunk[12..16].try_into().unwrap());
            let len = (tx * tx + ty * ty + tz * tz).sqrt();
            assert!((len - 1.0).abs() < 1e-4, "Tangent XYZ must stay unit-length");
            assert!((tw.abs() - 1.0).abs() < 1e-6, "Tangent W handedness must be +-1");
        }

        // Re-ingest Meshopt GLB and verify full round-trip semantics
        let reloaded = load_stage_scene(&out_meshopt, 64 * 1024 * 1024, &CancelToken::new()).unwrap();
        assert_eq!(reloaded.textures.len(), 4);
        assert_eq!(reloaded.meshes[0].tangents.len(), reloaded.meshes[0].positions.len());
        assert_eq!(reloaded.meshes[0].uvs_1.len(), reloaded.meshes[0].positions.len());
        let r_mat = &reloaded.materials[0];
        assert!(r_mat.base_color_texture.as_ref().unwrap().transform.is_some());
        assert!(r_mat.base_color_texture.as_ref().unwrap().sampler.is_some());
        assert_eq!(r_mat.normal_texture.as_ref().unwrap().tex_coord, 1);
        assert!((r_mat.normal_scale - 0.65).abs() < 1e-4);
        assert!(r_mat.metallic_roughness_texture.is_some());
        assert_eq!(r_mat.occlusion_texture.as_ref().unwrap().tex_coord, 1);
        assert!((r_mat.occlusion_strength - 0.75).abs() < 1e-4);
        assert!(r_mat.emissive_texture.is_some());

        // Also verify Universal mode encodes linear data maps as PNG (never JPEG) and prunes orphan
        let cfg_uni = JobConfig {
            ratio: 0.6,
            target_error: 0.03,
            max_tex_size: 2048,
            export_compat: ExportCompatMode::Universal,
            ..Default::default()
        };
        let rep_uni =
            optimize_file(&in_path, &out_universal, &cfg_uni, &CancelToken::new(), |_| {})
                .unwrap();
        assert!(!rep_uni.used_meshopt);
        assert_eq!(rep_uni.texture_count, 4);
        let uni_bytes = fs::read(&out_universal).unwrap();
        let uj_len = u32::from_le_bytes(uni_bytes[12..16].try_into().unwrap()) as usize;
        let uni_json: Value = serde_json::from_slice(&uni_bytes[20..20 + uj_len]).unwrap();
        assert_eq!(uni_json["images"].as_array().unwrap().len(), 4);
        let u_nrm_tex = uni_json["materials"][0]["normalTexture"]["index"].as_u64().unwrap() as usize;
        let u_nrm_img = uni_json["textures"][u_nrm_tex]["source"].as_u64().unwrap() as usize;
        assert_eq!(uni_json["images"][u_nrm_img]["mimeType"], json!("image/png"));
        let u_mr_tex = uni_json["materials"][0]["pbrMetallicRoughness"]["metallicRoughnessTexture"]["index"]
            .as_u64()
            .unwrap() as usize;
        let u_mr_img = uni_json["textures"][u_mr_tex]["source"].as_u64().unwrap() as usize;
        assert_eq!(uni_json["images"][u_mr_img]["mimeType"], json!("image/png"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_heavy_uses_instanced_metrics_when_preserving_instances() {
        // 400 instances of a 720-tri sphere => 288,000 expanded tris (> 250k) & 400 nodes (> 250)
        // Spread over a 40m x 40m stage so draw-call fragmentation is well below 1.5/m².
        let (mut pos, mut nrm, mut uvs, mut idx) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (lat, lon) = (15usize, 24usize);
        for i in 0..=lat {
            for j in 0..=lon {
                let th = (i as f32 / lat as f32) * std::f32::consts::PI;
                let ph = (j as f32 / lon as f32) * std::f32::consts::TAU;
                let (x, y, z) = (th.sin() * ph.cos() * 0.4, th.cos() * 0.4 + 0.4, th.sin() * ph.sin() * 0.4);
                pos.push([x, y, z]);
                nrm.push([th.sin() * ph.cos(), th.cos(), th.sin() * ph.sin()]);
                uvs.push([j as f32 / lon as f32, i as f32 / lat as f32]);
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
        let mut nodes = Vec::with_capacity(400);
        for r in 0..20 {
            for c in 0..20 {
                let mut m = [
                    1.0, 0.0, 0.0, 0.0,
                    0.0, 1.0, 0.0, 0.0,
                    0.0, 0.0, 1.0, 0.0,
                    c as f32 * 2.0, 0.0, r as f32 * 2.0, 1.0,
                ];
                m[12] = c as f32 * 2.0;
                nodes.push(StageNode {
                    name: format!("Chair_{r}_{c}"),
                    matrix: m,
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                });
            }
        }
        let scene = StageScene {
            name: "InstancedHall".to_string(),
            root_nodes: (0..nodes.len()).collect(),
            nodes,
            meshes: vec![StageMesh {
                id: 0,
                name: "ChairProto".to_string(),
                positions: pos,
                normals: nrm,
                uvs,
                uvs_1: vec![],
                tangents: vec![],
                indices: idx,
                material_index: Some(0),
                has_skin_or_morph: false,
                colors: vec![],
            }],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let mut cfg_inst = JobConfig::web_profile();
        cfg_inst.ratio = 0.9;
        let out_inst = optimize_loaded_scene(
            scene.clone(),
            "hall.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_inst,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(out_inst.web_ready, "instanced hall should be web_ready: {:?}", out_inst.web_blocking_reasons);
        assert!(!out_inst.post_heavy, "instanced hall should not be post_heavy: {:?}", out_inst.post_reasons);
        assert!(out_inst.post_reasons.is_empty());

        // Legacy flattened mode (--no-preserve-instances) with 400 non-merged copies?
        // Actually merge reduces draw calls to 1, while expanded tris are still > 250k or near floor.
        let mut cfg_flat = JobConfig::web_profile();
        cfg_flat.preserve_instances = false;
        cfg_flat.merge_static_by_material = false;
        cfg_flat.fit_web_budget = false;
        cfg_flat.ratio = 0.95;
        let out_flat = optimize_loaded_scene(
            scene,
            "hall.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_flat,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(out_flat.post_heavy, "unmerged flattened hall must warn as post_heavy");
        assert!(!out_flat.post_reasons.is_empty());
    }

    #[allow(clippy::too_many_arguments)]
    fn make_rippled_sphere(
        id: usize,
        name: &str,
        lat_bands: usize,
        lon_bands: usize,
        radius: f32,
        ripple_amp: f32,
        ripple_freq: f32,
        mat_idx: usize,
    ) -> StageMesh {
        let mut positions = Vec::with_capacity((lat_bands + 1) * (lon_bands + 1));
        let mut normals = Vec::with_capacity((lat_bands + 1) * (lon_bands + 1));
        let mut uvs = Vec::with_capacity((lat_bands + 1) * (lon_bands + 1));
        let mut indices = Vec::with_capacity(lat_bands * lon_bands * 6);
        for i in 0..=lat_bands {
            for j in 0..=lon_bands {
                let u = j as f32 / lon_bands as f32;
                let v = i as f32 / lat_bands as f32;
                let theta = v * std::f32::consts::PI;
                let phi = u * std::f32::consts::TAU;
                let ripple = 1.0 + ripple_amp * (theta * ripple_freq).sin() * (phi * ripple_freq).cos();
                let nx = theta.sin() * phi.cos();
                let ny = theta.cos();
                let nz = theta.sin() * phi.sin();
                let r = radius * ripple;
                positions.push([nx * r, ny * r + radius, nz * r]);
                normals.push([nx, ny, nz]);
                uvs.push([u, v]);
            }
        }
        let stride = (lon_bands + 1) as u32;
        for i in 0..lat_bands as u32 {
            for j in 0..lon_bands as u32 {
                let a = i * stride + j;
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
            uvs_1: Vec::new(),
            tangents: Vec::new(),
            indices,
            material_index: Some(mat_idx),
            has_skin_or_morph: false,
            colors: vec![],
        }
    }

    fn read_glb_stamp(glb_bytes: &[u8]) -> serde_json::Value {
        let jlen = u32::from_le_bytes(glb_bytes[12..16].try_into().unwrap()) as usize;
        let json: serde_json::Value = serde_json::from_slice(&glb_bytes[20..20 + jlen]).unwrap();
        json["asset"]["extras"]["alphaMeshOptimizer"].clone()
    }

    fn make_multi_box_chair(id: usize, name: &str, boxes: usize, mat_idx: usize) -> StageMesh {
        // Detached 12-tri closed cubes mimic bolted chair sub-parts that resist Pass 1 QEM,
        // keeping expanded tris > 250k in legacy flattened mode so Passes 2..4 fire on the hero.
        let mut positions = Vec::with_capacity(boxes * 8);
        let mut normals = Vec::with_capacity(boxes * 8);
        let mut uvs = Vec::with_capacity(boxes * 8);
        let mut indices = Vec::with_capacity(boxes * 36);
        for b in 0..boxes {
            let ox = (b % 4) as f32 * 0.14;
            let oy = (b / 4) as f32 * 0.14;
            let oz = 0.0f32;
            let s = 0.08f32;
            let base = positions.len() as u32;
            let verts = [
                [ox, oy, oz],
                [ox + s, oy, oz],
                [ox + s, oy + s, oz],
                [ox, oy + s, oz],
                [ox, oy, oz + s],
                [ox + s, oy, oz + s],
                [ox + s, oy + s, oz + s],
                [ox, oy + s, oz + s],
            ];
            for v in verts {
                positions.push(v);
                normals.push([0.0, 1.0, 0.0]);
                uvs.push([v[0], v[1]]);
            }
            for &i in &[
                0u32, 2, 1, 0, 3, 2,
                4, 5, 6, 4, 6, 7,
                0, 1, 5, 0, 5, 4,
                3, 6, 2, 3, 7, 6,
                0, 4, 7, 0, 7, 3,
                1, 2, 6, 1, 6, 5,
            ] {
                indices.push(base + i);
            }
        }
        StageMesh {
            id,
            name: name.to_string(),
            positions,
            normals,
            uvs,
            uvs_1: Vec::new(),
            tangents: Vec::new(),
            indices,
            material_index: Some(mat_idx),
            has_skin_or_morph: false,
            colors: vec![],
        }
    }

    #[test]
    fn phase2_hero_with_repeated_instances_quality_gate_and_shape_first() {
        // Hero statue (~4.6m tall, 16,000 tris, deep sculpted ripples) used once
        // alongside 1,500 repeated multi-part chairs (16 detached boxes = 192 tris each -> 288k expanded tris).
        // Mirrors LongPhung_R05.glb: default instanced budget (<= 2.5M rendered, <= 250k unique)
        // keeps ratio at 50% so the hero stays crisp, whereas --no-preserve-instances stays > 250k
        // after Pass 1 so Passes 2..4 crush the hero past 30 mm.
        let hero = make_rippled_sphere(0, "HeroStatue", 80, 100, 2.0, 0.42, 10.0, 0);
        let orig_hero_tris = hero.tri_count();
        let prop = make_multi_box_chair(1, "BallroomChair", 24, 1);

        let mut nodes = Vec::with_capacity(4001);
        let mut root_nodes = Vec::with_capacity(4001);
        root_nodes.push(0);
        nodes.push(StageNode {
            name: "HeroStatue".to_string(),
            matrix: [
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ],
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        for i in 0..4000usize {
            let col = (i % 80) as f32;
            let row = (i / 80) as f32;
            root_nodes.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Chair_{i}"),
                matrix: [
                    1.0, 0.0, 0.0, 0.0,
                    0.0, 1.0, 0.0, 0.0,
                    0.0, 0.0, 1.0, 0.0,
                    col * 1.2 - 30.0, 0.0, row * 1.2 + 6.0, 1.0,
                ],
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        let scene = StageScene {
            name: "HeroAndInstances".to_string(),
            root_nodes,
            nodes,
            meshes: vec![hero, prop],
            materials: vec![
                StageMaterial { name: "HeroMat".to_string(), ..Default::default() },
                StageMaterial { name: "ChairMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        // 1. Default web_profile() (preserve_instances=true): must PASS cleanly
        let cfg_default = JobConfig::web_profile();
        let out_default = optimize_loaded_scene(
            scene.clone(),
            "hero_inst.glb",
            4 * 1024 * 1024,
            &HashSet::new(),
            &cfg_default,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            out_default.quality.status,
            QualityStatus::Ok,
            "default instanced run should pass quality gate: {:?}",
            out_default.quality
        );
        assert!(out_default.web_ready, "default run should be web_ready");
        let stamp_default = read_glb_stamp(&out_default.glb_bytes);
        assert_eq!(stamp_default["qualityStatus"], "ok");
        assert_eq!(stamp_default["webReady"], true);

        // 2. Legacy (--no-preserve-instances): hero gets crushed and MUST be blocked
        let mut cfg_legacy = JobConfig::web_profile();
        cfg_legacy.simplify_engine = SimplifyEngine::Legacy;
        cfg_legacy.ratio = 0.5;
        cfg_legacy.preserve_instances = false;
        let out_legacy = optimize_loaded_scene(
            scene.clone(),
            "hero_inst.glb",
            4 * 1024 * 1024,
            &HashSet::new(),
            &cfg_legacy,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            out_legacy.quality.status,
            QualityStatus::Degraded,
            "legacy flattened run should be degraded: {:?}",
            out_legacy.quality
        );
        assert!(!out_legacy.web_ready, "degraded run must not be web_ready");
        let hero_q = out_legacy
            .quality
            .worst_meshes
            .iter()
            .find(|m| m.name == "HeroStatue")
            .expect("HeroStatue must appear in worst_meshes");
        assert!(hero_q.degraded, "HeroStatue must be marked degraded (passes={}, after_tris={}), got {hero_q:?}", out_legacy.passes_run, out_legacy.after_tris);
        let stamp_legacy = read_glb_stamp(&out_legacy.glb_bytes);
        assert_eq!(stamp_legacy["qualityStatus"], "degraded");
        assert_eq!(stamp_legacy["webReady"], false);

        // 3. shape_first=true with preserve_instances=false: hero restored to exact original tris
        let mut cfg_sf = cfg_legacy.clone();
        cfg_sf.shape_first = true;
        let out_sf = optimize_loaded_scene(
            scene.clone(),
            "hero_inst.glb",
            4 * 1024 * 1024,
            &HashSet::new(),
            &cfg_sf,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(
            out_sf.quality.status,
            QualityStatus::Ok,
            "shape_first run should pass quality gate: {:?}",
            out_sf.quality
        );
        let stamp_sf = read_glb_stamp(&out_sf.glb_bytes);
        assert_eq!(stamp_sf["qualityStatus"], "ok");
        // Verify restored hero triangle count directly from decoded output GLB
        let tmp_path = std::env::temp_dir().join(format!(
            "mesh_opt_sf_hero_{}.glb",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&tmp_path, &out_sf.glb_bytes).unwrap();
        let decoded_sf = load_stage_scene(&tmp_path, 256 * 1024 * 1024, &CancelToken::new()).unwrap();
        let _ = fs::remove_file(&tmp_path);
        let decoded_hero_tris: usize = decoded_sf
            .meshes
            .iter()
            .filter(|m| m.material_index == Some(0))
            .map(StageMesh::tri_count)
            .sum();
        assert_eq!(
            decoded_hero_tris, orig_hero_tris,
            "shape_first must restore HeroStatue to exact original triangle count"
        );

        // 4. drop_meshes removes selected mesh cleanly as informational (not degraded)
        let mut cfg_drop = JobConfig::web_profile();
        cfg_drop.drop_meshes.insert(1);
        let out_drop = optimize_loaded_scene(
            scene,
            "hero_inst.glb",
            4 * 1024 * 1024,
            &HashSet::new(),
            &cfg_drop,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_drop.quality.status, QualityStatus::Ok);
        assert_eq!(out_drop.quality.pruned_meshes.len(), 1);
        assert_eq!(out_drop.quality.pruned_meshes[0].reason, "dropped_by_user");
        assert!(!out_drop.quality.pruned_meshes[0].degraded);
    }

    #[test]
    fn phase2_pre_merge_max_p95_by_material_excludes_restored_and_separates_counts() {
        let dummy = StageMesh {
            id: 0,
            name: "M0".to_string(),
            material_index: Some(0),
            ..Default::default()
        };
        let mut m1 = dummy.clone();
        m1.id = 1;
        m1.name = "M1".to_string();
        let mut m2 = dummy.clone();
        m2.id = 2;
        m2.name = "M2".to_string();
        m2.material_index = Some(1);

        let make_item = |index: usize, p95_mm: f32, post_merge: bool, restored: bool, degraded: bool| {
            MeshQualityItem {
                index,
                name: format!("Mesh_{index}"),
                orig_tris: 100,
                opt_tris: 50,
                world_extent_m: 1.0,
                p50_mm: p95_mm * 0.5,
                p95_mm,
                p99_mm: p95_mm,
                max_mm: p95_mm,
                fwd_p95_mm: p95_mm,
                rev_p95_mm: p95_mm,
                threshold_mm: 20.0,
                normal_p95_deg: 0.0,
                edge_p95_mm: 0.0,
                edge_normal_p95_deg: 0.0,
                uv_p95: None,
                lost_components: 0,
                lost_minor_components: 0,
                prior_p95_mm: 0.0,
                unchecked_components: usize::from(index == 10),
                area_ratio: 1.0,
                degraded,
                post_merge,
                restored_original: restored,
            }
        };

        let pre_items = vec![
            make_item(10, 12.5, false, false, false),
            make_item(11, 25.0, false, true, false), // restored_original -> must be excluded
            make_item(12, 8.0, false, false, false),
        ];
        let by_mat = compute_pre_merge_max_p95_by_material(&[dummy, m1, m2], &[10, 11, 12], &pre_items);
        assert_eq!(by_mat.get(&Some(0)).copied(), Some(12.5));
        assert_eq!(by_mat.get(&Some(1)).copied(), Some(8.0));

        let mut all = pre_items;
        all.push(make_item(0, 31.0, true, false, true)); // post-merge degraded chunk
        let report = build_quality_report(all, Vec::new(), 5);
        assert_eq!(report.status, QualityStatus::Degraded);
        assert_eq!(report.measured_mesh_count, 3, "N/M denominator must count original meshes only");
        assert_eq!(report.degraded_mesh_count, 0, "post-merge chunks must not inflate original degraded count");
        assert_eq!(report.post_merge_measured_count, 1);
        assert_eq!(report.post_merge_degraded_count, 1);
        assert_eq!(report.unchecked_components, 1);
    }

    #[test]
    fn drop_meshes_with_world_error_dedup_produces_unique_quality_indices() {
        let make_prism = |offset: [f32; 3]| -> StageMesh {
            let base: [[f32; 3]; 6] = [
                [0.0, 0.0, 0.0],
                [0.30, 0.0, 0.0],
                [0.05, 0.0, 0.18],
                [0.02, 0.45, 0.01],
                [0.22, 0.35, 0.03],
                [0.04, 0.28, 0.14],
            ];
            let tris: [u32; 24] = [
                0, 2, 1, 3, 4, 5, 0, 1, 4, 0, 4, 3, 1, 2, 5, 1, 5, 4, 2, 0, 3, 2, 3, 5,
            ];
            let positions: Vec<[f32; 3]> = base
                .iter()
                .map(|p| [p[0] + offset[0], p[1] + offset[1], p[2] + offset[2]])
                .collect();
            let normals = vec![[0.0, 1.0, 0.0]; 6];
            let uvs = (0..6).map(|i| [i as f32 * 0.1, (i % 2) as f32 * 0.5]).collect();
            StageMesh {
                id: 0,
                name: "Prism".to_string(),
                positions,
                normals,
                uvs,
                indices: tris.to_vec(),
                material_index: Some(0),
                ..Default::default()
            }
        };
        let mut combined_pos = Vec::new();
        let mut combined_nrm = Vec::new();
        let mut combined_uv = Vec::new();
        let mut combined_idx = Vec::new();
        for k in 0..4 {
            let p = make_prism([k as f32 * 1.5, 0.0, 0.0]);
            let b = combined_pos.len() as u32;
            combined_pos.extend(p.positions);
            combined_nrm.extend(p.normals);
            combined_uv.extend(p.uvs);
            combined_idx.extend(p.indices.into_iter().map(|i| i + b));
        }
        let drop_me = StageMesh {
            id: 0,
            name: "DropMe".to_string(),
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![[0.0, 0.0]; 3],
            indices: vec![0, 1, 2],
            material_index: Some(0),
            ..Default::default()
        };
        let dedup_mesh = StageMesh {
            id: 1,
            name: "DedupPrisms".to_string(),
            positions: combined_pos,
            normals: combined_nrm,
            uvs: combined_uv,
            indices: combined_idx,
            material_index: Some(0),
            ..Default::default()
        };
        let scene = StageScene {
            name: "DropDedup".to_string(),
            root_nodes: vec![0, 1],
            nodes: vec![
                StageNode {
                    name: "DropNode".to_string(),
                    mesh_index: Some(0),
                    ..Default::default()
                },
                StageNode {
                    name: "DedupNode".to_string(),
                    mesh_index: Some(1),
                    ..Default::default()
                },
            ],
            meshes: vec![drop_me, dedup_mesh],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut cfg = JobConfig::web_profile();
        cfg.drop_meshes = HashSet::from([0]);
        cfg.instance_min_count = 3;
        cfg.merge_static_by_material = false;
        let out = optimize_loaded_scene(
            scene,
            "drop_dedup.glb",
            1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        let mut seen = HashSet::new();
        for item in &out.quality.worst_meshes {
            assert!(
                seen.insert(item.index),
                "duplicate quality index {} found in worst_meshes: {:?}",
                item.index,
                out.quality.worst_meshes
            );
        }
        let mut pruned_seen = HashSet::new();
        for p in &out.quality.pruned_meshes {
            assert!(
                pruned_seen.insert(p.index),
                "duplicate pruned index {}",
                p.index
            );
        }
        assert!(out.warnings.iter().any(|w| w.contains("Deduplicated")));
    }

    fn build_rigged_test_glb(big_texture: bool) -> Vec<u8> {
        use image::{ImageBuffer, ImageFormat, Rgba};
        use std::io::Cursor;

        let dim = if big_texture { 256u32 } else { 1u32 };
        let img = ImageBuffer::from_fn(dim, dim, |x, y| {
            Rgba([
                ((x.wrapping_mul(3).wrapping_add(y)) & 255) as u8,
                ((y.wrapping_mul(5)) & 255) as u8,
                ((x.wrapping_add(y.wrapping_mul(2))) & 255) as u8,
                255,
            ])
        });
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();

        let vcount = 64usize;
        let mut pos_b = Vec::with_capacity(vcount * 12);
        let mut nrm_b = Vec::with_capacity(vcount * 12);
        let mut uv_b = Vec::with_capacity(vcount * 8);
        let mut jnt_b = Vec::with_capacity(vcount * 4);
        let mut wgt_b = Vec::with_capacity(vcount * 16);
        for i in 0..vcount {
            let x = (i % 8) as f32 * 0.1;
            let y = (i / 8) as f32 * 0.1;
            for f in [x, y, 0.0f32] {
                pos_b.extend_from_slice(&f.to_le_bytes());
            }
            for f in [0.0f32, 0.0, 1.0] {
                nrm_b.extend_from_slice(&f.to_le_bytes());
            }
            for f in [(i % 8) as f32 / 8.0, (i / 8) as f32 / 8.0] {
                uv_b.extend_from_slice(&f.to_le_bytes());
            }
            jnt_b.extend_from_slice(&[0u8, 1, 0, 0]);
            for f in [0.75f32, 0.25, 0.0, 0.0] {
                wgt_b.extend_from_slice(&f.to_le_bytes());
            }
        }
        let mut idx_b = Vec::new();
        for t in 0..60u16 {
            for idx in [t, (t + 1) % vcount as u16, (t + 2) % vcount as u16] {
                idx_b.extend_from_slice(&idx.to_le_bytes());
            }
        }
        let ibm_vals: [f32; 32] = [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, -0.5, 0.0, 1.0,
        ];
        let ibm_b: Vec<u8> = ibm_vals.iter().flat_map(|f| f.to_le_bytes()).collect();
        let anim_t_b: Vec<u8> = [0.0f32, 1.0].iter().flat_map(|f| f.to_le_bytes()).collect();
        let anim_v_b: Vec<u8> = [0.0f32, 0.0, 0.0, 0.0, 0.2, 0.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();

        let mut bin = Vec::new();
        let mut bvs = Vec::new();
        let mut push_bv = |data: &[u8], stride: Option<usize>| {
            let off = bin.len();
            bin.extend_from_slice(data);
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let idx = bvs.len();
            let mut bv = serde_json::json!({
                "buffer": 0,
                "byteOffset": off,
                "byteLength": data.len(),
            });
            if let Some(s) = stride {
                bv.as_object_mut()
                    .unwrap()
                    .insert("byteStride".to_string(), serde_json::json!(s));
            }
            bvs.push(bv);
            idx
        };

        let bv_pos = push_bv(&pos_b, Some(12));
        let bv_nrm = push_bv(&nrm_b, Some(12));
        let bv_uv = push_bv(&uv_b, Some(8));
        let bv_jnt = push_bv(&jnt_b, Some(4));
        let bv_wgt = push_bv(&wgt_b, Some(16));
        let bv_idx = push_bv(&idx_b, None);
        let bv_ibm = push_bv(&ibm_b, None);
        let bv_at = push_bv(&anim_t_b, None);
        let bv_av = push_bv(&anim_v_b, None);
        let bv_img = push_bv(&png_bytes, None);

        let doc = serde_json::json!({
            "asset": {
                "version": "2.0",
                "generator": "Tripo Test",
                "extras": {
                    "ai_generated": true,
                    "ai_source": "Tripo",
                    "title": "Rigged Bot",
                    "made_with": { "model": "Tripo AI" }
                }
            },
            "scene": 0,
            "scenes": [{ "name": "RigScene", "nodes": [0, 4] }],
            "nodes": [
                { "name": "Armature", "extras": { "role": "armature" }, "children": [1, 2] },
                { "name": "Body", "extras": { "role": "skinned_mesh" }, "mesh": 0, "skin": 0 },
                { "name": "Hips", "extras": { "role": "joint" }, "translation": [0.0, 0.5, 0.0], "children": [3] },
                { "name": "Spine", "extras": { "role": "joint" }, "rotation": [0.0, 0.0, 0.0, 1.0], "translation": [0.0, 0.4, 0.0] },
                { "name": "StaticProp", "mesh": 1, "translation": [2.0, 0.0, 0.0] }
            ],
            "skins": [{ "joints": [2, 3], "skeleton": 2, "inverseBindMatrices": 6 }],
            "animations": [
                {
                    "name": "Idle",
                    "samplers": [{ "input": 7, "output": 8, "interpolation": "LINEAR" }],
                    "channels": [{ "sampler": 0, "target": { "node": 3, "path": "translation" } }]
                },
                {
                    "name": "Walk",
                    "samplers": [{ "input": 7, "output": 8, "interpolation": "LINEAR" }],
                    "channels": [{ "sampler": 0, "target": { "node": 2, "path": "translation" } }]
                }
            ],
            "meshes": [
                {
                    "name": "BodyMesh",
                    "primitives": [{
                        "attributes": {
                            "POSITION": 0,
                            "NORMAL": 1,
                            "TEXCOORD_0": 2,
                            "JOINTS_0": 3,
                            "WEIGHTS_0": 4
                        },
                        "indices": 5,
                        "material": 0
                    }]
                },
                {
                    "name": "PropMesh",
                    "primitives": [{
                        "attributes": { "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2 },
                        "indices": 5,
                        "material": 0
                    }]
                }
            ],
            "materials": [{
                "name": "BotMat",
                "pbrMetallicRoughness": {
                    "baseColorTexture": { "index": 0 }
                }
            }],
            "textures": [{ "source": 0 }],
            "images": [{ "bufferView": bv_img, "mimeType": "image/png" }],
            "accessors": [
                { "bufferView": bv_pos, "componentType": 5126, "count": vcount, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [0.7, 0.7, 0.0] },
                { "bufferView": bv_nrm, "componentType": 5126, "count": vcount, "type": "VEC3" },
                { "bufferView": bv_uv, "componentType": 5126, "count": vcount, "type": "VEC2" },
                { "bufferView": bv_jnt, "componentType": 5121, "count": vcount, "type": "VEC4" },
                { "bufferView": bv_wgt, "componentType": 5126, "count": vcount, "type": "VEC4" },
                { "bufferView": bv_idx, "componentType": 5123, "count": 180, "type": "SCALAR" },
                { "bufferView": bv_ibm, "componentType": 5126, "count": 2, "type": "MAT4" },
                { "bufferView": bv_at, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0.0], "max": [1.0] },
                { "bufferView": bv_av, "componentType": 5126, "count": 2, "type": "VEC3" }
            ],
            "bufferViews": bvs,
            "buffers": [{ "byteLength": bin.len() }]
        });

        let mut json_raw = serde_json::to_vec(&doc).unwrap();
        while !json_raw.len().is_multiple_of(4) {
            json_raw.push(b' ');
        }
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let total = 12 + 8 + json_raw.len() + 8 + bin.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(json_raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        out.extend_from_slice(&json_raw);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        out.extend_from_slice(&bin);
        out
    }

    fn parse_glb_json_bytes(glb: &[u8]) -> serde_json::Value {
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        serde_json::from_slice(&glb[20..20 + jlen]).unwrap()
    }

    #[test]
    fn rigged_animated_glb_roundtrip_preserves_skins_animations_extras_and_bypasses_merge() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_rigged_glb_rt");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let in_path = dir.join("rigged_in.glb");
        let out_auto = dir.join("rigged_auto.glb");
        let out_mo = dir.join("rigged_meshopt.glb");
        let raw_in = build_rigged_test_glb(true);
        fs::write(&in_path, &raw_in).unwrap();

        // 1. Auto/Universal mode with --merge-static, --preserve-instances, --strip-textures
        let cfg_auto = JobConfig {
            ratio: 0.5,
            target_error: 0.01,
            max_tex_size: 2048,
            webp_quality: 0.8,
            strip_textures: true,
            merge_static_by_material: true,
            preserve_instances: true,
            export_compat: ExportCompatMode::Auto,
            ..Default::default()
        };
        let rep = optimize_file(&in_path, &out_auto, &cfg_auto, &CancelToken::new(), |_| {})
            .unwrap();
        assert!(!rep.used_meshopt, "Auto mode <= 30 MB must emit Pure glTF 2.0");
        assert!(!rep.effective_config.merge_static_by_material);
        assert!(!rep.effective_config.preserve_instances);
        assert!(!rep.effective_config.strip_textures);
        assert!(rep.output_bytes < rep.input_bytes);
        assert!(rep.mesh_results.iter().all(|r| r.reason == "rig_preserved" && r.skipped));
        assert!(rep
            .warnings
            .iter()
            .any(|w| w.contains("preserved original hierarchy, skins")));
        assert!(!rep
            .warnings
            .iter()
            .any(|w| w.contains("without preserving skeletal animation tracks")));

        let out_bytes = fs::read(&out_auto).unwrap();
        let doc = parse_glb_json_bytes(&out_bytes);
        assert_eq!(doc["skins"].as_array().unwrap().len(), 1);
        assert_eq!(doc["skins"][0]["joints"], serde_json::json!([2, 3]));
        assert_eq!(doc["skins"][0]["skeleton"], 2);
        assert_eq!(doc["skins"][0]["inverseBindMatrices"], 6);
        assert_eq!(doc["animations"].as_array().unwrap().len(), 2);
        assert_eq!(doc["animations"][0]["name"], "Idle");
        assert_eq!(doc["animations"][1]["name"], "Walk");
        let attrs = &doc["meshes"][0]["primitives"][0]["attributes"];
        assert!(attrs["JOINTS_0"].is_u64());
        assert!(attrs["WEIGHTS_0"].is_u64());
        assert_eq!(doc["nodes"][1]["skin"], 0);
        assert_eq!(doc["nodes"][1]["extras"]["role"], "skinned_mesh");
        assert_eq!(doc["nodes"][2]["translation"], serde_json::json!([0.0, 0.5, 0.0]));
        assert_eq!(doc["nodes"][3]["extras"]["role"], "joint");
        assert_eq!(doc["scenes"][0]["name"], "RigScene");
        assert_eq!(doc["asset"]["extras"]["ai_source"], "Tripo");
        assert_eq!(doc["asset"]["extras"]["made_with"]["model"], "Tripo AI");
        assert!(doc["asset"]["extras"]["alphaMeshOptimizer"].is_object());
        assert!(doc.get("extensionsRequired").is_none());

        let reloaded = load_stage_scene(&out_auto, 64 * 1024 * 1024, &CancelToken::new()).unwrap();
        assert!(reloaded.has_animations);
        assert_eq!(reloaded.meshes.len(), 2);

        // 2. Meshopt mode also preserves skins/animations/extras/JOINTS_0/WEIGHTS_0
        let cfg_mo = JobConfig {
            ratio: 0.5,
            target_error: 0.01,
            max_tex_size: 2048,
            webp_quality: 0.8,
            export_compat: ExportCompatMode::Meshopt,
            ..Default::default()
        };
        let rep_mo = optimize_file(&in_path, &out_mo, &cfg_mo, &CancelToken::new(), |_| {})
            .unwrap();
        assert!(rep_mo.used_meshopt);
        assert!(rep_mo.output_bytes < rep_mo.input_bytes);
        let mo_bytes = fs::read(&out_mo).unwrap();
        let mo_doc = parse_glb_json_bytes(&mo_bytes);
        assert_eq!(mo_doc["skins"][0]["joints"], serde_json::json!([2, 3]));
        assert_eq!(mo_doc["animations"].as_array().unwrap().len(), 2);
        assert!(mo_doc["meshes"][0]["primitives"][0]["attributes"]["JOINTS_0"].is_u64());
        assert!(mo_doc["meshes"][0]["primitives"][0]["attributes"]["WEIGHTS_0"].is_u64());
        assert_eq!(mo_doc["asset"]["extras"]["ai_source"], "Tripo");
        assert!(mo_doc["extensionsRequired"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("EXT_meshopt_compression")));
        let reloaded_mo = load_stage_scene(&out_mo, 64 * 1024 * 1024, &CancelToken::new()).unwrap();
        assert!(reloaded_mo.has_animations);

        // 3. Incompressible rigged GLB returns exact original bytes untouched
        let in_tiny = dir.join("rigged_tiny.glb");
        let out_tiny = dir.join("rigged_tiny_out.glb");
        let raw_tiny = build_rigged_test_glb(false);
        fs::write(&in_tiny, &raw_tiny).unwrap();
        let rep_tiny = optimize_file(&in_tiny, &out_tiny, &cfg_auto, &CancelToken::new(), |_| {})
            .unwrap();
        assert_eq!(rep_tiny.output_bytes, raw_tiny.len() as u64);
        assert_eq!(fs::read(&out_tiny).unwrap(), raw_tiny);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rigged_glb_webp_required_downscale_in_universal_clears_extensions_required_and_reports_cleanly()
    {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_rigged_webp_req");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Build a rigged GLB with a 256x256 WebP image marked in both extensionsUsed and
        // extensionsRequired, plus KHR_materials_emissive_strength in extensionsUsed.
        let base_glb = build_rigged_test_glb(true);
        let jlen = u32::from_le_bytes(base_glb[12..16].try_into().unwrap()) as usize;
        let mut doc: serde_json::Value = serde_json::from_slice(&base_glb[20..20 + jlen]).unwrap();
        let bin_hdr = 20 + jlen;
        let blen = u32::from_le_bytes(base_glb[bin_hdr..bin_hdr + 4].try_into().unwrap()) as usize;
        let old_bin = &base_glb[bin_hdr + 8..bin_hdr + 8 + blen];

        // Replace image 0 bufferView bytes with high-entropy 512x512 WebP so downscaling to 64px
        // in Universal mode produces a strictly smaller JPEG.
        let img512 = image::ImageBuffer::from_fn(512u32, 512u32, |x, y| {
            let mut h = x.wrapping_mul(374_761_393).wrapping_add(y.wrapping_mul(668_265_263));
            h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
            h ^= h >> 16;
            image::Rgba([
                (h & 255) as u8,
                ((h >> 8) & 255) as u8,
                ((h >> 16) & 255) as u8,
                255,
            ])
        });
        let webp_mem = webp::Encoder::from_rgba(img512.as_raw(), 512, 512).encode(95.0);
        let webp_bytes: &[u8] = &webp_mem;

        let mut new_bin = old_bin.to_vec();
        while !new_bin.len().is_multiple_of(4) {
            new_bin.push(0);
        }
        let img_bv_idx = doc["images"][0]["bufferView"].as_u64().unwrap() as usize;
        let new_off = new_bin.len();
        new_bin.extend_from_slice(webp_bytes);
        while !new_bin.len().is_multiple_of(4) {
            new_bin.push(0);
        }
        doc["bufferViews"][img_bv_idx]["byteOffset"] = serde_json::json!(new_off);
        doc["bufferViews"][img_bv_idx]["byteLength"] = serde_json::json!(webp_bytes.len());
        doc["buffers"][0]["byteLength"] = serde_json::json!(new_bin.len());
        doc["images"][0]["mimeType"] = serde_json::json!("image/webp");
        doc["textures"][0] = serde_json::json!({
            "extensions": { "EXT_texture_webp": { "source": 0 } }
        });
        doc["extensionsUsed"] =
            serde_json::json!(["EXT_texture_webp", "KHR_materials_emissive_strength"]);
        doc["extensionsRequired"] = serde_json::json!(["EXT_texture_webp"]);

        let mut json_raw = serde_json::to_vec(&doc).unwrap();
        while !json_raw.len().is_multiple_of(4) {
            json_raw.push(b' ');
        }
        let total = 12 + 8 + json_raw.len() + 8 + new_bin.len();
        let mut in_glb = Vec::with_capacity(total);
        in_glb.extend_from_slice(&0x4654_6C67u32.to_le_bytes());
        in_glb.extend_from_slice(&2u32.to_le_bytes());
        in_glb.extend_from_slice(&(total as u32).to_le_bytes());
        in_glb.extend_from_slice(&(json_raw.len() as u32).to_le_bytes());
        in_glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
        in_glb.extend_from_slice(&json_raw);
        in_glb.extend_from_slice(&(new_bin.len() as u32).to_le_bytes());
        in_glb.extend_from_slice(&0x004E_4942u32.to_le_bytes());
        in_glb.extend_from_slice(&new_bin);

        let in_path = dir.join("webp_req_in.glb");
        let out_path = dir.join("webp_req_out.glb");
        fs::write(&in_path, &in_glb).unwrap();

        let cfg = JobConfig {
            ratio: 0.5,
            target_error: 0.01,
            max_tex_size: 64,
            webp_quality: 0.8,
            export_compat: ExportCompatMode::Universal,
            ..Default::default()
        };
        let rep = optimize_file(&in_path, &out_path, &cfg, &CancelToken::new(), |_| {}).unwrap();
        assert!(rep.output_bytes < rep.input_bytes);
        let out_bytes = fs::read(&out_path).unwrap();
        let out_doc = parse_glb_json_bytes(&out_bytes);
        // F-01: EXT_texture_webp must be cleared from BOTH extensionsUsed and extensionsRequired.
        let used_has_webp = out_doc
            .get("extensionsUsed")
            .and_then(|v| v.as_array())
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some("EXT_texture_webp")));
        let req_has_webp = out_doc
            .get("extensionsRequired")
            .and_then(|v| v.as_array())
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some("EXT_texture_webp")));
        assert!(!used_has_webp, "EXT_texture_webp should be removed from extensionsUsed");
        assert!(
            !req_has_webp,
            "EXT_texture_webp must also be removed from extensionsRequired (glTF 2.0 §3.12)"
        );
        // F-03: No stale "stripped in the output GLB" warning on rig-preserving path.
        assert!(
            !rep.warnings
                .iter()
                .any(|w| w.starts_with("Input uses glTF extension(s) not preserved on export")),
            "rig-preserving GLB path must not emit stripped-extension warning: {:?}",
            rep.warnings
        );

        // F-04: Pre-compressed meshopt rigged GLB re-run in Universal mode reflects Meshopt in effective_config.
        let mo_in = dir.join("pre_mo_in.glb");
        let mo_out = dir.join("pre_mo_out.glb");
        let mo_cfg = JobConfig {
            max_tex_size: 2048,
            export_compat: ExportCompatMode::Meshopt,
            ..Default::default()
        };
        optimize_file(&in_path, &mo_in, &mo_cfg, &CancelToken::new(), |_| {}).unwrap();
        let rep_u = optimize_file(&mo_in, &mo_out, &cfg, &CancelToken::new(), |_| {}).unwrap();
        assert!(rep_u.used_meshopt);
        assert_eq!(rep_u.effective_config.export_compat, ExportCompatMode::Meshopt);

        let _ = fs::remove_dir_all(&dir);
    }
}

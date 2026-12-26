use crate::analyze::is_led_display_surface;
use crate::merge::is_affine_mat4;
use crate::meshopt_facade::{
    compact_and_optimize_indices_ext, compute_surface_area, optimize_cache_and_fetch_ext,
    simplify_world_error_raw,
};
use crate::quality::{extract_components_with_vertex_map, OrigMeshCache, SurfaceComponent};
use crate::types::{
    quality_p95_threshold_mm, trs_to_mat4, CancelToken, JobConfig, MeshOptResultItem,
    MeshQualityItem, OptError, ProgressEvent, StageMaterial, StageMesh, StageScene,
    QUALITY_LOST_COMP_MIN_TRIS, WEB_STAGE_MAX_RENDERED_TRIS, WEB_STAGE_MAX_TRIS,
    WEB_STAGE_SMOOTH_RENDERED_TRIS,
};
use crate::weld::{weld_mesh, WeldedMesh};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const COARSE_EPS_MM: &[f32] = &[0.5, 1.5, 3.0, 4.5, 6.0, 8.0, 11.0, 16.0, 25.0, 45.0];
const EXT_EPS_MM: &[f32] = &[80.0, 150.0, 300.0];
const TINY_PRUNE_LIMIT_MM: f32 = 20.0;
const CHEAP_RESCUE_MAX_IDX: usize = 12; // 4 triangles
const IMPERCEPTIBLE_P95_MM: f32 = 0.5;
const IMPERCEPTIBLE_EDGE_P95_MM: f32 = 0.5;
const IMPERCEPTIBLE_MAX_MM: f32 = 2.0;
const IMPERCEPTIBLE_NORMAL_P95_DEG: f32 = 5.0;
const IMPERCEPTIBLE_UV_P95: f32 = 1.0 / 1024.0;

#[inline]
fn effective_p95_mm(q: &MeshQualityItem) -> f32 {
    q.p95_mm.max(q.edge_p95_mm)
}

fn is_imperceptible_quality(q: &MeshQualityItem) -> bool {
    !q.degraded
        && q.p95_mm <= IMPERCEPTIBLE_P95_MM
        && q.edge_p95_mm <= IMPERCEPTIBLE_EDGE_P95_MM
        && q.max_mm <= IMPERCEPTIBLE_MAX_MM
        && q.normal_p95_deg <= IMPERCEPTIBLE_NORMAL_P95_DEG
        && q.edge_normal_p95_deg <= IMPERCEPTIBLE_NORMAL_P95_DEG
        && q.uv_p95.is_none_or(|u| u <= IMPERCEPTIBLE_UV_P95)
}

fn tri_area_sq_f64(p0: [f32; 3], p1: [f32; 3], p2: [f32; 3]) -> f64 {
    let e1x = p1[0] as f64 - p0[0] as f64;
    let e1y = p1[1] as f64 - p0[1] as f64;
    let e1z = p1[2] as f64 - p0[2] as f64;
    let e2x = p2[0] as f64 - p0[0] as f64;
    let e2y = p2[1] as f64 - p0[1] as f64;
    let e2z = p2[2] as f64 - p0[2] as f64;
    let cx = e1y * e2z - e1z * e2y;
    let cy = e1z * e2x - e1x * e2z;
    let cz = e1x * e2y - e1y * e2x;
    0.25 * (cx * cx + cy * cy + cz * cz)
}

#[derive(Clone)]
struct Candidate {
    mesh: StageMesh,
    tris: usize,
    eps_mm: f32,
    actual_error: f32,
    quality: MeshQualityItem,
    reason: &'static str,
}

struct MeshBudgetPrep {
    unique_weight: usize,
    rendered_weight: usize,
    limit_mm: f32,
    world_extent_m: f32,
    world_mm_scale: f32,
    world_area_m2: f64,
    is_locked: bool,
    has_texture: bool,
    orig_tris: usize,
    orig_mesh: StageMesh,
    welded: Option<WeldedMesh>,
    welded_comps: Vec<SurfaceComponent>,
    vert_to_comp: Vec<u32>,
    best_comp_indices: Vec<Vec<u32>>,
    all_levels: Vec<Candidate>,
}

pub(crate) struct WorldErrorOutput {
    pub mesh_results: Vec<MeshOptResultItem>,
    pub quality_items: Vec<MeshQualityItem>,
    pub pruned_meshes: Vec<bool>,
    pub measure_ms: u64,
    pub passes_run: u32,
}

fn mul_mat4(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for c in 0..4 {
        for r in 0..4 {
            out[c * 4 + r] = a[r] * b[c * 4]
                + a[4 + r] * b[c * 4 + 1]
                + a[8 + r] * b[c * 4 + 2]
                + a[12 + r] * b[c * 4 + 3];
        }
    }
    out
}

fn det3x3_f64(m: &[f32; 16]) -> f64 {
    let a00 = m[0] as f64;
    let a01 = m[4] as f64;
    let a02 = m[8] as f64;
    let a10 = m[1] as f64;
    let a11 = m[5] as f64;
    let a12 = m[9] as f64;
    let a20 = m[2] as f64;
    let a21 = m[6] as f64;
    let a22 = m[10] as f64;
    a00 * (a11 * a22 - a12 * a21) - a01 * (a10 * a22 - a12 * a20) + a02 * (a10 * a21 - a11 * a20)
}

fn resolve_roots(scene: &StageScene) -> Vec<usize> {
    if !scene.root_nodes.is_empty() {
        return scene.root_nodes.clone();
    }
    let mut is_child = vec![false; scene.nodes.len()];
    for nd in &scene.nodes {
        for &c in &nd.children {
            if c < is_child.len() {
                is_child[c] = true;
            }
        }
    }
    let roots: Vec<usize> = (0..scene.nodes.len()).filter(|i| !is_child[*i]).collect();
    if roots.is_empty() {
        (0..scene.nodes.len()).collect()
    } else {
        roots
    }
}

/// Computes exact `(unique_weight, rendered_weight)` per mesh mirroring `merge::compute_instancing_stats`
/// so scene-level budget checks match final GLB GPU instancing counts (including mirrored parity batches).
fn compute_mesh_budget_weights(
    scene: &StageScene,
    preserve_instances: bool,
    min_instances: usize,
) -> (Vec<usize>, Vec<usize>) {
    let n = scene.meshes.len();
    let mut unique_w = vec![0usize; n];
    let mut rendered_w = vec![0usize; n];
    let min_inst = min_instances.max(2);

    if scene.nodes.is_empty() {
        unique_w.fill(1);
        rendered_w.fill(1);
        return (unique_w, rendered_w);
    }

    let mut eligible_pos = vec![false; n];
    let mut eligible_neg = vec![false; n];
    let mut eligible_cnt = vec![0usize; n];
    let mut non_inst_cnt = vec![0usize; n];
    let mut ext_rendered = vec![0usize; n];
    let mut ext_unique = vec![0usize; n];

    const ID: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ];

    struct WalkCtx<'a> {
        scene: &'a StageScene,
        eligible_pos: &'a mut [bool],
        eligible_neg: &'a mut [bool],
        eligible_cnt: &'a mut [usize],
        non_inst_cnt: &'a mut [usize],
        ext_rendered: &'a mut [usize],
        ext_unique: &'a mut [usize],
        visited: HashSet<usize>,
    }

    fn walk(ctx: &mut WalkCtx<'_>, node_idx: usize, parent_mat: &[f32; 16], parent_anim: bool) {
        if node_idx >= ctx.scene.nodes.len() || !ctx.visited.insert(node_idx) {
            return;
        }
        let nd = &ctx.scene.nodes[node_idx];
        let world = mul_mat4(parent_mat, &nd.matrix);
        let anim = parent_anim || nd.is_animated;
        if let Some(mi) = nd.mesh_index {
            if let Some(mesh) = ctx.scene.meshes.get(mi) {
                let mat = mesh.material_index.and_then(|i| ctx.scene.materials.get(i));
                let excluded = anim
                    || mesh.has_skin_or_morph
                    || is_led_display_surface(mesh, &nd.name, mat)
                    || !is_affine_mat4(&world);
                if !nd.gpu_instances.is_empty() && !excluded {
                    let ic = nd.gpu_instances.len();
                    let mut has_pos = false;
                    let mut has_neg = false;
                    for inst in &nd.gpu_instances {
                        let iw = mul_mat4(&world, &trs_to_mat4(inst));
                        if det3x3_f64(&iw) < 0.0 {
                            has_neg = true;
                        } else {
                            has_pos = true;
                        }
                        if has_pos && has_neg {
                            break;
                        }
                    }
                    let batches = usize::from(has_pos) + usize::from(has_neg);
                    ctx.ext_rendered[mi] += ic;
                    ctx.ext_unique[mi] += batches;
                } else if !nd.gpu_instances.is_empty() {
                    let ic = nd.gpu_instances.len();
                    ctx.non_inst_cnt[mi] += ic;
                } else if !excluded {
                    ctx.eligible_cnt[mi] += 1;
                    if det3x3_f64(&world) < 0.0 {
                        ctx.eligible_neg[mi] = true;
                    } else {
                        ctx.eligible_pos[mi] = true;
                    }
                } else {
                    ctx.non_inst_cnt[mi] += 1;
                }
            }
        }
        for &ch in &nd.children {
            walk(ctx, ch, &world, anim);
        }
        ctx.visited.remove(&node_idx);
    }

    let roots = resolve_roots(scene);
    let mut ctx = WalkCtx {
        scene,
        eligible_pos: &mut eligible_pos,
        eligible_neg: &mut eligible_neg,
        eligible_cnt: &mut eligible_cnt,
        non_inst_cnt: &mut non_inst_cnt,
        ext_rendered: &mut ext_rendered,
        ext_unique: &mut ext_unique,
        visited: HashSet::new(),
    };
    for r in roots {
        walk(&mut ctx, r, &ID, false);
    }

    for i in 0..n {
        let total = eligible_cnt[i] + non_inst_cnt[i] + ext_rendered[i];
        rendered_w[i] = total;
        if preserve_instances && eligible_cnt[i] >= min_inst {
            let batches = usize::from(eligible_pos[i]) + usize::from(eligible_neg[i]);
            unique_w[i] = batches + non_inst_cnt[i] + ext_unique[i];
        } else {
            unique_w[i] = eligible_cnt[i] + non_inst_cnt[i] + ext_unique[i];
        }
    }
    (unique_w, rendered_w)
}

fn compute_world_weld_eps(positions: &[[f32; 3]], world_mm_scale: f32) -> f32 {
    let mut max_abs = 0.0f64;
    for &p in positions {
        if p[0].is_finite() && p[1].is_finite() && p[2].is_finite() {
            max_abs = max_abs
                .max((p[0] as f64).abs())
                .max((p[1] as f64).abs())
                .max((p[2] as f64).abs());
        }
    }
    (0.1f64 / (world_mm_scale as f64).max(1e-6))
        .max(max_abs * 1e-5)
        .clamp(1e-7, 1e-4) as f32
}

fn has_open_borders(indices: &[u32]) -> bool {
    let mut edges: HashMap<(u32, u32), u32> = HashMap::with_capacity(indices.len());
    for tri in indices.as_chunks::<3>().0 {
        let pair_list = [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])];
        for (a, b) in pair_list {
            let key = if a < b { (a, b) } else { (b, a) };
            *edges.entry(key).or_insert(0) += 1;
        }
    }
    edges.values().any(|&c| c == 1)
}

fn stage_mesh_from_welded(template: &StageMesh, opt: crate::meshopt_facade::CompactOptimizedMesh) -> StageMesh {
    StageMesh {
        id: template.id,
        name: template.name.clone(),
        positions: opt.positions,
        normals: opt.normals,
        uvs: opt.uvs,
        uvs_1: opt.uvs_1,
        tangents: opt.tangents,
        colors: opt.colors,
        indices: opt.indices,
        material_index: template.material_index,
        has_skin_or_morph: template.has_skin_or_morph,
    }
}

fn optimize_original_mesh_from_welded(
    orig: &StageMesh,
    welded: &WeldedMesh,
    world_mm_scale: f32,
) -> StageMesh {
    if orig.indices.len() != welded.indices.len() || !welded.indices.len().is_multiple_of(3) {
        return orig.clone();
    }
    let scale_sq = (world_mm_scale as f64) * (world_mm_scale as f64);
    let mut clean_indices = Vec::with_capacity(welded.indices.len());
    for (o_tri, w_tri) in orig
        .indices
        .as_chunks::<3>()
        .0
        .iter()
        .zip(welded.indices.as_chunks::<3>().0.iter())
    {
        let wa = w_tri[0] as usize;
        let wb = w_tri[1] as usize;
        let wc = w_tri[2] as usize;
        let w_degen = wa == wb
            || wb == wc
            || wc == wa
            || tri_area_sq_f64(
                welded.positions[wa],
                welded.positions[wb],
                welded.positions[wc],
            ) <= 1e-24;
        if w_degen {
            let orig_area_mm2 = tri_area_sq_f64(
                orig.positions[o_tri[0] as usize],
                orig.positions[o_tri[1] as usize],
                orig.positions[o_tri[2] as usize],
            )
            .sqrt()
                * scale_sq;
            if orig_area_mm2 <= 1e-9 {
                continue;
            }
            return orig.clone();
        }
        clean_indices.extend_from_slice(w_tri);
    }
    if clean_indices.is_empty() {
        return orig.clone();
    }
    if let Ok((pos, nrm, uv, uv1, tan, col, idx)) = optimize_cache_and_fetch_ext(
        &welded.positions,
        &welded.normals,
        &welded.uvs,
        &welded.uvs_1,
        &welded.tangents,
        &welded.colors,
        &clean_indices,
    ) {
        if idx.len() == clean_indices.len() {
            return StageMesh {
                id: orig.id,
                name: orig.name.clone(),
                positions: pos,
                normals: nrm,
                uvs: uv,
                uvs_1: uv1,
                tangents: tan,
                colors: col,
                indices: idx,
                material_index: orig.material_index,
                has_skin_or_morph: orig.has_skin_or_morph,
            };
        }
    }
    orig.clone()
}

fn optimize_original_mesh(orig: &StageMesh, world_mm_scale: f32) -> StageMesh {
    let weld_eps = compute_world_weld_eps(&orig.positions, world_mm_scale);
    if let Ok(welded) = weld_mesh(orig, weld_eps) {
        return optimize_original_mesh_from_welded(orig, &welded, world_mm_scale);
    }
    orig.clone()
}

fn matching_welded_components(
    oc: &SurfaceComponent,
    welded_comps: &[SurfaceComponent],
    world_mm_scale: f32,
    pad_local: f32,
) -> Vec<usize> {
    let tol_local = (2.0 / world_mm_scale.max(1e-6)).max(1e-4);
    let exact: Vec<usize> = welded_comps
        .iter()
        .enumerate()
        .filter_map(|(wci, wc)| {
            let ok = (0..3).all(|k| {
                (oc.aabb.min[k] - wc.aabb.min[k]).abs() <= tol_local
                    && (oc.aabb.max[k] - wc.aabb.max[k]).abs() <= tol_local
            });
            ok.then_some(wci)
        })
        .collect();
    if !exact.is_empty() {
        return exact;
    }

    let mut best: Option<(usize, f32)> = None;
    for (wci, wc) in welded_comps.iter().enumerate() {
        let overlaps = oc.aabb.min[0] - pad_local <= wc.aabb.max[0]
            && oc.aabb.max[0] + pad_local >= wc.aabb.min[0]
            && oc.aabb.min[1] - pad_local <= wc.aabb.max[1]
            && oc.aabb.max[1] + pad_local >= wc.aabb.min[1]
            && oc.aabb.min[2] - pad_local <= wc.aabb.max[2]
            && oc.aabb.max[2] + pad_local >= wc.aabb.min[2];
        if !overlaps {
            continue;
        }
        let dist: f32 = (0..3)
            .map(|k| (oc.aabb.min[k] - wc.aabb.min[k]).abs() + (oc.aabb.max[k] - wc.aabb.max[k]).abs())
            .sum();
        if best.is_none_or(|(bi, bd)| dist < bd - 1e-6 || ((dist - bd).abs() <= 1e-6 && wci < bi)) {
            best = Some((wci, dist));
        }
    }
    best.map(|(wci, _)| vec![wci]).unwrap_or_default()
}

/// Simplifies a single detached welded component down to a cheap intact proxy (2–4 tris target)
/// so vanished feathers/petals/bars are rescued cheaply instead of snapping back to full original.
fn simplify_single_component_cheap(
    welded: &WeldedMesh,
    comp: &SurfaceComponent,
    eps_local: f32,
    protect_uv: bool,
) -> Option<Vec<u32>> {
    if comp.tri_indices.len() < 8 {
        return None;
    }
    let has_uv1 = !welded.uvs_1.is_empty();
    let has_tan = !welded.tangents.is_empty();
    let mut global_to_local: HashMap<u32, u32> = HashMap::with_capacity(comp.tri_indices.len() * 2);
    let mut local_to_global: Vec<u32> = Vec::with_capacity(comp.tri_indices.len() * 2);
    let mut pos = Vec::new();
    let mut nrm = Vec::new();
    let mut uv = Vec::new();
    let mut uv1 = Vec::new();
    let mut tan = Vec::new();
    let mut local_idx = Vec::with_capacity(comp.tri_indices.len() * 3);

    for &t in &comp.tri_indices {
        let b = t * 3;
        for k in 0..3 {
            let gv = welded.indices[b + k];
            let lv = *global_to_local.entry(gv).or_insert_with(|| {
                let id = local_to_global.len() as u32;
                let gi = gv as usize;
                local_to_global.push(gv);
                pos.push(welded.positions[gi]);
                nrm.push(welded.normals[gi]);
                uv.push(welded.uvs[gi]);
                if has_uv1 {
                    uv1.push(welded.uvs_1[gi]);
                }
                if has_tan {
                    tan.push(welded.tangents[gi]);
                }
                id
            });
            local_idx.push(lv);
        }
    }

    let open = has_open_borders(&local_idx);
    let target_idx = if open { 6 } else { 12 };
    let attempts = [
        (eps_local, false),
        (eps_local * 0.25, false),
        (eps_local * 0.10, false),
        (eps_local * 0.04, false),
        (eps_local, true),
    ];
    for (err, lock_b) in attempts {
        if let Ok(Some((sim, _))) = simplify_world_error_raw(
            &pos,
            &nrm,
            &uv,
            &uv1,
            &tan,
            &local_idx,
            None,
            target_idx,
            err.max(1e-7),
            lock_b,
            protect_uv,
        ) {
            if sim.len() >= 6 && sim.len() < local_idx.len() {
                let mapped: Vec<u32> = sim.into_iter().map(|lv| local_to_global[lv as usize]).collect();
                return Some(mapped);
            }
        }
    }
    None
}

fn apply_component_restore(
    sim_indices: &[u32],
    welded: &WeldedMesh,
    welded_comps: &[SurfaceComponent],
    vert_to_comp: &[u32],
    restore_comp: &[bool],
    best_comp_indices: Option<&[Vec<u32>]>,
    force_orig: &[bool],
) -> Vec<u32> {
    let mut out = Vec::with_capacity(sim_indices.len() + 64);
    for tri in sim_indices.as_chunks::<3>().0 {
        let c = vert_to_comp
            .get(tri[0] as usize)
            .copied()
            .unwrap_or(u32::MAX);
        if c != u32::MAX && restore_comp.get(c as usize).copied().unwrap_or(false) {
            continue;
        }
        out.extend_from_slice(tri);
    }
    for (ci, comp) in welded_comps.iter().enumerate() {
        if restore_comp.get(ci).copied().unwrap_or(false) {
            let use_best = !force_orig.get(ci).copied().unwrap_or(false)
                && best_comp_indices
                    .and_then(|s| s.get(ci))
                    .is_some_and(|v| !v.is_empty());
            if use_best {
                if let Some(best) = best_comp_indices.and_then(|s| s.get(ci)) {
                    out.extend_from_slice(best);
                    continue;
                }
            }
            for &t in &comp.tri_indices {
                let b = t * 3;
                out.push(welded.indices[b]);
                out.push(welded.indices[b + 1]);
                out.push(welded.indices[b + 2]);
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_protected_candidate(
    orig: &StageMesh,
    welded: &WeldedMesh,
    welded_comps: &[SurfaceComponent],
    vert_to_comp: &[u32],
    cache: &OrigMeshCache<'_>,
    eps_mm: f32,
    target_index_count: usize,
    lock_border: bool,
    protect_uv: bool,
    protect_large_components: bool,
    mut best_comp_indices: Option<&mut [Vec<u32>]>,
    measure_us: &AtomicU64,
) -> Result<Option<Candidate>, OptError> {
    let eps_local = (eps_mm / cache.world_mm_scale).max(1e-7);
    let allow_empty = cache.world_extent_m * 1000.0 < TINY_PRUNE_LIMIT_MM;
    let raw_opt = simplify_world_error_raw(
        &welded.positions,
        &welded.normals,
        &welded.uvs,
        &welded.uvs_1,
        &welded.tangents,
        &welded.indices,
        None,
        target_index_count.max(3),
        eps_local,
        lock_border,
        protect_uv,
    )?;

    // Whole-mesh disappearance guard for >= 2cm meshes: if raw output collapsed to 0 tris or < 5%
    // area, retry with border lock, then target-capped QEM, then per-component cheap rescue.
    let mut effective_raw = raw_opt;
    if !allow_empty {
        let too_tiny = match &effective_raw {
            None => false, // couldn't simplify (already >= orig); let caller decide on lock_border retry
            Some((ridx, _)) => {
                ridx.is_empty()
                    || (cache.orig_area > 1e-18
                        && compute_surface_area(&welded.positions, ridx) < cache.orig_area * 0.05)
            }
        };
        if too_tiny {
            let mut rescued = None;
            if !lock_border {
                if let Ok(Some((r2, e2))) = simplify_world_error_raw(
                    &welded.positions,
                    &welded.normals,
                    &welded.uvs,
                    &welded.uvs_1,
                    &welded.tangents,
                    &welded.indices,
                    None,
                    target_index_count.max(3),
                    eps_local,
                    true,
                    protect_uv,
                ) {
                    if !r2.is_empty()
                        && (cache.orig_area <= 1e-18
                            || compute_surface_area(&welded.positions, &r2)
                                >= cache.orig_area * 0.05)
                    {
                        rescued = Some((r2, e2));
                    }
                }
            }
            if rescued.is_none() && welded_comps.len() > 1 {
                let mut combined = Vec::new();
                for (ci, comp) in welded_comps.iter().enumerate() {
                    if let Some(cheap) =
                        simplify_single_component_cheap(welded, comp, eps_local, protect_uv)
                    {
                        if let Some(bs) = best_comp_indices.as_deref_mut() {
                            if bs[ci].is_empty() || cheap.len() < bs[ci].len() {
                                bs[ci] = cheap.clone();
                            }
                        }
                        combined.extend_from_slice(&cheap);
                    } else if let Some(best) = best_comp_indices
                        .as_deref()
                        .and_then(|s| s.get(ci))
                        .filter(|v| !v.is_empty())
                    {
                        combined.extend_from_slice(best);
                    } else {
                        for &t in &comp.tri_indices {
                            let b = t * 3;
                            combined.push(welded.indices[b]);
                            combined.push(welded.indices[b + 1]);
                            combined.push(welded.indices[b + 2]);
                        }
                    }
                }
                if !combined.is_empty()
                    && combined.len() < welded.indices.len()
                    && (cache.orig_area <= 1e-18
                        || compute_surface_area(&welded.positions, &combined)
                            >= cache.orig_area * 0.05)
                {
                    rescued = Some((combined, eps_local));
                }
            }
            if rescued.is_none() {
                let rescue_target_tris = (orig.tri_count() / 10).clamp(12, 240);
                if let Ok(Some((r3, e3))) = simplify_world_error_raw(
                    &welded.positions,
                    &welded.normals,
                    &welded.uvs,
                    &welded.uvs_1,
                    &welded.tangents,
                    &welded.indices,
                    None,
                    rescue_target_tris.saturating_mul(3),
                    eps_local,
                    false,
                    protect_uv,
                ) {
                    if !r3.is_empty()
                        && r3.len() < welded.indices.len()
                        && (cache.orig_area <= 1e-18
                            || compute_surface_area(&welded.positions, &r3)
                                >= cache.orig_area * 0.05)
                    {
                        rescued = Some((r3, e3));
                    }
                }
            }
            effective_raw = rescued;
        }
    }

    let Some((raw_indices, actual_error)) = effective_raw else {
        return Ok(None);
    };

    let mut working_indices = raw_indices;
    let num_wcomps = welded_comps.len();
    let mut restore_comp = vec![false; num_wcomps];
    let mut force_orig = vec![false; num_wcomps];
    let mut cheap_tried = vec![false; num_wcomps];
    let mut restored_any = false;

    if protect_large_components && num_wcomps > 0 {
        let mut surv_tris = vec![0usize; num_wcomps];
        for tri in working_indices.as_chunks::<3>().0 {
            let c = vert_to_comp
                .get(tri[0] as usize)
                .copied()
                .unwrap_or(u32::MAX);
            if c != u32::MAX {
                surv_tris[c as usize] += 1;
            }
        }
        for (ci, comp) in welded_comps.iter().enumerate() {
            if comp.tri_indices.len() < QUALITY_LOST_COMP_MIN_TRIS {
                continue;
            }
            let comp_ext_mm = comp.aabb.max_extent() * cache.world_mm_scale;
            if comp_ext_mm <= cache.threshold_mm {
                continue;
            }
            if surv_tris[ci] == 0 {
                restore_comp[ci] = true;
                restored_any = true;
                let has_tiny_cached = best_comp_indices
                    .as_deref()
                    .and_then(|s| s.get(ci))
                    .is_some_and(|v| !v.is_empty() && v.len() <= CHEAP_RESCUE_MAX_IDX);
                if !has_tiny_cached {
                    cheap_tried[ci] = true;
                    if let Some(cheap) =
                        simplify_single_component_cheap(welded, comp, eps_local, protect_uv)
                    {
                        if let Some(bs) = best_comp_indices.as_deref_mut() {
                            if bs[ci].is_empty() || cheap.len() < bs[ci].len() {
                                bs[ci] = cheap;
                            }
                        }
                    }
                }
            }
        }
        if restored_any {
            working_indices = apply_component_restore(
                &working_indices,
                welded,
                welded_comps,
                vert_to_comp,
                &restore_comp,
                best_comp_indices.as_deref(),
                &force_orig,
            );
        }
    }

    if working_indices.is_empty() {
        return Ok(None);
    }
    let compact = compact_and_optimize_indices_ext(
        &welded.positions,
        &welded.normals,
        &welded.uvs,
        &welded.uvs_1,
        &welded.tangents,
        &welded.colors,
        &working_indices,
    )?;
    let mut cand_mesh = stage_mesh_from_welded(orig, compact);
    let t_m = Instant::now();
    let (mut q_item, mut lost_orig) = cache.measure_candidate(&cand_mesh, false);
    measure_us.fetch_add(t_m.elapsed().as_micros() as u64, Ordering::Relaxed);

    // Second-chance exact repair: try cheap per-component rescue first, then cached intact
    // simplified component, escalating to original only if still drifted.
    if protect_large_components && !lost_orig.is_empty() && num_wcomps > 0 {
        let pad_local = (0.5 * cache.threshold_mm) / cache.world_mm_scale;
        let mut added = false;
        for &oi in &lost_orig {
            let oc = &cache.orig_comps[oi];
            for wci in matching_welded_components(oc, welded_comps, cache.world_mm_scale, pad_local) {
                let wc = &welded_comps[wci];
                if !force_orig[wci]
                    && wc.tri_indices.len() >= QUALITY_LOST_COMP_MIN_TRIS
                    && wc.aabb.max_extent() * cache.world_mm_scale > cache.threshold_mm
                {
                    if !cheap_tried[wci] {
                        cheap_tried[wci] = true;
                        if let Some(cheap) = simplify_single_component_cheap(
                            welded,
                            wc,
                            eps_local * 0.5,
                            protect_uv,
                        ) {
                            let prev_len = best_comp_indices
                                .as_deref()
                                .and_then(|s| s.get(wci))
                                .map_or(usize::MAX, |v| if v.is_empty() { usize::MAX } else { v.len() });
                            if cheap.len() < prev_len {
                                if let Some(bs) = best_comp_indices.as_deref_mut() {
                                    bs[wci] = cheap;
                                }
                                restore_comp[wci] = true;
                                added = true;
                                continue;
                            }
                        }
                    }
                    restore_comp[wci] = true;
                    force_orig[wci] = true;
                    added = true;
                }
            }
        }
        if added {
            working_indices = apply_component_restore(
                &working_indices,
                welded,
                welded_comps,
                vert_to_comp,
                &restore_comp,
                best_comp_indices.as_deref(),
                &force_orig,
            );
            let compact2 = compact_and_optimize_indices_ext(
                &welded.positions,
                &welded.normals,
                &welded.uvs,
                &welded.uvs_1,
                &welded.tangents,
                &welded.colors,
                &working_indices,
            )?;
            cand_mesh = stage_mesh_from_welded(orig, compact2);
            let t_m2 = Instant::now();
            let (q2, lost2) = cache.measure_candidate(&cand_mesh, false);
            measure_us.fetch_add(t_m2.elapsed().as_micros() as u64, Ordering::Relaxed);
            q_item = q2;
            lost_orig = lost2;
        }
    }

    // Independent per-component caching: cache every surviving non-overlapping component even if
    // another component in the same mesh drifted.
    if protect_large_components && num_wcomps > 0 {
        if let Some(best_slice) = best_comp_indices {
            let mut overlaps_lost = vec![false; num_wcomps];
            if !lost_orig.is_empty() {
                let pad_local = (0.5 * cache.threshold_mm) / cache.world_mm_scale;
                for &oi in &lost_orig {
                    let oc = &cache.orig_comps[oi];
                    for wci in
                        matching_welded_components(oc, welded_comps, cache.world_mm_scale, pad_local)
                    {
                        overlaps_lost[wci] = true;
                    }
                }
            }
            let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); num_wcomps];
            for tri in working_indices.as_chunks::<3>().0 {
                let c = vert_to_comp
                    .get(tri[0] as usize)
                    .copied()
                    .unwrap_or(u32::MAX);
                if c != u32::MAX && !overlaps_lost[c as usize] {
                    buckets[c as usize].extend_from_slice(tri);
                }
            }
            for (ci, bucket) in buckets.into_iter().enumerate() {
                if bucket.len() < 6 {
                    continue;
                }
                let cur_best_len = if best_slice[ci].is_empty() {
                    welded_comps[ci].tri_indices.len() * 3
                } else {
                    best_slice[ci].len()
                };
                if bucket.len() < cur_best_len {
                    best_slice[ci] = bucket;
                }
            }
        }
    }

    let tris = cand_mesh.tri_count();
    if tris == 0 && !allow_empty {
        return Ok(None);
    }

    let reason = if restored_any {
        "world_error_protected"
    } else if lock_border {
        "world_error_border_locked"
    } else {
        "world_error"
    };
    Ok(Some(Candidate {
        mesh: cand_mesh,
        tris,
        eps_mm,
        actual_error,
        quality: q_item,
        reason,
    }))
}

/// Keeps strictly non-dominated `(tris ASC, p95_mm/edge_p95_mm ASC)` candidates while protecting
/// passing levels and intermediate rim/edge/normal improvements until imperceptible quality is met.
fn prune_pareto_frontier(mut cands: Vec<Candidate>) -> Vec<Candidate> {
    cands.sort_by(|a, b| {
        a.tris
            .cmp(&b.tris)
            .then_with(|| a.quality.degraded.cmp(&b.quality.degraded))
            .then_with(|| {
                a.quality
                    .p95_mm
                    .partial_cmp(&b.quality.p95_mm)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                a.quality
                    .edge_p95_mm
                    .partial_cmp(&b.quality.edge_p95_mm)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                a.quality
                    .max_mm
                    .partial_cmp(&b.quality.max_mm)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let mut frontier: Vec<Candidate> = Vec::with_capacity(cands.len());
    let mut best_any_p95 = f32::INFINITY;
    let mut best_any_edge = f32::INFINITY;
    let mut best_passing_p95 = f32::INFINITY;
    let mut best_passing_edge = f32::INFINITY;
    let mut best_passing_max = f32::INFINITY;
    let mut best_passing_enorm = f32::INFINITY;
    let mut has_imperceptible = false;
    for c in cands {
        let p95 = c.quality.p95_mm;
        let edge = c.quality.edge_p95_mm;
        let imp = is_imperceptible_quality(&c.quality);
        if imp && !has_imperceptible {
            has_imperceptible = true;
            if !c.quality.degraded {
                best_passing_p95 = best_passing_p95.min(p95);
                best_passing_edge = best_passing_edge.min(edge);
                best_passing_max = best_passing_max.min(c.quality.max_mm);
                best_passing_enorm = best_passing_enorm.min(c.quality.edge_normal_p95_deg);
            }
            best_any_p95 = best_any_p95.min(p95);
            best_any_edge = best_any_edge.min(edge);
            frontier.push(c);
            continue;
        }
        if !c.quality.degraded {
            let improves_p95 = p95 + 1e-4 < best_passing_p95;
            let improves_edge = edge + 1e-4 < best_passing_edge;
            let improves_max = !has_imperceptible
                && best_passing_max > IMPERCEPTIBLE_MAX_MM
                && c.quality.max_mm + 0.1 < best_passing_max;
            let improves_enorm = !has_imperceptible
                && best_passing_enorm > IMPERCEPTIBLE_NORMAL_P95_DEG
                && c.quality.edge_normal_p95_deg + 0.5 < best_passing_enorm;
            if frontier.is_empty() || improves_p95 || improves_edge || improves_max || improves_enorm {
                best_passing_p95 = best_passing_p95.min(p95);
                best_passing_edge = best_passing_edge.min(edge);
                best_passing_max = best_passing_max.min(c.quality.max_mm);
                best_passing_enorm = best_passing_enorm.min(c.quality.edge_normal_p95_deg);
                best_any_p95 = best_any_p95.min(p95);
                best_any_edge = best_any_edge.min(edge);
                frontier.push(c);
            }
        } else if frontier.is_empty() || p95 + 1e-4 < best_any_p95 || edge + 1e-4 < best_any_edge {
            best_any_p95 = best_any_p95.min(p95);
            best_any_edge = best_any_edge.min(edge);
            frontier.push(c);
        }
    }
    frontier
}

fn totals_for_selection(preps: &[MeshBudgetPrep], sel: &[usize]) -> (usize, usize) {
    let mut u = 0usize;
    let mut r = 0usize;
    for (i, p) in preps.iter().enumerate() {
        let tris = p.all_levels[sel[i]].tris;
        u = u.saturating_add(tris.saturating_mul(p.unique_weight));
        r = r.saturating_add(tris.saturating_mul(p.rendered_weight));
    }
    (u, r)
}

fn select_for_common_e(
    preps: &[MeshBudgetPrep],
    e: f32,
    require_passing: bool,
    out_sel: &mut [usize],
) {
    for (i, p) in preps.iter().enumerate() {
        let pick = if e.is_infinite() {
            if require_passing {
                p.all_levels
                    .iter()
                    .position(|c| !c.quality.degraded)
                    .unwrap_or(p.all_levels.len() - 1)
            } else {
                0
            }
        } else {
            p.all_levels
                .iter()
                .position(|c| {
                    (c.quality.p95_mm <= e + 1e-4 && (!require_passing || !c.quality.degraded))
                        || is_imperceptible_quality(&c.quality)
                })
                .unwrap_or(p.all_levels.len() - 1)
        };
        out_sel[i] = pick;
    }
}

fn find_smallest_common_e(
    preps: &[MeshBudgetPrep],
    budget_unique: usize,
    budget_rendered: usize,
    require_passing: bool,
) -> (bool, f32, f32, Vec<usize>) {
    let mut distinct_e: Vec<f32> = Vec::new();
    for p in preps {
        for c in &p.all_levels {
            if c.quality.p95_mm.is_finite() && (!require_passing || !c.quality.degraded) {
                distinct_e.push(c.quality.p95_mm);
            }
        }
    }
    distinct_e.push(0.0);
    distinct_e.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    distinct_e.dedup_by(|a, b| (*a - *b).abs() <= 1e-4);

    let mut sel = vec![0usize; preps.len()];
    let mut prev_e = 0.0f32;
    for &e in &distinct_e {
        select_for_common_e(preps, e, require_passing, &mut sel);
        let (u, r) = totals_for_selection(preps, &sel);
        if u <= budget_unique && r <= budget_rendered {
            return (true, prev_e, e, sel);
        }
        prev_e = e;
    }
    select_for_common_e(preps, f32::INFINITY, require_passing, &mut sel);
    (false, prev_e, f32::INFINITY, sel)
}

/// Allocates unused budget in two passes without ever turning a passing mesh into a degraded mesh:
/// 1) Surface accuracy first (`p95_mm > IMPERCEPTIBLE_P95_MM`), maximizing area-weighted `delta_p95 / cost`.
/// 2) Edge, max-spike, normal, and UV polish for any remaining non-imperceptible mesh using spare headroom.
fn greedy_upgrade_in_headroom(
    preps: &[MeshBudgetPrep],
    sel: &mut [usize],
    budget_unique: usize,
    budget_rendered: usize,
) {
    let (mut cur_u, mut cur_r) = totals_for_selection(preps, sel);
    for pass in 0..2u8 {
        loop {
            if cur_u > budget_unique || cur_r > budget_rendered {
                return;
            }
            let rem_u = budget_unique.saturating_sub(cur_u);
            let rem_r = budget_rendered.saturating_sub(cur_r);
            let mut best: Option<(usize, usize, f64, usize, usize)> = None;

            for (i, p) in preps.iter().enumerate() {
                let ci = sel[i];
                if ci + 1 >= p.all_levels.len() {
                    continue;
                }
                let cur_c = &p.all_levels[ci];
                if is_imperceptible_quality(&cur_c.quality) {
                    continue;
                }
                if pass == 0 && cur_c.quality.p95_mm <= IMPERCEPTIBLE_P95_MM {
                    continue;
                }
                let nxt_idx = if !cur_c.quality.degraded {
                    match p.all_levels[(ci + 1)..]
                        .iter()
                        .position(|c| !c.quality.degraded)
                    {
                        Some(off) => ci + 1 + off,
                        None => continue,
                    }
                } else {
                    ci + 1
                };
                let nxt_c = &p.all_levels[nxt_idx];
                let dt = nxt_c.tris.saturating_sub(cur_c.tris);
                if dt == 0 {
                    continue;
                }
                let du = dt.saturating_mul(p.unique_weight);
                let dr = dt.saturating_mul(p.rendered_weight);
                if du > rem_u || dr > rem_r {
                    continue;
                }
                let dp = if pass == 0 {
                    let d = (cur_c.quality.p95_mm - nxt_c.quality.p95_mm).max(0.0) as f64;
                    if d <= 1e-9 && cur_c.quality.degraded == nxt_c.quality.degraded {
                        continue;
                    }
                    d
                } else {
                    let dp_eff = (effective_p95_mm(&cur_c.quality)
                        - effective_p95_mm(&nxt_c.quality))
                    .max(0.0) as f64;
                    let dp_max = (((cur_c.quality.max_mm - IMPERCEPTIBLE_MAX_MM).max(0.0)
                        - (nxt_c.quality.max_mm - IMPERCEPTIBLE_MAX_MM).max(0.0))
                    .max(0.0)
                        * 0.25) as f64;
                    let cur_n = cur_c
                        .quality
                        .normal_p95_deg
                        .max(cur_c.quality.edge_normal_p95_deg);
                    let nxt_n = nxt_c
                        .quality
                        .normal_p95_deg
                        .max(nxt_c.quality.edge_normal_p95_deg);
                    let dp_norm = (((cur_n - IMPERCEPTIBLE_NORMAL_P95_DEG).max(0.0)
                        - (nxt_n - IMPERCEPTIBLE_NORMAL_P95_DEG).max(0.0))
                    .max(0.0)
                        * 0.05) as f64;
                    let mut d = dp_eff + dp_max + dp_norm;
                    if d <= 1e-9 && cur_c.quality.degraded == nxt_c.quality.degraded {
                        if is_imperceptible_quality(&nxt_c.quality) {
                            d = 1e-4;
                        } else {
                            continue;
                        }
                    }
                    d
                };
                let visual_gain =
                    p.world_area_m2.max(1e-6) * (p.rendered_weight.max(1) as f64) * dp;
                let cost = (du as f64 / budget_unique.max(1) as f64)
                    + (dr as f64 / budget_rendered.max(1) as f64);
                let score = visual_gain / cost.max(1e-12);
                let better = match best {
                    None => true,
                    Some((bi, _, bscore, _, bdr)) => {
                        score > bscore + 1e-12
                            || ((score - bscore).abs() <= 1e-12
                                && (dr < bdr || (dr == bdr && i < bi)))
                    }
                };
                if better {
                    best = Some((i, nxt_idx, score, du, dr));
                }
            }

            let Some((pick, nxt_idx, _, du, dr)) = best else {
                break;
            };
            sel[pick] = nxt_idx;
            cur_u = cur_u.saturating_add(du);
            cur_r = cur_r.saturating_add(dr);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn simplify_scene_world_error<F>(
    scene: &mut StageScene,
    locked_set: &HashSet<usize>,
    mesh_world_scales: &[f32],
    meters_per_unit: f32,
    world_extents_m: &[f32],
    config: &JobConfig,
    cancel: &CancelToken,
    on_progress: &mut F,
) -> Result<WorldErrorOutput, OptError>
where
    F: FnMut(ProgressEvent) + Send,
{
    let started = Instant::now();
    let measure_us = AtomicU64::new(0);
    let work_us = AtomicU64::new(0);
    let total_meshes = scene.meshes.len();
    let min_inst = config.instance_min_count.max(2);
    let (unique_weights, rendered_weights) =
        compute_mesh_budget_weights(scene, config.preserve_instances, min_inst);

    on_progress(ProgressEvent {
        phase: "simplify".to_string(),
        done: 0,
        total: total_meshes.max(1),
        message: format!("WorldError: building Pareto levels for {total_meshes} mesh(es)..."),
    });

    // Step 1-3: Parallel per-mesh candidate generation + quality.rs measurement
    let preps: Result<Vec<MeshBudgetPrep>, OptError> = scene
        .meshes
        .par_iter()
        .enumerate()
        .map(|(idx, mesh)| {
            let t_w = Instant::now();
            cancel.check()?;
            let orig_tris = mesh.tri_count();
            let world_scale = mesh_world_scales.get(idx).copied().unwrap_or(1.0);
            let world_mm_scale = (world_scale * meters_per_unit * 1000.0).max(1e-6);
            let world_extent_m = world_extents_m.get(idx).copied().unwrap_or(1.0);
            let limit_mm = quality_p95_threshold_mm(world_extent_m);
            let has_texture = mesh
                .material_index
                .and_then(|mi| scene.materials.get(mi))
                .is_some_and(StageMaterial::has_any_texture);
            let is_locked = locked_set.contains(&idx)
                || mesh.has_skin_or_morph
                || rendered_weights[idx] == 0
                || orig_tris < 12;

            let world_m_scale = (world_mm_scale as f64) * 1e-3;
            let world_area_m2 =
                compute_surface_area(&mesh.positions, &mesh.indices) * world_m_scale * world_m_scale;

            if is_locked {
                let orig_opt_mesh = if orig_tris > 0 {
                    optimize_original_mesh(mesh, world_mm_scale)
                } else {
                    mesh.clone()
                };
                let orig_opt_tris = orig_opt_mesh.tri_count();
                let orig_quality = MeshQualityItem {
                    index: idx,
                    name: mesh.name.clone(),
                    orig_tris,
                    opt_tris: orig_opt_tris,
                    world_extent_m,
                    p50_mm: 0.0,
                    p95_mm: 0.0,
                    p99_mm: 0.0,
                    max_mm: 0.0,
                    fwd_p95_mm: 0.0,
                    rev_p95_mm: 0.0,
                    threshold_mm: limit_mm,
                    normal_p95_deg: 0.0,
                    edge_p95_mm: 0.0,
                    edge_normal_p95_deg: 0.0,
                    uv_p95: None,
                    lost_components: 0,
                    lost_minor_components: 0,
                    prior_p95_mm: 0.0,
                    unchecked_components: 0,
                    area_ratio: 1.0,
                    degraded: false,
                    post_merge: false,
                    restored_original: false,
                };
                let orig_cand = Candidate {
                    mesh: orig_opt_mesh,
                    tris: orig_opt_tris,
                    eps_mm: 0.0,
                    actual_error: 0.0,
                    quality: orig_quality,
                    reason: if locked_set.contains(&idx) {
                        "locked"
                    } else {
                        "original"
                    },
                };
                return Ok(MeshBudgetPrep {
                    unique_weight: unique_weights[idx],
                    rendered_weight: rendered_weights[idx],
                    limit_mm,
                    world_extent_m,
                    world_mm_scale,
                    world_area_m2,
                    is_locked: true,
                    has_texture,
                    orig_tris,
                    orig_mesh: mesh.clone(),
                    welded: None,
                    welded_comps: Vec::new(),
                    vert_to_comp: Vec::new(),
                    best_comp_indices: Vec::new(),
                    all_levels: vec![orig_cand],
                });
            }

            let weld_eps = compute_world_weld_eps(&mesh.positions, world_mm_scale);
            let welded = weld_mesh(mesh, weld_eps)?;
            let orig_opt_mesh = if orig_tris > 0 {
                optimize_original_mesh_from_welded(mesh, &welded, world_mm_scale)
            } else {
                mesh.clone()
            };
            let orig_opt_tris = orig_opt_mesh.tri_count();
            let orig_quality = MeshQualityItem {
                index: idx,
                name: mesh.name.clone(),
                orig_tris,
                opt_tris: orig_opt_tris,
                world_extent_m,
                p50_mm: 0.0,
                p95_mm: 0.0,
                p99_mm: 0.0,
                max_mm: 0.0,
                fwd_p95_mm: 0.0,
                rev_p95_mm: 0.0,
                threshold_mm: limit_mm,
                normal_p95_deg: 0.0,
                edge_p95_mm: 0.0,
                edge_normal_p95_deg: 0.0,
                uv_p95: None,
                lost_components: 0,
                lost_minor_components: 0,
                prior_p95_mm: 0.0,
                unchecked_components: 0,
                area_ratio: 1.0,
                degraded: false,
                post_merge: false,
                restored_original: false,
            };
            let orig_cand = Candidate {
                mesh: orig_opt_mesh,
                tris: orig_opt_tris,
                eps_mm: 0.0,
                actual_error: 0.0,
                quality: orig_quality,
                reason: "original",
            };
            let (welded_comps, vert_to_comp) =
                extract_components_with_vertex_map(&welded_as_stage(mesh, &welded), world_mm_scale);
            let t_cache = Instant::now();
            let cache = OrigMeshCache::new(
                idx,
                mesh,
                world_scale,
                meters_per_unit,
                world_extent_m,
                has_texture,
            );
            measure_us.fetch_add(t_cache.elapsed().as_micros() as u64, Ordering::Relaxed);

            let min_useful_savings = ((orig_tris as f32) * 0.05).max(16.0) as usize;
            let mut pool = vec![orig_cand];
            let mut seen_tris: HashSet<usize> = HashSet::new();
            let mut best_comp_indices: Vec<Vec<u32>> = vec![Vec::new(); welded_comps.len()];

            for &eps_mm in COARSE_EPS_MM {
                cancel.check()?;
                let protect = eps_mm <= limit_mm;
                let mut try_border_lock = false;
                if let Some(c) = build_protected_candidate(
                    mesh,
                    &welded,
                    &welded_comps,
                    &vert_to_comp,
                    &cache,
                    eps_mm,
                    3,
                    false,
                    has_texture,
                    protect,
                    Some(&mut best_comp_indices),
                    &measure_us,
                )? {
                    if protect
                        && (c.quality.lost_components > 0
                            || c.quality.edge_p95_mm > eps_mm.max(1.0))
                    {
                        try_border_lock = true;
                    }
                    if orig_tris.saturating_sub(c.tris) >= min_useful_savings
                        && seen_tris.insert(c.tris)
                    {
                        pool.push(c);
                    }
                } else {
                    try_border_lock = true;
                }

                if try_border_lock {
                    if let Some(c) = build_protected_candidate(
                        mesh,
                        &welded,
                        &welded_comps,
                        &vert_to_comp,
                        &cache,
                        eps_mm,
                        3,
                        true,
                        has_texture,
                        protect,
                        Some(&mut best_comp_indices),
                        &measure_us,
                    )? {
                        if orig_tris.saturating_sub(c.tris) >= min_useful_savings
                            && seen_tris.insert(c.tris)
                        {
                            pool.push(c);
                        }
                    }
                }
            }

            // Fill large (>30%) triangle gaps below the lightest passing candidate with
            // target-ratio QEM probes so open-border filigree/cutout meshes can pass
            // `edge_p95_mm <= quality_edge_p95_threshold_mm(limit_mm)` without jumping straight back to original.
            if orig_tris >= 256 {
                let min_pass_tris = pool
                    .iter()
                    .filter(|c| !c.quality.degraded)
                    .map(|c| c.tris)
                    .min()
                    .unwrap_or(orig_tris);
                let max_deg_below = pool
                    .iter()
                    .filter(|c| c.quality.degraded && c.tris < min_pass_tris)
                    .map(|c| c.tris)
                    .max()
                    .unwrap_or(0);
                if min_pass_tris >= 256 && max_deg_below < (min_pass_tris * 70) / 100 {
                    for &ratio in &[0.70f32, 0.55, 0.40, 0.28] {
                        cancel.check()?;
                        let target_tris = ((min_pass_tris as f32) * ratio).round() as usize;
                        if target_tris <= max_deg_below
                            || orig_tris.saturating_sub(target_tris) < min_useful_savings
                        {
                            continue;
                        }
                        if let Some(c) = build_protected_candidate(
                            mesh,
                            &welded,
                            &welded_comps,
                            &vert_to_comp,
                            &cache,
                            limit_mm.max(1.0),
                            target_tris.saturating_mul(3),
                            false,
                            has_texture,
                            true,
                            Some(&mut best_comp_indices),
                            &measure_us,
                        )? {
                            if orig_tris.saturating_sub(c.tris) >= min_useful_savings
                                && seen_tris.insert(c.tris)
                            {
                                pool.push(c);
                            }
                        }
                    }
                }
            }

            let frontier = prune_pareto_frontier(pool);
            work_us.fetch_add(t_w.elapsed().as_micros() as u64, Ordering::Relaxed);
            Ok(MeshBudgetPrep {
                unique_weight: unique_weights[idx],
                rendered_weight: rendered_weights[idx],
                limit_mm,
                world_extent_m,
                world_mm_scale,
                world_area_m2,
                is_locked: false,
                has_texture,
                orig_tris,
                orig_mesh: mesh.clone(),
                welded: Some(welded),
                welded_comps,
                vert_to_comp,
                best_comp_indices,
                all_levels: frontier,
            })
        })
        .collect();
    let mut preps = preps?;
    cancel.check()?;

    // Budgets: default Web uses smooth rendered cap; shape_first uses Web hard cap.
    // When fit_web_budget is on, `ratio` scales min(web_cap, orig_tris) for both unique and rendered
    // triangles so the slider remains meaningful on heavy stages (1.0 = full Web budget).
    let total_orig_unique: usize = preps
        .iter()
        .map(|p| p.orig_tris.saturating_mul(p.unique_weight))
        .sum();
    let total_orig_rendered: usize = preps
        .iter()
        .map(|p| p.orig_tris.saturating_mul(p.rendered_weight))
        .sum();
    let effective_ratio = if config.ratio.is_finite() {
        config.ratio.clamp(0.05, 1.0)
    } else {
        1.0
    };
    let (budget_unique, budget_rendered) = if config.fit_web_budget {
        let web_unique_cap = WEB_STAGE_MAX_TRIS;
        let web_rendered_cap = if config.shape_first {
            if config.preserve_instances {
                WEB_STAGE_MAX_RENDERED_TRIS
            } else {
                WEB_STAGE_MAX_TRIS
            }
        } else if config.preserve_instances {
            WEB_STAGE_SMOOTH_RENDERED_TRIS
        } else {
            WEB_STAGE_MAX_TRIS
        };
        if effective_ratio >= 1.0 - 1e-6 {
            (web_unique_cap, web_rendered_cap)
        } else {
            let base_unique = web_unique_cap.min(total_orig_unique);
            let base_rendered = web_rendered_cap.min(total_orig_rendered);
            let uniq_cap = ((base_unique as f64) * (effective_ratio as f64))
                .round()
                .max(1.0) as usize;
            let rend_cap = ((base_rendered as f64) * (effective_ratio as f64))
                .round()
                .max(1.0) as usize;
            (uniq_cap, rend_cap)
        }
    } else if effective_ratio >= 1.0 - 1e-6 {
        (usize::MAX, usize::MAX)
    } else {
        let target = ((total_orig_rendered as f64) * (effective_ratio as f64))
            .round()
            .max(1.0) as usize;
        (usize::MAX, target)
    };

    // First search for the smallest common E where every mesh also satisfies `!degraded`.
    // Only fall back to uncapped common E if no all-passing solution fits both budgets.
    let mut require_passing = true;
    let (mut found_fit, mut e_lo, mut e_hi, mut sel) =
        find_smallest_common_e(&preps, budget_unique, budget_rendered, true);
    if !found_fit {
        require_passing = false;
        (found_fit, e_lo, e_hi, sel) =
            find_smallest_common_e(&preps, budget_unique, budget_rendered, false);
    }

    // Dynamic coarse extension only if coarsest stop (45 mm) still exceeds budget
    if !found_fit {
        for &ext_eps in EXT_EPS_MM {
            cancel.check()?;
            let prev_totals = totals_for_selection(&preps, &vec![0usize; total_meshes]);
            let extras: Result<Vec<Option<Candidate>>, OptError> = preps
                .par_iter()
                .enumerate()
                .map(|(idx, p)| {
                    if p.is_locked {
                        return Ok(None);
                    }
                    let Some(ref welded) = p.welded else {
                        return Ok(None);
                    };
                    let t_cache = Instant::now();
                    let cache = OrigMeshCache::new(
                        idx,
                        &p.orig_mesh,
                        p.world_mm_scale / (meters_per_unit * 1000.0).max(1e-6),
                        meters_per_unit,
                        p.world_extent_m,
                        p.has_texture,
                    );
                    measure_us.fetch_add(t_cache.elapsed().as_micros() as u64, Ordering::Relaxed);
                    build_protected_candidate(
                        &p.orig_mesh,
                        welded,
                        &p.welded_comps,
                        &p.vert_to_comp,
                        &cache,
                        ext_eps,
                        3,
                        false,
                        p.has_texture,
                        false,
                        None,
                        &measure_us,
                    )
                })
                .collect();
            for (i, opt_c) in extras?.into_iter().enumerate() {
                if let Some(c) = opt_c {
                    let mut pool = std::mem::take(&mut preps[i].all_levels);
                    pool.push(c);
                    preps[i].all_levels = prune_pareto_frontier(pool);
                }
            }
            let (fit, lo, hi, s) =
                find_smallest_common_e(&preps, budget_unique, budget_rendered, false);
            found_fit = fit;
            e_lo = lo;
            e_hi = hi;
            sel = s;
            if found_fit {
                break;
            }
            let new_totals = totals_for_selection(&preps, &vec![0usize; total_meshes]);
            if new_totals == prev_totals {
                break;
            }
        }
    }

    // Fine bracket refinement around [E_lo, E_hi] using the same `require_passing` mode
    let mut passes_run = 1u32;
    if found_fit && e_hi.is_finite() && e_hi > e_lo + 0.15 {
        passes_run = 2;
        let mut sel_lo = vec![0usize; total_meshes];
        let mut sel_hi = vec![0usize; total_meshes];
        select_for_common_e(&preps, e_lo, require_passing, &mut sel_lo);
        select_for_common_e(&preps, e_hi, require_passing, &mut sel_hi);
        let probes = [
            e_lo + (e_hi - e_lo) * 0.25,
            e_lo + (e_hi - e_lo) * 0.50,
            e_lo + (e_hi - e_lo) * 0.75,
        ];
        on_progress(ProgressEvent {
            phase: "simplify".to_string(),
            done: total_meshes,
            total: total_meshes.max(1),
            message: format!("WorldError: refining common error bracket [{e_lo:.2}, {e_hi:.2}] mm..."),
        });

        let fine_res: Result<Vec<Vec<Candidate>>, OptError> = preps
            .par_iter()
            .enumerate()
            .map(|(idx, p)| {
                let t_w = Instant::now();
                cancel.check()?;
                if p.is_locked {
                    return Ok(Vec::new());
                }
                let differs = sel_lo[idx] != sel_hi[idx]
                    || p.all_levels[sel_hi[idx]].quality.p95_mm > e_lo + 0.15;
                if !differs {
                    return Ok(Vec::new());
                }
                let Some(ref welded) = p.welded else {
                    return Ok(Vec::new());
                };
                let t_cache = Instant::now();
                let cache = OrigMeshCache::new(
                    idx,
                    &p.orig_mesh,
                    p.world_mm_scale / (meters_per_unit * 1000.0).max(1e-6),
                    meters_per_unit,
                    p.world_extent_m,
                    p.has_texture,
                );
                measure_us.fetch_add(t_cache.elapsed().as_micros() as u64, Ordering::Relaxed);
                let mut local_best = p.best_comp_indices.clone();
                let mut added = Vec::new();
                for &eps_mm in &probes {
                    cancel.check()?;
                    let protect = eps_mm <= p.limit_mm;
                    let mut try_border_lock = false;
                    if let Some(c) = build_protected_candidate(
                        &p.orig_mesh,
                        welded,
                        &p.welded_comps,
                        &p.vert_to_comp,
                        &cache,
                        eps_mm,
                        3,
                        false,
                        p.has_texture,
                        protect,
                        Some(&mut local_best),
                        &measure_us,
                    )? {
                        if require_passing
                            && protect
                            && (c.quality.lost_components > 0
                                || c.quality.edge_p95_mm > eps_mm.max(1.0))
                        {
                            try_border_lock = true;
                        }
                        added.push(c);
                    } else if require_passing {
                        try_border_lock = true;
                    }
                    if try_border_lock {
                        if let Some(c) = build_protected_candidate(
                            &p.orig_mesh,
                            welded,
                            &p.welded_comps,
                            &p.vert_to_comp,
                            &cache,
                            eps_mm,
                            3,
                            true,
                            p.has_texture,
                            protect,
                            Some(&mut local_best),
                            &measure_us,
                        )? {
                            added.push(c);
                        }
                    }
                }
                work_us.fetch_add(t_w.elapsed().as_micros() as u64, Ordering::Relaxed);
                Ok(added)
            })
            .collect();
        for (i, added) in fine_res?.into_iter().enumerate() {
            if !added.is_empty() {
                let mut pool = std::mem::take(&mut preps[i].all_levels);
                pool.extend(added);
                preps[i].all_levels = prune_pareto_frontier(pool);
            }
        }
        let (fit2, _, _, sel2) =
            find_smallest_common_e(&preps, budget_unique, budget_rendered, require_passing);
        found_fit = fit2;
        sel = sel2;
    }

    // Last-resort pruning strictly for sub-2cm meshes when coarsest level still exceeds budget
    // (never silently delete meshes when shape_first is enabled).
    if !found_fit && !config.shape_first {
        let (mut cur_u, mut cur_r) = totals_for_selection(&preps, &sel);
        let mut tiny_indices: Vec<(f32, usize)> = preps
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                !p.is_locked
                    && p.world_extent_m * 1000.0 < TINY_PRUNE_LIMIT_MM
                    && p.all_levels[sel[*i]].tris > 0
            })
            .map(|(i, p)| (p.world_extent_m, i))
            .collect();
        tiny_indices.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        for (_, i) in tiny_indices {
            if cur_u <= budget_unique && cur_r <= budget_rendered {
                break;
            }
            let p = &preps[i];
            let cache = OrigMeshCache::new(
                i,
                &p.orig_mesh,
                p.world_mm_scale / (meters_per_unit * 1000.0).max(1e-6),
                meters_per_unit,
                p.world_extent_m,
                p.has_texture,
            );
            let mut pruned_mesh = p.orig_mesh.clone();
            pruned_mesh.positions.clear();
            pruned_mesh.normals.clear();
            pruned_mesh.uvs.clear();
            pruned_mesh.uvs_1.clear();
            pruned_mesh.tangents.clear();
            pruned_mesh.colors.clear();
            pruned_mesh.indices.clear();
            let t_m = Instant::now();
            let (q_pruned, _) = cache.measure_candidate(&pruned_mesh, false);
            measure_us.fetch_add(t_m.elapsed().as_micros() as u64, Ordering::Relaxed);
            let old_tris = p.all_levels[sel[i]].tris;
            let actual_error = p.world_extent_m;
            cur_u = cur_u.saturating_sub(old_tris.saturating_mul(p.unique_weight));
            cur_r = cur_r.saturating_sub(old_tris.saturating_mul(p.rendered_weight));
            preps[i].all_levels.insert(
                0,
                Candidate {
                    mesh: pruned_mesh,
                    tris: 0,
                    eps_mm: f32::INFINITY,
                    actual_error,
                    quality: q_pruned,
                    reason: "pruned_tiny_sub_2cm",
                },
            );
            sel[i] = 0;
        }
    }

    // Item 2: Allocate remaining headroom by (world_area_m2 * rendered_weight * delta_p95) / cost
    greedy_upgrade_in_headroom(&preps, &mut sel, budget_unique, budget_rendered);

    // Item 7: Gap-fill when degraded meshes remain and unused budget allows adding tris
    let mut exhausted_gap: HashSet<(usize, usize)> = HashSet::new();
    for _ in 0..8 {
        cancel.check()?;
        let (cur_u, cur_r) = totals_for_selection(&preps, &sel);
        if cur_u > budget_unique || cur_r > budget_rendered {
            break;
        }
        let rem_u = budget_unique.saturating_sub(cur_u);
        let rem_r = budget_rendered.saturating_sub(cur_r);
        let mut pick: Option<(usize, f64, usize)> = None;

        for (i, p) in preps.iter().enumerate() {
            if p.is_locked || p.unique_weight == 0 || p.rendered_weight == 0 {
                continue;
            }
            let ci = sel[i];
            if ci + 1 >= p.all_levels.len() {
                continue;
            }
            let cur_c = &p.all_levels[ci];
            if !cur_c.quality.degraded {
                continue;
            }
            let nxt_c = &p.all_levels[ci + 1];
            let max_add = (rem_u / p.unique_weight).min(rem_r / p.rendered_weight);
            if max_add < 16 {
                continue;
            }
            let target_tris = cur_c.tris.saturating_add(max_add);
            if target_tris >= nxt_c.tris || exhausted_gap.contains(&(i, target_tris)) {
                continue;
            }
            let gain = p.world_area_m2.max(1e-6)
                * (p.rendered_weight.max(1) as f64)
                * (effective_p95_mm(&cur_c.quality) - effective_p95_mm(&nxt_c.quality)).max(1.0)
                    as f64;
            if pick.is_none_or(|(bi, bg, _)| gain > bg + 1e-12 || ((gain - bg).abs() <= 1e-12 && i < bi)) {
                pick = Some((i, gain, target_tris));
            }
        }

        let Some((mi, _, target_tris)) = pick else {
            break;
        };
        exhausted_gap.insert((mi, target_tris));
        let cur_tris = preps[mi].all_levels[sel[mi]].tris;
        let cur_eff = effective_p95_mm(&preps[mi].all_levels[sel[mi]].quality);
        let cur_lost = preps[mi].all_levels[sel[mi]].quality.lost_components;
        let cur_deg = preps[mi].all_levels[sel[mi]].quality.degraded;
        let eps_probe = preps[mi].all_levels[sel[mi]]
            .eps_mm
            .max(preps[mi].limit_mm)
            .max(1.0);
        let Some(welded) = preps[mi].welded.as_ref() else {
            continue;
        };
        let t_cache = Instant::now();
        let cache = OrigMeshCache::new(
            mi,
            &preps[mi].orig_mesh,
            preps[mi].world_mm_scale / (meters_per_unit * 1000.0).max(1e-6),
            meters_per_unit,
            preps[mi].world_extent_m,
            preps[mi].has_texture,
        );
        measure_us.fetch_add(t_cache.elapsed().as_micros() as u64, Ordering::Relaxed);
        let max_eps = eps_probe * 4.0;
        let mut improved = false;
        for probe_eps in [eps_probe, max_eps] {
            if let Some(c) = build_protected_candidate(
                &preps[mi].orig_mesh,
                welded,
                &preps[mi].welded_comps,
                &preps[mi].vert_to_comp,
                &cache,
                probe_eps,
                target_tris.saturating_mul(3),
                false,
                preps[mi].has_texture,
                false,
                None,
                &measure_us,
            )? {
                let fits = c.tris > cur_tris && c.tris <= target_tris;
                let no_regress = cur_deg || !c.quality.degraded;
                let better = effective_p95_mm(&c.quality) + 1e-4 < cur_eff
                    || c.quality.lost_components < cur_lost
                    || (!c.quality.degraded && cur_deg);
                if fits && no_regress && better {
                    preps[mi].all_levels[sel[mi]] = c;
                    improved = true;
                    break;
                }
            }
        }
        if !improved {
            continue;
        }
    }

    // Item 6: shape_first advances any still-degraded mesh to its lightest passing level
    // (even if that exceeds Web hard caps; report honestly via web_ready / web_blocking_reasons).
    if config.shape_first {
        for (i, p) in preps.iter().enumerate() {
            if p.all_levels[sel[i]].quality.degraded {
                if let Some(pass_j) = p.all_levels[sel[i]..]
                    .iter()
                    .position(|c| !c.quality.degraded)
                {
                    sel[i] += pass_j;
                } else {
                    sel[i] = p.all_levels.len() - 1;
                }
            }
        }
    }

    let final_candidates: Vec<Candidate> = preps
        .iter_mut()
        .enumerate()
        .map(|(i, p)| p.all_levels.swap_remove(sel[i]))
        .collect();

    let mut mesh_results = Vec::with_capacity(total_meshes);
    let mut quality_items = Vec::with_capacity(total_meshes);
    let mut pruned_meshes = vec![false; total_meshes];

    for (idx, cand) in final_candidates.into_iter().enumerate() {
        let orig_tris = preps[idx].orig_tris;
        let is_pruned = cand.tris == 0 && orig_tris > 0;
        if is_pruned {
            pruned_meshes[idx] = true;
        }
        let skipped = cand.reason == "locked" || cand.reason == "original";
        mesh_results.push(MeshOptResultItem {
            index: idx,
            name: preps[idx].orig_mesh.name.clone(),
            before_tris: orig_tris,
            after_tris: cand.tris,
            actual_error: cand.actual_error,
            skipped,
            reason: cand.reason.to_string(),
        });
        quality_items.push(cand.quality);
        scene.meshes[idx] = cand.mesh;
    }

    on_progress(ProgressEvent {
        phase: "simplify".to_string(),
        done: total_meshes,
        total: total_meshes.max(1),
        message: format!("WorldError simplified {total_meshes} mesh(es)."),
    });

    let wall_ms = started.elapsed().as_millis() as u64;
    let m_us = measure_us.load(Ordering::Relaxed);
    let w_us = work_us.load(Ordering::Relaxed);
    let measure_ms = if w_us > 0 {
        ((wall_ms as u128 * m_us as u128) / w_us as u128) as u64
    } else {
        0
    };

    Ok(WorldErrorOutput {
        mesh_results,
        quality_items,
        pruned_meshes,
        measure_ms,
        passes_run,
    })
}

fn welded_as_stage(template: &StageMesh, welded: &WeldedMesh) -> StageMesh {
    StageMesh {
        id: template.id,
        name: template.name.clone(),
        positions: welded.positions.clone(),
        normals: welded.normals.clone(),
        uvs: welded.uvs.clone(),
        uvs_1: welded.uvs_1.clone(),
        tangents: welded.tangents.clone(),
        colors: welded.colors.clone(),
        indices: welded.indices.clone(),
        material_index: template.material_index,
        has_skin_or_morph: template.has_skin_or_morph,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{optimize_file, optimize_loaded_scene};
    use crate::types::{QualityStatus, SimplifyEngine, StageNode, TexturePayload};
    use std::fs;

    fn make_rippled_sphere_mesh(
        id: usize,
        name: &str,
        lat: usize,
        lon: usize,
        radius: f32,
        ripple_amp: f32,
        mat_idx: usize,
    ) -> StageMesh {
        let mut positions = Vec::with_capacity((lat + 1) * (lon + 1));
        let mut normals = Vec::with_capacity((lat + 1) * (lon + 1));
        let mut uvs = Vec::with_capacity((lat + 1) * (lon + 1));
        let mut indices = Vec::with_capacity(lat * lon * 6);
        for i in 0..=lat {
            for j in 0..=lon {
                let u = j as f32 / lon as f32;
                let v = i as f32 / lat as f32;
                let th = v * std::f32::consts::PI;
                let ph = u * std::f32::consts::TAU;
                let r = radius * (1.0 + ripple_amp * (th * 6.0).sin() * (ph * 6.0).cos());
                let nx = th.sin() * ph.cos();
                let ny = th.cos();
                let nz = th.sin() * ph.sin();
                positions.push([nx * r, ny * r + radius, nz * r]);
                normals.push([nx, ny, nz]);
                uvs.push([u, v]);
            }
        }
        let stride = (lon + 1) as u32;
        for i in 0..lat as u32 {
            for j in 0..lon as u32 {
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

    fn make_box_at(dst: &mut StageMesh, ox: f32, oy: f32, oz: f32, sx: f32, sy: f32, sz: f32) {
        let base = dst.positions.len() as u32;
        for p in [
            [ox, oy, oz],
            [ox + sx, oy, oz],
            [ox + sx, oy + sy, oz],
            [ox, oy + sy, oz],
            [ox, oy, oz + sz],
            [ox + sx, oy, oz + sz],
            [ox + sx, oy + sy, oz + sz],
            [ox, oy + sy, oz + sz],
        ] {
            dst.positions.push(p);
            dst.normals.push([0.0, 1.0, 0.0]);
            dst.uvs.push([p[0], p[1]]);
        }
        for &i in &[
            0u32, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 3, 6, 2, 3, 7, 6, 0, 4, 7, 0,
            7, 3, 1, 2, 6, 1, 6, 5,
        ] {
            dst.indices.push(base + i);
        }
    }

    fn make_thin_tube(id: usize, name: &str, segs: usize, rings: usize, radius: f32, len: f32) -> StageMesh {
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        for r in 0..=rings {
            let y = (r as f32 / rings as f32) * len;
            for s in 0..=segs {
                let ang = (s as f32 / segs as f32) * std::f32::consts::TAU;
                let nx = ang.cos();
                let nz = ang.sin();
                positions.push([nx * radius, y, nz * radius]);
                normals.push([nx, 0.0, nz]);
                uvs.push([s as f32 / segs as f32, r as f32 / rings as f32]);
            }
        }
        let stride = (segs + 1) as u32;
        for r in 0..rings as u32 {
            for s in 0..segs as u32 {
                let a = r * stride + s;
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
            material_index: Some(0),
            has_skin_or_morph: false,
            colors: vec![],
        }
    }

    fn identity_mat() -> [f32; 16] {
        [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ]
    }

    fn make_hero_inst_scene(inst_count: usize) -> StageScene {
        let hero = make_rippled_sphere_mesh(0, "HeroSculpture", 24, 32, 1.5, 0.12, 0);
        let chair = make_rippled_sphere_mesh(1, "RepeatedChair", 10, 14, 0.35, 0.0, 1);
        let mut nodes = Vec::with_capacity(inst_count + 1);
        let mut roots = Vec::with_capacity(inst_count + 1);
        roots.push(0);
        nodes.push(StageNode {
            name: "HeroSculpture".to_string(),
            matrix: identity_mat(),
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        for i in 0..inst_count {
            let mut m = identity_mat();
            m[12] = (i % 20) as f32 * 1.2 - 12.0;
            m[14] = (i / 20) as f32 * 1.2 + 5.0;
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Chair_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        StageScene {
            name: "WorldErrorHero".to_string(),
            root_nodes: roots,
            nodes,
            meshes: vec![hero, chair],
            materials: vec![
                StageMaterial { name: "HeroMat".to_string(), ..Default::default() },
                StageMaterial { name: "ChairMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        }
    }

    #[test]
    fn world_error_is_deterministic_across_thread_counts() {
        let scene = make_hero_inst_scene(24);
        let mut cfg = JobConfig::web_profile();
        cfg.simplify_engine = SimplifyEngine::WorldError;

        let p1 = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let p4 = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let out1 = p1.install(|| {
            optimize_loaded_scene(
                scene.clone(),
                "det.glb",
                1024 * 1024,
                &HashSet::new(),
                &cfg,
                &CancelToken::new(),
                &mut |_| {},
            )
            .unwrap()
        });
        let out4 = p4.install(|| {
            optimize_loaded_scene(
                scene,
                "det.glb",
                1024 * 1024,
                &HashSet::new(),
                &cfg,
                &CancelToken::new(),
                &mut |_| {},
            )
            .unwrap()
        });
        assert_eq!(out1.glb_bytes, out4.glb_bytes, "GLB must be identical across 1 vs 4 threads");
        assert_eq!(out1.quality.status, out4.quality.status);
        assert_eq!(out1.quality.max_p95_mm, out4.quality.max_p95_mm);
        assert_eq!(out1.quality.degraded_mesh_count, out4.quality.degraded_mesh_count);
    }

    #[test]
    fn world_error_protects_components_and_handles_archetypes() {
        // 1. Hero + instances (instanced + flattened shape_first exceeding 250k cap)
        let scene_hi = make_hero_inst_scene(1000);
        let mut cfg_we = JobConfig::web_profile();
        cfg_we.simplify_engine = SimplifyEngine::WorldError;
        let out_hi = optimize_loaded_scene(
            scene_hi.clone(),
            "hero.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg_we,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_hi.simplify_engine, SimplifyEngine::WorldError);
        assert_eq!(out_hi.quality.status, QualityStatus::Ok);
        assert!(out_hi.web_ready);

        let mut cfg_sf = cfg_we.clone();
        cfg_sf.preserve_instances = false;
        cfg_sf.shape_first = true;
        let out_sf = optimize_loaded_scene(
            scene_hi,
            "hero_flat.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg_sf,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_sf.quality.status, QualityStatus::Ok);
        assert!(out_sf.after_tris < out_sf.before_tris, "shape_first should still simplify cleanly");

        // 2. Thin pipes & cables
        let pipe = make_thin_tube(0, "ThinPipe", 16, 20, 0.02, 4.0);
        let scene_pipe = StageScene {
            name: "Pipe".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "Pipe".to_string(),
                matrix: identity_mat(),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![pipe],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let out_pipe = optimize_loaded_scene(
            scene_pipe,
            "pipe.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_we,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_pipe.quality.status, QualityStatus::Ok);
        assert!(out_pipe.after_tris > 0);

        // 3. Textured surface with UV seam
        let mut tex_mesh = make_rippled_sphere_mesh(0, "TexturedGlobe", 16, 24, 1.0, 0.05, 0);
        for (i, uv) in tex_mesh.uvs.iter_mut().enumerate() {
            if i % 3 == 0 {
                uv[0] += 0.25; // explicit UV seam discontinuity
            }
        }
        let tex_mat = StageMaterial {
            base_color_texture: Some(crate::types::TextureSlotInfo::new(0)),
            ..Default::default()
        };
        let mut png_bytes = Vec::new();
        {
            let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 120, 80, 255]));
            img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
                .unwrap();
        }
        let scene_tex = StageScene {
            name: "Textured".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "TexturedGlobe".to_string(),
                matrix: identity_mat(),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![tex_mesh],
            materials: vec![tex_mat],
            textures: vec![TexturePayload {
                name: "albedo.png".to_string(),
                mime_type: "image/png".to_string(),
                raw_bytes: png_bytes,
                width: 4,
                height: 4,
                content_hash: 1,
                is_linear_data: false,
            }],
            has_animations: false,
            warnings: vec![],
        };
        let out_tex = optimize_loaded_scene(
            scene_tex,
            "tex.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_we,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_tex.quality.status, QualityStatus::Ok);

        // 4. Mesh with > 1,000 detached components (large bars must survive)
        let mut multi = StageMesh {
            id: 0,
            name: "ManyParts".to_string(),
            material_index: Some(0),
            ..Default::default()
        };
        for i in 0..1050usize {
            let ox = (i % 35) as f32 * 0.20;
            let oy = (i / 35) as f32 * 0.20;
            make_box_at(&mut multi, ox, oy, 0.0, 0.08, 0.08, 0.08);
        }
        let scene_multi = StageScene {
            name: "Multi".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "ManyParts".to_string(),
                matrix: identity_mat(),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![multi],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let out_multi = optimize_loaded_scene(
            scene_multi,
            "multi.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_we,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_multi.quality.status, QualityStatus::Ok);
        assert!(out_multi.quality.pruned_meshes.is_empty());

        // 5. Mirrored (det < 0) + non-uniform scaled nodes ([3.0, 0.5, 1.0])
        let mut m_pos = identity_mat();
        m_pos[0] = 3.0;
        m_pos[5] = 0.5;
        let mut m_neg = m_pos;
        m_neg[0] = -3.0;
        let scene_mirror = StageScene {
            name: "Mirrored".to_string(),
            root_nodes: vec![0, 1, 2, 3, 4, 5],
            nodes: vec![
                StageNode { name: "A".into(), matrix: m_pos, mesh_index: Some(0), children: vec![], is_animated: false, gpu_instances: vec![] },
                StageNode { name: "B".into(), matrix: m_pos, mesh_index: Some(0), children: vec![], is_animated: false, gpu_instances: vec![] },
                StageNode { name: "C".into(), matrix: m_pos, mesh_index: Some(0), children: vec![], is_animated: false, gpu_instances: vec![] },
                StageNode { name: "D".into(), matrix: m_neg, mesh_index: Some(0), children: vec![], is_animated: false, gpu_instances: vec![] },
                StageNode { name: "E".into(), matrix: m_neg, mesh_index: Some(0), children: vec![], is_animated: false, gpu_instances: vec![] },
                StageNode { name: "F".into(), matrix: m_neg, mesh_index: Some(0), children: vec![], is_animated: false, gpu_instances: vec![] },
            ],
            meshes: vec![make_rippled_sphere_mesh(0, "ScaledSphere", 16, 20, 0.5, 0.08, 0)],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let out_mirror = optimize_loaded_scene(
            scene_mirror,
            "mirror.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_we,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_mirror.quality.status, QualityStatus::Ok);
        assert_eq!(out_mirror.instanced_groups, 2);
    }

    #[test]
    fn world_error_runs_on_fbx_obj_and_ledstudio() {
        let dir = std::env::temp_dir().join(format!(
            "alpha_mesh_opt_we_fmts_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = JobConfig::web_profile();
        cfg.simplify_engine = SimplifyEngine::WorldError;

        // OBJ
        let obj_in = dir.join("stage.obj");
        let obj_out = dir.join("stage_obj.glb");
        let sphere = make_rippled_sphere_mesh(0, "ObjProp", 10, 14, 1.0, 0.04, 0);
        let mut obj_txt = String::from("o ObjProp\n");
        for p in &sphere.positions {
            obj_txt.push_str(&format!("v {} {} {}\n", p[0], p[1], p[2]));
        }
        for tri in sphere.indices.as_chunks::<3>().0 {
            obj_txt.push_str(&format!("f {} {} {}\n", tri[0] + 1, tri[1] + 1, tri[2] + 1));
        }
        fs::write(&obj_in, obj_txt).unwrap();
        let rep_obj = optimize_file(&obj_in, &obj_out, &cfg, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(rep_obj.simplify_engine, SimplifyEngine::WorldError);
        assert_eq!(rep_obj.quality.status, QualityStatus::Ok);

        // FBX 7.4 ASCII
        let fbx_in = dir.join("stage.fbx");
        let fbx_out = dir.join("stage_fbx.glb");
        let fbx_ascii = r#"; FBX 7.4.0 project file
FBXHeaderExtension:  {
    FBXHeaderVersion: 1003
    FBXVersion: 7400
}
Objects:  {
    Geometry: 1001, "Geometry::Box", "Mesh" {
        Vertices: *24 {
            a: 0,0,0, 2,0,0, 2,2,0, 0,2,0, 0,0,2, 2,0,2, 2,2,2, 0,2,2
        }
        PolygonVertexIndex: *24 {
            a: 0,1,2,-4, 4,7,6,-6, 0,4,5,-2, 2,6,7,-4, 0,3,7,-5, 1,5,6,-3
        }
    }
    Model: 1002, "Model::StageBox", "Mesh" {
        Version: 232
    }
}
Connections:  {
    C: "OO",1001,1002
    C: "OO",1002,0
}
"#;
        fs::write(&fbx_in, fbx_ascii).unwrap();
        let rep_fbx = optimize_file(&fbx_in, &fbx_out, &cfg, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(rep_fbx.simplify_engine, SimplifyEngine::WorldError);
        assert_eq!(rep_fbx.quality.status, QualityStatus::Ok);

        // .ledstudio
        let ls_in = dir.join("in.ledstudio");
        let ls_out = dir.join("out.ledstudio");
        let scene = StageScene {
            name: "LsWe".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "ObjProp".to_string(),
                matrix: identity_mat(),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![sphere],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let (glb_bytes, _) =
            crate::glb_writer::encode_scene_glb_with_options(&scene, &[], None, false).unwrap();
        use base64::Engine as _;
        let proj = serde_json::json!({
            "format": "ALPHA_LED_STUDIO/0.2",
            "schemaVersion": 2,
            "model": {
                "name": "stage.glb",
                "files": [{
                    "name": "stage.glb",
                    "path": "stage.glb",
                    "data": format!("data:model/gltf-binary;base64,{}", base64::engine::general_purpose::STANDARD.encode(&glb_bytes))
                }]
            },
            "media": [],
            "screens": [],
            "lights": [],
            "live": {}
        });
        fs::write(&ls_in, serde_json::to_vec(&proj).unwrap()).unwrap();
        let rep_ls = optimize_file(&ls_in, &ls_out, &cfg, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(rep_ls.simplify_engine, SimplifyEngine::WorldError);
        assert_eq!(rep_ls.quality.status, QualityStatus::Ok);

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_dummy_candidate(index: usize, tris: usize, p95_mm: f32, lost: usize, degraded: bool) -> Candidate {
        Candidate {
            mesh: StageMesh {
                id: index,
                name: format!("Mesh_{index}"),
                ..Default::default()
            },
            tris,
            eps_mm: p95_mm,
            actual_error: p95_mm,
            quality: MeshQualityItem {
                index,
                name: format!("Mesh_{index}"),
                orig_tris: 1000,
                opt_tris: tris,
                world_extent_m: 1.0,
                p50_mm: p95_mm * 0.5,
                p95_mm,
                p99_mm: p95_mm,
                max_mm: p95_mm,
                fwd_p95_mm: p95_mm,
                rev_p95_mm: p95_mm,
                threshold_mm: 15.0,
                normal_p95_deg: 0.0,
                edge_p95_mm: 0.0,
                edge_normal_p95_deg: 0.0,
                uv_p95: None,
                lost_components: lost,
                lost_minor_components: 0,
                prior_p95_mm: 0.0,
                unchecked_components: 0,
                area_ratio: 1.0,
                degraded,
                post_merge: false,
                restored_original: false,
            },
            reason: "test",
        }
    }

    #[test]
    fn greedy_upgrade_never_degrades_passing_mesh() {
        let levels = prune_pareto_frontier(vec![
            make_dummy_candidate(0, 100, 6.0, 0, false),
            make_dummy_candidate(0, 150, 4.0, 1, true),
            make_dummy_candidate(0, 220, 1.0, 0, false),
        ]);
        assert_eq!(levels.len(), 3, "passing level must coexist with degraded level");

        let preps = vec![MeshBudgetPrep {
            unique_weight: 1,
            rendered_weight: 1,
            limit_mm: 15.0,
            world_extent_m: 1.0,
            world_mm_scale: 1000.0,
            world_area_m2: 1.0,
            is_locked: false,
            has_texture: false,
            orig_tris: 1000,
            orig_mesh: StageMesh::default(),
            welded: None,
            welded_comps: Vec::new(),
            vert_to_comp: Vec::new(),
            best_comp_indices: Vec::new(),
            all_levels: levels,
        }];

        // Budget only fits degraded level 1 (150 tris): must stay at passing level 0 (100 tris)
        let mut sel1 = vec![0usize];
        greedy_upgrade_in_headroom(&preps, &mut sel1, 180, 180);
        assert_eq!(sel1[0], 0);
        assert!(!preps[0].all_levels[sel1[0]].quality.degraded);

        // Budget fits passing level 2 (220 tris): must skip degraded level 1 and jump to level 2
        let mut sel2 = vec![0usize];
        greedy_upgrade_in_headroom(&preps, &mut sel2, 250, 250);
        assert_eq!(sel2[0], 2);
        assert!(!preps[0].all_levels[sel2[0]].quality.degraded);
    }

    #[test]
    fn world_error_prefers_all_passing_solution_when_in_budget() {
        let hero = make_rippled_sphere_mesh(0, "HeroStatue", 40, 48, 2.0, 0.12, 0);
        let small = make_rippled_sphere_mesh(1, "SmallFlower", 14, 18, 0.12, 0.08, 1);
        let mut nodes = vec![StageNode {
            name: "HeroStatue".to_string(),
            matrix: identity_mat(),
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        }];
        let mut roots = vec![0];
        for i in 0..800usize {
            let mut m = identity_mat();
            m[12] = (i % 40) as f32 * 0.5 - 10.0;
            m[14] = (i / 40) as f32 * 0.5 + 6.0;
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Flower_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        let scene = StageScene {
            name: "AllPassFit".to_string(),
            root_nodes: roots,
            nodes,
            meshes: vec![hero, small],
            materials: vec![
                StageMaterial { name: "HeroMat".to_string(), ..Default::default() },
                StageMaterial { name: "FlowerMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut cfg = JobConfig::web_profile();
        cfg.simplify_engine = SimplifyEngine::WorldError;
        let out = optimize_loaded_scene(
            scene,
            "all_pass.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out.quality.degraded_mesh_count, 0);
        assert_eq!(out.quality.status, QualityStatus::Ok);
        assert!(out.unique_tris <= WEB_STAGE_MAX_TRIS);
        assert!(out.after_tris <= WEB_STAGE_SMOOTH_RENDERED_TRIS);
    }

    #[test]
    fn world_error_falls_back_to_uncapped_common_e_when_no_passing_fit() {
        let hero = make_rippled_sphere_mesh(0, "HeroStatue", 32, 40, 2.0, 0.25, 0);
        let mut prop = StageMesh {
            id: 1,
            name: "FlatBoxes".to_string(),
            material_index: Some(1),
            ..Default::default()
        };
        for i in 0..20usize {
            make_box_at(&mut prop, (i % 5) as f32 * 0.2, (i / 5) as f32 * 0.2, 0.0, 0.1, 0.1, 0.1);
        }
        let mut nodes = vec![StageNode {
            name: "HeroStatue".to_string(),
            matrix: identity_mat(),
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        }];
        let mut roots = vec![0];
        for i in 0..1200usize {
            let mut m = identity_mat();
            m[12] = (i % 40) as f32 * 1.0 - 20.0;
            m[14] = (i / 40) as f32 * 1.0 + 6.0;
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Prop_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        let scene = StageScene {
            name: "NoPassFit".to_string(),
            root_nodes: roots,
            nodes,
            meshes: vec![hero, prop],
            materials: vec![
                StageMaterial { name: "HeroMat".to_string(), ..Default::default() },
                StageMaterial { name: "PropMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut cfg = JobConfig::web_profile();
        cfg.simplify_engine = SimplifyEngine::WorldError;
        cfg.preserve_instances = false;
        let out = optimize_loaded_scene(
            scene,
            "no_pass.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(out.after_tris <= WEB_STAGE_MAX_TRIS);
        assert_eq!(out.quality.status, QualityStatus::Degraded);
        assert!(out.quality.degraded_mesh_count > 0);
    }

    #[test]
    fn world_error_shape_first_stays_within_hard_cap_when_passing_fit_exists() {
        let hero = make_rippled_sphere_mesh(0, "HeroStatue", 40, 48, 2.0, 0.12, 0);
        let small = make_rippled_sphere_mesh(1, "SmallFlower", 14, 18, 0.12, 0.08, 1);
        let mut nodes = vec![StageNode {
            name: "HeroStatue".to_string(),
            matrix: identity_mat(),
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        }];
        let mut roots = vec![0];
        for i in 0..800usize {
            let mut m = identity_mat();
            m[12] = (i % 40) as f32 * 0.5 - 10.0;
            m[14] = (i / 40) as f32 * 0.5 + 6.0;
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Flower_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        let scene = StageScene {
            name: "SfHardCapFit".to_string(),
            root_nodes: roots,
            nodes,
            meshes: vec![hero, small],
            materials: vec![
                StageMaterial { name: "HeroMat".to_string(), ..Default::default() },
                StageMaterial { name: "FlowerMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut cfg = JobConfig::web_profile();
        cfg.simplify_engine = SimplifyEngine::WorldError;
        cfg.shape_first = true;
        let out = optimize_loaded_scene(
            scene,
            "sf_fit.glb",
            2 * 1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out.quality.degraded_mesh_count, 0);
        assert_eq!(out.quality.status, QualityStatus::Ok);
        assert!(out.unique_tris <= WEB_STAGE_MAX_TRIS);
        assert!(out.after_tris <= WEB_STAGE_MAX_RENDERED_TRIS);
        assert!(out.web_ready);
    }

    #[test]
    fn phase3c_defaults_are_world_error_v3_and_ratio_one() {
        assert_eq!(crate::types::WEB_PROFILE_VERSION, 4);
        assert_eq!(SimplifyEngine::default(), SimplifyEngine::WorldError);
        assert_eq!(JobConfig::default().simplify_engine, SimplifyEngine::WorldError);
        let wp = JobConfig::web_profile();
        assert_eq!(wp.simplify_engine, SimplifyEngine::WorldError);
        assert_eq!(wp.ratio, 1.0);
        assert!(wp.fit_web_budget);
    }

    #[test]
    fn phase3c_ratio_caps_world_error_and_allows_full_one() {
        let hero = make_rippled_sphere_mesh(0, "HeroCap", 28, 36, 1.5, 0.10, 0);
        let scene = StageScene {
            name: "RatioCap".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "HeroCap".to_string(),
                matrix: identity_mat(),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![hero],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let orig_tris = scene.meshes[0].tri_count();

        // fit_web_budget=true, ratio=1.0 vs ratio=0.25 (extra upper-bound cap)
        let cfg_full = JobConfig::web_profile();
        let out_full = optimize_loaded_scene(
            scene.clone(),
            "ratio_full.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_full,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();

        let mut cfg_cap = JobConfig::web_profile();
        cfg_cap.ratio = 0.25;
        let out_cap = optimize_loaded_scene(
            scene.clone(),
            "ratio_cap.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_cap,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(
            out_cap.after_tris <= ((orig_tris as f64) * 0.25).round() as usize + 16,
            "ratio=0.25 must cap rendered tris, got {}/{orig_tris}",
            out_cap.after_tris
        );
        assert!(out_cap.after_tris < out_full.after_tris);

        // fit_web_budget=false, ratio=1.0 must NOT clamp to 0.95
        let mut cfg_no_cap = JobConfig::web_profile();
        cfg_no_cap.fit_web_budget = false;
        cfg_no_cap.ratio = 1.0;
        let out_no_cap = optimize_loaded_scene(
            scene.clone(),
            "ratio_nocap.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_no_cap,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_no_cap.effective_config.ratio, 1.0);
        assert!(out_no_cap.config_adjustments.is_empty());

        // Out-of-range ratio emits clamped ratio adjustment only (never targetError)
        let mut cfg_over = JobConfig::web_profile();
        cfg_over.ratio = 1.5;
        let out_over = optimize_loaded_scene(
            scene,
            "ratio_over.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg_over,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out_over.effective_config.ratio, 1.0);
        assert!(out_over
            .config_adjustments
            .iter()
            .any(|s| s.starts_with("ratio ")));
        assert!(!out_over
            .config_adjustments
            .iter()
            .any(|s| s.contains("targetError")));
    }

    #[test]
    fn phase3c_ratio_scales_web_budget_on_heavy_instanced_scene() {
        let hero = make_rippled_sphere_mesh(0, "HeavyHero", 40, 48, 2.0, 0.12, 0);
        let chair = make_rippled_sphere_mesh(1, "HeavyChair", 20, 24, 0.4, 0.08, 1);
        let mut nodes = vec![StageNode {
            name: "HeavyHero".to_string(),
            matrix: identity_mat(),
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        }];
        let mut roots = vec![0];
        for i in 0..4000usize {
            let mut m = identity_mat();
            m[12] = (i % 80) as f32 * 0.8 - 32.0;
            m[14] = (i / 80) as f32 * 0.8 + 6.0;
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Chair_{i}"),
                matrix: m,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        let scene = StageScene {
            name: "HeavyBudgetScale".to_string(),
            root_nodes: roots,
            nodes,
            meshes: vec![hero, chair],
            materials: vec![
                StageMaterial { name: "HeroMat".to_string(), ..Default::default() },
                StageMaterial { name: "ChairMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut prev_rend = usize::MAX;
        for ratio in [1.0f32, 0.75, 0.50, 0.30] {
            let mut cfg = JobConfig::web_profile();
            cfg.ratio = ratio;
            let out = optimize_loaded_scene(
                scene.clone(),
                "heavy_scale.glb",
                2 * 1024 * 1024,
                &HashSet::new(),
                &cfg,
                &CancelToken::new(),
                &mut |_| {},
            )
            .unwrap();
            let rend_cap = ((WEB_STAGE_SMOOTH_RENDERED_TRIS as f64) * (ratio as f64)).round() as usize;
            let uniq_cap = ((WEB_STAGE_MAX_TRIS as f64) * (ratio as f64)).round() as usize;
            assert!(
                out.after_tris <= rend_cap,
                "ratio={ratio}: rendered {} exceeded scaled cap {rend_cap}",
                out.after_tris
            );
            assert!(
                out.unique_tris <= uniq_cap,
                "ratio={ratio}: unique {} exceeded scaled cap {uniq_cap}",
                out.unique_tris
            );
            assert!(
                out.after_tris < prev_rend,
                "ratio={ratio}: rendered {} did not decrease below {prev_rend}",
                out.after_tris
            );
            prev_rend = out.after_tris;
        }
    }

    #[test]
    fn phase3c_optimize_original_mesh_welds_and_drops_only_zero_area_degenerate_tris() {
        // Unwelded triangle soup with 2 valid triangles + 1 exact zero-area degenerate triangle
        let mut soup = StageMesh {
            id: 0,
            name: "SoupWithDegen".to_string(),
            positions: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                // duplicate positions for second triangle (should weld)
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
                // exact zero-area collinear degenerate triangle
                [2.0, 0.0, 0.0],
                [3.0, 0.0, 0.0],
                [4.0, 0.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 9],
            uvs: vec![[0.0, 0.0]; 9],
            uvs_1: Vec::new(),
            tangents: Vec::new(),
            indices: vec![0, 1, 2, 3, 4, 5, 6, 7, 8],
            material_index: Some(0),
            has_skin_or_morph: false,
            colors: vec![],
        };
        let opt = optimize_original_mesh(&soup, 1000.0);
        assert_eq!(opt.tri_count(), 2, "only zero-area degenerate triangle should be dropped");
        assert_eq!(opt.positions.len(), 4, "duplicate vertices must be welded");

        // Non-zero-area sliver collapsed by weld_eps must NOT be dropped -> returns original
        soup.positions[7] = [2.0, 1e-4, 0.0]; // area ~ 1e-4 m^2 = 100 mm^2 >> 1e-9
        soup.positions[8] = [2.0 + 1e-5, 0.0, 0.0]; // snaps to vertex 6 under weld_eps=1e-4
        let opt_keep = optimize_original_mesh(&soup, 1000.0);
        assert_eq!(
            opt_keep.tri_count(),
            3,
            "non-zero-area triangle collapsed by welding must fall back to original"
        );
    }

    #[test]
    fn phase3c_imperceptible_ceiling_stops_headroom_upgrades_and_checks_normal_and_uv() {
        // Positive case: already <= 0.5mm, <= 5 deg, <= 1/1024 UV -> stop upgrading
        let mut c0 = make_dummy_candidate(0, 100, 0.4, 0, false);
        c0.quality.normal_p95_deg = 4.0;
        c0.quality.uv_p95 = Some(0.5 / 1024.0);
        let c1 = make_dummy_candidate(0, 400, 0.0, 0, false);

        // Negative case 1: normal_p95_deg > 5.0 -> MUST upgrade
        let mut n0 = c0.clone();
        n0.quality.normal_p95_deg = 6.0;
        let n1 = make_dummy_candidate(1, 400, 0.0, 0, false);

        // Negative case 2: uv_p95 > 1/1024 -> MUST upgrade
        let mut u0 = c0.clone();
        u0.quality.uv_p95 = Some(1.5 / 1024.0);
        let u1 = make_dummy_candidate(2, 400, 0.0, 0, false);

        let make_prep = |levels: Vec<Candidate>| MeshBudgetPrep {
            unique_weight: 1,
            rendered_weight: 1,
            limit_mm: 15.0,
            world_extent_m: 1.0,
            world_mm_scale: 1000.0,
            world_area_m2: 1.0,
            is_locked: false,
            has_texture: true,
            orig_tris: 400,
            orig_mesh: StageMesh::default(),
            welded: None,
            welded_comps: Vec::new(),
            vert_to_comp: Vec::new(),
            best_comp_indices: Vec::new(),
            all_levels: levels,
        };

        let preps = vec![
            make_prep(vec![c0.clone(), c1.clone()]),
            make_prep(vec![n0, n1]),
            make_prep(vec![u0, u1]),
        ];
        let mut sel = vec![0usize, 0usize, 0usize];
        greedy_upgrade_in_headroom(&preps, &mut sel, 10_000, 10_000);
        assert_eq!(sel[0], 0, "imperceptible mesh must not waste headroom");
        assert_eq!(sel[1], 1, "mesh with normal_p95_deg > 5 must still upgrade");
        assert_eq!(sel[2], 1, "mesh with uv_p95 > 1/1024 must still upgrade");

        // Phase 4 Round 2: edge_p95_mm > 0.5, max_mm > 2.0, edge_normal_p95_deg > 5.0 must ALL upgrade
        let mut e0 = c0.clone();
        e0.quality.edge_p95_mm = 0.8;
        let e1 = make_dummy_candidate(3, 400, 0.0, 0, false);

        let mut m0 = c0.clone();
        m0.quality.max_mm = 5.0;
        let m1 = make_dummy_candidate(4, 400, 0.0, 0, false);

        let mut en0 = c0.clone();
        en0.quality.edge_normal_p95_deg = 8.0;
        let en1 = make_dummy_candidate(5, 400, 0.0, 0, false);

        let preps2 = vec![
            make_prep(vec![c0, c1]),
            make_prep(vec![e0, e1]),
            make_prep(vec![m0, m1]),
            make_prep(vec![en0, en1]),
        ];
        let mut sel2 = vec![0usize, 0usize, 0usize, 0usize];
        greedy_upgrade_in_headroom(&preps2, &mut sel2, 20_000, 20_000);
        assert_eq!(sel2[0], 0, "fully imperceptible mesh must not waste headroom");
        assert_eq!(sel2[1], 1, "mesh with edge_p95_mm > 0.5 must upgrade");
        assert_eq!(sel2[2], 1, "mesh with max_mm > 2.0 must upgrade");
        assert_eq!(sel2[3], 1, "mesh with edge_normal_p95_deg > 5.0 must upgrade");
    }

    #[test]
    fn phase4b_pareto_frontier_keeps_rim_max_mm_improvement_when_area_p95_is_tiny() {
        let mut coarse = make_dummy_candidate(0, 24, 0.001, 0, false);
        coarse.quality.max_mm = 59.1;
        coarse.quality.edge_p95_mm = 10.0;
        let mut mid = make_dummy_candidate(0, 84, 0.001, 0, false);
        mid.quality.max_mm = 4.0;
        mid.quality.edge_p95_mm = 0.8;
        let mut orig = make_dummy_candidate(0, 168, 0.0, 0, false);
        orig.quality.max_mm = 0.0;
        orig.quality.edge_p95_mm = 0.0;

        let frontier = prune_pareto_frontier(vec![orig, mid, coarse]);
        assert_eq!(
            frontier.len(),
            3,
            "frontier must retain coarse, mid, and orig when rim edge_p95_mm/max_mm improve"
        );
    }

    #[test]
    fn phase4b_gap_probes_find_intermediate_passing_level_for_flat_open_border_mesh() {
        // Multi-strip flat curved ribbon (open border, ~0 plane curvature) where QEM error
        // jumps from original to very coarse unless target-ratio gap probes run.
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        let segs = 48usize;
        let rings = 6usize;
        for s in 0..=segs {
            let a = (s as f32 / segs as f32) * std::f32::consts::PI;
            let (ca, sa) = (a.cos(), a.sin());
            for r in 0..=rings {
                let rad = 1.0 + (r as f32 / rings as f32) * 0.25;
                positions.push([ca * rad, 0.0, sa * rad]);
                normals.push([0.0, 1.0, 0.0]);
                uvs.push([s as f32 / segs as f32, r as f32 / rings as f32]);
            }
        }
        let stride = (rings + 1) as u32;
        for s in 0..segs as u32 {
            for r in 0..rings as u32 {
                let i0 = s * stride + r;
                let i1 = i0 + 1;
                let i2 = i0 + stride;
                let i3 = i2 + 1;
                indices.extend_from_slice(&[i0, i2, i3, i0, i3, i1]);
            }
        }
        let orig_tris = indices.len() / 3;
        let ribbon = StageMesh {
            id: 0,
            name: "FlatCurvedRibbon".to_string(),
            positions,
            normals,
            uvs,
            uvs_1: Vec::new(),
            tangents: Vec::new(),
            colors: Vec::new(),
            indices,
            material_index: Some(0),
            has_skin_or_morph: false,
        };
        let scene = StageScene {
            name: "RibbonGapProbe".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "FlatCurvedRibbon".to_string(),
                matrix: identity_mat(),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![ribbon],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut cfg = JobConfig::web_profile();
        cfg.ratio = 0.50;
        let out = optimize_loaded_scene(
            scene,
            "ribbon.glb",
            1024 * 1024,
            &HashSet::new(),
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(out.after_tris < orig_tris, "expected simplification below {orig_tris}, got {}", out.after_tris);
        assert_eq!(out.quality.degraded_mesh_count, 0, "expected passing intermediate level");
    }

    #[test]
    fn shape_first_never_prunes_sub_2cm_mesh_when_over_budget() {
        // Locked heavy mesh forces total triangles above budget even at max eps so `!found_fit`.
        let mut heavy = make_thin_tube(0, "LockedHeavy", 256, 512, 1.0, 4.0);
        heavy.name = "LED_SCREEN_MAIN".to_string();
        let tiny = make_thin_tube(1, "TinyPin", 8, 2, 0.004, 0.015); // 15 mm < 20 mm
        let tiny_orig_tris = tiny.tri_count();
        let mut scene = StageScene {
            name: "ShapeFirstTiny".to_string(),
            root_nodes: vec![0, 1],
            nodes: vec![
                StageNode {
                    name: "LED_SCREEN_MAIN".to_string(),
                    matrix: identity_mat(),
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "TinyPin".to_string(),
                    matrix: identity_mat(),
                    mesh_index: Some(1),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
            ],
            meshes: vec![heavy, tiny],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let mut locked = HashSet::new();
        locked.insert(0usize);
        let mut cfg = JobConfig::web_profile();
        cfg.shape_first = true;
        let out = simplify_scene_world_error(
            &mut scene,
            &locked,
            &[1.0, 1.0],
            1.0,
            &[4.0, 0.015],
            &cfg,
            &CancelToken::new(),
            &mut |_| {},
        )
        .unwrap();
        assert!(
            out.mesh_results[1].after_tris > 0 && out.mesh_results[1].after_tris <= tiny_orig_tris,
            "shape_first must keep sub-2cm mesh non-empty, got {:?}",
            out.mesh_results[1]
        );
        assert!(
            out.pruned_meshes.iter().all(|&p| !p),
            "shape_first must not prune any mesh, got {:?}",
            out.pruned_meshes
        );
    }

    #[test]
    fn world_error_preserves_vertex_colors_through_optimize_and_merge() {
        let mut colored = make_thin_tube(0, "ColoredProp", 16, 12, 0.5, 2.0);
        colored.colors = colored
            .positions
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let t = (i % 5) as f32 / 4.0;
                [0.2 + 0.6 * t, 0.7 - 0.5 * t, 0.3, 1.0]
            })
            .collect();
        let scene = StageScene {
            name: "VertexColorRoundtrip".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "ColoredProp".to_string(),
                matrix: identity_mat(),
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            }],
            meshes: vec![colored],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let cfg = JobConfig::web_profile();
        let dir = std::env::temp_dir().join(format!("amo_vcol_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let in_path = dir.join("in.glb");
        let out_path = dir.join("out.glb");
        let bytes = crate::glb_writer::encode_glb(&scene, &[], 64 * 1024 * 1024, 256 * 1024 * 1024)
            .unwrap();
        crate::glb_writer::write_glb_atomic(&in_path, &bytes).unwrap();
        let _rep = optimize_file(&in_path, &out_path, &cfg, &CancelToken::new(), |_| {}).unwrap();
        let reloaded =
            crate::ingest::glb_reader::load_gltf_or_glb(&out_path, &CancelToken::new()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!reloaded.meshes.is_empty());
        let m = &reloaded.meshes[0];
        assert_eq!(
            m.colors.len(),
            m.positions.len(),
            "COLOR_0 must survive optimize_file + write_glb + re-ingest"
        );
        assert!(
            m.colors.iter().any(|c| (c[0] - c[1]).abs() > 0.1),
            "expected non-uniform vertex colors to survive"
        );
    }
}

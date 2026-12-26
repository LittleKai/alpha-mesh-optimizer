use crate::types::OptError;
use meshopt::ffi;
use std::collections::HashMap;
use std::mem;
use std::sync::Once;

/// Matches `meshopt_SimplifyLockBorder` (`1 << 0`) in meshoptimizer v1.0+.
pub const SIMPLIFY_LOCK_BORDER: u32 = 1 << 0;
/// Matches `meshopt_SimplifyErrorAbsolute` (`1 << 2`): interpret `target_error` in linear object/world units.
pub const SIMPLIFY_ERROR_ABSOLUTE: u32 = 1 << 2;
/// Matches `meshopt_SimplifyPrune` (`1 << 3`): allow pruning microscopic disconnected components (micro-hardware only).
pub const SIMPLIFY_PRUNE: u32 = 1 << 3;
/// Matches `meshopt_SimplifyPermissive` (`1 << 5`): allow collapses across flat-shaded normal seams.
pub const SIMPLIFY_PERMISSIVE: u32 = 1 << 5;
/// Matches `meshopt_SimplifyErrorClamped` (`1 << 8`): clamp attribute error to match position error scale.
pub const SIMPLIFY_ERROR_CLAMPED: u32 = 1 << 8;
/// Matches `meshopt_SimplifyVertex_Lock` (`1 << 0`): lock vertex against collapse.
pub const SIMPLIFY_VERTEX_LOCK: u8 = 1 << 0;
/// Matches `meshopt_SimplifyVertex_Protect` (`1 << 1`): keep UV seam protected under `SIMPLIFY_PERMISSIVE`.
pub const SIMPLIFY_VERTEX_PROTECT: u8 = 1 << 1;

const MAX_SLOPPY_TARGET_ERROR: f32 = 0.10;

static MESHOPT_INIT: Once = Once::new();

/// Locks `meshopt` global index encoding version once before any parallel worker executes.
/// Vertex streams pass `version = 0` explicitly via `encode_vertex_buffer_level`.
pub fn init_meshopt_once() {
    MESHOPT_INIT.call_once(|| unsafe {
        ffi::meshopt_encodeIndexVersion(1);
    });
}

/// Safe replacement for `meshopt::calc_uv_offset_and_scale` (Defect #1: upstream folds from f32::MAX).
pub fn calc_uv_offset_and_scale_checked(uvs: &[[f32; 2]]) -> Result<([f32; 2], [f32; 2]), OptError> {
    if uvs.is_empty() {
        return Ok(([0.0, 0.0], [1.0, 1.0]));
    }
    let mut min_uv = [f32::INFINITY; 2];
    let mut max_uv = [f32::NEG_INFINITY; 2];
    for uv in uvs {
        if !uv[0].is_finite() || !uv[1].is_finite() {
            return Err(OptError::InvalidGeometry(
                "UV coordinates contain NaN or Infinity.".to_string(),
            ));
        }
        min_uv[0] = min_uv[0].min(uv[0]);
        min_uv[1] = min_uv[1].min(uv[1]);
        max_uv[0] = max_uv[0].max(uv[0]);
        max_uv[1] = max_uv[1].max(uv[1]);
    }
    let range = [
        (max_uv[0] - min_uv[0]).max(0.0),
        (max_uv[1] - min_uv[1]).max(0.0),
    ];
    Ok((min_uv, range))
}

/// Safe replacement for `meshopt::convert_indices_32_to_16` (Defect #2: upstream wraps 65536 -> 0u16).
pub fn convert_indices_checked(indices: &[u32], vertex_count: usize) -> Result<Vec<u16>, OptError> {
    if vertex_count > 65_535 {
        return Err(OptError::InvalidMeshopt(format!(
            "Cannot convert to u16 indices: vertex_count ({vertex_count}) exceeds 65535."
        )));
    }
    let mut out = Vec::with_capacity(indices.len());
    for &idx in indices {
        if (idx as usize) >= vertex_count {
            return Err(OptError::InvalidMeshopt(format!(
                "Index {idx} out of bounds for vertex_count {vertex_count}."
            )));
        }
        let u16_idx = u16::try_from(idx).map_err(|_| {
            OptError::InvalidMeshopt(format!("Index {idx} overflows u16."))
        })?;
        out.push(u16_idx);
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct CompactOptimizedMesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub uvs_1: Vec<[f32; 2]>,
    pub tangents: Vec<[f32; 4]>,
    pub colors: Vec<[f32; 4]>,
    pub indices: Vec<u32>,
    pub actual_error: f32,
}

pub type OptimizedMeshStreams = (Vec<[f32; 3]>, Vec<[f32; 3]>, Vec<[f32; 2]>, Vec<u32>);
pub type OptimizedMeshExtStreams = (
    Vec<[f32; 3]>,
    Vec<[f32; 3]>,
    Vec<[f32; 2]>,
    Vec<[f32; 2]>,
    Vec<[f32; 4]>,
    Vec<[f32; 4]>,
    Vec<u32>,
);

/// Runs `meshopt_optimizeVertexCache` + `meshopt_optimizeVertexFetchRemap` across all streams,
/// optionally carrying `uvs_1` (`TEXCOORD_1`), `tangents` (`TANGENT`), and `colors` (`COLOR_0`)
/// when non-empty.
#[allow(clippy::too_many_arguments)]
pub fn optimize_cache_and_fetch_ext(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    uvs_1: &[[f32; 2]],
    tangents: &[[f32; 4]],
    colors: &[[f32; 4]],
    indices: &[u32],
) -> Result<OptimizedMeshExtStreams, OptError> {
    let v_count = positions.len();
    if v_count == 0 || indices.is_empty() || !indices.len().is_multiple_of(3) {
        return Err(OptError::InvalidGeometry(
            "Cannot optimize empty or non-triangle mesh.".to_string(),
        ));
    }
    if normals.len() != v_count || uvs.len() != v_count {
        return Err(OptError::InvalidGeometry(
            "Attribute length mismatch during vertex fetch optimization.".to_string(),
        ));
    }
    let has_uv1 = !uvs_1.is_empty();
    let has_tan = !tangents.is_empty();
    let has_col = !colors.is_empty();
    if (has_uv1 && uvs_1.len() != v_count)
        || (has_tan && tangents.len() != v_count)
        || (has_col && colors.len() != v_count)
    {
        return Err(OptError::InvalidGeometry(
            "Secondary attribute length mismatch during vertex fetch optimization.".to_string(),
        ));
    }
    if indices.iter().any(|&i| (i as usize) >= v_count) {
        return Err(OptError::InvalidMeshopt(
            "Index out of bounds during vertex cache optimization.".to_string(),
        ));
    }

    let mut opt_indices = vec![0u32; indices.len()];
    unsafe {
        ffi::meshopt_optimizeVertexCache(
            opt_indices.as_mut_ptr(),
            indices.as_ptr(),
            indices.len(),
            v_count,
        );
    }

    let mut remap = vec![u32::MAX; v_count];
    let unique = unsafe {
        ffi::meshopt_optimizeVertexFetchRemap(
            remap.as_mut_ptr(),
            opt_indices.as_ptr(),
            opt_indices.len(),
            v_count,
        )
    };
    if unique == 0 {
        return Err(OptError::InvalidMeshopt(
            "optimizeVertexFetchRemap produced 0 unique vertices.".to_string(),
        ));
    }

    let mut out_pos = vec![[0.0f32; 3]; unique];
    let mut out_nrm = vec![[0.0f32; 3]; unique];
    let mut out_uv = vec![[0.0f32; 2]; unique];
    let mut out_uv1 = if has_uv1 { vec![[0.0f32; 2]; unique] } else { Vec::new() };
    let mut out_tan = if has_tan { vec![[0.0f32; 4]; unique] } else { Vec::new() };
    let mut out_col = if has_col { vec![[1.0f32; 4]; unique] } else { Vec::new() };

    for (old_v, &dst_raw) in remap.iter().enumerate() {
        let dst = dst_raw as usize;
        if dst_raw == u32::MAX || dst >= unique {
            continue;
        }
        out_pos[dst] = positions[old_v];
        out_nrm[dst] = normals[old_v];
        out_uv[dst] = uvs[old_v];
        if has_uv1 {
            out_uv1[dst] = uvs_1[old_v];
        }
        if has_tan {
            out_tan[dst] = tangents[old_v];
        }
        if has_col {
            out_col[dst] = colors[old_v];
        }
    }

    for idx in &mut opt_indices {
        let mapped = remap[*idx as usize];
        if mapped == u32::MAX || (mapped as usize) >= unique {
            return Err(OptError::InvalidMeshopt(
                "Invalid remap sentinel encountered in index buffer.".to_string(),
            ));
        }
        *idx = mapped;
    }

    Ok((out_pos, out_nrm, out_uv, out_uv1, out_tan, out_col, opt_indices))
}

/// Runs `meshopt_optimizeVertexCache` + `meshopt_optimizeVertexFetchRemap` across all 3 streams.
pub fn optimize_cache_and_fetch(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
) -> Result<OptimizedMeshStreams, OptError> {
    let (pos, nrm, uv, _, _, _, idx) =
        optimize_cache_and_fetch_ext(positions, normals, uvs, &[], &[], &[], indices)?;
    Ok((pos, nrm, uv, idx))
}

/// Computes AABB extents `[dx, dy, dz]` of a vertex position slice.
pub fn compute_aabb_extents(positions: &[[f32; 3]]) -> [f32; 3] {
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    for p in positions {
        for k in 0..3 {
            if p[k].is_finite() {
                mn[k] = mn[k].min(p[k]);
                mx[k] = mx[k].max(p[k]);
            }
        }
    }
    if !mn[0].is_finite() {
        return [0.0; 3];
    }
    [
        (mx[0] - mn[0]).max(0.0),
        (mx[1] - mn[1]).max(0.0),
        (mx[2] - mn[2]).max(0.0),
    ]
}

/// Computes AABB extents `[dx, dy, dz]` strictly over in-bounds vertices referenced by `indices`
/// (falling back to `compute_aabb_extents(positions)` only when `indices` is empty) so unreferenced
/// vertices in shared glTF `POSITION` accessors never skew extent guards or world-scale error caps.
pub fn compute_indexed_aabb_extents(positions: &[[f32; 3]], indices: &[u32]) -> [f32; 3] {
    if indices.is_empty() {
        return compute_aabb_extents(positions);
    }
    let v_len = positions.len();
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    for &idx in indices {
        let i = idx as usize;
        if i >= v_len {
            continue;
        }
        let p = positions[i];
        for k in 0..3 {
            if p[k].is_finite() {
                mn[k] = mn[k].min(p[k]);
                mx[k] = mx[k].max(p[k]);
            }
        }
    }
    [
        if mn[0].is_finite() && mx[0].is_finite() { (mx[0] - mn[0]).max(0.0) } else { 0.0 },
        if mn[1].is_finite() && mx[1].is_finite() { (mx[1] - mn[1]).max(0.0) } else { 0.0 },
        if mn[2].is_finite() && mx[2].is_finite() { (mx[2] - mn[2]).max(0.0) } else { 0.0 },
    ]
}

/// Computes total triangle surface area in local coordinate units squared.
pub fn compute_surface_area(positions: &[[f32; 3]], indices: &[u32]) -> f64 {
    let v_len = positions.len();
    let mut area = 0.0f64;
    for &[i0, i1, i2] in indices.as_chunks::<3>().0 {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        if a >= v_len || b >= v_len || c >= v_len {
            continue;
        }
        let pa = positions[a];
        let pb = positions[b];
        let pc = positions[c];
        let ux = (pb[0] - pa[0]) as f64;
        let uy = (pb[1] - pa[1]) as f64;
        let uz = (pb[2] - pa[2]) as f64;
        let vx = (pc[0] - pa[0]) as f64;
        let vy = (pc[1] - pa[1]) as f64;
        let vz = (pc[2] - pa[2]) as f64;
        let cx = uy * vz - uz * vy;
        let cy = uz * vx - ux * vz;
        let cz = ux * vy - uy * vx;
        let tri_area = 0.5 * (cx * cx + cy * cy + cz * cz).sqrt();
        if tri_area.is_finite() {
            area += tri_area;
        }
    }
    area
}

/// Counts `(total_components, structural_components)` in a mesh by welding co-located vertices
/// at `1e-4` local tolerance and unioning triangle edges. A component counts as structural when
/// it has at least `min_component_tris` triangles and world surface area `>= min_component_area_m2`
/// (separating 3D volumetric bars/tubes from single-triangle soup and tiny fasteners).
pub fn count_structural_components(
    positions: &[[f32; 3]],
    indices: &[u32],
    world_scale_m: f32,
    min_component_tris: usize,
    min_component_area_m2: f64,
) -> (usize, usize) {
    let v_len = positions.len();
    if v_len == 0 || indices.len() < 3 {
        return (0, 0);
    }
    let scale = if world_scale_m.is_finite() && world_scale_m > 0.0 {
        world_scale_m as f64
    } else {
        1.0
    };
    let area_scale = scale * scale;
    let inv_tol = 1e4f64;

    let mut pos_map: HashMap<(i64, i64, i64), usize> = HashMap::with_capacity(v_len);
    let mut v_remap = vec![0usize; v_len];
    let mut next_id = 0usize;
    for (i, p) in positions.iter().enumerate() {
        let key = (
            (p[0] as f64 * inv_tol).round() as i64,
            (p[1] as f64 * inv_tol).round() as i64,
            (p[2] as f64 * inv_tol).round() as i64,
        );
        let id = *pos_map.entry(key).or_insert_with(|| {
            let cur = next_id;
            next_id += 1;
            cur
        });
        v_remap[i] = id;
    }

    let mut parent: Vec<usize> = (0..next_id).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    fn union(parent: &mut [usize], a: usize, b: usize) {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            parent[ra] = rb;
        }
    }

    for &[i0, i1, i2] in indices.as_chunks::<3>().0 {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        if a >= v_len || b >= v_len || c >= v_len {
            continue;
        }
        union(&mut parent, v_remap[a], v_remap[b]);
        union(&mut parent, v_remap[b], v_remap[c]);
    }

    let mut comp_stats: HashMap<usize, (usize, f64)> = HashMap::new();
    for &[i0, i1, i2] in indices.as_chunks::<3>().0 {
        let (a, b, c) = (i0 as usize, i1 as usize, i2 as usize);
        if a >= v_len || b >= v_len || c >= v_len {
            continue;
        }
        let root = find(&mut parent, v_remap[a]);
        let pa = positions[a];
        let pb = positions[b];
        let pc = positions[c];
        let ux = (pb[0] - pa[0]) as f64;
        let uy = (pb[1] - pa[1]) as f64;
        let uz = (pb[2] - pa[2]) as f64;
        let vx = (pc[0] - pa[0]) as f64;
        let vy = (pc[1] - pa[1]) as f64;
        let vz = (pc[2] - pa[2]) as f64;
        let cx = uy * vz - uz * vy;
        let cy = uz * vx - ux * vz;
        let cz = ux * vy - uy * vx;
        let tri_area = 0.5 * (cx * cx + cy * cy + cz * cz).sqrt();
        let entry = comp_stats.entry(root).or_insert((0, 0.0));
        entry.0 += 1;
        if tri_area.is_finite() {
            entry.1 += tri_area * area_scale;
        }
    }

    let total = comp_stats.len();
    let structural = comp_stats
        .values()
        .filter(|&&(tris, area_m2)| tris >= min_component_tris && area_m2 >= min_component_area_m2)
        .count();
    (total, structural)
}

/// Guards against cumulative shape collapse against an explicit reference `(ref_extents, ref_area)`
/// (typically the original un-decimated mesh) so multi-pass simplification cannot silently erode
/// surface area below `min_area_ratio`.
pub fn preserves_ref_bounds_and_area(
    ref_extents: [f32; 3],
    ref_area: f64,
    after_pos: &[[f32; 3]],
    after_idx: &[u32],
    min_extent_ratio: f32,
    min_area_ratio: f64,
) -> bool {
    let ae = compute_indexed_aabb_extents(after_pos, after_idx);
    let bmax = ref_extents[0].max(ref_extents[1]).max(ref_extents[2]);
    if bmax.is_finite() && bmax > 1e-6 {
        for k in 0..3 {
            if ref_extents[k] > bmax * 0.10 && ae[k] < ref_extents[k] * min_extent_ratio {
                return false;
            }
        }
    }
    if min_area_ratio > 0.0 && ref_area.is_finite() && ref_area > 1e-9 {
        let aa = compute_surface_area(after_pos, after_idx);
        if !aa.is_finite() || aa < ref_area * min_area_ratio {
            return false;
        }
    }
    true
}

/// Guards against catastrophic shape collapse or interior object deletion during simplification:
/// verifies every non-trivial AABB axis (`> 10%` of max extent) retains `>= min_extent_ratio`
/// and total surface area retains `>= min_area_ratio`.
pub fn preserves_geometry_bounds_and_area(
    before_pos: &[[f32; 3]],
    before_idx: &[u32],
    after_pos: &[[f32; 3]],
    after_idx: &[u32],
    min_extent_ratio: f32,
    min_area_ratio: f64,
) -> bool {
    let be = compute_indexed_aabb_extents(before_pos, before_idx);
    let ba = if min_area_ratio > 0.0 {
        compute_surface_area(before_pos, before_idx)
    } else {
        0.0
    };
    preserves_ref_bounds_and_area(be, ba, after_pos, after_idx, min_extent_ratio, min_area_ratio)
}

/// Builds a per-vertex `vertex_lock` array marking UV-seam (and mirrored-tangent seam) vertices
/// with `SIMPLIFY_VERTEX_PROTECT` (`1 << 1`), matching `gltfpack::simplifyProtect`.
pub fn build_uv_seam_protect_locks(positions: &[[f32; 3]], uvs: &[[f32; 2]]) -> Vec<u8> {
    build_uv_and_tangent_seam_protect_locks(positions, uvs, &[], &[])
}

pub fn build_uv_and_tangent_seam_protect_locks(
    positions: &[[f32; 3]],
    uvs: &[[f32; 2]],
    uvs_1: &[[f32; 2]],
    tangents: &[[f32; 4]],
) -> Vec<u8> {
    let n = positions.len();
    let mut locks = vec![0u8; n];
    if n == 0 || uvs.len() != n {
        return locks;
    }

    #[inline]
    fn canon_bits(v: f32) -> u32 {
        if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() }
    }

    let has_uv1 = uvs_1.len() == n;
    let has_tan = tangents.len() == n;
    struct SeamEntry {
        uv0: [f32; 2],
        uv1: [f32; 2],
        tan_w: f32,
        is_seam: bool,
    }
    let mut pos_uv: HashMap<[u32; 3], SeamEntry> = HashMap::with_capacity(n);
    for i in 0..n {
        let p = positions[i];
        let key = [canon_bits(p[0]), canon_bits(p[1]), canon_bits(p[2])];
        let uv0 = uvs[i];
        let uv1 = if has_uv1 { uvs_1[i] } else { [0.0, 0.0] };
        let tan_w = if has_tan { tangents[i][3] } else { 0.0 };
        match pos_uv.get_mut(&key) {
            None => {
                pos_uv.insert(
                    key,
                    SeamEntry {
                        uv0,
                        uv1,
                        tan_w,
                        is_seam: false,
                    },
                );
            }
            Some(entry) => {
                if !entry.is_seam {
                    let uv0_diff = (uv0[0] - entry.uv0[0]).abs() > 1e-4
                        || (uv0[1] - entry.uv0[1]).abs() > 1e-4;
                    let uv1_diff = has_uv1
                        && ((uv1[0] - entry.uv1[0]).abs() > 1e-4
                            || (uv1[1] - entry.uv1[1]).abs() > 1e-4);
                    let tan_flip = has_tan && (tan_w * entry.tan_w) < 0.0;
                    if uv0_diff || uv1_diff || tan_flip {
                        entry.is_seam = true;
                    }
                }
            }
        }
    }

    for i in 0..n {
        let p = positions[i];
        let key = [canon_bits(p[0]), canon_bits(p[1]), canon_bits(p[2])];
        if pos_uv.get(&key).is_some_and(|e| e.is_seam) {
            locks[i] = SIMPLIFY_VERTEX_PROTECT;
        }
    }
    locks
}

/// Checked QEM simplification wrapper (Defect #3 fix: strict bounds assertions + 0xFFFFFFFF remap sentinel).
#[allow(clippy::too_many_arguments)]
pub fn simplify_with_attributes_checked(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
    vertex_lock: Option<&[u8]>,
    target_index_count: usize,
    target_error: f32,
    lock_border: bool,
) -> Result<Option<CompactOptimizedMesh>, OptError> {
    let options = if lock_border { SIMPLIFY_LOCK_BORDER } else { 0 };
    simplify_with_options_checked(
        positions,
        normals,
        uvs,
        indices,
        vertex_lock,
        target_index_count,
        target_error,
        options,
        true,
        None,
    )
}

/// Checked QEM simplification with explicit `meshopt_Simplify*` bitmask, optional UV protection
/// (set `protect_uv_seams = true` only for textured materials so box-mapped untextured hardware
/// does not stall `SIMPLIFY_PERMISSIVE`), and optional `(min_extent_ratio, min_area_ratio)` guard.
#[allow(clippy::too_many_arguments)]
pub fn simplify_with_options_checked(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
    vertex_lock: Option<&[u8]>,
    target_index_count: usize,
    target_error: f32,
    options: u32,
    protect_uv_seams: bool,
    bounds_guard: Option<(f32, f64)>,
) -> Result<Option<CompactOptimizedMesh>, OptError> {
    simplify_with_options_ext(
        positions,
        normals,
        uvs,
        &[],
        &[],
        &[],
        indices,
        vertex_lock,
        target_index_count,
        target_error,
        options,
        protect_uv_seams,
        bounds_guard,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn simplify_with_options_ext(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    uvs_1: &[[f32; 2]],
    tangents: &[[f32; 4]],
    colors: &[[f32; 4]],
    indices: &[u32],
    vertex_lock: Option<&[u8]>,
    target_index_count: usize,
    target_error: f32,
    options: u32,
    protect_uv_seams: bool,
    bounds_guard: Option<(f32, f64)>,
) -> Result<Option<CompactOptimizedMesh>, OptError> {
    let v_count = positions.len();
    if v_count == 0 || indices.is_empty() || !indices.len().is_multiple_of(3) {
        return Err(OptError::InvalidGeometry(
            "Mesh must have non-empty positions and triangle indices divisible by 3.".to_string(),
        ));
    }
    if normals.len() != v_count || uvs.len() != v_count {
        return Err(OptError::InvalidGeometry(
            "Normal and UV stream lengths must match position count.".to_string(),
        ));
    }
    let has_uv1 = !uvs_1.is_empty();
    let has_tan = !tangents.is_empty();
    let has_col = !colors.is_empty();
    if (has_uv1 && uvs_1.len() != v_count)
        || (has_tan && tangents.len() != v_count)
        || (has_col && colors.len() != v_count)
    {
        return Err(OptError::InvalidGeometry(
            "Secondary attribute stream lengths must match position count.".to_string(),
        ));
    }
    if let Some(locks) = vertex_lock {
        if locks.len() != v_count {
            return Err(OptError::InvalidMeshopt(format!(
                "vertex_lock length ({}) != vertex_count ({v_count}).",
                locks.len()
            )));
        }
    }
    if indices.iter().any(|&i| (i as usize) >= v_count) {
        return Err(OptError::InvalidMeshopt(
            "Input index buffer contains out-of-bounds vertex index.".to_string(),
        ));
    }

    // Interleaved attributes [nx, ny, nz, u, v]:
    // - Zero UV weight when untextured so arbitrary box-projected UVs do not block QEM.
    // - In unlocked permissive convergence passes (SIMPLIFY_PERMISSIVE without SIMPLIFY_LOCK_BORDER),
    //   zero normal weight so 90-degree flat-shaded creases on tiny hardware (bolts/hinges/cushions)
    //   do not stall QEM at high triangle counts (matching glTF-Transform position-only QEM).
    const ATTR_FLOATS: usize = 5;
    let is_unlocked_permissive =
        (options & SIMPLIFY_PERMISSIVE) != 0 && (options & SIMPLIFY_LOCK_BORDER) == 0;
    let nrm_weight = if is_unlocked_permissive { 0.0 } else { 0.5 };
    let uv_weight = if protect_uv_seams { 1.0 } else { 0.0 };
    let weights: [f32; ATTR_FLOATS] = [nrm_weight, nrm_weight, nrm_weight, uv_weight, uv_weight];
    let mut attrs = Vec::with_capacity(v_count * ATTR_FLOATS);
    for i in 0..v_count {
        attrs.push(normals[i][0]);
        attrs.push(normals[i][1]);
        attrs.push(normals[i][2]);
        attrs.push(uvs[i][0]);
        attrs.push(uvs[i][1]);
    }

    let merged_locks: Option<Vec<u8>> = if (options & SIMPLIFY_PERMISSIVE) != 0 && protect_uv_seams {
        let mut auto = build_uv_and_tangent_seam_protect_locks(positions, uvs, uvs_1, tangents);
        if let Some(caller) = vertex_lock {
            for (a, &c) in auto.iter_mut().zip(caller.iter()) {
                *a |= c;
            }
        }
        Some(auto)
    } else {
        None
    };
    let effective_locks: Option<&[u8]> = merged_locks.as_deref().or(vertex_lock);

    let mut sim_indices = vec![0u32; indices.len()];
    let mut actual_error: f32 = 0.0;

    let sim_count = unsafe {
        ffi::meshopt_simplifyWithAttributes(
            sim_indices.as_mut_ptr(),
            indices.as_ptr(),
            indices.len(),
            positions.as_ptr().cast::<f32>(),
            v_count,
            mem::size_of::<[f32; 3]>(),
            attrs.as_ptr(),
            ATTR_FLOATS * mem::size_of::<f32>(),
            weights.as_ptr(),
            ATTR_FLOATS,
            effective_locks.map_or(std::ptr::null(), |l| l.as_ptr()),
            target_index_count,
            target_error,
            options,
            &mut actual_error,
        )
    };
    sim_indices.truncate(sim_count);

    if sim_indices.is_empty()
        || sim_indices.len() >= indices.len()
        || !sim_indices.len().is_multiple_of(3)
    {
        return Ok(None);
    }

    // Compact referenced vertices while explicitly guarding 0xFFFFFFFF unreferenced sentinel
    let mut remap = vec![u32::MAX; v_count];
    let mut unique: usize = 0;
    for &idx in &sim_indices {
        let vi = idx as usize;
        if vi >= v_count {
            return Err(OptError::InvalidMeshopt(
                "Simplifier produced out-of-bounds index.".to_string(),
            ));
        }
        if remap[vi] == u32::MAX {
            remap[vi] = unique as u32;
            unique += 1;
        }
    }

    let mut compact_pos = vec![[0.0f32; 3]; unique];
    let mut compact_nrm = vec![[0.0f32; 3]; unique];
    let mut compact_uv = vec![[0.0f32; 2]; unique];
    let mut compact_uv1 = if has_uv1 { vec![[0.0f32; 2]; unique] } else { Vec::new() };
    let mut compact_tan = if has_tan { vec![[0.0f32; 4]; unique] } else { Vec::new() };
    let mut compact_col = if has_col { vec![[1.0f32; 4]; unique] } else { Vec::new() };
    for (old_v, &dst_raw) in remap.iter().enumerate() {
        if dst_raw == u32::MAX || (dst_raw as usize) >= unique {
            continue;
        }
        let dst = dst_raw as usize;
        compact_pos[dst] = positions[old_v];
        compact_nrm[dst] = normals[old_v];
        compact_uv[dst] = uvs[old_v];
        if has_uv1 {
            compact_uv1[dst] = uvs_1[old_v];
        }
        if has_tan {
            compact_tan[dst] = tangents[old_v];
        }
        if has_col {
            compact_col[dst] = colors[old_v];
        }
    }
    for idx in &mut sim_indices {
        let mapped = remap[*idx as usize];
        if mapped == u32::MAX || (mapped as usize) >= unique {
            return Err(OptError::InvalidMeshopt(
                "Unreferenced sentinel found in compacted index buffer.".to_string(),
            ));
        }
        *idx = mapped;
    }

    let (opt_pos, opt_nrm, opt_uv, opt_uv1, opt_tan, opt_col, opt_idx) =
        optimize_cache_and_fetch_ext(
            &compact_pos,
            &compact_nrm,
            &compact_uv,
            &compact_uv1,
            &compact_tan,
            &compact_col,
            &sim_indices,
        )?;

    if let Some((min_ext, min_area)) = bounds_guard {
        if !preserves_geometry_bounds_and_area(
            positions, indices, &opt_pos, &opt_idx, min_ext, min_area,
        ) {
            return Ok(None);
        }
    }

    Ok(Some(CompactOptimizedMesh {
        positions: opt_pos,
        normals: opt_nrm,
        uvs: opt_uv,
        uvs_1: opt_uv1,
        tangents: opt_tan,
        colors: opt_col,
        indices: opt_idx,
        actual_error: if actual_error.is_finite() { actual_error } else { 0.0 },
    }))
}

/// Compacts referenced vertices from `sim_indices` (guarding `0xFFFFFFFF` sentinels) and runs
/// vertex-cache/fetch optimization across all attribute streams.
#[allow(clippy::too_many_arguments)]
pub fn compact_and_optimize_indices_ext(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    uvs_1: &[[f32; 2]],
    tangents: &[[f32; 4]],
    colors: &[[f32; 4]],
    sim_indices: &[u32],
) -> Result<CompactOptimizedMesh, OptError> {
    let v_count = positions.len();
    let has_uv1 = !uvs_1.is_empty();
    let has_tan = !tangents.is_empty();
    let has_col = !colors.is_empty();
    if sim_indices.is_empty() || !sim_indices.len().is_multiple_of(3) {
        return Err(OptError::InvalidGeometry(
            "Cannot compact empty or non-triangle index buffer.".to_string(),
        ));
    }
    if (has_uv1 && uvs_1.len() != v_count)
        || (has_tan && tangents.len() != v_count)
        || (has_col && colors.len() != v_count)
    {
        return Err(OptError::InvalidGeometry(
            "Secondary attribute stream lengths must match position count.".to_string(),
        ));
    }

    let mut remap = vec![u32::MAX; v_count];
    let mut unique: usize = 0;
    for &idx in sim_indices {
        let vi = idx as usize;
        if vi >= v_count {
            return Err(OptError::InvalidMeshopt(
                "Simplifier produced out-of-bounds index.".to_string(),
            ));
        }
        if remap[vi] == u32::MAX {
            remap[vi] = unique as u32;
            unique += 1;
        }
    }

    let mut compact_pos = vec![[0.0f32; 3]; unique];
    let mut compact_nrm = vec![[0.0f32; 3]; unique];
    let mut compact_uv = vec![[0.0f32; 2]; unique];
    let mut compact_uv1 = if has_uv1 { vec![[0.0f32; 2]; unique] } else { Vec::new() };
    let mut compact_tan = if has_tan { vec![[0.0f32; 4]; unique] } else { Vec::new() };
    let mut compact_col = if has_col { vec![[1.0f32; 4]; unique] } else { Vec::new() };
    for (old_v, &dst_raw) in remap.iter().enumerate() {
        if dst_raw == u32::MAX || (dst_raw as usize) >= unique {
            continue;
        }
        let dst = dst_raw as usize;
        compact_pos[dst] = positions[old_v];
        compact_nrm[dst] = normals[old_v];
        compact_uv[dst] = uvs[old_v];
        if has_uv1 {
            compact_uv1[dst] = uvs_1[old_v];
        }
        if has_tan {
            compact_tan[dst] = tangents[old_v];
        }
        if has_col {
            compact_col[dst] = colors[old_v];
        }
    }
    let mut remapped_idx = Vec::with_capacity(sim_indices.len());
    for &idx in sim_indices {
        let mapped = remap[idx as usize];
        if mapped == u32::MAX || (mapped as usize) >= unique {
            return Err(OptError::InvalidMeshopt(
                "Unreferenced sentinel found in compacted index buffer.".to_string(),
            ));
        }
        remapped_idx.push(mapped);
    }

    let (opt_pos, opt_nrm, opt_uv, opt_uv1, opt_tan, opt_col, opt_idx) =
        optimize_cache_and_fetch_ext(
            &compact_pos,
            &compact_nrm,
            &compact_uv,
            &compact_uv1,
            &compact_tan,
            &compact_col,
            &remapped_idx,
        )?;

    Ok(CompactOptimizedMesh {
        positions: opt_pos,
        normals: opt_nrm,
        uvs: opt_uv,
        uvs_1: opt_uv1,
        tangents: opt_tan,
        colors: opt_col,
        indices: opt_idx,
        actual_error: 0.0,
    })
}

/// Runs `meshopt_simplifyWithAttributes` in absolute local error mode with clamped attribute
/// error (`SIMPLIFY_ERROR_ABSOLUTE | SIMPLIFY_ERROR_CLAMPED | SIMPLIFY_PERMISSIVE`, plus optional
/// `SIMPLIFY_LOCK_BORDER`), returning raw uncompacted indices referencing the input vertex arrays
/// so callers can inspect/restore detached components before compacting.
#[allow(clippy::too_many_arguments)]
pub fn simplify_world_error_raw(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    uvs_1: &[[f32; 2]],
    tangents: &[[f32; 4]],
    indices: &[u32],
    vertex_lock: Option<&[u8]>,
    target_index_count: usize,
    target_error_local: f32,
    lock_border: bool,
    protect_uv_seams: bool,
) -> Result<Option<(Vec<u32>, f32)>, OptError> {
    let v_count = positions.len();
    if v_count == 0 || indices.is_empty() || !indices.len().is_multiple_of(3) {
        return Err(OptError::InvalidGeometry(
            "Mesh must have non-empty positions and triangle indices divisible by 3.".to_string(),
        ));
    }
    if normals.len() != v_count || uvs.len() != v_count {
        return Err(OptError::InvalidGeometry(
            "Normal and UV stream lengths must match position count.".to_string(),
        ));
    }
    if (!uvs_1.is_empty() && uvs_1.len() != v_count)
        || (!tangents.is_empty() && tangents.len() != v_count)
    {
        return Err(OptError::InvalidGeometry(
            "Secondary attribute stream lengths must match position count.".to_string(),
        ));
    }
    if indices.iter().any(|&i| (i as usize) >= v_count) {
        return Err(OptError::InvalidMeshopt(
            "Input index buffer contains out-of-bounds vertex index.".to_string(),
        ));
    }

    let options = SIMPLIFY_ERROR_ABSOLUTE
        | SIMPLIFY_ERROR_CLAMPED
        | SIMPLIFY_PERMISSIVE
        | if lock_border { SIMPLIFY_LOCK_BORDER } else { 0 };

    let ext = compute_indexed_aabb_extents(positions, indices);
    let vertex_scale = ext[0].max(ext[1]).max(ext[2]).max(1e-6);
    let rel_err = (target_error_local.max(0.0) / vertex_scale).clamp(1e-5, 1.0);

    const ATTR_FLOATS: usize = 5;
    let nrm_weight = (rel_err * 0.5).min(0.25);
    let uv_weight = if protect_uv_seams {
        (rel_err * 10.0).min(1.0)
    } else {
        0.0
    };
    let weights: [f32; ATTR_FLOATS] = [nrm_weight, nrm_weight, nrm_weight, uv_weight, uv_weight];
    let mut attrs = Vec::with_capacity(v_count * ATTR_FLOATS);
    for i in 0..v_count {
        attrs.push(normals[i][0]);
        attrs.push(normals[i][1]);
        attrs.push(normals[i][2]);
        attrs.push(uvs[i][0]);
        attrs.push(uvs[i][1]);
    }

    let merged_locks: Option<Vec<u8>> = if protect_uv_seams {
        let mut auto = build_uv_and_tangent_seam_protect_locks(positions, uvs, uvs_1, tangents);
        if let Some(caller) = vertex_lock {
            for (a, &c) in auto.iter_mut().zip(caller.iter()) {
                *a |= c;
            }
        }
        Some(auto)
    } else {
        None
    };
    let effective_locks: Option<&[u8]> = merged_locks.as_deref().or(vertex_lock);

    let mut sim_indices = vec![0u32; indices.len()];
    let mut actual_error: f32 = 0.0;
    let sim_count = unsafe {
        ffi::meshopt_simplifyWithAttributes(
            sim_indices.as_mut_ptr(),
            indices.as_ptr(),
            indices.len(),
            positions.as_ptr().cast::<f32>(),
            v_count,
            mem::size_of::<[f32; 3]>(),
            attrs.as_ptr(),
            ATTR_FLOATS * mem::size_of::<f32>(),
            weights.as_ptr(),
            ATTR_FLOATS,
            effective_locks.map_or(std::ptr::null(), |l| l.as_ptr()),
            target_index_count.min(indices.len()),
            target_error_local.max(0.0),
            options,
            &mut actual_error,
        )
    };
    sim_indices.truncate(sim_count);

    if sim_indices.len() >= indices.len() || !sim_indices.len().is_multiple_of(3) {
        return Ok(None);
    }

    let safe_err = if actual_error.is_finite() {
        actual_error
    } else if sim_indices.is_empty() {
        target_error_local.max(0.0)
    } else {
        0.0
    };
    Ok(Some((sim_indices, safe_err)))
}

/// Checked sloppy QEM fallback (`meshopt_simplifySloppy`) used only as a bounded local fallback
/// on small non-LED, non-architectural prototypes when permissive QEM stalls above Web caps.
/// Clamps `target_error <= 0.10` (matching `gltfpack`) so grid resolution stays >= 10x10x10 and
/// guards against AABB / surface-area collapse.
pub fn simplify_sloppy_checked(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
    target_index_count: usize,
    target_error: f32,
) -> Result<Option<CompactOptimizedMesh>, OptError> {
    simplify_sloppy_with_guard_checked(
        positions,
        normals,
        uvs,
        indices,
        target_index_count,
        target_error,
        (0.65, 0.45),
    )
}

/// Checked sloppy fallback with explicit `(min_extent_ratio, min_area_ratio)` preservation guard.
pub fn simplify_sloppy_with_guard_checked(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
    target_index_count: usize,
    target_error: f32,
    bounds_guard: (f32, f64),
) -> Result<Option<CompactOptimizedMesh>, OptError> {
    simplify_sloppy_with_guard_ext(
        positions,
        normals,
        uvs,
        &[],
        &[],
        &[],
        indices,
        target_index_count,
        target_error,
        bounds_guard,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn simplify_sloppy_with_guard_ext(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    uvs_1: &[[f32; 2]],
    tangents: &[[f32; 4]],
    colors: &[[f32; 4]],
    indices: &[u32],
    target_index_count: usize,
    target_error: f32,
    bounds_guard: (f32, f64),
) -> Result<Option<CompactOptimizedMesh>, OptError> {
    let v_count = positions.len();
    if v_count == 0 || indices.is_empty() || !indices.len().is_multiple_of(3) {
        return Err(OptError::InvalidGeometry(
            "Mesh must have non-empty positions and triangle indices divisible by 3.".to_string(),
        ));
    }
    if normals.len() != v_count || uvs.len() != v_count {
        return Err(OptError::InvalidGeometry(
            "Normal and UV stream lengths must match position count.".to_string(),
        ));
    }
    let has_uv1 = !uvs_1.is_empty();
    let has_tan = !tangents.is_empty();
    let has_col = !colors.is_empty();
    if (has_uv1 && uvs_1.len() != v_count)
        || (has_tan && tangents.len() != v_count)
        || (has_col && colors.len() != v_count)
    {
        return Err(OptError::InvalidGeometry(
            "Secondary attribute stream lengths must match position count.".to_string(),
        ));
    }
    if indices.iter().any(|&i| (i as usize) >= v_count) {
        return Err(OptError::InvalidMeshopt(
            "Input index buffer contains out-of-bounds vertex index.".to_string(),
        ));
    }

    let safe_error = if target_error.is_finite() {
        target_error.clamp(0.001, MAX_SLOPPY_TARGET_ERROR)
    } else {
        MAX_SLOPPY_TARGET_ERROR
    };
    let mut sim_indices = vec![0u32; indices.len()];
    let mut actual_error: f32 = 0.0;
    let sim_count = unsafe {
        ffi::meshopt_simplifySloppy(
            sim_indices.as_mut_ptr(),
            indices.as_ptr(),
            indices.len(),
            positions.as_ptr().cast::<f32>(),
            v_count,
            mem::size_of::<[f32; 3]>(),
            std::ptr::null(),
            target_index_count,
            safe_error,
            &mut actual_error,
        )
    };
    sim_indices.truncate(sim_count);

    if sim_indices.is_empty()
        || sim_indices.len() >= indices.len()
        || !sim_indices.len().is_multiple_of(3)
    {
        return Ok(None);
    }

    let mut remap = vec![u32::MAX; v_count];
    let mut unique: usize = 0;
    for &idx in &sim_indices {
        let vi = idx as usize;
        if vi >= v_count {
            return Err(OptError::InvalidMeshopt(
                "Sloppy simplifier produced out-of-bounds index.".to_string(),
            ));
        }
        if remap[vi] == u32::MAX {
            remap[vi] = unique as u32;
            unique += 1;
        }
    }

    let mut compact_pos = vec![[0.0f32; 3]; unique];
    let mut compact_nrm = vec![[0.0f32; 3]; unique];
    let mut compact_uv = vec![[0.0f32; 2]; unique];
    let mut compact_uv1 = if has_uv1 { vec![[0.0f32; 2]; unique] } else { Vec::new() };
    let mut compact_tan = if has_tan { vec![[0.0f32; 4]; unique] } else { Vec::new() };
    let mut compact_col = if has_col { vec![[1.0f32; 4]; unique] } else { Vec::new() };
    for (old_v, &dst_raw) in remap.iter().enumerate() {
        if dst_raw == u32::MAX || (dst_raw as usize) >= unique {
            continue;
        }
        let dst = dst_raw as usize;
        compact_pos[dst] = positions[old_v];
        compact_nrm[dst] = normals[old_v];
        compact_uv[dst] = uvs[old_v];
        if has_uv1 {
            compact_uv1[dst] = uvs_1[old_v];
        }
        if has_tan {
            compact_tan[dst] = tangents[old_v];
        }
        if has_col {
            compact_col[dst] = colors[old_v];
        }
    }
    for idx in &mut sim_indices {
        let mapped = remap[*idx as usize];
        if mapped == u32::MAX || (mapped as usize) >= unique {
            return Err(OptError::InvalidMeshopt(
                "Unreferenced sentinel found in compacted sloppy index buffer.".to_string(),
            ));
        }
        *idx = mapped;
    }

    let (opt_pos, opt_nrm, opt_uv, opt_uv1, opt_tan, opt_col, opt_idx) =
        optimize_cache_and_fetch_ext(
            &compact_pos,
            &compact_nrm,
            &compact_uv,
            &compact_uv1,
            &compact_tan,
            &compact_col,
            &sim_indices,
        )?;

    if !preserves_geometry_bounds_and_area(
        positions,
        indices,
        &opt_pos,
        &opt_idx,
        bounds_guard.0,
        bounds_guard.1,
    ) {
        return Ok(None);
    }

    Ok(Some(CompactOptimizedMesh {
        positions: opt_pos,
        normals: opt_nrm,
        uvs: opt_uv,
        uvs_1: opt_uv1,
        tangents: opt_tan,
        colors: opt_col,
        indices: opt_idx,
        actual_error: if actual_error.is_finite() { actual_error } else { 0.0 },
    }))
}

/// Encodes vertex buffer with version 0 (matches JS `MeshoptEncoder.encodeGltfBuffer(..., "ATTRIBUTES", 0)`).
pub fn encode_vertex_buffer_v0<T>(vertices: &[T]) -> Result<Vec<u8>, OptError> {
    init_meshopt_once();
    if vertices.is_empty() {
        return Err(OptError::InvalidMeshopt(
            "Cannot encode empty vertex buffer.".to_string(),
        ));
    }
    let stride = mem::size_of::<T>();
    if stride == 0 || stride > 256 || !stride.is_multiple_of(4) {
        return Err(OptError::InvalidMeshopt(format!(
            "Unsupported vertex stride {stride} for EXT_meshopt_compression."
        )));
    }
    meshopt::encode_vertex_buffer_level(vertices, 2, Some(0))
        .map_err(|e| OptError::InvalidMeshopt(format!("encode_vertex_buffer_level failed: {e}")))
}

/// Encodes triangle index buffer with version 1 locked via `init_meshopt_once`.
pub fn encode_index_buffer_v1(indices: &[u32], vertex_count: usize) -> Result<Vec<u8>, OptError> {
    init_meshopt_once();
    if indices.is_empty() || !indices.len().is_multiple_of(3) {
        return Err(OptError::InvalidMeshopt(
            "Index buffer for TRIANGLES mode must be non-empty and divisible by 3.".to_string(),
        ));
    }
    if indices.iter().any(|&i| (i as usize) >= vertex_count) {
        return Err(OptError::InvalidMeshopt(
            "Index out of bounds while encoding Meshopt index buffer.".to_string(),
        ));
    }
    meshopt::encode_index_buffer(indices, vertex_count)
        .map_err(|e| OptError::InvalidMeshopt(format!("encode_index_buffer failed: {e}")))
}

/// Encodes raw interleaved vertex attribute bytes with Meshopt v0 (`ATTRIBUTES`).
pub fn encode_vertex_bytes_v0(
    raw: &[u8],
    count: usize,
    byte_stride: usize,
) -> Result<Vec<u8>, OptError> {
    init_meshopt_once();
    if count == 0 || byte_stride == 0 || byte_stride > 256 || !byte_stride.is_multiple_of(4) {
        return Err(OptError::InvalidMeshopt(format!(
            "Unsupported vertex count ({count}) or stride ({byte_stride}) for EXT_meshopt_compression."
        )));
    }
    let expected = count.checked_mul(byte_stride).ok_or_else(|| {
        OptError::InvalidMeshopt("Vertex byte length overflow.".to_string())
    })?;
    if raw.len() != expected {
        return Err(OptError::InvalidMeshopt(format!(
            "Vertex buffer byte length ({}) != count * byteStride ({expected}).",
            raw.len()
        )));
    }
    let bound = unsafe { ffi::meshopt_encodeVertexBufferBound(count, byte_stride) };
    let mut encoded = vec![0u8; bound];
    let size = unsafe {
        ffi::meshopt_encodeVertexBufferLevel(
            encoded.as_mut_ptr(),
            encoded.len(),
            raw.as_ptr().cast(),
            count,
            byte_stride,
            2,
            0,
        )
    };
    if size == 0 {
        return Err(OptError::InvalidMeshopt(
            "meshopt_encodeVertexBufferLevel returned 0 bytes.".to_string(),
        ));
    }
    encoded.truncate(size);
    Ok(encoded)
}

/// Encodes raw little-endian u16/u32 triangle index bytes with Meshopt v1 (`TRIANGLES`).
pub fn encode_index_bytes_v1(
    raw: &[u8],
    count: usize,
    byte_stride: usize,
    vertex_count: usize,
) -> Result<Vec<u8>, OptError> {
    if (byte_stride != 2 && byte_stride != 4) || count == 0 || !count.is_multiple_of(3) {
        return Err(OptError::InvalidMeshopt(format!(
            "Unsupported index count ({count}) or stride ({byte_stride}) for TRIANGLES mode."
        )));
    }
    let expected = count.checked_mul(byte_stride).ok_or_else(|| {
        OptError::InvalidMeshopt("Index byte length overflow.".to_string())
    })?;
    if raw.len() != expected {
        return Err(OptError::InvalidMeshopt(format!(
            "Index buffer byte length ({}) != count * byteStride ({expected}).",
            raw.len()
        )));
    }
    let mut indices = Vec::with_capacity(count);
    if byte_stride == 2 {
        for &chunk in raw.as_chunks::<2>().0 {
            indices.push(u16::from_le_bytes(chunk) as u32);
        }
    } else {
        for &chunk in raw.as_chunks::<4>().0 {
            indices.push(u32::from_le_bytes(chunk));
        }
    }
    encode_index_buffer_v1(&indices, vertex_count)
}

/// Decodes a `EXT_meshopt_compression` bufferView back to raw bytes with memory cap & filter support.
pub fn decode_gltf_buffer(
    encoded: &[u8],
    count: usize,
    byte_stride: usize,
    mode: &str,
    filter: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, OptError> {
    if count == 0 || byte_stride == 0 || byte_stride > 256 {
        return Err(OptError::InvalidMeshopt(
            "Invalid EXT_meshopt_compression count or byteStride.".to_string(),
        ));
    }
    let total_bytes = count.checked_mul(byte_stride).ok_or_else(|| {
        OptError::InvalidMeshopt("Meshopt decoded byte size overflow.".to_string())
    })?;
    if total_bytes > max_bytes {
        return Err(OptError::InvalidMeshopt(format!(
            "Meshopt bufferView ({total_bytes} bytes) exceeds cap ({max_bytes} bytes)."
        )));
    }

    let mut out = vec![0u8; total_bytes];
    let rc = match mode {
        "ATTRIBUTES" => unsafe {
            ffi::meshopt_decodeVertexBuffer(
                out.as_mut_ptr().cast(),
                count,
                byte_stride,
                encoded.as_ptr(),
                encoded.len(),
            )
        },
        "TRIANGLES" => unsafe {
            ffi::meshopt_decodeIndexBuffer(
                out.as_mut_ptr().cast(),
                count,
                byte_stride,
                encoded.as_ptr(),
                encoded.len(),
            )
        },
        "INDICES" => unsafe {
            ffi::meshopt_decodeIndexSequence(
                out.as_mut_ptr().cast(),
                count,
                byte_stride,
                encoded.as_ptr(),
                encoded.len(),
            )
        },
        other => {
            return Err(OptError::InvalidMeshopt(format!(
                "Unknown EXT_meshopt_compression mode: {other}"
            )));
        }
    };
    if rc != 0 {
        return Err(OptError::InvalidMeshopt(format!(
            "Meshopt decoder returned error code {rc} for mode {mode}."
        )));
    }

    if mode == "ATTRIBUTES" {
        match filter {
            "NONE" | "" => {}
            "OCTAHEDRAL" => unsafe {
                ffi::meshopt_decodeFilterOct(out.as_mut_ptr().cast(), count, byte_stride);
            },
            "QUATERNION" => unsafe {
                ffi::meshopt_decodeFilterQuat(out.as_mut_ptr().cast(), count, byte_stride);
            },
            "EXPONENTIAL" => unsafe {
                ffi::meshopt_decodeFilterExp(out.as_mut_ptr().cast(), count, byte_stride);
            },
            "COLOR" => unsafe {
                ffi::meshopt_decodeFilterColor(out.as_mut_ptr().cast(), count, byte_stride);
            },
            other => {
                return Err(OptError::InvalidMeshopt(format!(
                    "Unknown EXT_meshopt_compression filter: {other}"
                )));
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rayon::prelude::*;

    #[test]
    fn defect1_uv_offset_and_scale_handles_exact_unit_bounds() {
        let uvs = [[0.0, 0.0], [1.0, 1.0], [0.25, 0.75]];
        let (min_uv, range_uv) = calc_uv_offset_and_scale_checked(&uvs).unwrap();
        assert_eq!(min_uv, [0.0, 0.0]);
        assert_eq!(range_uv, [1.0, 1.0]);

        let bad = [[0.0, f32::NAN]];
        assert!(calc_uv_offset_and_scale_checked(&bad).is_err());
    }

    #[test]
    fn defect2_convert_indices_rejects_65536_instead_of_wrapping() {
        let ok = convert_indices_checked(&[0, 1, 65_534], 65_535).unwrap();
        assert_eq!(ok, vec![0u16, 1, 65_534]);

        let err = convert_indices_checked(&[0, 1, 65_535], 65_536);
        assert!(err.is_err(), "65536 vertices must NEVER wrap 65536 -> 0u16");
    }

    #[test]
    fn defect3_simplify_guards_undersized_lock_and_sentinel() {
        let pos = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let nrm = vec![[0.0, 0.0, 1.0]; 3];
        let uv = vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        let idx = vec![0, 1, 2];
        let bad_lock = vec![0u8; 2];

        let res = simplify_with_attributes_checked(
            &pos,
            &nrm,
            &uv,
            &idx,
            Some(&bad_lock),
            3,
            0.02,
            true,
        );
        assert!(res.is_err());
    }

    #[test]
    fn defect4_parallel_encode_index_is_deterministic_version_1() {
        init_meshopt_once();
        let indices: Vec<u32> = (0..180).collect();
        let baseline = encode_index_buffer_v1(&indices, 180).unwrap();
        assert_eq!(meshopt::decode_index_version(&baseline), Some(1));

        let batch: Vec<Vec<u8>> = (0..32)
            .into_par_iter()
            .map(|_| encode_index_buffer_v1(&indices, 180).unwrap())
            .collect();
        for item in &batch {
            assert_eq!(item, &baseline);
        }

        let decoded = decode_gltf_buffer(&baseline, indices.len(), 4, "TRIANGLES", "NONE", 65536).unwrap();
        assert_eq!(decoded.len(), indices.len() * 4);
    }

    #[test]
    fn simplify_reduces_dense_grid_and_compacts_cleanly() {
        let n = 16usize;
        let mut pos = Vec::new();
        let mut nrm = Vec::new();
        let mut uv = Vec::new();
        for y in 0..=n {
            for x in 0..=n {
                let fx = x as f32 / n as f32;
                let fy = y as f32 / n as f32;
                let z = 0.05 * (fx * std::f32::consts::PI * 2.0).sin() * (fy * std::f32::consts::PI * 2.0).cos();
                pos.push([fx * 4.0, fy * 4.0, z]);
                nrm.push([0.0, 0.0, 1.0]);
                uv.push([fx, fy]);
            }
        }
        let mut idx = Vec::new();
        let stride = (n + 1) as u32;
        for y in 0..n as u32 {
            for x in 0..n as u32 {
                let a = y * stride + x;
                let b = a + 1;
                let c = a + stride;
                let d = c + 1;
                idx.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }
        let target = (idx.len() / 2) - ((idx.len() / 2) % 3);
        let sim = simplify_with_attributes_checked(&pos, &nrm, &uv, &idx, None, target, 0.05, true)
            .unwrap()
            .expect("Dense grid should simplify");
        assert!(sim.indices.len() < idx.len());
        assert!(sim.positions.len() <= pos.len());
        assert!(sim.indices.iter().all(|&i| (i as usize) < sim.positions.len()));
    }

    #[test]
    fn simplify_sloppy_reduces_dense_grid_and_compacts_cleanly() {
        let n = 16usize;
        let mut pos = Vec::new();
        let mut nrm = Vec::new();
        let mut uv = Vec::new();
        for y in 0..=n {
            for x in 0..=n {
                let fx = x as f32 / n as f32;
                let fy = y as f32 / n as f32;
                let z = 0.08 * (fx * std::f32::consts::PI * 2.0).sin() * (fy * std::f32::consts::PI * 2.0).cos();
                pos.push([fx * 4.0, fy * 4.0, z]);
                nrm.push([0.0, 0.0, 1.0]);
                uv.push([fx, fy]);
            }
        }
        let mut idx = Vec::new();
        let stride = (n + 1) as u32;
        for y in 0..n as u32 {
            for x in 0..n as u32 {
                let a = y * stride + x;
                let b = a + 1;
                let c = a + stride;
                let d = c + 1;
                idx.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }
        let target = (idx.len() / 4) - ((idx.len() / 4) % 3);
        let sim = simplify_sloppy_checked(&pos, &nrm, &uv, &idx, target, 0.35)
            .unwrap()
            .expect("Dense grid should simplify via sloppy pass");
        assert!(sim.indices.len() < idx.len());
        assert!(sim.indices.len().is_multiple_of(3));
        assert!(sim.positions.len() <= pos.len());
        assert!(sim.indices.iter().all(|&i| (i as usize) < sim.positions.len()));
    }

    fn make_flat_shaded_cylinder(segs: usize, rings: usize) -> OptimizedMeshStreams {
        // Every quad face has distinct flat normal (3 verts/tri equivalent after unweld -> >=3 wedges per corner)
        let mut pos = Vec::new();
        let mut nrm = Vec::new();
        let mut uv = Vec::new();
        let mut idx = Vec::new();
        let radius = 0.2f32;
        let height = 0.5f32;
        for r in 0..rings {
            let y0 = (r as f32 / rings as f32) * height;
            let y1 = ((r + 1) as f32 / rings as f32) * height;
            let v0 = r as f32 / rings as f32;
            let v1 = (r + 1) as f32 / rings as f32;
            for s in 0..segs {
                let a0 = (s as f32 / segs as f32) * std::f32::consts::TAU;
                let next_s = (s + 1) % segs;
                let a1 = (next_s as f32 / segs as f32) * std::f32::consts::TAU;
                let p00 = [a0.cos() * radius, y0, a0.sin() * radius];
                let p10 = [a1.cos() * radius, y0, a1.sin() * radius];
                let p11 = [a1.cos() * radius, y1, a1.sin() * radius];
                let p01 = [a0.cos() * radius, y1, a0.sin() * radius];
                let mid = 0.5 * (a0 + a1);
                let fnrm = [mid.cos(), 0.0, mid.sin()];
                let u0 = s as f32 / segs as f32;
                let u1 = (s + 1) as f32 / segs as f32;
                let base = pos.len() as u32;
                pos.extend_from_slice(&[p00, p10, p11, p01]);
                nrm.extend_from_slice(&[fnrm; 4]);
                uv.extend_from_slice(&[[u0, v0], [u1, v0], [u1, v1], [u0, v1]]);
                idx.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
            }
        }
        (pos, nrm, uv, idx)
    }

    #[test]
    fn bug_7_permissive_simplifies_flat_shaded_hardware_and_protects_uv_seams() {
        let (pos, nrm, uv, idx) = make_flat_shaded_cylinder(16, 6);
        let orig_tris = idx.len() / 3; // 192 flat-shaded tris
        let target_idx = (orig_tris / 4) * 3;

        // Standard QEM stalls on flat-shaded vertices with >= 3 co-located wedges (Kind_Locked)
        let std_res =
            simplify_with_attributes_checked(&pos, &nrm, &uv, &idx, None, target_idx, 0.12, false)
                .unwrap();
        let std_tris = std_res.as_ref().map_or(orig_tris, |m| m.indices.len() / 3);

        // Permissive QEM on untextured hardware collapses cleanly across flat normal seams
        let perm_untex = simplify_with_options_checked(
            &pos,
            &nrm,
            &uv,
            &idx,
            None,
            target_idx,
            0.12,
            SIMPLIFY_PERMISSIVE,
            false,
            Some((0.70, 0.65)),
        )
        .unwrap()
        .expect("Permissive QEM should simplify flat-shaded cylinder");
        let perm_tris = perm_untex.indices.len() / 3;
        assert!(
            perm_tris < std_tris && perm_tris <= orig_tris / 2,
            "Expected permissive QEM ({perm_tris}) to beat standard QEM ({std_tris}) on flat-shaded mesh"
        );

        // UV-seam protection tags only the meridian where u=0 meets u=1
        let locks = build_uv_seam_protect_locks(&pos, &uv);
        let protected_count = locks.iter().filter(|&&l| (l & SIMPLIFY_VERTEX_PROTECT) != 0).count();
        assert!(protected_count > 0 && protected_count < pos.len());
    }

    #[test]
    fn bug_7_bounds_and_area_guard_rejects_collapse_and_allows_planar() {
        // Planar mesh (z == 0) must be accepted when x/y and area stay intact
        let before_pos = vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0], [0.0, 10.0, 0.0]];
        let before_idx = vec![0, 1, 2, 0, 2, 3];
        assert!(preserves_geometry_bounds_and_area(
            &before_pos, &before_idx, &before_pos, &before_idx, 0.70, 0.65
        ));

        // Removing half the area (interior collapse leaving one triangle) must fail area >= 0.65
        let half_idx = vec![0, 1, 2];
        assert!(!preserves_geometry_bounds_and_area(
            &before_pos, &before_idx, &before_pos, &half_idx, 0.70, 0.65
        ));

        // Collapsing Y axis by 70% must fail extent >= 0.70
        let squashed_pos = vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 2.0, 0.0], [0.0, 2.0, 0.0]];
        assert!(!preserves_geometry_bounds_and_area(
            &before_pos, &before_idx, &squashed_pos, &before_idx, 0.70, 0.10
        ));

        // Unreferenced outlier vertex in shared POSITION accessor must not inflate indexed AABB
        let mut shared_pos = before_pos.clone();
        shared_pos.push([500.0, 500.0, 500.0]);
        assert_eq!(compute_indexed_aabb_extents(&shared_pos, &before_idx), [10.0, 10.0, 0.0]);
        assert!(preserves_geometry_bounds_and_area(
            &shared_pos, &before_idx, &before_pos, &before_idx, 0.99, 0.99
        ));
    }

    #[test]
    fn review_s1_004_sloppy_handles_nan_target_error_safely() {
        let (pos, nrm, uv, idx) = make_flat_shaded_cylinder(16, 6);
        let res = simplify_sloppy_checked(&pos, &nrm, &uv, &idx, (idx.len() / 6) * 3, f32::NAN)
            .expect("NaN target_error must be clamped cleanly instead of failing or panicking");
        if let Some(sim) = res {
            assert!(sim.actual_error.is_finite());
        }
    }
}

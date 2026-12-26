use crate::analyze::{classify_mesh_lock_with_context, is_led_display_surface};
use crate::meshopt_facade::optimize_cache_and_fetch_ext;
use crate::types::{
    trs_to_mat4, CancelToken, OptError, StageMaterial, StageMesh, StageNode, StageScene,
    MAX_MESHOPT_TOTAL_BYTES,
};
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_CHUNK_VERTICES: usize = 500_000;
const MAX_CHUNK_INDICES: usize = 2_000_000;

const IDENTITY_MAT4: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0,
    0.0, 1.0, 0.0, 0.0,
    0.0, 0.0, 1.0, 0.0,
    0.0, 0.0, 0.0, 1.0,
];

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

fn transform_point(m: &[f32; 16], p: [f32; 3]) -> [f32; 3] {
    let w = m[3] * p[0] + m[7] * p[1] + m[11] * p[2] + m[15];
    let inv_w = if w.abs() > 1e-6 { 1.0 / w } else { 1.0 };
    [
        (m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12]) * inv_w,
        (m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13]) * inv_w,
        (m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14]) * inv_w,
    ]
}

/// Returns `(upper_left_3x3_det, inverse_transpose_3x3_row_major)` for normal transformation.
fn normal_matrix_3x3(m: &[f32; 16]) -> (f64, [[f64; 3]; 3]) {
    // Column-major 4x4 -> row-major 3x3:
    // row 0: m[0], m[4], m[8]
    // row 1: m[1], m[5], m[9]
    // row 2: m[2], m[6], m[10]
    let a00 = m[0] as f64;
    let a01 = m[4] as f64;
    let a02 = m[8] as f64;
    let a10 = m[1] as f64;
    let a11 = m[5] as f64;
    let a12 = m[9] as f64;
    let a20 = m[2] as f64;
    let a21 = m[6] as f64;
    let a22 = m[10] as f64;

    let c00 = a11 * a22 - a12 * a21;
    let c01 = -(a10 * a22 - a12 * a20);
    let c02 = a10 * a21 - a11 * a20;
    let c10 = -(a01 * a22 - a02 * a21);
    let c11 = a00 * a22 - a02 * a20;
    let c12 = -(a00 * a21 - a01 * a20);
    let c20 = a01 * a12 - a02 * a11;
    let c21 = -(a00 * a12 - a02 * a10);
    let c22 = a00 * a11 - a01 * a10;

    let det = a00 * c00 + a01 * c01 + a02 * c02;
    if det.abs() > 1e-12 {
        let inv = 1.0 / det;
        // (M^-1)^T = cof(M) / det(M)
        (
            det,
            [
                [c00 * inv, c01 * inv, c02 * inv],
                [c10 * inv, c11 * inv, c12 * inv],
                [c20 * inv, c21 * inv, c22 * inv],
            ],
        )
    } else {
        (
            det,
            [
                [a00, a01, a02],
                [a10, a11, a12],
                [a20, a21, a22],
            ],
        )
    }
}

fn transform_normal(nrm_mat: &[[f64; 3]; 3], n: [f32; 3]) -> [f32; 3] {
    let x = nrm_mat[0][0] * n[0] as f64 + nrm_mat[0][1] * n[1] as f64 + nrm_mat[0][2] * n[2] as f64;
    let y = nrm_mat[1][0] * n[0] as f64 + nrm_mat[1][1] * n[1] as f64 + nrm_mat[1][2] * n[2] as f64;
    let z = nrm_mat[2][0] * n[0] as f64 + nrm_mat[2][1] * n[1] as f64 + nrm_mat[2][2] * n[2] as f64;
    let len = (x * x + y * y + z * z).sqrt();
    if len > 1e-8 && len.is_finite() {
        [(x / len) as f32, (y / len) as f32, (z / len) as f32]
    } else {
        [0.0, 1.0, 0.0]
    }
}

fn transform_tangent(m: &[f32; 16], t: [f32; 4], flip: bool) -> [f32; 4] {
    let x = (m[0] * t[0] + m[4] * t[1] + m[8] * t[2]) as f64;
    let y = (m[1] * t[0] + m[5] * t[1] + m[9] * t[2]) as f64;
    let z = (m[2] * t[0] + m[6] * t[1] + m[10] * t[2]) as f64;
    let len = (x * x + y * y + z * z).sqrt();
    let w = if flip { -t[3] } else { t[3] };
    if len > 1e-8 && len.is_finite() {
        [(x / len) as f32, (y / len) as f32, (z / len) as f32, w]
    } else {
        [1.0, 0.0, 0.0, w]
    }
}

fn estimate_mesh_decoded_bytes(
    verts: usize,
    indices: usize,
    has_uv1: bool,
    has_tangents: bool,
    has_colors: bool,
) -> usize {
    let idx_stride = if verts > 65_535 { 4 } else { 2 };
    let vert_stride = 32usize
        + if has_uv1 { 8 } else { 0 }
        + if has_tangents { 16 } else { 0 }
        + if has_colors { 16 } else { 0 };
    verts
        .saturating_mul(vert_stride)
        .saturating_add(indices.saturating_mul(idx_stride))
}

struct MergeInstance {
    node_idx: Option<usize>,
    mesh_idx: usize,
    world: [f32; 16],
}

fn is_protected_instance(
    mesh: &StageMesh,
    mesh_idx: usize,
    node_name: &str,
    material: Option<&StageMaterial>,
    ancestor_animated: bool,
    locked_set: &HashSet<usize>,
) -> bool {
    if ancestor_animated || mesh.has_skin_or_morph {
        return true;
    }
    if is_led_display_surface(mesh, node_name, material) {
        return true;
    }
    let (_, _, lock_reason) = classify_mesh_lock_with_context(mesh, node_name, material, false);
    if lock_reason == "planar_panel" || lock_reason == "led_named_planar" {
        return true;
    }
    if locked_set.contains(&mesh_idx) && lock_reason != "small" {
        return true;
    }
    false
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

/// Merges static, non-LED, non-locked mesh instances grouped by `material_index`,
/// baking world transforms into vertex streams and updating `scene.nodes`/`scene.meshes`.
/// Returns the number of source mesh instances absorbed into merged chunks.
pub fn merge_static_by_material(
    scene: &mut StageScene,
    locked_set: &HashSet<usize>,
    cancel: &CancelToken,
) -> Result<usize, OptError> {
    let (count, _) = merge_static_by_material_with_remap(scene, locked_set, cancel)?;
    Ok(count)
}

pub(crate) fn is_affine_mat4(m: &[f32; 16]) -> bool {
    m[3].abs() <= 1e-6 && m[7].abs() <= 1e-6 && m[11].abs() <= 1e-6 && (m[15] - 1.0).abs() <= 1e-6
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

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct InstancingStats {
    pub draw_calls: usize,
    pub unique_tris: usize,
    pub rendered_tris: usize,
    pub instanced_groups: usize,
    pub total_instances: usize,
    pub instance_vram_bytes: u64,
}

/// Computes GPU instancing metrics mirroring `Importer.gltf` (`01-math-webgl.js`) and
/// `inspectImportPrecheck` (`02-mapping-spatial.js`) in LumiStage Web Phase 1:
/// static, non-LED, non-animated, non-skinned/morphed, affine nodes sharing `mesh_idx` with
/// combined `count >= min_instances` split into 1 or 2 parity batches (`pos`, `mirrored`), and
/// `unique_tris` sums triangles per emitted GPU mesh.
pub(crate) fn compute_instancing_stats(
    scene: &StageScene,
    min_instances: usize,
) -> InstancingStats {
    let min_inst = min_instances.max(2);
    let mut eligible_groups: HashMap<usize, (usize, bool, bool)> = HashMap::new();
    let mut individual_draws = 0usize;
    let mut individual_unique_tris = 0usize;
    let mut rendered_tris = 0usize;
    let mut ext_inst_groups_out = (0usize, 0usize);

    if scene.nodes.is_empty() {
        for mesh in &scene.meshes {
            let t = mesh.tri_count();
            rendered_tris = rendered_tris.saturating_add(t);
            individual_unique_tris = individual_unique_tris.saturating_add(t);
            individual_draws += 1;
        }
    } else {
        struct StatsCtx<'a> {
            scene: &'a StageScene,
            eligible_groups: &'a mut HashMap<usize, (usize, bool, bool)>,
            individual_draws: &'a mut usize,
            individual_unique_tris: &'a mut usize,
            rendered_tris: &'a mut usize,
            ext_inst_groups: (usize, usize),
            visited: HashSet<usize>,
        }
        fn walk_stats(
            ctx: &mut StatsCtx<'_>,
            node_idx: usize,
            parent_mat: &[f32; 16],
            parent_animated: bool,
        ) {
            if node_idx >= ctx.scene.nodes.len() || !ctx.visited.insert(node_idx) {
                return;
            }
            let nd = &ctx.scene.nodes[node_idx];
            let world = mul_mat4(parent_mat, &nd.matrix);
            let animated = parent_animated || nd.is_animated;
            if let Some(mi) = nd.mesh_index {
                if let Some(mesh) = ctx.scene.meshes.get(mi) {
                    let t = mesh.tri_count();
                    let mat = mesh.material_index.and_then(|idx| ctx.scene.materials.get(idx));
                    let excluded = animated
                        || mesh.has_skin_or_morph
                        || is_led_display_surface(mesh, &nd.name, mat)
                        || !is_affine_mat4(&world);
                    if !nd.gpu_instances.is_empty() && !excluded {
                        let ic = nd.gpu_instances.len();
                        *ctx.rendered_tris = ctx.rendered_tris.saturating_add(t.saturating_mul(ic));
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
                        // Record EXT_mesh_gpu_instancing node directly as an instanced group.
                        *ctx.individual_draws += batches;
                        *ctx.individual_unique_tris = ctx
                            .individual_unique_tris
                            .saturating_add(t.saturating_mul(batches));
                        ctx.ext_inst_groups.0 += batches;
                        ctx.ext_inst_groups.1 = ctx.ext_inst_groups.1.saturating_add(ic);
                    } else if !nd.gpu_instances.is_empty() {
                        let ic = nd.gpu_instances.len();
                        *ctx.rendered_tris = ctx.rendered_tris.saturating_add(t.saturating_mul(ic));
                        *ctx.individual_draws += ic;
                        *ctx.individual_unique_tris = ctx
                            .individual_unique_tris
                            .saturating_add(t.saturating_mul(ic));
                    } else {
                        *ctx.rendered_tris = ctx.rendered_tris.saturating_add(t);
                        if !excluded {
                            let mirrored = det3x3_f64(&world) < 0.0;
                            let entry = ctx.eligible_groups.entry(mi).or_insert((0, false, false));
                            entry.0 += 1;
                            if mirrored {
                                entry.2 = true;
                            } else {
                                entry.1 = true;
                            }
                        } else {
                            *ctx.individual_draws += 1;
                            *ctx.individual_unique_tris =
                                ctx.individual_unique_tris.saturating_add(t);
                        }
                    }
                }
            }
            for &child in &nd.children {
                walk_stats(ctx, child, &world, animated);
            }
            ctx.visited.remove(&node_idx);
        }

        let roots = resolve_roots(scene);
        let mut ctx = StatsCtx {
            scene,
            eligible_groups: &mut eligible_groups,
            individual_draws: &mut individual_draws,
            individual_unique_tris: &mut individual_unique_tris,
            rendered_tris: &mut rendered_tris,
            ext_inst_groups: (0, 0),
            visited: HashSet::new(),
        };
        for r in roots {
            walk_stats(&mut ctx, r, &IDENTITY_MAT4, false);
        }
        ext_inst_groups_out = ctx.ext_inst_groups;
    }

    let mut draw_calls = individual_draws;
    let mut unique_tris = individual_unique_tris;
    let mut instanced_groups = ext_inst_groups_out.0;
    let mut total_instances = ext_inst_groups_out.1;
    for (mi, (count, has_pos, has_neg)) in eligible_groups {
        let mesh_tris = scene.meshes.get(mi).map_or(0, StageMesh::tri_count);
        if count >= min_inst {
            let batches = usize::from(has_pos) + usize::from(has_neg);
            draw_calls += batches;
            instanced_groups += batches;
            total_instances = total_instances.saturating_add(count);
            unique_tris = unique_tris.saturating_add(mesh_tris.saturating_mul(batches));
        } else {
            draw_calls += count;
            unique_tris = unique_tris.saturating_add(mesh_tris.saturating_mul(count));
        }
    }
    let instance_vram_bytes = (total_instances as u64).saturating_mul(64);
    InstancingStats {
        draw_calls,
        unique_tris,
        rendered_tris,
        instanced_groups,
        total_instances,
        instance_vram_bytes,
    }
}

/// Same as [`merge_static_by_material`], also returning the remapped `locked_set`
/// aligned to the post-merge `scene.meshes` indices (newly merged static chunks are unlocked).
pub(crate) fn merge_static_by_material_with_remap(
    scene: &mut StageScene,
    locked_set: &HashSet<usize>,
    cancel: &CancelToken,
) -> Result<(usize, HashSet<usize>), OptError> {
    merge_static_by_material_selective(scene, locked_set, None, cancel)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MergeGroupKey {
    material_index: Option<usize>,
    has_uvs_1: bool,
    has_tangents: bool,
    has_colors: bool,
}

fn make_merge_group_key(mesh: &StageMesh) -> MergeGroupKey {
    let v_len = mesh.positions.len();
    MergeGroupKey {
        material_index: mesh.material_index,
        has_uvs_1: v_len > 0 && mesh.uvs_1.len() == v_len,
        has_tangents: v_len > 0 && mesh.tangents.len() == v_len,
        has_colors: v_len > 0 && mesh.colors.len() == v_len,
    }
}

/// Selective static merge: when `preserve_min_instances` is `Some(min_inst)`, repeated static
/// affine groups sharing `(mesh_idx, mirrored)` with `count >= min_inst` stay unmerged so
/// GPU-instancing renderers (LumiStage Web Phase 1 + Blender Linked Instances) render them in
/// 1 draw call while singletons/pairs (`count < min_inst`) still merge by material and orphan
/// meshes are pruned.
pub(crate) fn merge_static_by_material_selective(
    scene: &mut StageScene,
    locked_set: &HashSet<usize>,
    preserve_min_instances: Option<usize>,
    cancel: &CancelToken,
) -> Result<(usize, HashSet<usize>), OptError> {
    if scene.meshes.len() < 2 && scene.nodes.len() < 2 {
        return Ok((0, locked_set.clone()));
    }

    let min_inst = preserve_min_instances.map(|n| n.max(2));
    let mut groups: BTreeMap<MergeGroupKey, Vec<MergeInstance>> = BTreeMap::new();
    let mut kept_mesh_counts: HashMap<usize, usize> = HashMap::new();

    if scene.nodes.is_empty() {
        for (mi, mesh) in scene.meshes.iter().enumerate() {
            let mat = mesh.material_index.and_then(|idx| scene.materials.get(idx));
            if is_protected_instance(mesh, mi, &mesh.name, mat, false, locked_set) {
                *kept_mesh_counts.entry(mi).or_default() += 1;
            } else {
                let key = make_merge_group_key(mesh);
                groups
                    .entry(key)
                    .or_default()
                    .push(MergeInstance {
                        node_idx: None,
                        mesh_idx: mi,
                        world: IDENTITY_MAT4,
                    });
            }
        }
    } else {
        struct WalkCtx<'a> {
            scene: &'a StageScene,
            locked_set: &'a HashSet<usize>,
            preserve_ext_inst: bool,
            eligible_instances: &'a mut Vec<MergeInstance>,
            kept_mesh_counts: &'a mut HashMap<usize, usize>,
            visited: HashSet<usize>,
        }

        fn walk(
            ctx: &mut WalkCtx<'_>,
            node_idx: usize,
            parent_mat: &[f32; 16],
            parent_animated: bool,
        ) {
            if node_idx >= ctx.scene.nodes.len() || !ctx.visited.insert(node_idx) {
                return;
            }
            let nd = &ctx.scene.nodes[node_idx];
            let world = mul_mat4(parent_mat, &nd.matrix);
            let animated = parent_animated || nd.is_animated;

            if let Some(mi) = nd.mesh_index {
                if let Some(mesh) = ctx.scene.meshes.get(mi) {
                    let mat = mesh.material_index.and_then(|idx| ctx.scene.materials.get(idx));
                    if !nd.gpu_instances.is_empty() {
                        if ctx.preserve_ext_inst
                            || is_protected_instance(mesh, mi, &nd.name, mat, animated, ctx.locked_set)
                        {
                            *ctx.kept_mesh_counts.entry(mi).or_default() += nd.gpu_instances.len();
                        } else {
                            for inst in &nd.gpu_instances {
                                ctx.eligible_instances.push(MergeInstance {
                                    node_idx: Some(node_idx),
                                    mesh_idx: mi,
                                    world: mul_mat4(&world, &trs_to_mat4(inst)),
                                });
                            }
                        }
                    } else if is_protected_instance(mesh, mi, &nd.name, mat, animated, ctx.locked_set) {
                        *ctx.kept_mesh_counts.entry(mi).or_default() += 1;
                    } else {
                        ctx.eligible_instances.push(MergeInstance {
                            node_idx: Some(node_idx),
                            mesh_idx: mi,
                            world,
                        });
                    }
                }
            }

            for &child in &nd.children {
                walk(ctx, child, &world, animated);
            }
            ctx.visited.remove(&node_idx);
        }

        let roots = resolve_roots(scene);
        let mut eligible_instances: Vec<MergeInstance> = Vec::new();
        let mut ctx = WalkCtx {
            scene,
            locked_set,
            preserve_ext_inst: min_inst.is_some(),
            eligible_instances: &mut eligible_instances,
            kept_mesh_counts: &mut kept_mesh_counts,
            visited: HashSet::new(),
        };
        for r in roots {
            walk(&mut ctx, r, &IDENTITY_MAT4, false);
        }

        let mut preserved_buckets: HashSet<(usize, bool)> = HashSet::new();
        if let Some(threshold) = min_inst {
            let mut bucket_counts: HashMap<(usize, bool), usize> = HashMap::new();
            for inst in &eligible_instances {
                if is_affine_mat4(&inst.world) {
                    let mirrored = det3x3_f64(&inst.world) < 0.0;
                    *bucket_counts.entry((inst.mesh_idx, mirrored)).or_default() += 1;
                }
            }
            for (key, cnt) in bucket_counts {
                if cnt >= threshold {
                    preserved_buckets.insert(key);
                }
            }
        }

        for inst in eligible_instances {
            let preserve_this = min_inst.is_some()
                && (!is_affine_mat4(&inst.world)
                    || preserved_buckets
                        .contains(&(inst.mesh_idx, det3x3_f64(&inst.world) < 0.0)));
            if preserve_this {
                *kept_mesh_counts.entry(inst.mesh_idx).or_default() += 1;
            } else {
                let mesh = &scene.meshes[inst.mesh_idx];
                let key = make_merge_group_key(mesh);
                groups.entry(key).or_default().push(inst);
            }
        }
    }

    // Material groups with < 2 instances stay untouched.
    let mut mergeable_groups: Vec<(MergeGroupKey, Vec<MergeInstance>)> = Vec::new();
    for (group_key, instances) in groups {
        if instances.len() >= 2 {
            mergeable_groups.push((group_key, instances));
        } else {
            for inst in instances {
                *kept_mesh_counts.entry(inst.mesh_idx).or_default() += 1;
            }
        }
    }

    let has_orphan_meshes =
        min_inst.is_some() && !scene.nodes.is_empty() && kept_mesh_counts.len() < scene.meshes.len();
    if mergeable_groups.is_empty() && !has_orphan_meshes {
        return Ok((0, locked_set.clone()));
    }

    // Check Meshopt decoded 256 MiB budget before baking instanced copies.
    let unmerged_bytes: usize = scene
        .meshes
        .iter()
        .map(|m| {
            estimate_mesh_decoded_bytes(
                m.positions.len(),
                m.indices.len(),
                !m.uvs_1.is_empty(),
                !m.tangents.is_empty(),
                !m.colors.is_empty(),
            )
        })
        .sum();
    let mut post_merge_bytes: usize = kept_mesh_counts
        .keys()
        .filter_map(|&mi| scene.meshes.get(mi))
        .map(|m| {
            estimate_mesh_decoded_bytes(
                m.positions.len(),
                m.indices.len(),
                !m.uvs_1.is_empty(),
                !m.tangents.is_empty(),
                !m.colors.is_empty(),
            )
        })
        .sum();
    for (group_key, instances) in &mergeable_groups {
        let mut chunk_v = 0usize;
        let mut chunk_i = 0usize;
        for inst in instances {
            let m = &scene.meshes[inst.mesh_idx];
            let mv = m.positions.len();
            let mi = m.indices.len();
            if chunk_v > 0 && (chunk_v + mv > MAX_CHUNK_VERTICES || chunk_i + mi > MAX_CHUNK_INDICES) {
                post_merge_bytes = post_merge_bytes.saturating_add(estimate_mesh_decoded_bytes(
                    chunk_v,
                    chunk_i,
                    group_key.has_uvs_1,
                    group_key.has_tangents,
                    group_key.has_colors,
                ));
                chunk_v = 0;
                chunk_i = 0;
            }
            chunk_v += mv;
            chunk_i += mi;
        }
        if chunk_v > 0 {
            post_merge_bytes = post_merge_bytes.saturating_add(estimate_mesh_decoded_bytes(
                chunk_v,
                chunk_i,
                group_key.has_uvs_1,
                group_key.has_tangents,
                group_key.has_colors,
            ));
        }
    }

    let safe_budget = (MAX_MESHOPT_TOTAL_BYTES * 85) / 100;
    if post_merge_bytes > safe_budget && post_merge_bytes > unmerged_bytes {
        scene.warnings.push(
            "Skipped static mesh merge because baking instanced geometry would approach the 256 MiB Meshopt decoded cap.".to_string(),
        );
        return Ok((0, locked_set.clone()));
    }

    let mut merged_source_nodes: HashSet<usize> = HashSet::new();
    let mut merged_instance_count = 0usize;
    let mut merged_meshes: Vec<StageMesh> = Vec::new();

    for (group_key, instances) in mergeable_groups {
        cancel.check()?;
        let mat_idx = group_key.material_index;
        let group_has_uv1 = group_key.has_uvs_1;
        let group_has_tan = group_key.has_tangents;
        let group_has_col = group_key.has_colors;
        let base_name = match mat_idx.and_then(|i| scene.materials.get(i)) {
            Some(mat) if !mat.name.trim().is_empty() => format!("Merged_{}", mat.name.trim()),
            Some(mat_idx_val) => {
                let _ = mat_idx_val;
                "Merged_Material".to_string()
            }
            None => "Merged_Default".to_string(),
        };

        let mut chunk_idx = 0usize;
        let mut positions: Vec<[f32; 3]> = Vec::new();
        let mut normals: Vec<[f32; 3]> = Vec::new();
        let mut uvs: Vec<[f32; 2]> = Vec::new();
        let mut uvs_1: Vec<[f32; 2]> = Vec::new();
        let mut tangents: Vec<[f32; 4]> = Vec::new();
        let mut colors: Vec<[f32; 4]> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();

        #[allow(clippy::too_many_arguments)]
        let flush_chunk = |chunk_idx: &mut usize,
                           positions: &mut Vec<[f32; 3]>,
                           normals: &mut Vec<[f32; 3]>,
                           uvs: &mut Vec<[f32; 2]>,
                           uvs_1: &mut Vec<[f32; 2]>,
                           tangents: &mut Vec<[f32; 4]>,
                           colors: &mut Vec<[f32; 4]>,
                           indices: &mut Vec<u32>,
                           out: &mut Vec<StageMesh>|
         -> Result<(), OptError> {
            if positions.is_empty() || indices.is_empty() {
                positions.clear();
                normals.clear();
                uvs.clear();
                uvs_1.clear();
                tangents.clear();
                colors.clear();
                indices.clear();
                return Ok(());
            }
            *chunk_idx += 1;
            let name = if *chunk_idx == 1 {
                base_name.clone()
            } else {
                format!("{base_name}_{}", *chunk_idx)
            };
            let (opt_pos, opt_nrm, opt_uv, opt_uv1, opt_tan, opt_col, opt_idx) =
                optimize_cache_and_fetch_ext(
                    positions, normals, uvs, uvs_1, tangents, colors, indices,
                )?;
            out.push(StageMesh {
                id: 0,
                name,
                positions: opt_pos,
                normals: opt_nrm,
                uvs: opt_uv,
                uvs_1: opt_uv1,
                tangents: opt_tan,
                colors: opt_col,
                indices: opt_idx,
                material_index: mat_idx,
                has_skin_or_morph: false,
            });
            positions.clear();
            normals.clear();
            uvs.clear();
            uvs_1.clear();
            tangents.clear();
            colors.clear();
            indices.clear();
            Ok(())
        };

        for inst in instances {
            cancel.check()?;
            if let Some(ni) = inst.node_idx {
                merged_source_nodes.insert(ni);
            }
            merged_instance_count += 1;

            let src = &scene.meshes[inst.mesh_idx];
            if src.positions.is_empty() || src.indices.is_empty() {
                continue;
            }
            let src_v = src.positions.len();
            let src_i = src.indices.len();
            if !positions.is_empty()
                && (positions.len() + src_v > MAX_CHUNK_VERTICES
                    || indices.len() + src_i > MAX_CHUNK_INDICES)
            {
                flush_chunk(
                    &mut chunk_idx,
                    &mut positions,
                    &mut normals,
                    &mut uvs,
                    &mut uvs_1,
                    &mut tangents,
                    &mut colors,
                    &mut indices,
                    &mut merged_meshes,
                )?;
            }

            let base_v = u32::try_from(positions.len()).map_err(|_| {
                OptError::InvalidGeometry("Merged mesh vertex count overflowed u32.".to_string())
            })?;
            let (det3, nrm_mat) = normal_matrix_3x3(&inst.world);
            let flip_winding = det3 < 0.0;

            for i in 0..src_v {
                positions.push(transform_point(&inst.world, src.positions[i]));
                let n = src.normals.get(i).copied().unwrap_or([0.0, 1.0, 0.0]);
                normals.push(transform_normal(&nrm_mat, n));
                uvs.push(src.uvs.get(i).copied().unwrap_or([0.0, 0.0]));
                if group_has_uv1 {
                    uvs_1.push(src.uvs_1.get(i).copied().unwrap_or([0.0, 0.0]));
                }
                if group_has_tan {
                    let t = src.tangents.get(i).copied().unwrap_or([1.0, 0.0, 0.0, 1.0]);
                    tangents.push(transform_tangent(&inst.world, t, flip_winding));
                }
                if group_has_col {
                    colors.push(src.colors.get(i).copied().unwrap_or([1.0, 1.0, 1.0, 1.0]));
                }
            }

            for &[i0, i1, i2] in src.indices.as_chunks::<3>().0 {
                if (i0 as usize) < src_v && (i1 as usize) < src_v && (i2 as usize) < src_v {
                    if flip_winding {
                        indices.push(base_v + i0);
                        indices.push(base_v + i2);
                        indices.push(base_v + i1);
                    } else {
                        indices.push(base_v + i0);
                        indices.push(base_v + i1);
                        indices.push(base_v + i2);
                    }
                }
            }
        }

        flush_chunk(
            &mut chunk_idx,
            &mut positions,
            &mut normals,
            &mut uvs,
            &mut uvs_1,
            &mut tangents,
            &mut colors,
            &mut indices,
            &mut merged_meshes,
        )?;
    }

    // Clear mesh_index on merged source nodes, then prune empty non-animated subtrees.
    if scene.nodes.is_empty() {
        let mut next_meshes: Vec<StageMesh> = Vec::new();
        let mut next_locked: HashSet<usize> = HashSet::new();
        let mut kept_ids: Vec<usize> = kept_mesh_counts.keys().copied().collect();
        kept_ids.sort_unstable();
        for old_idx in kept_ids {
            if let Some(mut m) = scene.meshes.get(old_idx).cloned() {
                let new_mi = next_meshes.len();
                m.id = new_mi;
                if locked_set.contains(&old_idx) {
                    next_locked.insert(new_mi);
                }
                next_meshes.push(m);
            }
        }
        for mut m in merged_meshes {
            m.id = next_meshes.len();
            next_meshes.push(m);
        }
        scene.meshes = next_meshes;
        return Ok((merged_instance_count, next_locked));
    }

    for &ni in &merged_source_nodes {
        if let Some(nd) = scene.nodes.get_mut(ni) {
            nd.mesh_index = None;
            nd.gpu_instances.clear();
        }
    }

    let n_len = scene.nodes.len();
    let mut needed = vec![false; n_len];
    let mut visiting = vec![false; n_len];

    fn mark_needed(
        idx: usize,
        nodes: &[StageNode],
        needed: &mut [bool],
        visiting: &mut [bool],
    ) -> bool {
        if idx >= nodes.len() {
            return false;
        }
        if needed[idx] {
            return true;
        }
        if visiting[idx] {
            return false;
        }
        visiting[idx] = true;
        let nd = &nodes[idx];
        let mut keep = nd.mesh_index.is_some() || nd.is_animated;
        for &c in &nd.children {
            if mark_needed(c, nodes, needed, visiting) {
                keep = true;
            }
        }
        visiting[idx] = false;
        needed[idx] = keep;
        keep
    }

    let orig_roots = resolve_roots(scene);
    for &r in &orig_roots {
        mark_needed(r, &scene.nodes, &mut needed, &mut visiting);
    }

    // Compact needed nodes and collect only referenced kept meshes (no orphans).
    let mut node_remap: HashMap<usize, usize> = HashMap::new();
    let mut next_nodes: Vec<StageNode> = Vec::new();
    for (old_ni, nd) in scene.nodes.iter().enumerate() {
        if needed[old_ni] {
            node_remap.insert(old_ni, next_nodes.len());
            next_nodes.push(nd.clone());
        }
    }

    let mut mesh_remap: HashMap<usize, usize> = HashMap::new();
    let mut next_meshes: Vec<StageMesh> = Vec::new();

    for nd in &mut next_nodes {
        nd.children = nd
            .children
            .iter()
            .filter_map(|old_c| node_remap.get(old_c).copied())
            .collect();
        if let Some(old_mi) = nd.mesh_index {
            if let Some(&new_mi) = mesh_remap.get(&old_mi) {
                nd.mesh_index = Some(new_mi);
            } else if let Some(mut m) = scene.meshes.get(old_mi).cloned() {
                let new_mi = next_meshes.len();
                m.id = new_mi;
                mesh_remap.insert(old_mi, new_mi);
                next_meshes.push(m);
                nd.mesh_index = Some(new_mi);
            } else {
                nd.mesh_index = None;
            }
        }
    }

    let mut next_roots: Vec<usize> = orig_roots
        .iter()
        .filter_map(|r| node_remap.get(r).copied())
        .collect();

    for mut m in merged_meshes {
        let new_mi = next_meshes.len();
        m.id = new_mi;
        let node_name = m.name.clone();
        next_meshes.push(m);
        let new_ni = next_nodes.len();
        next_nodes.push(StageNode {
            name: node_name,
            matrix: IDENTITY_MAT4,
            mesh_index: Some(new_mi),
            children: Vec::new(),
            is_animated: false,
            gpu_instances: Vec::new(),
        });
        next_roots.push(new_ni);
    }

    let mut next_locked: HashSet<usize> = HashSet::new();
    for (&old_mi, &new_mi) in &mesh_remap {
        if locked_set.contains(&old_mi) {
            next_locked.insert(new_mi);
        }
    }

    scene.nodes = next_nodes;
    scene.root_nodes = next_roots;
    scene.meshes = next_meshes;

    Ok((merged_instance_count, next_locked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StageMaterial;

    fn make_quad(name: &str, mat: Option<usize>) -> StageMesh {
        StageMesh {
            id: 0,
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
            material_index: mat,
            has_skin_or_morph: false,
            ..Default::default()
        }
    }

    fn translation_mat(tx: f32, ty: f32, tz: f32) -> [f32; 16] {
        [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            tx, ty, tz, 1.0,
        ]
    }

    fn mirrored_x_mat(tx: f32) -> [f32; 16] {
        [
            -1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            tx, 0.0, 0.0, 1.0,
        ]
    }

    #[test]
    fn merges_static_meshes_by_material_preserving_led_and_locked() {
        let mat0 = StageMaterial {
            name: "TrussSteel".to_string(),
            ..Default::default()
        };
        let mat1 = StageMaterial {
            name: "ScreenMat".to_string(),
            ..Default::default()
        };

        // 0: static small truss part A (mat 0)
        // 1: static small truss part B (mat 0, instanced twice including mirrored)
        // 2: LED-named < 24 tris wall (mat 1, MUST NOT merge)
        // 3: animated part (mat 0, MUST NOT merge)
        // 4: explicitly user-locked non-small mesh (mat 0, MUST NOT merge)
        let mut locked_mesh = make_quad("CustomProp", Some(0));
        // give >= 24 tris so it is not classified "small"
        locked_mesh.positions = (0..30).map(|i| [i as f32 * 0.1, 0.0, 0.0]).collect();
        locked_mesh.normals = vec![[0.0, 0.0, 1.0]; 30];
        locked_mesh.uvs = vec![[0.0, 0.0]; 30];
        locked_mesh.indices = (0..26).flat_map(|i| [0u32, (i + 1) as u32, (i + 2) as u32]).collect();

        let mut scene = StageScene {
            name: "MergeTest".to_string(),
            root_nodes: vec![0, 1, 2, 3, 4, 5],
            nodes: vec![
                StageNode {
                    name: "TrussA".to_string(),
                    matrix: translation_mat(2.0, 0.0, 0.0),
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "TrussB".to_string(),
                    matrix: translation_mat(5.0, 0.0, 0.0),
                    mesh_index: Some(1),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "TrussB_Mirror".to_string(),
                    matrix: mirrored_x_mat(10.0),
                    mesh_index: Some(1),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "Main_LED_Wall".to_string(),
                    matrix: IDENTITY_MAT4,
                    mesh_index: Some(2),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "AnimDoor".to_string(),
                    matrix: IDENTITY_MAT4,
                    mesh_index: Some(3),
                    children: vec![],
                    is_animated: true,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "CustomPropNode".to_string(),
                    matrix: IDENTITY_MAT4,
                    mesh_index: Some(4),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
            ],
            meshes: vec![
                make_quad("TrussA", Some(0)),
                make_quad("TrussB", Some(0)),
                make_quad("Main_LED_Wall", Some(1)),
                make_quad("AnimDoor", Some(0)),
                locked_mesh,
            ],
            materials: vec![mat0, mat1],
            textures: vec![],
            has_animations: true,
            warnings: vec![],
        };

        // Include mesh 0 ("small") and mesh 4 ("CustomProp") in locked_set:
        // small non-LED parts still merge, CustomProp stays protected.
        let locked_set: HashSet<usize> = [0usize, 2usize, 4usize].into_iter().collect();
        let merged_count = merge_static_by_material(&mut scene, &locked_set, &CancelToken::new()).unwrap();

        assert_eq!(merged_count, 3); // TrussA + TrussB + TrussB_Mirror
        // Remaining meshes: Main_LED_Wall, AnimDoor, CustomProp, Merged_TrussSteel
        assert_eq!(scene.meshes.len(), 4);
        assert_eq!(scene.nodes.len(), 4);
        assert!(scene.meshes.iter().any(|m| m.name == "Main_LED_Wall"));
        assert!(scene.meshes.iter().any(|m| m.name == "AnimDoor"));
        assert!(scene.meshes.iter().any(|m| m.name == "CustomProp"));
        let merged = scene.meshes.iter().find(|m| m.name == "Merged_TrussSteel").unwrap();
        assert_eq!(merged.tri_count(), 6); // 3 quads * 2 tris

        // Verify mirrored triangle winding produces outward +Z normal (same side as unmirrored quads)
        let mut pos_z_tris = 0;
        for &[i0, i1, i2] in merged.indices.as_chunks::<3>().0 {
            let a = merged.positions[i0 as usize];
            let b = merged.positions[i1 as usize];
            let c = merged.positions[i2 as usize];
            let ux = b[0] - a[0];
            let uy = b[1] - a[1];
            let vx = c[0] - a[0];
            let vy = c[1] - a[1];
            let nz = ux * vy - uy * vx;
            if nz > 0.0 {
                pos_z_tris += 1;
            }
        }
        assert_eq!(pos_z_tris, 6);

        // No orphan meshes: every mesh index is referenced by a node
        let ref_meshes: HashSet<usize> = scene.nodes.iter().filter_map(|n| n.mesh_index).collect();
        assert_eq!(ref_meshes.len(), scene.meshes.len());
    }

    #[test]
    fn skips_merge_when_unmerged_already_near_or_over_safe_budget_and_instancing_grows_it() {
        let mut big = make_quad("BigStatic", Some(0));
        // 7_200_000 * 32 = 230_400_000 bytes > 85% of 256 MiB (228_170_137 bytes).
        big.positions = vec![[0.0, 0.0, 0.0]; 7_200_000];
        big.normals = vec![[0.0, 1.0, 0.0]; 7_200_000];
        big.uvs = vec![[0.0, 0.0]; 7_200_000];
        big.indices = vec![0, 1, 2];

        let mut scene = StageScene {
            name: "BudgetOverTest".to_string(),
            root_nodes: vec![0, 1],
            nodes: vec![
                StageNode {
                    name: "InstA".to_string(),
                    matrix: IDENTITY_MAT4,
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "InstB".to_string(),
                    matrix: translation_mat(2.0, 0.0, 0.0),
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
            ],
            meshes: vec![big],
            materials: vec![StageMaterial {
                name: "Steel".to_string(),
                ..Default::default()
            }],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let merged = merge_static_by_material(&mut scene, &HashSet::new(), &CancelToken::new()).unwrap();
        assert_eq!(merged, 0);
        assert_eq!(scene.meshes.len(), 1);
        assert!(!scene.warnings.is_empty());
    }

    #[test]
    fn infer_root_nodes_avoids_double_walking_children_when_root_nodes_empty() {
        let mut scene = StageScene {
            name: "EmptyRootsHierarchy".to_string(),
            root_nodes: vec![],
            nodes: vec![
                StageNode {
                    name: "Parent".to_string(),
                    matrix: translation_mat(10.0, 0.0, 0.0),
                    mesh_index: None,
                    children: vec![1, 2],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "ChildA".to_string(),
                    matrix: translation_mat(1.0, 0.0, 0.0),
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "ChildB".to_string(),
                    matrix: translation_mat(2.0, 0.0, 0.0),
                    mesh_index: Some(1),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
            ],
            meshes: vec![make_quad("QuadA", Some(0)), make_quad("QuadB", Some(0))],
            materials: vec![StageMaterial {
                name: "Frame".to_string(),
                ..Default::default()
            }],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let merged = merge_static_by_material(&mut scene, &HashSet::new(), &CancelToken::new()).unwrap();
        assert_eq!(merged, 2);
        assert_eq!(scene.meshes.len(), 1);
        assert_eq!(scene.meshes[0].tri_count(), 4);
    }

    #[test]
    fn review_f03_compute_instancing_stats_matches_lumistage_web_parity() {
        let mut mir = IDENTITY_MAT4;
        mir[0] = -1.0;
        let mut non_affine = IDENTITY_MAT4;
        non_affine[3] = 0.01;

        let mut nodes = Vec::new();
        let mut roots = Vec::new();
        // Mesh 0 (Chair, 2 tris): 10 pos + 1 mir + 1 anim + 1 non-affine
        for i in 0..10 {
            let mut m = IDENTITY_MAT4;
            m[12] = i as f32;
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("ChairPos_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        roots.push(nodes.len());
        nodes.push(StageNode {
            name: "ChairMir_0".to_string(),
            matrix: mir,
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        roots.push(nodes.len());
        nodes.push(StageNode {
            name: "ChairAnim".to_string(),
            matrix: IDENTITY_MAT4,
            mesh_index: Some(0),
            children: vec![],
            is_animated: true,
            gpu_instances: vec![],
        });
        roots.push(nodes.len());
        nodes.push(StageNode {
            name: "ChairNonAffine".to_string(),
            matrix: non_affine,
            mesh_index: Some(0),
            children: vec![],
            is_animated: false,
            gpu_instances: vec![],
        });
        // Mesh 1 (Bracket, 2 tris): 2 pos + 2 mir (combined 4 >= 3 -> 2 instanced batches)
        for i in 0..2 {
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("BracketPos_{i}"),
                matrix: IDENTITY_MAT4,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("BracketMir_{i}"),
                matrix: mir,
                mesh_index: Some(1),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        // Mesh 2 (SmallProp, 2 tris): 2 pos (< 3 -> 2 unbatched draws)
        for i in 0..2 {
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Prop_{i}"),
                matrix: IDENTITY_MAT4,
                mesh_index: Some(2),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        // Mesh 3 (LED_MAIN_SCREEN, 2 tris): 4 pos (excluded as LED -> 4 individual draws)
        for i in 0..4 {
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("LED_MAIN_SCREEN_{i}"),
                matrix: IDENTITY_MAT4,
                mesh_index: Some(3),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }

        let scene = StageScene {
            name: "WebParity".to_string(),
            root_nodes: roots,
            nodes,
            meshes: vec![
                make_quad("Chair", Some(0)),
                make_quad("Bracket", Some(0)),
                make_quad("SmallProp", Some(0)),
                make_quad("LED_MAIN_SCREEN", Some(1)),
            ],
            materials: vec![
                StageMaterial { name: "Metal".to_string(), ..Default::default() },
                StageMaterial { name: "LedMat".to_string(), ..Default::default() },
            ],
            textures: vec![],
            has_animations: true,
            warnings: vec![],
        };

        let stats = compute_instancing_stats(&scene, 3);
        assert_eq!(stats.instanced_groups, 4, "Mesh 0 (pos+mir) + Mesh 1 (pos+mir) = 4 instanced batches");
        assert_eq!(stats.total_instances, 15, "11 Chair + 4 Bracket = 15 GPU instances");
        assert_eq!(stats.draw_calls, 12, "4 batches + 2 excluded Chair + 2 unbatched Prop + 4 LED = 12");
        assert_eq!(stats.unique_tris, 24, "12 emitted GPU meshes * 2 tris = 24 unique GPU tris");
        assert_eq!(stats.rendered_tris, 46, "23 total rendered instances * 2 tris = 46");
        assert_eq!(stats.instance_vram_bytes, 15 * 64);
    }

    #[test]
    fn pbr_materials_with_distinct_slots_stay_separate_and_merge_preserves_tangents() {
        use crate::types::{StageSampler, TextureSlotInfo, TextureTransformInfo};

        let base_mat = StageMaterial {
            name: "PbrA".to_string(),
            base_color_texture: Some(TextureSlotInfo::new(0)),
            normal_texture: Some(TextureSlotInfo {
                image_index: 1,
                tex_coord: 1,
                sampler: Some(StageSampler {
                    mag_filter: Some(9728),
                    min_filter: None,
                    wrap_s: 33_071,
                    wrap_t: 10_497,
                }),
                transform: Some(TextureTransformInfo {
                    offset: [0.25, 0.0],
                    rotation: 0.0,
                    scale: [2.0, 2.0],
                    tex_coord: None,
                }),
            }),
            normal_scale: 0.7,
            metallic_roughness_texture: Some(TextureSlotInfo::new(2)),
            occlusion_texture: Some(TextureSlotInfo::new(2)),
            occlusion_strength: 0.8,
            emissive_texture: Some(TextureSlotInfo::new(3)),
            emissive_factor: [0.5, 0.5, 0.5],
            ..Default::default()
        };

        let mut diff_normal_scale = base_mat.clone();
        diff_normal_scale.normal_scale = 1.2;
        assert_ne!(base_mat.dedup_key(), diff_normal_scale.dedup_key());

        let mut diff_orm = base_mat.clone();
        diff_orm.metallic_roughness_texture = Some(TextureSlotInfo::new(9));
        assert_ne!(base_mat.dedup_key(), diff_orm.dedup_key());

        let mut diff_occ_strength = base_mat.clone();
        diff_occ_strength.occlusion_strength = 0.4;
        assert_ne!(base_mat.dedup_key(), diff_occ_strength.dedup_key());

        let mut diff_transform = base_mat.clone();
        diff_transform.normal_texture.as_mut().unwrap().transform.as_mut().unwrap().rotation = 0.5;
        assert_ne!(base_mat.dedup_key(), diff_transform.dedup_key());

        let mut mesh_a = make_quad("QuadTanA", Some(0));
        mesh_a.uvs_1 = vec![[0.1, 0.2], [0.9, 0.2], [0.9, 0.8], [0.1, 0.8]];
        mesh_a.tangents = vec![
            [1.0, 0.0, 0.0, 1.0],
            [1.0, 0.0, 0.0, -1.0],
            [1.0, 0.0, 0.0, 1.0],
            [1.0, 0.0, 0.0, -1.0],
        ];
        let mut mesh_b = make_quad("QuadTanB", Some(1));
        mesh_b.uvs_1 = mesh_a.uvs_1.clone();
        mesh_b.tangents = mesh_a.tangents.clone();

        let mut mir = IDENTITY_MAT4;
        mir[0] = -1.0;
        mir[12] = 5.0;

        let mut scene = StageScene {
            name: "MergePbrTangents".to_string(),
            root_nodes: vec![0, 1, 2],
            nodes: vec![
                StageNode {
                    name: "PosA".to_string(),
                    matrix: IDENTITY_MAT4,
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "MirA".to_string(),
                    matrix: mir,
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "DistinctNormalMat".to_string(),
                    matrix: translation_mat(10.0, 0.0, 0.0),
                    mesh_index: Some(1),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
            ],
            meshes: vec![mesh_a, mesh_b],
            materials: vec![base_mat, diff_normal_scale],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let merged = merge_static_by_material(&mut scene, &HashSet::new(), &CancelToken::new()).unwrap();
        assert_eq!(merged, 2, "Only the two PosA/MirA instances sharing mat 0 may merge");
        assert_eq!(scene.meshes.len(), 2, "Mat 0 merged chunk and Mat 1 mesh must remain separate");

        let merged_chunk = scene.meshes.iter().find(|m| m.material_index == Some(0)).unwrap();
        assert_eq!(merged_chunk.uvs_1.len(), merged_chunk.positions.len());
        assert_eq!(merged_chunk.tangents.len(), merged_chunk.positions.len());
        // Mirrored instance flips tangent.w (+1/-1), so both signs must still exist and stay unit-length
        assert!(merged_chunk.tangents.iter().all(|t| (t[3].abs() - 1.0).abs() < 1e-6));
        assert!(merged_chunk.tangents.iter().any(|t| t[3] > 0.0));
        assert!(merged_chunk.tangents.iter().any(|t| t[3] < 0.0));
    }
}

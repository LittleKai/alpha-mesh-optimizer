use crate::meshopt_facade::compute_surface_area;
use crate::types::{
    quality_edge_p95_threshold_mm, quality_p95_threshold_mm, CancelToken, MeshQualityItem,
    OptError, PrunedMeshInfo, QualityReport, QualityStatus, StageMesh, QUALITY_EDGE_P95_FACTOR,
    QUALITY_LOST_COMP_MIN_TRIS, QUALITY_PRUNED_LIMIT_MM,
};
use rayon::prelude::*;
use std::collections::BTreeMap;

const BVH_LEAF_CAP: usize = 8;
const BVH_MAX_DEPTH: usize = 32;
const MAX_LARGE_COMPONENTS_SAMPLED: usize = 2048;
const MAX_MINOR_COMPONENTS_SAMPLED: usize = 256;
const MAX_REVERSE_COMPONENTS_SAMPLED: usize = 64;
const MIN_SAMPLES_PER_COMPONENT: usize = 8;
const MAX_WORST_NON_DEGRADED: usize = 15;
const MAX_REPORT_REASONS: usize = 5;
const MIN_FEATURE_EDGE_SAMPLES: usize = 256;
const MAX_FEATURE_EDGE_SAMPLES: usize = 1024;
/// cos(30 deg): dihedral angle > 30 deg is classified as a sharp crease feature edge.
const SHARP_EDGE_COS_THRESHOLD: f32 = 0.866_025_4;

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    #[inline]
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut z = self.0;
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    #[inline]
    fn next_f64(&mut self) -> f64 {
        // 53 bits of uniform precision in [0, 1)
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn norm3(a: [f32; 3]) -> [f32; 3] {
    let l2 = dot3(a, a);
    if l2 > 1e-20 && l2.is_finite() {
        let inv = l2.sqrt().recip();
        [a[0] * inv, a[1] * inv, a[2] * inv]
    } else {
        [0.0, 1.0, 0.0]
    }
}

#[inline]
fn dist_sq3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

#[inline]
fn is_finite3(p: [f32; 3]) -> bool {
    p[0].is_finite() && p[1].is_finite() && p[2].is_finite()
}

/// Exact closest point on triangle `(a, b, c)` to point `p` (Christer Ericson, RTCD §5.1.5).
/// Returns `(closest_point, [u, v, w])` barycentric weights summing to 1.
#[inline]
fn closest_point_on_triangle(
    p: [f32; 3],
    a: [f32; 3],
    b: [f32; 3],
    c: [f32; 3],
) -> ([f32; 3], [f32; 3]) {
    let ab = sub3(b, a);
    let ac = sub3(c, a);
    let ap = sub3(p, a);
    let d1 = dot3(ab, ap);
    let d2 = dot3(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return (a, [1.0, 0.0, 0.0]);
    }

    let bp = sub3(p, b);
    let d3 = dot3(ab, bp);
    let d4 = dot3(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return (b, [0.0, 1.0, 0.0]);
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let denom = d1 - d3;
        let v = if denom.abs() > 1e-30 { d1 / denom } else { 0.0 };
        return (add3(a, scale3(ab, v)), [1.0 - v, v, 0.0]);
    }

    let cp = sub3(p, c);
    let d5 = dot3(ab, cp);
    let d6 = dot3(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return (c, [0.0, 0.0, 1.0]);
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let denom = d2 - d6;
        let w = if denom.abs() > 1e-30 { d2 / denom } else { 0.0 };
        return (add3(a, scale3(ac, w)), [1.0 - w, 0.0, w]);
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let denom = (d4 - d3) + (d5 - d6);
        let w = if denom.abs() > 1e-30 {
            (d4 - d3) / denom
        } else {
            0.0
        };
        let pt = add3(b, scale3(sub3(c, b), w));
        return (pt, [0.0, 1.0 - w, w]);
    }

    let sum = va + vb + vc;
    if sum.abs() <= 1e-30 || !sum.is_finite() {
        return (a, [1.0, 0.0, 0.0]);
    }
    let denom = 1.0 / sum;
    let v = vb * denom;
    let w = vc * denom;
    let u = 1.0 - v - w;
    let pt = [
        a[0] * u + b[0] * v + c[0] * w,
        a[1] * u + b[1] * v + c[1] * w,
        a[2] * u + b[2] * v + c[2] * w,
    ];
    (pt, [u, v, w])
}

#[derive(Clone, Copy)]
pub(crate) struct Aabb {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Aabb {
    #[inline]
    fn empty() -> Self {
        Self {
            min: [f32::INFINITY; 3],
            max: [f32::NEG_INFINITY; 3],
        }
    }

    #[inline]
    fn expand_point(&mut self, p: [f32; 3]) {
        for k in 0..3 {
            self.min[k] = self.min[k].min(p[k]);
            self.max[k] = self.max[k].max(p[k]);
        }
    }

    #[inline]
    fn expand_aabb(&mut self, other: &Aabb) {
        for k in 0..3 {
            self.min[k] = self.min[k].min(other.min[k]);
            self.max[k] = self.max[k].max(other.max[k]);
        }
    }

    #[inline]
    fn dist_sq_to_point(&self, p: [f32; 3]) -> f32 {
        let mut d2 = 0.0f32;
        for k in 0..3 {
            if p[k] < self.min[k] {
                let d = self.min[k] - p[k];
                d2 += d * d;
            } else if p[k] > self.max[k] {
                let d = p[k] - self.max[k];
                d2 += d * d;
            }
        }
        d2
    }

    #[inline]
    pub(crate) fn max_extent(&self) -> f32 {
        let dx = (self.max[0] - self.min[0]).max(0.0);
        let dy = (self.max[1] - self.min[1]).max(0.0);
        let dz = (self.max[2] - self.min[2]).max(0.0);
        dx.max(dy).max(dz)
    }
}

#[derive(Clone, Copy)]
struct TriBvhNode {
    aabb: Aabb,
    // For leaves: start/count into `tri_order`. For internal: left child index (`right = left + 1`), count == 0.
    start_or_left: u32,
    count: u32,
}

struct TriBvh {
    nodes: Vec<TriBvhNode>,
    tri_order: Vec<u32>,
    tris: Vec<[u32; 3]>,
}

struct NearestHit {
    dist_sq: f32,
    tri_idx: u32,
    bary: [f32; 3],
}

impl TriBvh {
    fn build(mesh: &StageMesh) -> Self {
        let v_len = mesh.positions.len();
        let tri_total = mesh.indices.len() / 3;
        let mut tris = Vec::with_capacity(tri_total);
        let mut tri_aabbs = Vec::with_capacity(tri_total);
        let mut centroids = Vec::with_capacity(tri_total);

        for t in 0..tri_total {
            let i0 = mesh.indices[t * 3] as usize;
            let i1 = mesh.indices[t * 3 + 1] as usize;
            let i2 = mesh.indices[t * 3 + 2] as usize;
            if i0 >= v_len || i1 >= v_len || i2 >= v_len {
                continue;
            }
            let a = mesh.positions[i0];
            let b = mesh.positions[i1];
            let c = mesh.positions[i2];
            if !is_finite3(a) || !is_finite3(b) || !is_finite3(c) {
                continue;
            }
            let mut bb = Aabb::empty();
            bb.expand_point(a);
            bb.expand_point(b);
            bb.expand_point(c);
            tris.push([i0 as u32, i1 as u32, i2 as u32]);
            tri_aabbs.push(bb);
            centroids.push([
                (a[0] + b[0] + c[0]) * (1.0 / 3.0),
                (a[1] + b[1] + c[1]) * (1.0 / 3.0),
                (a[2] + b[2] + c[2]) * (1.0 / 3.0),
            ]);
        }

        let mut tri_order: Vec<u32> = (0..tris.len() as u32).collect();
        let mut nodes = Vec::with_capacity(tris.len().max(1) * 2);
        if !tri_order.is_empty() {
            let total_tris = tri_order.len();
            nodes.push(TriBvhNode {
                aabb: Aabb::empty(),
                start_or_left: 0,
                count: total_tris as u32,
            });
            Self::build_node(&mut nodes, &mut tri_order, &tri_aabbs, &centroids, 0, 0, total_tris, 0);
        }
        Self {
            nodes,
            tri_order,
            tris,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_node(
        nodes: &mut Vec<TriBvhNode>,
        tri_order: &mut [u32],
        tri_aabbs: &[Aabb],
        centroids: &[[f32; 3]],
        node_idx: usize,
        start: usize,
        end: usize,
        depth: usize,
    ) {
        let mut bounds = Aabb::empty();
        let mut c_bounds = Aabb::empty();
        for &ti in &tri_order[start..end] {
            let i = ti as usize;
            bounds.expand_aabb(&tri_aabbs[i]);
            c_bounds.expand_point(centroids[i]);
        }
        let count = end - start;
        nodes[node_idx].aabb = bounds;

        if count <= BVH_LEAF_CAP || depth >= BVH_MAX_DEPTH {
            nodes[node_idx].start_or_left = start as u32;
            nodes[node_idx].count = count as u32;
            return;
        }

        let ext = [
            c_bounds.max[0] - c_bounds.min[0],
            c_bounds.max[1] - c_bounds.min[1],
            c_bounds.max[2] - c_bounds.min[2],
        ];
        let axis = if ext[0] >= ext[1] && ext[0] >= ext[2] {
            0
        } else if ext[1] >= ext[2] {
            1
        } else {
            2
        };

        if ext[axis] <= 1e-12 {
            nodes[node_idx].start_or_left = start as u32;
            nodes[node_idx].count = count as u32;
            return;
        }

        let mid = start + count / 2;
        tri_order[start..end].select_nth_unstable_by(mid - start, |&a, &b| {
            centroids[a as usize][axis]
                .partial_cmp(&centroids[b as usize][axis])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.cmp(&b))
        });

        let left_idx = nodes.len();
        nodes.push(TriBvhNode {
            aabb: Aabb::empty(),
            start_or_left: 0,
            count: 0,
        });
        nodes.push(TriBvhNode {
            aabb: Aabb::empty(),
            start_or_left: 0,
            count: 0,
        });
        nodes[node_idx].start_or_left = left_idx as u32;
        nodes[node_idx].count = 0;

        Self::build_node(nodes, tri_order, tri_aabbs, centroids, left_idx, start, mid, depth + 1);
        Self::build_node(nodes, tri_order, tri_aabbs, centroids, left_idx + 1, mid, end, depth + 1);
    }

    fn nearest(&self, p: [f32; 3], positions: &[[f32; 3]]) -> Option<NearestHit> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut best_d2 = f32::INFINITY;
        let mut best_tri = 0u32;
        let mut best_bary = [1.0f32, 0.0, 0.0];

        let mut stack = [0u32; 64];
        let mut sp = 0usize;
        if self.nodes[0].aabb.dist_sq_to_point(p) >= best_d2 {
            return None;
        }
        stack[sp] = 0;
        sp += 1;

        while sp > 0 {
            sp -= 1;
            let ni = stack[sp] as usize;
            let node = self.nodes[ni];
            if node.count > 0 {
                let start = node.start_or_left as usize;
                let end = start + node.count as usize;
                for &ti in &self.tri_order[start..end] {
                    let tri = self.tris[ti as usize];
                    let a = positions[tri[0] as usize];
                    let b = positions[tri[1] as usize];
                    let c = positions[tri[2] as usize];
                    let (cp, bary) = closest_point_on_triangle(p, a, b, c);
                    let d2 = dist_sq3(p, cp);
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_tri = ti;
                        best_bary = bary;
                    }
                }
            } else {
                let left = node.start_or_left as usize;
                let right = left + 1;
                let dl = self.nodes[left].aabb.dist_sq_to_point(p);
                let dr = self.nodes[right].aabb.dist_sq_to_point(p);
                if dl <= dr {
                    if dr < best_d2 && sp < stack.len() {
                        stack[sp] = right as u32;
                        sp += 1;
                    }
                    if dl < best_d2 && sp < stack.len() {
                        stack[sp] = left as u32;
                        sp += 1;
                    }
                } else {
                    if dl < best_d2 && sp < stack.len() {
                        stack[sp] = left as u32;
                        sp += 1;
                    }
                    if dr < best_d2 && sp < stack.len() {
                        stack[sp] = right as u32;
                        sp += 1;
                    }
                }
            }
        }

        if best_d2.is_finite() {
            Some(NearestHit {
                dist_sq: best_d2,
                tri_idx: best_tri,
                bary: best_bary,
            })
        } else {
            None
        }
    }
}

struct UnionFind {
    parent: Vec<u32>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n as u32).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, mut x: u32) -> u32 {
        let mut root = x;
        while self.parent[root as usize] != root {
            root = self.parent[root as usize];
        }
        while self.parent[x as usize] != root {
            let next = self.parent[x as usize];
            self.parent[x as usize] = root;
            x = next;
        }
        root
    }

    fn union(&mut self, a: u32, b: u32) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.rank[ra as usize] < self.rank[rb as usize] {
            self.parent[ra as usize] = rb;
        } else if self.rank[ra as usize] > self.rank[rb as usize] {
            self.parent[rb as usize] = ra;
        } else {
            self.parent[rb as usize] = ra;
            self.rank[ra as usize] = self.rank[ra as usize].saturating_add(1);
        }
    }
}

pub(crate) struct SurfaceComponent {
    pub first_tri_idx: usize,
    pub tri_indices: Vec<usize>,
    pub tri_areas: Vec<f64>,
    #[allow(dead_code)]
    pub total_area: f64,
    pub aabb: Aabb,
}

/// Deterministically extracts welded connected components sorted by `first_tri_idx` and returns
/// `(components, vert_to_comp)` where `vert_to_comp[vi]` is `u32::MAX` for unreferenced vertices.
pub(crate) fn extract_components_with_vertex_map(
    mesh: &StageMesh,
    world_mm_scale: f32,
) -> (Vec<SurfaceComponent>, Vec<u32>) {
    let comps = extract_components(mesh, world_mm_scale);
    let mut vert_to_comp = vec![u32::MAX; mesh.positions.len()];
    let v_len = mesh.positions.len();
    for (ci, comp) in comps.iter().enumerate() {
        let cid = ci as u32;
        for &t in &comp.tri_indices {
            for k in 0..3 {
                let vi = mesh.indices[t * 3 + k] as usize;
                if vi < v_len {
                    vert_to_comp[vi] = cid;
                }
            }
        }
    }
    (comps, vert_to_comp)
}

/// Deterministically extracts welded connected components sorted by `first_tri_idx`.
/// Weld cell targets 0.1 mm in world space (clamped above float32 precision floor) so tiny-local
/// meshes with large node scales do not collapse detached parts together.
fn extract_components(mesh: &StageMesh, world_mm_scale: f32) -> Vec<SurfaceComponent> {
    let v_len = mesh.positions.len();
    let tri_total = mesh.indices.len() / 3;
    if v_len == 0 || tri_total == 0 {
        return Vec::new();
    }

    let mut max_abs = 0.0f64;
    for &p in &mesh.positions {
        if is_finite3(p) {
            max_abs = max_abs
                .max((p[0] as f64).abs())
                .max((p[1] as f64).abs())
                .max((p[2] as f64).abs());
        }
    }
    let target_cell = 0.1f64 / (world_mm_scale as f64).max(1e-9);
    let float_floor = (max_abs * 1e-5).max(1e-9);
    let cell = target_cell.max(float_floor);
    let inv_cell = 1.0 / cell;

    // Weld positions deterministically via BTreeMap.
    let mut grid: BTreeMap<[i64; 3], u32> = BTreeMap::new();
    let mut v_to_rep = vec![0u32; v_len];
    let mut next_rep = 0u32;
    for (vi, &p) in mesh.positions.iter().enumerate() {
        if !is_finite3(p) {
            v_to_rep[vi] = next_rep;
            next_rep += 1;
            continue;
        }
        let key = [
            (p[0] as f64 * inv_cell).clamp(-4.5e15, 4.5e15).round() as i64,
            (p[1] as f64 * inv_cell).clamp(-4.5e15, 4.5e15).round() as i64,
            (p[2] as f64 * inv_cell).clamp(-4.5e15, 4.5e15).round() as i64,
        ];
        let rep = *grid.entry(key).or_insert_with(|| {
            let id = next_rep;
            next_rep += 1;
            id
        });
        v_to_rep[vi] = rep;
    }

    let mut uf = UnionFind::new(next_rep as usize);
    let mut valid_tris: Vec<(usize, u32, f64, Aabb)> = Vec::with_capacity(tri_total);
    for t in 0..tri_total {
        let i0 = mesh.indices[t * 3] as usize;
        let i1 = mesh.indices[t * 3 + 1] as usize;
        let i2 = mesh.indices[t * 3 + 2] as usize;
        if i0 >= v_len || i1 >= v_len || i2 >= v_len {
            continue;
        }
        let a = mesh.positions[i0];
        let b = mesh.positions[i1];
        let c = mesh.positions[i2];
        if !is_finite3(a) || !is_finite3(b) || !is_finite3(c) {
            continue;
        }
        let r0 = v_to_rep[i0];
        let r1 = v_to_rep[i1];
        let r2 = v_to_rep[i2];
        uf.union(r0, r1);
        uf.union(r1, r2);
        let ab = [
            (b[0] - a[0]) as f64,
            (b[1] - a[1]) as f64,
            (b[2] - a[2]) as f64,
        ];
        let ac = [
            (c[0] - a[0]) as f64,
            (c[1] - a[1]) as f64,
            (c[2] - a[2]) as f64,
        ];
        let cx = ab[1] * ac[2] - ab[2] * ac[1];
        let cy = ab[2] * ac[0] - ab[0] * ac[2];
        let cz = ab[0] * ac[1] - ab[1] * ac[0];
        let area = 0.5 * (cx * cx + cy * cy + cz * cz).sqrt();
        let mut bb = Aabb::empty();
        bb.expand_point(a);
        bb.expand_point(b);
        bb.expand_point(c);
        valid_tris.push((t, r0, if area.is_finite() { area } else { 0.0 }, bb));
    }

    let mut comp_map: BTreeMap<u32, SurfaceComponent> = BTreeMap::new();
    for (t, rep, area, bb) in valid_tris {
        let root = uf.find(rep);
        let comp = comp_map.entry(root).or_insert_with(|| SurfaceComponent {
            first_tri_idx: t,
            tri_indices: Vec::new(),
            tri_areas: Vec::new(),
            total_area: 0.0,
            aabb: Aabb::empty(),
        });
        if t < comp.first_tri_idx {
            comp.first_tri_idx = t;
        }
        comp.tri_indices.push(t);
        comp.tri_areas.push(area);
        comp.total_area += area;
        comp.aabb.expand_aabb(&bb);
    }

    let mut comps: Vec<SurfaceComponent> = comp_map.into_values().collect();
    comps.sort_by_key(|c| c.first_tri_idx);
    comps
}

struct SurfaceSample {
    pos: [f32; 3],
    normal: Option<[f32; 3]>,
    uv: Option<[f32; 2]>,
    comp_idx: Option<usize>,
    is_area_sample: bool,
}

#[allow(clippy::too_many_arguments)]
fn sample_triangle(
    mesh: &StageMesh,
    tri_idx: usize,
    has_normals: bool,
    has_uvs: bool,
    rng: &mut SplitMix64,
    comp_idx: Option<usize>,
    is_area_sample: bool,
) -> SurfaceSample {
    let i0 = mesh.indices[tri_idx * 3] as usize;
    let i1 = mesh.indices[tri_idx * 3 + 1] as usize;
    let i2 = mesh.indices[tri_idx * 3 + 2] as usize;
    let r1 = rng.next_f64().sqrt() as f32;
    let r2 = rng.next_f64() as f32;
    let u = 1.0 - r1;
    let v = r1 * (1.0 - r2);
    let w = r1 * r2;
    let a = mesh.positions[i0];
    let b = mesh.positions[i1];
    let c = mesh.positions[i2];
    let pos = [
        a[0] * u + b[0] * v + c[0] * w,
        a[1] * u + b[1] * v + c[1] * w,
        a[2] * u + b[2] * v + c[2] * w,
    ];
    let normal = if has_normals {
        let n0 = mesh.normals[i0];
        let n1 = mesh.normals[i1];
        let n2 = mesh.normals[i2];
        Some(norm3([
            n0[0] * u + n1[0] * v + n2[0] * w,
            n0[1] * u + n1[1] * v + n2[1] * w,
            n0[2] * u + n1[2] * v + n2[2] * w,
        ]))
    } else {
        None
    };
    let uv = if has_uvs {
        let t0 = mesh.uvs[i0];
        let t1 = mesh.uvs[i1];
        let t2 = mesh.uvs[i2];
        Some([
            t0[0] * u + t1[0] * v + t2[0] * w,
            t0[1] * u + t1[1] * v + t2[1] * w,
        ])
    } else {
        None
    };
    SurfaceSample {
        pos,
        normal,
        uv,
        comp_idx,
        is_area_sample,
    }
}

fn sample_mesh_surface(
    mesh: &StageMesh,
    comps: &[SurfaceComponent],
    has_texture: bool,
    seed: u64,
    track_components: bool,
    world_mm_scale: f32,
    threshold_mm: f32,
) -> (Vec<SurfaceSample>, usize) {
    let tri_total = mesh.indices.len() / 3;
    let v_len = mesh.positions.len();
    if tri_total == 0 || v_len == 0 {
        return (Vec::new(), 0);
    }
    let has_normals = mesh.normals.len() == v_len;
    let has_uvs = has_texture && mesh.uvs.len() == v_len;
    let mut rng = SplitMix64::new(seed);

    let area_budget = (tri_total / 2).clamp(256, 2048);
    let mut samples = Vec::with_capacity(area_budget + 64);

    // 1. Area-weighted CDF across all valid triangles (sole source for p50/p95/p99, normal, UV).
    let mut cdf = Vec::with_capacity(tri_total);
    let mut tri_ids = Vec::with_capacity(tri_total);
    let mut tri_comp = Vec::with_capacity(tri_total);
    let mut total_area = 0.0f64;

    if !comps.is_empty() {
        for (ci, comp) in comps.iter().enumerate() {
            for (&t, &area) in comp.tri_indices.iter().zip(comp.tri_areas.iter()) {
                if area > 0.0 {
                    total_area += area;
                    cdf.push(total_area);
                    tri_ids.push(t);
                    tri_comp.push(ci);
                }
            }
        }
    }

    if total_area > 0.0 && !cdf.is_empty() {
        for _ in 0..area_budget {
            let pick = rng.next_f64() * total_area;
            let pos = cdf.partition_point(|&x| x < pick).min(tri_ids.len() - 1);
            samples.push(sample_triangle(
                mesh,
                tri_ids[pos],
                has_normals,
                has_uvs,
                &mut rng,
                if track_components {
                    Some(tri_comp[pos])
                } else {
                    None
                },
                true,
            ));
        }
    } else {
        // Fallback uniform sampling if all triangles are degenerate/zero-area.
        for _ in 0..area_budget.min(tri_total) {
            let t = (rng.next_u64() as usize) % tri_total;
            let i0 = mesh.indices[t * 3] as usize;
            let i1 = mesh.indices[t * 3 + 1] as usize;
            let i2 = mesh.indices[t * 3 + 2] as usize;
            if i0 < v_len && i1 < v_len && i2 < v_len {
                samples.push(sample_triangle(mesh, t, has_normals, has_uvs, &mut rng, None, true));
            }
        }
    }

    // 2. Per-component samples (excluded from percentiles; used for lost-component check & max_mm).
    let mut unchecked_components = 0usize;
    if !comps.is_empty() {
        let mut draw_comp_samples = |ci: usize, k_samples: usize, track: bool| {
            let comp = &comps[ci];
            if comp.tri_indices.is_empty() || k_samples == 0 {
                return;
            }
            let mut local_cdf = Vec::with_capacity(comp.tri_areas.len());
            let mut local_acc = 0.0f64;
            for &a in &comp.tri_areas {
                local_acc += a;
                local_cdf.push(local_acc);
            }
            for _ in 0..k_samples {
                let ti = if local_acc > 0.0 {
                    let pick = rng.next_f64() * local_acc;
                    let idx = local_cdf
                        .partition_point(|&x| x < pick)
                        .min(comp.tri_indices.len() - 1);
                    comp.tri_indices[idx]
                } else {
                    let idx = (rng.next_u64() as usize) % comp.tri_indices.len();
                    comp.tri_indices[idx]
                };
                samples.push(sample_triangle(
                    mesh,
                    ti,
                    has_normals,
                    has_uvs,
                    &mut rng,
                    if track { Some(ci) } else { None },
                    false,
                ));
            }
        };

        let cmp_by_extent = |&a: &usize, &b: &usize| {
            comps[b]
                .aabb
                .max_extent()
                .partial_cmp(&comps[a].aabb.max_extent())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| comps[a].first_tri_idx.cmp(&comps[b].first_tri_idx))
        };

        if track_components {
            let mut large: Vec<usize> = Vec::new();
            let mut minor: Vec<usize> = Vec::new();
            for (ci, comp) in comps.iter().enumerate() {
                if comp.tri_indices.len() < QUALITY_LOST_COMP_MIN_TRIS {
                    continue;
                }
                let ext_mm = comp.aabb.max_extent() * world_mm_scale;
                if ext_mm > threshold_mm {
                    large.push(ci);
                } else {
                    minor.push(ci);
                }
            }
            large.sort_by(cmp_by_extent);
            minor.sort_by(cmp_by_extent);
            unchecked_components = large.len().saturating_sub(MAX_LARGE_COMPONENTS_SAMPLED);
            for &ci in large.iter().take(MAX_LARGE_COMPONENTS_SAMPLED) {
                draw_comp_samples(ci, MIN_SAMPLES_PER_COMPONENT, true);
            }
            for &ci in minor.iter().take(MAX_MINOR_COMPONENTS_SAMPLED) {
                draw_comp_samples(ci, 1, true);
            }
        } else {
            let mut rev_large: Vec<usize> = comps
                .iter()
                .enumerate()
                .filter_map(|(ci, comp)| {
                    (comp.tri_indices.len() >= QUALITY_LOST_COMP_MIN_TRIS
                        && comp.aabb.max_extent() * world_mm_scale > threshold_mm)
                        .then_some(ci)
                })
                .collect();
            rev_large.sort_by(cmp_by_extent);
            for &ci in rev_large.iter().take(MAX_REVERSE_COMPONENTS_SAMPLED) {
                draw_comp_samples(ci, MIN_SAMPLES_PER_COMPONENT, false);
            }
        }
    }

    // 3. Include the 6 AABB extreme referenced vertices (min/max X, Y, Z) so sharp spikes
    //    protruding outside the surface envelope are always detected in max_mm either way.
    let mut ext_verts: [Option<(f32, usize)>; 6] = [None; 6];
    for &idx in &mesh.indices {
        let vi = idx as usize;
        if vi >= v_len {
            continue;
        }
        let p = mesh.positions[vi];
        if !is_finite3(p) {
            continue;
        }
        for (axis, &coord) in p.iter().enumerate() {
            let lo_slot = axis * 2;
            let hi_slot = axis * 2 + 1;
            if ext_verts[lo_slot].is_none_or(|(best, best_i)| coord < best || (coord == best && vi < best_i)) {
                ext_verts[lo_slot] = Some((coord, vi));
            }
            if ext_verts[hi_slot].is_none_or(|(best, best_i)| coord > best || (coord == best && vi < best_i)) {
                ext_verts[hi_slot] = Some((coord, vi));
            }
        }
    }
    let mut seen = [usize::MAX; 6];
    let mut seen_len = 0usize;
    for slot in ext_verts.into_iter().flatten() {
        let vi = slot.1;
        if seen[..seen_len].contains(&vi) {
            continue;
        }
        seen[seen_len] = vi;
        seen_len += 1;
        samples.push(SurfaceSample {
            pos: mesh.positions[vi],
            normal: has_normals.then(|| norm3(mesh.normals[vi])),
            uv: has_uvs.then(|| mesh.uvs[vi]),
            comp_idx: None,
            is_area_sample: false,
        });
    }

    (samples, unchecked_components)
}

#[inline]
fn percentile(sorted: &[f32], q: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f32 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[inline]
fn face_normal(positions: &[[f32; 3]], tri: [u32; 3]) -> [f32; 3] {
    let a = positions[tri[0] as usize];
    let b = positions[tri[1] as usize];
    let c = positions[tri[2] as usize];
    norm3(cross3(sub3(b, a), sub3(c, a)))
}

struct DirStats {
    p50_mm: f32,
    p95_mm: f32,
    p99_mm: f32,
    max_mm: f32,
    normal_p95_deg: f32,
    uv_p95: Option<f32>,
    comp_dists_mm: Vec<Vec<f32>>,
}

fn eval_direction(
    samples: &[SurfaceSample],
    target: &StageMesh,
    bvh: &TriBvh,
    world_mm_scale: f32,
    has_texture: bool,
    comp_count: usize,
) -> DirStats {
    let t_vlen = target.positions.len();
    let t_has_normals = target.normals.len() == t_vlen;
    let t_has_uvs = has_texture && target.uvs.len() == t_vlen;

    let mut area_dists = Vec::with_capacity(samples.len());
    let mut max_mm = 0.0f32;
    let mut normal_errs = Vec::with_capacity(samples.len());
    let mut uv_errs = Vec::with_capacity(if t_has_uvs { samples.len() } else { 0 });
    let mut comp_dists: Vec<Vec<f32>> = if comp_count > 0 {
        vec![Vec::new(); comp_count]
    } else {
        Vec::new()
    };

    for s in samples {
        let Some(hit) = bvh.nearest(s.pos, &target.positions) else {
            continue;
        };
        let d_mm = hit.dist_sq.sqrt() * world_mm_scale;
        max_mm = max_mm.max(d_mm);
        if let Some(ci) = s.comp_idx {
            if ci < comp_dists.len() {
                comp_dists[ci].push(d_mm);
            }
        }
        if !s.is_area_sample {
            continue;
        }
        area_dists.push(d_mm);
        let tri = bvh.tris[hit.tri_idx as usize];
        let [u, v, w] = hit.bary;
        if let Some(sn) = s.normal {
            let tn = if t_has_normals {
                let n0 = target.normals[tri[0] as usize];
                let n1 = target.normals[tri[1] as usize];
                let n2 = target.normals[tri[2] as usize];
                norm3([
                    n0[0] * u + n1[0] * v + n2[0] * w,
                    n0[1] * u + n1[1] * v + n2[1] * w,
                    n0[2] * u + n1[2] * v + n2[2] * w,
                ])
            } else {
                face_normal(&target.positions, tri)
            };
            let dot = dot3(sn, tn).clamp(-1.0, 1.0);
            normal_errs.push(dot.acos().to_degrees());
        }
        if let Some(su) = s.uv {
            if t_has_uvs {
                let t0 = target.uvs[tri[0] as usize];
                let t1 = target.uvs[tri[1] as usize];
                let t2 = target.uvs[tri[2] as usize];
                let tu = t0[0] * u + t1[0] * v + t2[0] * w;
                let tv = t0[1] * u + t1[1] * v + t2[1] * w;
                let du = su[0] - tu;
                let dv = su[1] - tv;
                uv_errs.push((du * du + dv * dv).sqrt());
            }
        }
    }

    area_dists.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    normal_errs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    uv_errs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    DirStats {
        p50_mm: percentile(&area_dists, 0.50),
        p95_mm: percentile(&area_dists, 0.95),
        p99_mm: percentile(&area_dists, 0.99),
        max_mm,
        normal_p95_deg: percentile(&normal_errs, 0.95),
        uv_p95: if uv_errs.is_empty() {
            None
        } else {
            Some(percentile(&uv_errs, 0.95))
        },
        comp_dists_mm: comp_dists,
    }
}

#[derive(Clone, Copy)]
struct EdgeIncident {
    va: u32,
    vb: u32,
    vc: u32,
    face_normal: [f32; 3],
}

struct FeatureEdge {
    va: u32,
    vb: u32,
    length: f64,
    inc: [EdgeIncident; 2],
    inc_count: u8,
}

struct StripNormalSample {
    pos: [f32; 3],
    normal: [f32; 3],
}

/// Deterministically extracts open/boundary/non-manifold edges and sharp dihedral crease edges
/// (> 30 deg) using the same world-space position weld grid as `extract_components`.
/// When `minor_filter` is provided `(comps, threshold_mm)` and at least one component exceeds
/// `threshold_mm`, edges belonging to sub-threshold detached components are excluded so
/// intentionally tolerated minor components cannot drown out real silhouette/rim errors.
fn extract_feature_edges(
    mesh: &StageMesh,
    world_mm_scale: f32,
    minor_filter: Option<(&[SurfaceComponent], f32)>,
) -> Vec<FeatureEdge> {
    let v_len = mesh.positions.len();
    let tri_total = mesh.indices.len() / 3;
    if v_len == 0 || tri_total == 0 {
        return Vec::new();
    }

    let mut skip_tri: Vec<bool> = Vec::new();
    if let Some((comps, threshold_mm)) = minor_filter {
        let has_major = comps
            .iter()
            .any(|c| c.aabb.max_extent() * world_mm_scale > threshold_mm);
        if has_major {
            skip_tri = vec![false; tri_total];
            for c in comps {
                if c.aabb.max_extent() * world_mm_scale <= threshold_mm {
                    for &t in &c.tri_indices {
                        if t < tri_total {
                            skip_tri[t] = true;
                        }
                    }
                }
            }
        }
    }

    let mut max_abs = 0.0f64;
    for &p in &mesh.positions {
        if is_finite3(p) {
            max_abs = max_abs
                .max((p[0] as f64).abs())
                .max((p[1] as f64).abs())
                .max((p[2] as f64).abs());
        }
    }
    let target_cell = 0.1f64 / (world_mm_scale as f64).max(1e-9);
    let float_floor = (max_abs * 1e-5).max(1e-9);
    let cell = target_cell.max(float_floor);
    let inv_cell = 1.0 / cell;

    let mut grid: BTreeMap<[i64; 3], u32> = BTreeMap::new();
    let mut v_to_rep = vec![0u32; v_len];
    let mut next_rep = 0u32;
    for (vi, &p) in mesh.positions.iter().enumerate() {
        if !is_finite3(p) {
            v_to_rep[vi] = next_rep;
            next_rep += 1;
            continue;
        }
        let key = [
            (p[0] as f64 * inv_cell).clamp(-4.5e15, 4.5e15).round() as i64,
            (p[1] as f64 * inv_cell).clamp(-4.5e15, 4.5e15).round() as i64,
            (p[2] as f64 * inv_cell).clamp(-4.5e15, 4.5e15).round() as i64,
        ];
        let rep = *grid.entry(key).or_insert_with(|| {
            let id = next_rep;
            next_rep += 1;
            id
        });
        v_to_rep[vi] = rep;
    }

    struct EdgeAccum {
        count: u32,
        inc: [EdgeIncident; 2],
    }

    let mut edge_map: BTreeMap<(u32, u32), EdgeAccum> = BTreeMap::new();
    for t in 0..tri_total {
        if !skip_tri.is_empty() && skip_tri[t] {
            continue;
        }
        let i0 = mesh.indices[t * 3] as usize;
        let i1 = mesh.indices[t * 3 + 1] as usize;
        let i2 = mesh.indices[t * 3 + 2] as usize;
        if i0 >= v_len || i1 >= v_len || i2 >= v_len {
            continue;
        }
        let a = mesh.positions[i0];
        let b = mesh.positions[i1];
        let c = mesh.positions[i2];
        if !is_finite3(a) || !is_finite3(b) || !is_finite3(c) {
            continue;
        }
        let cp = cross3(sub3(b, a), sub3(c, a));
        let area2 = dot3(cp, cp).sqrt();
        if !area2.is_finite() || area2 <= 1e-18 {
            continue;
        }
        let inv_a2 = area2.recip();
        let fnrm = [cp[0] * inv_a2, cp[1] * inv_a2, cp[2] * inv_a2];
        let tri_verts = [
            (i0 as u32, i1 as u32, i2 as u32),
            (i1 as u32, i2 as u32, i0 as u32),
            (i2 as u32, i0 as u32, i1 as u32),
        ];
        for (va, vb, vc) in tri_verts {
            let ra = v_to_rep[va as usize];
            let rb = v_to_rep[vb as usize];
            if ra == rb {
                continue;
            }
            let key = if ra < rb { (ra, rb) } else { (rb, ra) };
            let inc = EdgeIncident {
                va,
                vb,
                vc,
                face_normal: fnrm,
            };
            edge_map
                .entry(key)
                .and_modify(|e| {
                    if e.count < 2 {
                        e.inc[e.count as usize] = inc;
                    }
                    e.count = e.count.saturating_add(1);
                })
                .or_insert(EdgeAccum {
                    count: 1,
                    inc: [inc, inc],
                });
        }
    }

    let mut features = Vec::new();
    for ((_, _), acc) in edge_map {
        let is_feature = if acc.count == 1 || acc.count >= 3 {
            true
        } else if acc.count == 2 {
            dot3(acc.inc[0].face_normal, acc.inc[1].face_normal) < SHARP_EDGE_COS_THRESHOLD
        } else {
            false
        };
        if !is_feature {
            continue;
        }
        let p0 = mesh.positions[acc.inc[0].va as usize];
        let p1 = mesh.positions[acc.inc[0].vb as usize];
        let dx = p1[0] as f64 - p0[0] as f64;
        let dy = p1[1] as f64 - p0[1] as f64;
        let dz = p1[2] as f64 - p0[2] as f64;
        let len = (dx * dx + dy * dy + dz * dz).sqrt();
        if !len.is_finite() || len <= 1e-9 {
            continue;
        }
        features.push(FeatureEdge {
            va: acc.inc[0].va,
            vb: acc.inc[0].vb,
            length: len,
            inc: acc.inc,
            inc_count: acc.count.min(2) as u8,
        });
    }
    features
}

/// Samples feature edges uniformly by arc length and also produces thin-strip normal samples
/// 25% inward into each incident triangle so narrow riser/bevel normals are never swamped by caps.
fn sample_feature_edges(
    mesh: &StageMesh,
    edges: &[FeatureEdge],
    seed: u64,
) -> (Vec<[f32; 3]>, Vec<StripNormalSample>) {
    if edges.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let has_normals = mesh.normals.len() == mesh.positions.len();
    let budget = (edges.len().saturating_mul(2)).clamp(MIN_FEATURE_EDGE_SAMPLES, MAX_FEATURE_EDGE_SAMPLES);
    let mut cdf = Vec::with_capacity(edges.len());
    let mut total_len = 0.0f64;
    for e in edges {
        total_len += e.length;
        cdf.push(total_len);
    }
    if total_len <= 0.0 || !total_len.is_finite() {
        return (Vec::new(), Vec::new());
    }

    let mut rng = SplitMix64::new(seed);
    let mut edge_pts = Vec::with_capacity(budget);
    let mut strip_samples = Vec::with_capacity(budget * 2);

    for _ in 0..budget {
        let pick = rng.next_f64() * total_len;
        let ei = cdf.partition_point(|&x| x < pick).min(edges.len() - 1);
        let e = &edges[ei];
        let t = rng.next_f64() as f32;
        let p0 = mesh.positions[e.va as usize];
        let p1 = mesh.positions[e.vb as usize];
        let p_edge = [
            p0[0] + (p1[0] - p0[0]) * t,
            p0[1] + (p1[1] - p0[1]) * t,
            p0[2] + (p1[2] - p0[2]) * t,
        ];
        edge_pts.push(p_edge);

        for &inc in &e.inc[..(e.inc_count as usize)] {
            let ia = inc.va as usize;
            let ib = inc.vb as usize;
            let ic = inc.vc as usize;
            let pa = mesh.positions[ia];
            let pb = mesh.positions[ib];
            let pc = mesh.positions[ic];
            let w0 = 0.75 * (1.0 - t);
            let w1 = 0.75 * t;
            let w2 = 0.25f32;
            let pos = [
                pa[0] * w0 + pb[0] * w1 + pc[0] * w2,
                pa[1] * w0 + pb[1] * w1 + pc[1] * w2,
                pa[2] * w0 + pb[2] * w1 + pc[2] * w2,
            ];
            let normal = if has_normals {
                let na = mesh.normals[ia];
                let nb = mesh.normals[ib];
                let nc = mesh.normals[ic];
                norm3([
                    na[0] * w0 + nb[0] * w1 + nc[0] * w2,
                    na[1] * w0 + nb[1] * w1 + nc[1] * w2,
                    na[2] * w0 + nb[2] * w1 + nc[2] * w2,
                ])
            } else {
                inc.face_normal
            };
            strip_samples.push(StripNormalSample { pos, normal });
        }
    }

    (edge_pts, strip_samples)
}

fn eval_edge_direction(
    edge_pts: &[[f32; 3]],
    strip_samples: &[StripNormalSample],
    target: &StageMesh,
    bvh: &TriBvh,
    world_mm_scale: f32,
) -> (f32, f32, f32) {
    let t_vlen = target.positions.len();
    let t_has_normals = target.normals.len() == t_vlen;

    let mut edge_dists = Vec::with_capacity(edge_pts.len());
    let mut edge_max_mm = 0.0f32;
    for &p in edge_pts {
        let Some(hit) = bvh.nearest(p, &target.positions) else {
            continue;
        };
        let d_mm = hit.dist_sq.sqrt() * world_mm_scale;
        edge_max_mm = edge_max_mm.max(d_mm);
        edge_dists.push(d_mm);
    }

    let mut strip_norm_errs = Vec::with_capacity(strip_samples.len());
    for s in strip_samples {
        let Some(hit) = bvh.nearest(s.pos, &target.positions) else {
            continue;
        };
        let tri = bvh.tris[hit.tri_idx as usize];
        let [u, v, w] = hit.bary;
        let tn = if t_has_normals {
            let n0 = target.normals[tri[0] as usize];
            let n1 = target.normals[tri[1] as usize];
            let n2 = target.normals[tri[2] as usize];
            norm3([
                n0[0] * u + n1[0] * v + n2[0] * w,
                n0[1] * u + n1[1] * v + n2[1] * w,
                n0[2] * u + n1[2] * v + n2[2] * w,
            ])
        } else {
            face_normal(&target.positions, tri)
        };
        let dot = dot3(s.normal, tn).clamp(-1.0, 1.0);
        strip_norm_errs.push(dot.acos().to_degrees());
    }

    edge_dists.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    strip_norm_errs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    (
        percentile(&edge_dists, 0.95),
        edge_max_mm,
        percentile(&strip_norm_errs, 0.95),
    )
}

pub(crate) struct MeasureSpec<'a> {
    pub index: usize,
    pub orig: &'a StageMesh,
    pub opt: &'a StageMesh,
    pub world_scale: f32,
    pub meters_per_unit: f32,
    pub world_extent_m: f32,
    pub has_texture: bool,
    pub unchanged: bool,
    pub post_merge: bool,
    pub prior_p95_mm: f32,
}

/// Reusable precomputed original-mesh cache so evaluating multiple simplification candidates for
/// the same mesh inside `world_error` reuses `orig_comps`, `orig_bvh`, and `orig_samples` with
/// results strictly identical to `measure_mesh_pair`.
pub(crate) struct OrigMeshCache<'a> {
    pub orig: &'a StageMesh,
    pub index: usize,
    pub world_extent_m: f32,
    pub world_mm_scale: f32,
    pub threshold_mm: f32,
    pub has_texture: bool,
    pub orig_area: f64,
    pub orig_comps: Vec<SurfaceComponent>,
    orig_bvh: TriBvh,
    orig_samples: Vec<SurfaceSample>,
    orig_edge_pts: Vec<[f32; 3]>,
    orig_strip_samples: Vec<StripNormalSample>,
    unchecked_components: usize,
    seed_base: u64,
}

impl<'a> OrigMeshCache<'a> {
    pub(crate) fn new(
        index: usize,
        orig: &'a StageMesh,
        world_scale: f32,
        meters_per_unit: f32,
        world_extent_m: f32,
        has_texture: bool,
    ) -> Self {
        let threshold_mm = quality_p95_threshold_mm(world_extent_m);
        let world_mm_scale = (world_scale * meters_per_unit * 1000.0).max(1e-6);
        let seed_base = (index as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
        let orig_area = compute_surface_area(&orig.positions, &orig.indices);
        let orig_comps = extract_components(orig, world_mm_scale);
        let (orig_samples, unchecked_components) = sample_mesh_surface(
            orig,
            &orig_comps,
            has_texture,
            seed_base ^ 1,
            true,
            world_mm_scale,
            threshold_mm,
        );
        let orig_edges =
            extract_feature_edges(orig, world_mm_scale, Some((&orig_comps, threshold_mm)));
        let (orig_edge_pts, orig_strip_samples) =
            sample_feature_edges(orig, &orig_edges, seed_base ^ 3);
        let orig_bvh = TriBvh::build(orig);
        Self {
            orig,
            index,
            world_extent_m,
            world_mm_scale,
            threshold_mm,
            has_texture,
            orig_area,
            orig_comps,
            orig_bvh,
            orig_samples,
            orig_edge_pts,
            orig_strip_samples,
            unchecked_components,
            seed_base,
        }
    }

    pub(crate) fn measure_candidate(
        &self,
        opt: &StageMesh,
        unchanged: bool,
    ) -> (MeshQualityItem, Vec<usize>) {
        let orig_tris = self.orig.tri_count();
        let opt_tris = opt.tri_count();
        if unchanged
            || orig_tris == 0
            || (self.orig.positions.len() == opt.positions.len()
                && self.orig.indices.len() == opt.indices.len()
                && self.orig.positions == opt.positions
                && self.orig.indices == opt.indices)
        {
            return (
                MeshQualityItem {
                    index: self.index,
                    name: self.orig.name.clone(),
                    orig_tris,
                    opt_tris,
                    world_extent_m: self.world_extent_m,
                    p50_mm: 0.0,
                    p95_mm: 0.0,
                    p99_mm: 0.0,
                    max_mm: 0.0,
                    fwd_p95_mm: 0.0,
                    rev_p95_mm: 0.0,
                    threshold_mm: self.threshold_mm,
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
                },
                Vec::new(),
            );
        }

        if opt_tris == 0 {
            let mut lost = 0usize;
            let mut lost_minor = 0usize;
            let mut lost_indices = Vec::new();
            for (ci, c) in self.orig_comps.iter().enumerate() {
                if c.tri_indices.len() < QUALITY_LOST_COMP_MIN_TRIS {
                    continue;
                }
                let comp_ext_mm = c.aabb.max_extent() * self.world_mm_scale;
                if comp_ext_mm > self.threshold_mm {
                    lost += 1;
                    lost_indices.push(ci);
                } else {
                    lost_minor += 1;
                }
            }
            if lost == 0 && lost_minor == 0 {
                lost = 1;
            }
            return (
                MeshQualityItem {
                    index: self.index,
                    name: self.orig.name.clone(),
                    orig_tris,
                    opt_tris: 0,
                    world_extent_m: self.world_extent_m,
                    p50_mm: f32::INFINITY,
                    p95_mm: f32::INFINITY,
                    p99_mm: f32::INFINITY,
                    max_mm: f32::INFINITY,
                    fwd_p95_mm: f32::INFINITY,
                    rev_p95_mm: f32::INFINITY,
                    threshold_mm: self.threshold_mm,
                    normal_p95_deg: 180.0,
                    edge_p95_mm: f32::INFINITY,
                    edge_normal_p95_deg: 180.0,
                    uv_p95: None,
                    lost_components: lost,
                    lost_minor_components: lost_minor,
                    prior_p95_mm: 0.0,
                    unchecked_components: 0,
                    area_ratio: 0.0,
                    degraded: true,
                    post_merge: false,
                    restored_original: false,
                },
                lost_indices,
            );
        }

        let opt_comps = extract_components(opt, self.world_mm_scale);
        let (opt_samples, _) = sample_mesh_surface(
            opt,
            &opt_comps,
            self.has_texture,
            self.seed_base ^ 2,
            false,
            self.world_mm_scale,
            self.threshold_mm,
        );
        let opt_edges = extract_feature_edges(opt, self.world_mm_scale, None);
        let (opt_edge_pts, opt_strip_samples) =
            sample_feature_edges(opt, &opt_edges, self.seed_base ^ 4);
        let opt_bvh = TriBvh::build(opt);

        let fwd = eval_direction(
            &self.orig_samples,
            opt,
            &opt_bvh,
            self.world_mm_scale,
            self.has_texture,
            self.orig_comps.len(),
        );
        let rev = eval_direction(
            &opt_samples,
            self.orig,
            &self.orig_bvh,
            self.world_mm_scale,
            self.has_texture,
            0,
        );
        let (fwd_edge_p95, fwd_edge_max, fwd_edge_norm_p95) = eval_edge_direction(
            &self.orig_edge_pts,
            &self.orig_strip_samples,
            opt,
            &opt_bvh,
            self.world_mm_scale,
        );
        let (rev_edge_p95, rev_edge_max, rev_edge_norm_p95) = eval_edge_direction(
            &opt_edge_pts,
            &opt_strip_samples,
            self.orig,
            &self.orig_bvh,
            self.world_mm_scale,
        );

        let mut lost_components = 0usize;
        let mut lost_minor_components = 0usize;
        let mut lost_indices = Vec::new();
        for (ci, comp) in self.orig_comps.iter().enumerate() {
            if comp.tri_indices.len() < QUALITY_LOST_COMP_MIN_TRIS {
                continue;
            }
            let comp_ext_mm = comp.aabb.max_extent() * self.world_mm_scale;
            if let Some(cd) = fwd.comp_dists_mm.get(ci) {
                if !cd.is_empty() {
                    let mut sorted = cd.clone();
                    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    if percentile(&sorted, 0.50) > self.threshold_mm {
                        if comp_ext_mm > self.threshold_mm {
                            lost_components += 1;
                            lost_indices.push(ci);
                        } else {
                            lost_minor_components += 1;
                        }
                    }
                }
            }
        }

        let p50_mm = fwd.p50_mm.max(rev.p50_mm);
        let p95_mm = fwd.p95_mm.max(rev.p95_mm);
        let p99_mm = fwd.p99_mm.max(rev.p99_mm);
        let edge_p95_mm = fwd_edge_p95.max(rev_edge_p95);
        let edge_max_mm = fwd_edge_max.max(rev_edge_max);
        let max_mm = fwd.max_mm.max(rev.max_mm).max(edge_max_mm);
        let normal_p95_deg = fwd.normal_p95_deg.max(rev.normal_p95_deg);
        let edge_normal_p95_deg = fwd_edge_norm_p95.max(rev_edge_norm_p95);
        let uv_p95 = match (fwd.uv_p95, rev.uv_p95) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let opt_area = compute_surface_area(&opt.positions, &opt.indices);
        let area_ratio = if self.orig_area > 1e-18 {
            (opt_area / self.orig_area) as f32
        } else {
            1.0
        };
        let edge_threshold_mm = quality_edge_p95_threshold_mm(self.threshold_mm);
        let degraded = p95_mm > self.threshold_mm
            || edge_p95_mm > edge_threshold_mm
            || lost_components > 0;

        (
            MeshQualityItem {
                index: self.index,
                name: self.orig.name.clone(),
                orig_tris,
                opt_tris,
                world_extent_m: self.world_extent_m,
                p50_mm,
                p95_mm,
                p99_mm,
                max_mm,
                fwd_p95_mm: fwd.p95_mm,
                rev_p95_mm: rev.p95_mm,
                threshold_mm: self.threshold_mm,
                normal_p95_deg,
                edge_p95_mm,
                edge_normal_p95_deg,
                uv_p95,
                lost_components,
                lost_minor_components,
                prior_p95_mm: 0.0,
                unchecked_components: self.unchecked_components,
                area_ratio,
                degraded,
                post_merge: false,
                restored_original: false,
            },
            lost_indices,
        )
    }
}

pub(crate) fn measure_mesh_pair(spec: &MeasureSpec<'_>) -> MeshQualityItem {
    let orig_tris = spec.orig.tri_count();
    let opt_tris = spec.opt.tri_count();
    let threshold_mm = quality_p95_threshold_mm(spec.world_extent_m);
    let world_mm_scale = (spec.world_scale * spec.meters_per_unit * 1000.0).max(1e-6);

    if spec.unchanged
        || orig_tris == 0
        || (spec.orig.positions.len() == spec.opt.positions.len()
            && spec.orig.indices.len() == spec.opt.indices.len()
            && spec.orig.positions == spec.opt.positions
            && spec.orig.indices == spec.opt.indices)
    {
        return MeshQualityItem {
            index: spec.index,
            name: spec.orig.name.clone(),
            orig_tris,
            opt_tris,
            world_extent_m: spec.world_extent_m,
            p50_mm: 0.0,
            p95_mm: 0.0,
            p99_mm: 0.0,
            max_mm: 0.0,
            fwd_p95_mm: 0.0,
            rev_p95_mm: 0.0,
            threshold_mm,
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
            post_merge: spec.post_merge,
            restored_original: false,
        };
    }

    if opt_tris == 0 {
        let orig_comps = extract_components(spec.orig, world_mm_scale);
        let mut lost = 0usize;
        let mut lost_minor = 0usize;
        for c in &orig_comps {
            if c.tri_indices.len() < QUALITY_LOST_COMP_MIN_TRIS {
                continue;
            }
            let comp_ext_mm = c.aabb.max_extent() * world_mm_scale;
            if comp_ext_mm > threshold_mm {
                lost += 1;
            } else {
                lost_minor += 1;
            }
        }
        if lost == 0 && lost_minor == 0 {
            lost = 1;
        }
        return MeshQualityItem {
            index: spec.index,
            name: spec.orig.name.clone(),
            orig_tris,
            opt_tris: 0,
            world_extent_m: spec.world_extent_m,
            p50_mm: f32::INFINITY,
            p95_mm: f32::INFINITY,
            p99_mm: f32::INFINITY,
            max_mm: f32::INFINITY,
            fwd_p95_mm: f32::INFINITY,
            rev_p95_mm: f32::INFINITY,
            threshold_mm,
            normal_p95_deg: 180.0,
            edge_p95_mm: f32::INFINITY,
            edge_normal_p95_deg: 180.0,
            uv_p95: None,
            lost_components: lost,
            lost_minor_components: lost_minor,
            prior_p95_mm: spec.prior_p95_mm.max(0.0),
            unchecked_components: 0,
            area_ratio: 0.0,
            degraded: true,
            post_merge: spec.post_merge,
            restored_original: false,
        };
    }

    let seed_base = (spec.index as u64).wrapping_mul(0x517C_C1B7_2722_0A95)
        ^ (if spec.post_merge { 0xA5A5_0000 } else { 0 });

    let orig_comps = extract_components(spec.orig, world_mm_scale);
    let opt_comps = extract_components(spec.opt, world_mm_scale);
    let (orig_samples, unchecked_components) = sample_mesh_surface(
        spec.orig,
        &orig_comps,
        spec.has_texture,
        seed_base ^ 1,
        true,
        world_mm_scale,
        threshold_mm,
    );
    let (opt_samples, _) = sample_mesh_surface(
        spec.opt,
        &opt_comps,
        spec.has_texture,
        seed_base ^ 2,
        false,
        world_mm_scale,
        threshold_mm,
    );
    let orig_edges = extract_feature_edges(spec.orig, world_mm_scale, Some((&orig_comps, threshold_mm)));
    let opt_edges = extract_feature_edges(spec.opt, world_mm_scale, None);
    let (orig_edge_pts, orig_strip_samples) =
        sample_feature_edges(spec.orig, &orig_edges, seed_base ^ 3);
    let (opt_edge_pts, opt_strip_samples) =
        sample_feature_edges(spec.opt, &opt_edges, seed_base ^ 4);

    let opt_bvh = TriBvh::build(spec.opt);
    let orig_bvh = TriBvh::build(spec.orig);

    let fwd = eval_direction(
        &orig_samples,
        spec.opt,
        &opt_bvh,
        world_mm_scale,
        spec.has_texture,
        orig_comps.len(),
    );
    let rev = eval_direction(
        &opt_samples,
        spec.orig,
        &orig_bvh,
        world_mm_scale,
        spec.has_texture,
        0,
    );
    let (fwd_edge_p95, fwd_edge_max, fwd_edge_norm_p95) = eval_edge_direction(
        &orig_edge_pts,
        &orig_strip_samples,
        spec.opt,
        &opt_bvh,
        world_mm_scale,
    );
    let (rev_edge_p95, rev_edge_max, rev_edge_norm_p95) = eval_edge_direction(
        &opt_edge_pts,
        &opt_strip_samples,
        spec.orig,
        &orig_bvh,
        world_mm_scale,
    );

    let mut lost_components = 0usize;
    let mut lost_minor_components = 0usize;
    for (ci, comp) in orig_comps.iter().enumerate() {
        if comp.tri_indices.len() < QUALITY_LOST_COMP_MIN_TRIS {
            continue;
        }
        let comp_ext_mm = comp.aabb.max_extent() * world_mm_scale;
        if let Some(cd) = fwd.comp_dists_mm.get(ci) {
            if !cd.is_empty() {
                let mut sorted = cd.clone();
                sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                if percentile(&sorted, 0.50) > threshold_mm {
                    if comp_ext_mm > threshold_mm {
                        lost_components += 1;
                    } else {
                        lost_minor_components += 1;
                    }
                }
            }
        }
    }

    let prior = spec.prior_p95_mm.max(0.0);
    let fwd_p95_mm = fwd.p95_mm + prior;
    let rev_p95_mm = rev.p95_mm + prior;
    let p50_mm = fwd.p50_mm.max(rev.p50_mm);
    let p95_mm = fwd_p95_mm.max(rev_p95_mm);
    let p99_mm = fwd.p99_mm.max(rev.p99_mm) + prior;
    let edge_p95_mm = fwd_edge_p95.max(rev_edge_p95) + prior;
    let edge_max_mm = fwd_edge_max.max(rev_edge_max) + prior;
    let max_mm = (fwd.max_mm.max(rev.max_mm) + prior).max(edge_max_mm);
    let normal_p95_deg = fwd.normal_p95_deg.max(rev.normal_p95_deg);
    let edge_normal_p95_deg = fwd_edge_norm_p95.max(rev_edge_norm_p95);
    let uv_p95 = match (fwd.uv_p95, rev.uv_p95) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    let orig_area = compute_surface_area(&spec.orig.positions, &spec.orig.indices);
    let opt_area = compute_surface_area(&spec.opt.positions, &spec.opt.indices);
    let area_ratio = if orig_area > 1e-18 {
        (opt_area / orig_area) as f32
    } else {
        1.0
    };
    let edge_threshold_mm = quality_edge_p95_threshold_mm(threshold_mm);
    let degraded =
        p95_mm > threshold_mm || edge_p95_mm > edge_threshold_mm || lost_components > 0;

    MeshQualityItem {
        index: spec.index,
        name: spec.orig.name.clone(),
        orig_tris,
        opt_tris,
        world_extent_m: spec.world_extent_m,
        p50_mm,
        p95_mm,
        p99_mm,
        max_mm,
        fwd_p95_mm,
        rev_p95_mm,
        threshold_mm,
        normal_p95_deg,
        edge_p95_mm,
        edge_normal_p95_deg,
        uv_p95,
        lost_components,
        lost_minor_components,
        prior_p95_mm: prior,
        unchecked_components,
        area_ratio,
        degraded,
        post_merge: spec.post_merge,
        restored_original: false,
    }
}

pub(crate) fn measure_meshes_parallel(
    specs: &[MeasureSpec<'_>],
    cancel: &CancelToken,
) -> Result<Vec<MeshQualityItem>, OptError> {
    specs
        .par_iter()
        .map(|spec| {
            cancel.check()?;
            Ok(measure_mesh_pair(spec))
        })
        .collect()
}

pub(crate) fn build_quality_report(
    mut items: Vec<MeshQualityItem>,
    mut pruned_meshes: Vec<PrunedMeshInfo>,
    measure_ms: u64,
) -> QualityReport {
    let mut max_p95_mm = 0.0f32;
    let mut max_edge_p95_mm = 0.0f32;
    let mut max_error_mm = 0.0f32;
    let mut orig_degraded_count = 0usize;
    let mut post_merge_degraded_count = 0usize;
    let mut unchecked_components = 0usize;

    let pruned_measured = pruned_meshes
        .iter()
        .filter(|p| p.reason == "pruned_micro_hardware")
        .count();
    let orig_items_count = items.iter().filter(|it| !it.post_merge).count();
    let measured_mesh_count = orig_items_count + pruned_measured;
    let post_merge_measured_count = items.iter().filter(|it| it.post_merge).count();

    for it in &items {
        unchecked_components += it.unchecked_components;
        if !it.restored_original {
            if it.p95_mm.is_finite() {
                max_p95_mm = max_p95_mm.max(it.p95_mm);
            }
            if it.edge_p95_mm.is_finite() {
                max_edge_p95_mm = max_edge_p95_mm.max(it.edge_p95_mm);
            }
            if it.max_mm.is_finite() {
                max_error_mm = max_error_mm.max(it.max_mm);
            }
            if it.degraded {
                if it.post_merge {
                    post_merge_degraded_count += 1;
                } else {
                    orig_degraded_count += 1;
                }
            }
        }
    }

    pruned_meshes.sort_by(|a, b| {
        b.degraded
            .cmp(&a.degraded)
            .then_with(|| {
                b.world_extent_m
                    .partial_cmp(&a.world_extent_m)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.index.cmp(&b.index))
    });
    let pruned_degraded_count = pruned_meshes.iter().filter(|p| p.degraded).count();
    let degraded_mesh_count = orig_degraded_count + pruned_degraded_count;
    let total_degraded = degraded_mesh_count + post_merge_degraded_count;

    items.sort_by(|a, b| {
        b.degraded
            .cmp(&a.degraded)
            .then_with(|| {
                let ea_limit = quality_edge_p95_threshold_mm(a.threshold_mm);
                let eb_limit = quality_edge_p95_threshold_mm(b.threshold_mm);
                let ra = if a.threshold_mm > 0.0 {
                    (a.p95_mm / a.threshold_mm).max(a.edge_p95_mm / ea_limit)
                } else {
                    a.p95_mm.max(a.edge_p95_mm / QUALITY_EDGE_P95_FACTOR)
                };
                let rb = if b.threshold_mm > 0.0 {
                    (b.p95_mm / b.threshold_mm).max(b.edge_p95_mm / eb_limit)
                } else {
                    b.p95_mm.max(b.edge_p95_mm / QUALITY_EDGE_P95_FACTOR)
                };
                rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                b.p95_mm
                    .max(b.edge_p95_mm / QUALITY_EDGE_P95_FACTOR)
                    .partial_cmp(&a.p95_mm.max(a.edge_p95_mm / QUALITY_EDGE_P95_FACTOR))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.index.cmp(&b.index))
    });

    let mut reasons = Vec::new();
    let mut shown_reasons = 0usize;
    for it in items.iter().filter(|m| m.degraded).take(MAX_REPORT_REASONS) {
        let edge_limit = quality_edge_p95_threshold_mm(it.threshold_mm);
        if it.lost_components > 0 && it.p95_mm <= it.threshold_mm && it.edge_p95_mm <= edge_limit {
            reasons.push(format!(
                "Mesh '{}' (#{}): {} detached component(s) lost",
                it.name, it.index, it.lost_components
            ));
        } else if it.p95_mm <= it.threshold_mm && it.edge_p95_mm > edge_limit {
            let label = if it.edge_p95_mm.is_finite() {
                format!("{:.1} mm", it.edge_p95_mm)
            } else {
                "empty".to_string()
            };
            reasons.push(format!(
                "Mesh '{}' (#{}): edge p95 deviation {} > {:.1} mm limit",
                it.name, it.index, label, edge_limit
            ));
        } else {
            let label = if it.p95_mm.is_finite() {
                format!("{:.1} mm", it.p95_mm)
            } else {
                "empty".to_string()
            };
            reasons.push(format!(
                "Mesh '{}' (#{}): p95 deviation {} > {:.1} mm limit",
                it.name, it.index, label, it.threshold_mm
            ));
        }
        shown_reasons += 1;
    }
    if shown_reasons < MAX_REPORT_REASONS {
        for p in pruned_meshes
            .iter()
            .filter(|m| m.degraded)
            .take(MAX_REPORT_REASONS - shown_reasons)
        {
            reasons.push(format!(
                "Mesh '{}' (#{}): pruned ({:.1} mm extent > {:.1} mm limit, {} instances)",
                p.name,
                p.index,
                p.world_extent_m * 1000.0,
                QUALITY_PRUNED_LIMIT_MM,
                p.instance_count
            ));
            shown_reasons += 1;
        }
    }
    if total_degraded > shown_reasons {
        reasons.push(format!(
            "...and {} more degraded mesh(es)",
            total_degraded - shown_reasons
        ));
    }

    let mut worst_meshes = Vec::new();
    let mut non_degraded_kept = 0usize;
    for it in items {
        if it.degraded {
            worst_meshes.push(it);
        } else if non_degraded_kept < MAX_WORST_NON_DEGRADED
            && !it.restored_original
            && (it.p95_mm > 0.0 || it.edge_p95_mm > 0.0)
        {
            non_degraded_kept += 1;
            worst_meshes.push(it);
        }
    }

    let status = if total_degraded > 0 {
        QualityStatus::Degraded
    } else {
        QualityStatus::Ok
    };

    QualityReport {
        status,
        max_p95_mm,
        max_edge_p95_mm,
        max_error_mm,
        degraded_mesh_count,
        measured_mesh_count,
        post_merge_degraded_count,
        post_merge_measured_count,
        unchecked_components,
        worst_meshes,
        pruned_meshes,
        reasons,
        measure_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_unit_cube(offset: [f32; 3], scale: f32) -> StageMesh {
        let [ox, oy, oz] = offset;
        let s = scale;
        let positions = vec![
            [ox, oy, oz],
            [ox + s, oy, oz],
            [ox + s, oy + s, oz],
            [ox, oy + s, oz],
            [ox, oy, oz + s],
            [ox + s, oy, oz + s],
            [ox + s, oy + s, oz + s],
            [ox, oy + s, oz + s],
        ];
        let normals = positions
            .iter()
            .map(|p| norm3([p[0] - (ox + s * 0.5), p[1] - (oy + s * 0.5), p[2] - (oz + s * 0.5)]))
            .collect();
        let uvs = positions.iter().map(|p| [p[0] - ox, p[1] - oy]).collect();
        let indices = vec![
            0, 2, 1, 0, 3, 2, // back
            4, 5, 6, 4, 6, 7, // front
            0, 1, 5, 0, 5, 4, // bottom
            3, 6, 2, 3, 7, 6, // top
            0, 4, 7, 0, 7, 3, // left
            1, 2, 6, 1, 6, 5, // right
        ];
        StageMesh {
            id: 0,
            name: "Cube".to_string(),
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

    fn make_grid_sheet(n: usize, size: f32, z: f32) -> StageMesh {
        let mut positions = Vec::with_capacity((n + 1) * (n + 1));
        let mut normals = Vec::with_capacity((n + 1) * (n + 1));
        let mut uvs = Vec::with_capacity((n + 1) * (n + 1));
        let mut indices = Vec::with_capacity(n * n * 6);
        for r in 0..=n {
            for c in 0..=n {
                let u = c as f32 / n as f32;
                let v = r as f32 / n as f32;
                positions.push([u * size, v * size, z]);
                normals.push([0.0, 0.0, 1.0]);
                uvs.push([u, v]);
            }
        }
        let stride = (n + 1) as u32;
        for r in 0..n as u32 {
            for c in 0..n as u32 {
                let a = r * stride + c;
                let b = a + 1;
                let d = a + stride;
                let e = d + 1;
                indices.extend_from_slice(&[a, b, e, a, e, d]);
            }
        }
        StageMesh {
            id: 0,
            name: "Sheet".to_string(),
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

    fn append_mesh(dst: &mut StageMesh, src: &StageMesh) {
        let base = dst.positions.len() as u32;
        dst.positions.extend_from_slice(&src.positions);
        dst.normals.extend_from_slice(&src.normals);
        dst.uvs.extend_from_slice(&src.uvs);
        dst.indices.extend(src.indices.iter().map(|i| i + base));
    }

    #[test]
    fn quality_unchanged_mesh_has_zero_deviation() {
        let cube = make_unit_cube([0.0, 0.0, 0.0], 1.0);
        let item = measure_mesh_pair(&MeasureSpec {
            index: 0,
            orig: &cube,
            opt: &cube,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 1.0,
            has_texture: true,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert_eq!(item.p50_mm, 0.0);
        assert_eq!(item.p95_mm, 0.0);
        assert_eq!(item.max_mm, 0.0);
        assert_eq!(item.lost_components, 0);
        assert!(!item.degraded);
    }

    #[test]
    fn quality_known_10mm_translation_matches_within_tolerance() {
        let orig = make_grid_sheet(8, 1.0, 0.0);
        let opt = make_grid_sheet(8, 1.0, 0.01); // shifted +10 mm in Z
        let item = measure_mesh_pair(&MeasureSpec {
            index: 0,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 1.0,
            has_texture: true,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert!((item.p50_mm - 10.0).abs() <= 0.1, "p50_mm={}", item.p50_mm);
        assert!((item.p95_mm - 10.0).abs() <= 0.1, "p95_mm={}", item.p95_mm);
        assert!((item.max_mm - 10.0).abs() <= 0.1, "max_mm={}", item.max_mm);
    }

    #[test]
    fn quality_detects_added_spike_in_reverse_direction() {
        let orig = make_grid_sheet(12, 1.0, 0.0);
        let mut opt = orig.clone();
        // Add a narrow 50 mm spike sticking straight out of the center (+Z)
        let base = opt.positions.len() as u32;
        opt.positions.extend_from_slice(&[
            [0.50, 0.50, 0.0],
            [0.505, 0.50, 0.0],
            [0.5025, 0.50, 0.05],
        ]);
        opt.normals.extend_from_slice(&[[0.0, 1.0, 0.0]; 3]);
        opt.uvs.extend_from_slice(&[[0.5, 0.5]; 3]);
        opt.indices.extend_from_slice(&[base, base + 1, base + 2]);

        let item = measure_mesh_pair(&MeasureSpec {
            index: 0,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 1.0,
            has_texture: true,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert!(
            item.max_mm >= 49.0 && item.max_mm <= 51.0,
            "expected spike detected (~50 mm), got max_mm={}",
            item.max_mm
        );
    }

    #[test]
    fn quality_detects_deleted_detached_component() {
        let mut orig = make_unit_cube([0.0, 0.0, 0.0], 1.0);
        let opt = orig.clone();
        let small_part = make_unit_cube([1.5, 0.2, 0.2], 0.08); // detached 8 cm part
        append_mesh(&mut orig, &small_part);

        let item = measure_mesh_pair(&MeasureSpec {
            index: 0,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 1.6,
            has_texture: true,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert_eq!(item.lost_components, 1);
        assert!(item.area_ratio > 0.0 && item.area_ratio < 1.0);
        assert!(item.degraded);
    }

    #[test]
    fn quality_minor_detached_component_below_limit_is_informational_only() {
        let mut orig = make_unit_cube([0.0, 0.0, 0.0], 2.0); // ext = 2m -> limit = 15mm
        let opt = orig.clone();
        // Tiny 10 mm detached cube placed 120 mm away -> smaller than 15 mm limit
        let tiny_part = make_unit_cube([2.12, 0.5, 0.5], 0.01);
        append_mesh(&mut orig, &tiny_part);

        let item = measure_mesh_pair(&MeasureSpec {
            index: 0,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 2.13,
            has_texture: true,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert_eq!(item.lost_components, 0, "minor component must not block");
        assert_eq!(item.lost_minor_components, 1, "minor component must be counted");
        assert!(!item.degraded, "p95 should stay well under 15mm and minor loss must not degrade");
    }

    #[test]
    fn quality_measurement_is_deterministic() {
        let orig = make_unit_cube([0.0, 0.0, 0.0], 1.0);
        let opt = make_unit_cube([0.005, 0.003, 0.0], 0.99);
        let spec = MeasureSpec {
            index: 7,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 1.0,
            has_texture: true,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        };
        let a = measure_mesh_pair(&spec);
        let b = measure_mesh_pair(&spec);
        assert_eq!(a.p50_mm, b.p50_mm);
        assert_eq!(a.p95_mm, b.p95_mm);
        assert_eq!(a.p99_mm, b.p99_mm);
        assert_eq!(a.max_mm, b.max_mm);
        assert_eq!(a.normal_p95_deg, b.normal_p95_deg);
        assert_eq!(a.uv_p95, b.uv_p95);
        assert_eq!(a.lost_components, b.lost_components);
        assert_eq!(a.degraded, b.degraded);
    }

    #[test]
    fn quality_many_lost_minor_components_do_not_pollute_p95() {
        let mut orig = make_unit_cube([0.0, 0.0, 0.0], 2.0); // ext >= 2m -> limit = 30mm
        let opt = orig.clone();
        // Add 200 tiny detached 10mm cubes 200mm away (well below 30mm limit in size)
        for i in 0..200usize {
            let x = 2.20 + (i % 10) as f32 * 0.03;
            let y = (i / 10) as f32 * 0.03;
            append_mesh(&mut orig, &make_unit_cube([x, y, 0.0], 0.01));
        }

        let item = measure_mesh_pair(&MeasureSpec {
            index: 1,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 2.5,
            has_texture: false,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert!(item.p95_mm < 1.0, "minor component samples must not pollute p95, got {}", item.p95_mm);
        assert_eq!(item.lost_components, 0);
        assert_eq!(item.lost_minor_components, 200);
        assert!(!item.degraded);
        assert!(item.max_mm >= 199.0, "max_mm must still reflect lost minor components, got {}", item.max_mm);
    }

    #[test]
    fn quality_more_than_256_components_catches_lost_thin_bar() {
        let mut orig = StageMesh {
            id: 0,
            name: "ManyPlatesPlusBar".to_string(),
            positions: Vec::new(),
            normals: Vec::new(),
            uvs: Vec::new(),
            uvs_1: Vec::new(),
            tangents: Vec::new(),
            indices: Vec::new(),
            material_index: Some(0),
            has_skin_or_morph: false,
            colors: vec![],
        };
        // 300 detached flat plates (0.25m x 0.25m -> larger area than the thin bar)
        for i in 0..300usize {
            let ox = (i % 20) as f32 * 0.35;
            let oy = (i / 20) as f32 * 0.35;
            let base = orig.positions.len() as u32;
            let s = 0.25f32;
            let t = 0.04f32;
            for v in [
                [ox, oy, 0.0],
                [ox + s, oy, 0.0],
                [ox + s, oy + s, 0.0],
                [ox, oy + s, 0.0],
                [ox, oy, t],
                [ox + s, oy, t],
                [ox + s, oy + s, t],
                [ox, oy + s, t],
            ] {
                orig.positions.push(v);
                orig.normals.push([0.0, 0.0, 1.0]);
                orig.uvs.push([0.0, 0.0]);
            }
            for &idx in &[
                0u32, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 3, 6, 2, 3, 7, 6, 0, 4,
                7, 0, 7, 3, 1, 2, 6, 1, 6, 5,
            ] {
                orig.indices.push(base + idx);
            }
        }
        let opt = orig.clone();

        // Append 1 long thin bar (0.80m x 0.004m x 0.004m) with tiny surface area, deleted in `opt`
        let bar_base = orig.positions.len() as u32;
        let bx = 8.0f32;
        let by = 8.0f32;
        let len = 0.80f32;
        let w = 0.004f32;
        for v in [
            [bx, by, 0.0],
            [bx + len, by, 0.0],
            [bx + len, by + w, 0.0],
            [bx, by + w, 0.0],
            [bx, by, w],
            [bx + len, by, w],
            [bx + len, by + w, w],
            [bx, by + w, w],
        ] {
            orig.positions.push(v);
            orig.normals.push([0.0, 0.0, 1.0]);
            orig.uvs.push([0.0, 0.0]);
        }
        for &idx in &[
            0u32, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 3, 6, 2, 3, 7, 6, 0, 4, 7,
            0, 7, 3, 1, 2, 6, 1, 6, 5,
        ] {
            orig.indices.push(bar_base + idx);
        }

        let item = measure_mesh_pair(&MeasureSpec {
            index: 2,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 9.0,
            has_texture: false,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert_eq!(item.lost_components, 1, "lost long thin bar among >256 components must be caught");
        assert_eq!(item.unchecked_components, 0);
        assert!(item.degraded);
    }

    #[test]
    fn quality_world_space_welding_separates_parts_at_scale_1000() {
        // Two detached cubes with local size 0.0001 (= 100mm at scale 1000) separated by
        // 0.00005 (= 50mm, which a fixed local 1e-4 weld would fuse into one component).
        let mut orig = make_unit_cube([0.0, 0.0, 0.0], 0.0001);
        let opt = orig.clone();
        append_mesh(&mut orig, &make_unit_cube([0.00015, 0.0, 0.0], 0.0001));

        let item = measure_mesh_pair(&MeasureSpec {
            index: 3,
            orig: &orig,
            opt: &opt,
            world_scale: 1000.0,
            meters_per_unit: 1.0,
            world_extent_m: 0.25, // limit = max(5, min(30, 5)) = 5mm
            has_texture: false,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert_eq!(item.lost_components, 1, "world-space weld must keep the two scaled cubes separate");
        assert!(item.degraded);
    }

    #[test]
    fn quality_post_merge_accumulates_prior_p95_error() {
        let orig = make_grid_sheet(8, 2.0, 0.0); // ext = 2m -> threshold = 15mm
        let opt = make_grid_sheet(8, 2.0, 0.008); // shifted +8mm

        let no_prior = measure_mesh_pair(&MeasureSpec {
            index: 4,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 2.0,
            has_texture: false,
            unchanged: false,
            post_merge: true,
            prior_p95_mm: 0.0,
        });
        assert!(!no_prior.degraded, "8mm alone should pass 15mm threshold");

        let with_prior = measure_mesh_pair(&MeasureSpec {
            index: 4,
            orig: &orig,
            opt: &opt,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 2.0,
            has_texture: false,
            unchanged: false,
            post_merge: true,
            prior_p95_mm: 10.0,
        });
        assert!(with_prior.p95_mm >= 17.5, "expected ~18mm accumulated p95, got {}", with_prior.p95_mm);
        assert!(with_prior.degraded, "8mm + 10mm prior must exceed 15mm threshold");
    }

    fn make_curved_pedestal_slab(segs: usize, radius: f32, height: f32, tilt_rim_normals: bool) -> StageMesh {
        // Large flat top/bottom caps + narrow vertical curved rim (like Booth pedestal steps)
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();

        // Top & bottom center verts
        positions.push([0.0, height, 0.0]);
        normals.push([0.0, 1.0, 0.0]);
        uvs.push([0.5, 0.5]);
        positions.push([0.0, 0.0, 0.0]);
        normals.push([0.0, -1.0, 0.0]);
        uvs.push([0.5, 0.5]);

        // Cap ring vertices (flat normals)
        let top_ring = positions.len() as u32;
        for i in 0..segs {
            let a = (i as f32 / segs as f32) * std::f32::consts::TAU;
            let (x, z) = (a.cos() * radius, a.sin() * radius);
            positions.push([x, height, z]);
            normals.push([0.0, 1.0, 0.0]);
            uvs.push([0.5 + a.cos() * 0.5, 0.5 + a.sin() * 0.5]);
        }
        let bot_ring = positions.len() as u32;
        for i in 0..segs {
            let a = (i as f32 / segs as f32) * std::f32::consts::TAU;
            let (x, z) = (a.cos() * radius, a.sin() * radius);
            positions.push([x, 0.0, z]);
            normals.push([0.0, -1.0, 0.0]);
            uvs.push([0.5 + a.cos() * 0.5, 0.5 + a.sin() * 0.5]);
        }
        for i in 0..segs as u32 {
            let j = (i + 1) % segs as u32;
            indices.extend_from_slice(&[0, top_ring + j, top_ring + i]);
            indices.extend_from_slice(&[1, bot_ring + i, bot_ring + j]);
        }

        // Separate rim ring vertices (radial normals, optionally tilted to simulate broken riser normals)
        let rim_top = positions.len() as u32;
        for i in 0..segs {
            let a = (i as f32 / segs as f32) * std::f32::consts::TAU;
            let (cx, sz) = (a.cos(), a.sin());
            positions.push([cx * radius, height, sz * radius]);
            let n = if tilt_rim_normals {
                norm3([cx, 0.65, sz])
            } else {
                [cx, 0.0, sz]
            };
            normals.push(n);
            uvs.push([i as f32 / segs as f32, 1.0]);
        }
        let rim_bot = positions.len() as u32;
        for i in 0..segs {
            let a = (i as f32 / segs as f32) * std::f32::consts::TAU;
            let (cx, sz) = (a.cos(), a.sin());
            positions.push([cx * radius, 0.0, sz * radius]);
            let n = if tilt_rim_normals {
                norm3([cx, 0.65, sz])
            } else {
                [cx, 0.0, sz]
            };
            normals.push(n);
            uvs.push([i as f32 / segs as f32, 0.0]);
        }
        for i in 0..segs as u32 {
            let j = (i + 1) % segs as u32;
            let t0 = rim_top + i;
            let t1 = rim_top + j;
            let b0 = rim_bot + i;
            let b1 = rim_bot + j;
            indices.extend_from_slice(&[t0, t1, b1, t0, b1, b0]);
        }

        StageMesh {
            id: 0,
            name: "PedestalSlab".to_string(),
            positions,
            normals,
            uvs,
            uvs_1: Vec::new(),
            tangents: Vec::new(),
            colors: Vec::new(),
            indices,
            material_index: Some(0),
            has_skin_or_morph: false,
        }
    }

    #[test]
    fn phase4b_feature_edge_and_strip_normal_catch_thin_pedestal_rim() {
        // Radius = 2.0m, thin riser height = 0.03m (top+bottom caps = ~98.5% of total area!)
        let orig = make_curved_pedestal_slab(64, 2.0, 0.03, false);
        let coarse = make_curved_pedestal_slab(12, 2.0, 0.03, true); // polygonal chord sag + tilted riser normals

        let item = measure_mesh_pair(&MeasureSpec {
            index: 10,
            orig: &orig,
            opt: &coarse,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 4.0, // threshold = 15 mm
            has_texture: false,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        let edge_limit = quality_edge_p95_threshold_mm(item.threshold_mm);
        assert!(
            item.edge_p95_mm > edge_limit,
            "expected edge_p95_mm to catch polygonal rim sagitta (>{edge_limit}mm), got edge_p95_mm={} p95_mm={} max_mm={}",
            item.edge_p95_mm,
            item.p95_mm,
            item.max_mm
        );
        assert!(
            item.edge_normal_p95_deg > 10.0,
            "expected edge_normal_p95_deg to catch tilted thin-strip riser normals, got edge_normal_p95_deg={} area_norm={}",
            item.edge_normal_p95_deg,
            item.normal_p95_deg
        );
        assert!(
            item.degraded,
            "degraded gate must fail when edge_p95_mm > {edge_limit}mm even if area p95 passes"
        );
    }

    #[test]
    fn phase4c_edge_p95_limit_is_two_times_surface_threshold() {
        // Radius = 2.0m, world_extent_m = 4.0 -> surface threshold = 15 mm, edge limit = 30 mm.
        let orig = make_curved_pedestal_slab(64, 2.0, 0.03, false);
        // 20-seg chord sagitta = 2000 * (1 - cos(pi/20)) ~ 24.6 mm (between 15 mm and 30 mm).
        let mid = make_curved_pedestal_slab(20, 2.0, 0.03, false);
        let mid_item = measure_mesh_pair(&MeasureSpec {
            index: 11,
            orig: &orig,
            opt: &mid,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 4.0,
            has_texture: false,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert!(
            mid_item.edge_p95_mm > mid_item.threshold_mm
                && mid_item.edge_p95_mm <= quality_edge_p95_threshold_mm(mid_item.threshold_mm),
            "expected mid edge_p95_mm in (15, 30] mm, got edge={} thr={}",
            mid_item.edge_p95_mm,
            mid_item.threshold_mm
        );
        assert!(
            !mid_item.degraded,
            "edge_p95_mm between 1x and 2x surface limit must NOT mark degraded"
        );

        // 16-seg chord sagitta = 2000 * (1 - cos(pi/16)) ~ 38.4 mm (> 30 mm), while area p95 stays < 15 mm.
        let coarse = make_curved_pedestal_slab(16, 2.0, 0.03, false);
        let coarse_item = measure_mesh_pair(&MeasureSpec {
            index: 12,
            orig: &orig,
            opt: &coarse,
            world_scale: 1.0,
            meters_per_unit: 1.0,
            world_extent_m: 4.0,
            has_texture: false,
            unchanged: false,
            post_merge: false,
            prior_p95_mm: 0.0,
        });
        assert!(
            coarse_item.p95_mm <= coarse_item.threshold_mm,
            "expected coarse area p95_mm <= 15 mm to exercise edge-only reason, got {}",
            coarse_item.p95_mm
        );
        assert!(
            coarse_item.edge_p95_mm > quality_edge_p95_threshold_mm(coarse_item.threshold_mm),
            "expected coarse edge_p95_mm > 30 mm, got {}",
            coarse_item.edge_p95_mm
        );
        assert!(coarse_item.degraded, "edge_p95_mm > 2x surface limit must mark degraded");
        let report = build_quality_report(vec![coarse_item], Vec::new(), 1);
        assert!(
            report.reasons.iter().any(|r| r.contains("> 30.0 mm limit")),
            "expected reason citing 2x edge limit (> 30.0 mm limit), got {:?}",
            report.reasons
        );
    }
}

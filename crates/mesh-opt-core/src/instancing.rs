use crate::types::{
    CancelToken, GpuInstanceTrs, OptError, StageMesh, StageNode, StageScene,
    WEB_STAGE_MAX_INSTANCES, WEB_STAGE_MAX_INSTANCE_VRAM_BYTES, WEB_STAGE_MAX_MESHES,
};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};

const MIN_COMP_TRIS: usize = 4;
const MAX_COMP_TRIS: usize = 20_000;
const MIN_SAVED_TRIS: usize = 24;
/// Strict per-vertex world-space position match tolerance (mm).
pub(crate) const DEDUP_POS_TOL_MM: f64 = 0.05;
/// Strict per-vertex normal alignment threshold (~5.1 deg).
const DEDUP_NORMAL_MIN_DOT: f64 = 0.996;
/// Strict per-vertex UV component tolerance.
const DEDUP_UV_TOL: f64 = 1e-4;
/// Strict per-vertex linear vertex-color tolerance.
const DEDUP_COLOR_TOL: f64 = 1e-3;
/// Strict per-vertex tangent direction dot threshold.
const DEDUP_TAN_MIN_DOT: f64 = 0.99;
/// Fast eigenvalue ratio prefilter before SVD/vertex check.
const EIGVAL_PREFILTER_TOL: f64 = 0.03;
/// Rigid + uniform-scale invariant hash bin scale (bin width = 0.005).
const SIG_QUANT_SCALE: f64 = 200.0;
/// Hard caps on hash-bin candidate comparisons to prevent O(N^2) blowups.
const MAX_PROBES_PER_COMP: usize = 16;
const MAX_PROTOS_PER_BIN: usize = 16;
const NUM_DIST_QUANTILES: usize = 6;

const IDENTITY_MAT4: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0,
    0.0, 1.0, 0.0, 0.0,
    0.0, 0.0, 1.0, 0.0,
    0.0, 0.0, 0.0, 1.0,
];

#[derive(Debug, Default, Clone)]
pub(crate) struct DedupSummary {
    pub groups_created: usize,
    pub instances_created: usize,
    pub tris_deduped: usize,
    pub max_match_err_mm: f32,
    /// Per-mesh max match error (mm) for newly created prototype meshes (keyed by mesh index).
    pub prototype_err_mm: HashMap<usize, f32>,
}

#[inline]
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

#[inline]
fn is_affine_mat4(m: &[f32; 16]) -> bool {
    m[3].abs() <= 1e-6 && m[7].abs() <= 1e-6 && m[11].abs() <= 1e-6 && (m[15] - 1.0).abs() <= 1e-6
}

#[inline]
fn is_uniform_scale_mat4(m: &[f32; 16]) -> bool {
    let sx = ((m[0] as f64).powi(2) + (m[1] as f64).powi(2) + (m[2] as f64).powi(2)).sqrt();
    let sy = ((m[4] as f64).powi(2) + (m[5] as f64).powi(2) + (m[6] as f64).powi(2)).sqrt();
    let sz = ((m[8] as f64).powi(2) + (m[9] as f64).powi(2) + (m[10] as f64).powi(2)).sqrt();
    let mx = sx.max(sy).max(sz);
    let mn = sx.min(sy).min(sz);
    mx > 1e-8 && (mx - mn) <= mx * 1e-4
}

#[inline]
fn mat3_max_scale(m: &[f32; 16]) -> f64 {
    let sx = ((m[0] as f64).powi(2) + (m[1] as f64).powi(2) + (m[2] as f64).powi(2)).sqrt();
    let sy = ((m[4] as f64).powi(2) + (m[5] as f64).powi(2) + (m[6] as f64).powi(2)).sqrt();
    let sz = ((m[8] as f64).powi(2) + (m[9] as f64).powi(2) + (m[10] as f64).powi(2)).sqrt();
    let s = sx.max(sy).max(sz);
    if s.is_finite() && s > 1e-8 { s } else { 1.0 }
}

#[inline]
fn transform_point(m: &[f32; 16], p: [f32; 3]) -> [f32; 3] {
    [
        m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12],
        m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13],
        m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14],
    ]
}

fn normal_matrix_det(m: &[f32; 16]) -> (f64, [[f64; 3]; 3]) {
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

#[inline]
fn transform_normal_f32(nm: &[[f64; 3]; 3], n: [f32; 3]) -> [f32; 3] {
    let x = nm[0][0] * n[0] as f64 + nm[0][1] * n[1] as f64 + nm[0][2] * n[2] as f64;
    let y = nm[1][0] * n[0] as f64 + nm[1][1] * n[1] as f64 + nm[1][2] * n[2] as f64;
    let z = nm[2][0] * n[0] as f64 + nm[2][1] * n[1] as f64 + nm[2][2] * n[2] as f64;
    let l = (x * x + y * y + z * z).sqrt();
    if l > 1e-8 && l.is_finite() {
        [(x / l) as f32, (y / l) as f32, (z / l) as f32]
    } else {
        [0.0, 1.0, 0.0]
    }
}

#[inline]
fn transform_tangent_f32(m: &[f32; 16], t: [f32; 4], flip: bool) -> [f32; 4] {
    let x = (m[0] * t[0] + m[4] * t[1] + m[8] * t[2]) as f64;
    let y = (m[1] * t[0] + m[5] * t[1] + m[9] * t[2]) as f64;
    let z = (m[2] * t[0] + m[6] * t[1] + m[10] * t[2]) as f64;
    let l = (x * x + y * y + z * z).sqrt();
    let w = if flip { -t[3] } else { t[3] };
    if l > 1e-8 && l.is_finite() {
        [(x / l) as f32, (y / l) as f32, (z / l) as f32, w]
    } else {
        [1.0, 0.0, 0.0, w]
    }
}

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline]
fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline]
fn norm3(a: [f64; 3]) -> f64 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

#[inline]
fn mat3_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

#[inline]
fn mat3_mul_vec(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

#[inline]
fn mat3_det(m: &[[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

/// Jacobi eigendecomposition of a symmetric 3x3 matrix.
/// Returns `(eigenvalues_desc, eigenvectors_columns)` where column `k` is eigenvector `k`.
fn sym3_eigen(mut a: [[f64; 3]; 3]) -> ([f64; 3], [[f64; 3]; 3]) {
    let mut v = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..32 {
        let mut p = 0usize;
        let mut q = 1usize;
        let mut best = a[0][1].abs();
        if a[0][2].abs() > best {
            best = a[0][2].abs();
            p = 0;
            q = 2;
        }
        if a[1][2].abs() > best {
            best = a[1][2].abs();
            p = 1;
            q = 2;
        }
        if best <= 1e-15 {
            break;
        }
        let app = a[p][p];
        let aqq = a[q][q];
        let apq = a[p][q];
        let tau = (aqq - app) / (2.0 * apq);
        let t = if tau >= 0.0 {
            1.0 / (tau + (1.0 + tau * tau).sqrt())
        } else {
            -1.0 / (-tau + (1.0 + tau * tau).sqrt())
        };
        let c = 1.0 / (1.0 + t * t).sqrt();
        let s = t * c;
        let r = 3 - p - q;
        a[p][p] = app - t * apq;
        a[q][q] = aqq + t * apq;
        a[p][q] = 0.0;
        a[q][p] = 0.0;
        let arp = a[r][p];
        let arq = a[r][q];
        a[r][p] = c * arp - s * arq;
        a[p][r] = a[r][p];
        a[r][q] = s * arp + c * arq;
        a[q][r] = a[r][q];
        for row in &mut v {
            let vp = row[p];
            let vq = row[q];
            row[p] = c * vp - s * vq;
            row[q] = s * vp + c * vq;
        }
    }
    let mut order = [0usize, 1, 2];
    order.sort_by(|&i, &j| a[j][j].total_cmp(&a[i][i]));
    let evals = [a[order[0]][order[0]], a[order[1]][order[1]], a[order[2]][order[2]]];
    let mut evecs = [[0.0f64; 3]; 3];
    for c_out in 0..3 {
        let c_in = order[c_out];
        for r in 0..3 {
            evecs[r][c_out] = v[r][c_in];
        }
    }
    // Ensure right-handed basis
    let c0 = [evecs[0][0], evecs[1][0], evecs[2][0]];
    let c1 = [evecs[0][1], evecs[1][1], evecs[2][1]];
    let c2 = cross3(c0, c1);
    evecs[0][2] = c2[0];
    evecs[1][2] = c2[1];
    evecs[2][2] = c2[2];
    (evals, evecs)
}

/// Exact Kabsch orthogonal matrix `R` minimizing `sum |R * p_i - q_i|^2`.
/// When `allow_reflection` is false, forces `det(R) = +1`; otherwise matches `det_sign` (`+1` or `-1`).
fn kabsch_orthogonal(h: &[[f64; 3]; 3], desired_det_sign: f64) -> [[f64; 3]; 3] {
    // S = H^T * H
    let mut ht = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            ht[r][c] = h[c][r];
        }
    }
    let s = mat3_mul(&ht, h);
    let (evals, v) = sym3_eigen(s);
    let mut cols_u = [[0.0f64; 3]; 3];
    let mut valid = [false; 3];
    let max_sv = evals[0].max(0.0).sqrt();
    for k in 0..3 {
        let sv = evals[k].max(0.0).sqrt();
        if sv > 1e-10 * max_sv.max(1e-12) {
            let vk = [v[0][k], v[1][k], v[2][k]];
            let hk = mat3_mul_vec(h, vk);
            cols_u[k] = [hk[0] / sv, hk[1] / sv, hk[2] / sv];
            valid[k] = true;
        }
    }
    // Orthonormalize missing columns (coplanar / collinear cases)
    if !valid[0] {
        cols_u[0] = [1.0, 0.0, 0.0];
    } else {
        let l = norm3(cols_u[0]).max(1e-12);
        cols_u[0] = [cols_u[0][0] / l, cols_u[0][1] / l, cols_u[0][2] / l];
    }
    if !valid[1] {
        let ref_v = if cols_u[0][0].abs() < 0.9 {
            [1.0, 0.0, 0.0]
        } else {
            [0.0, 1.0, 0.0]
        };
        let orth = cross3(cols_u[0], ref_v);
        let l = norm3(orth).max(1e-12);
        cols_u[1] = [orth[0] / l, orth[1] / l, orth[2] / l];
    } else {
        // Gram-Schmidt against col 0
        let d = dot3(cols_u[0], cols_u[1]);
        let orth = [
            cols_u[1][0] - d * cols_u[0][0],
            cols_u[1][1] - d * cols_u[0][1],
            cols_u[1][2] - d * cols_u[0][2],
        ];
        let l = norm3(orth).max(1e-12);
        cols_u[1] = [orth[0] / l, orth[1] / l, orth[2] / l];
    }
    let c2 = cross3(cols_u[0], cols_u[1]);
    cols_u[2] = if desired_det_sign < 0.0 {
        [-c2[0], -c2[1], -c2[2]]
    } else {
        c2
    };
    let u = [
        [cols_u[0][0], cols_u[1][0], cols_u[2][0]],
        [cols_u[0][1], cols_u[1][1], cols_u[2][1]],
        [cols_u[0][2], cols_u[1][2], cols_u[2][2]],
    ];
    let mut vt = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            vt[r][c] = v[c][r];
        }
    }
    let mut r_mat = mat3_mul(&u, &vt);
    if (desired_det_sign < 0.0 && mat3_det(&r_mat) > 0.0)
        || (desired_det_sign >= 0.0 && mat3_det(&r_mat) < 0.0)
    {
        for row in &mut cols_u[2] {
            *row = -*row;
        }
        let u2 = [
            [cols_u[0][0], cols_u[1][0], cols_u[2][0]],
            [cols_u[0][1], cols_u[1][1], cols_u[2][1]],
            [cols_u[0][2], cols_u[1][2], cols_u[2][2]],
        ];
        r_mat = mat3_mul(&u2, &vt);
    }
    r_mat
}

/// Converts a proper 3x3 rotation matrix (`det = +1`) to a unit quaternion `[x, y, z, w]`.
fn mat3_to_quat(m: &[[f64; 3]; 3]) -> [f32; 4] {
    let trace = m[0][0] + m[1][1] + m[2][2];
    let (x, y, z, w) = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        (
            (m[2][1] - m[1][2]) / s,
            (m[0][2] - m[2][0]) / s,
            (m[1][0] - m[0][1]) / s,
            0.25 * s,
        )
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt() * 2.0;
        (
            0.25 * s,
            (m[0][1] + m[1][0]) / s,
            (m[0][2] + m[2][0]) / s,
            (m[2][1] - m[1][2]) / s,
        )
    } else if m[1][1] > m[2][2] {
        let s = (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt() * 2.0;
        (
            (m[0][1] + m[1][0]) / s,
            0.25 * s,
            (m[1][2] + m[2][1]) / s,
            (m[0][2] - m[2][0]) / s,
        )
    } else {
        let s = (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt() * 2.0;
        (
            (m[0][2] + m[2][0]) / s,
            (m[1][2] + m[2][1]) / s,
            0.25 * s,
            (m[1][0] - m[0][1]) / s,
        )
    };
    let len = (x * x + y * y + z * z + w * w).sqrt().max(1e-12);
    [(x / len) as f32, (y / len) as f32, (z / len) as f32, (w / len) as f32]
}

fn decompose_ortho_scale_to_trs(
    r: &[[f64; 3]; 3],
    s: f64,
    t: [f64; 3],
    mirrored: bool,
) -> GpuInstanceTrs {
    if mirrored {
        // R_proper = R * diag(-1, 1, 1) so R_proper * diag(-s, s, s) == s * R exactly.
        let r_proper = [
            [-r[0][0], r[0][1], r[0][2]],
            [-r[1][0], r[1][1], r[1][2]],
            [-r[2][0], r[2][1], r[2][2]],
        ];
        GpuInstanceTrs {
            translation: [t[0] as f32, t[1] as f32, t[2] as f32],
            rotation: mat3_to_quat(&r_proper),
            scale: [-(s as f32), s as f32, s as f32],
        }
    } else {
        GpuInstanceTrs {
            translation: [t[0] as f32, t[1] as f32, t[2] as f32],
            rotation: mat3_to_quat(r),
            scale: [s as f32, s as f32, s as f32],
        }
    }
}

struct Dsu {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }
    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }
    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        if self.rank[ra] < self.rank[rb] {
            self.parent[ra] = rb;
        } else if self.rank[ra] > self.rank[rb] {
            self.parent[rb] = ra;
        } else {
            self.parent[rb] = ra;
            self.rank[ra] += 1;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SpaceScope {
    /// Single-node eligible meshes transformed into world space (cross-mesh dedup).
    World,
    /// Multi-node shared mesh extracted in local space under that mesh index.
    LocalMesh(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BucketKey {
    scope: SpaceScope,
    material_index: Option<usize>,
    vert_count: usize,
    tri_count: usize,
    attr_mask: u8,
}

struct ExtractedComp {
    scope: SpaceScope,
    source_mesh_idx: usize,
    material_index: Option<usize>,
    /// Original triangle indices in `source_mesh_idx`.
    src_tris: Vec<usize>,
    first_tri_idx: usize,
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    uvs_1: Vec<[f32; 2]>,
    tangents: Vec<[f32; 4]>,
    colors: Vec<[f32; 4]>,
    local_indices: Vec<u32>,
    /// Same indices with triangle winding reversed `(a, c, b)` for fast reflection matching.
    local_indices_rev: Vec<u32>,
    attr_mask: u8,
    centroid: [f64; 3],
    rms_radius: f64,
    /// Normalized covariance eigenvalues descending (sum = 1).
    eigvals: [f64; 3],
    /// Principal axes (columns).
    eigvecs: [[f64; 3]; 3],
    /// Quantiles of sorted normalized vertex distances to centroid (`d_i / rms_radius`).
    sorted_r_quantiles: [f64; NUM_DIST_QUANTILES],
    /// Dual half-bin-shifted rigid+uniform-scale invariant hash keys.
    sig_a: [i32; 2 + NUM_DIST_QUANTILES],
    sig_b: [i32; 2 + NUM_DIST_QUANTILES],
    /// Scale multiplier to convert component positions to physical mm.
    mm_scale: f64,
}

fn extract_components_from_mesh(
    mesh: &StageMesh,
    mesh_idx: usize,
    scope: SpaceScope,
    world_mat: Option<&[f32; 16]>,
    mm_scale_override: f64,
    cancel: &CancelToken,
) -> Result<Vec<ExtractedComp>, OptError> {
    let v_len = mesh.positions.len();
    let t_count = mesh.tri_count();
    if v_len == 0 || t_count < MIN_COMP_TRIS {
        return Ok(Vec::new());
    }

    let flip_world_winding = world_mat.is_some_and(|m| normal_matrix_det(m).0 < 0.0);
    let nrm_mat = world_mat.map(|m| normal_matrix_det(m).1);

    let xform_pos: Vec<[f32; 3]> = match world_mat {
        Some(m) => mesh.positions.iter().map(|&p| transform_point(m, p)).collect(),
        None => mesh.positions.clone(),
    };

    // Position weld at ~0.01 mm in world space to connect across UV/normal seams
    let weld_eps = (0.01 / mm_scale_override.max(1e-6)).max(1e-6);
    let inv_eps = 1.0 / weld_eps;
    let mut pos_id: HashMap<(i64, i64, i64), usize> = HashMap::with_capacity(v_len);
    let mut dsu = Dsu::new(t_count);
    let mut first_tri_for_pos: HashMap<usize, usize> = HashMap::with_capacity(v_len);

    for (ti, &[i0u, i1u, i2u]) in mesh.indices.as_chunks::<3>().0.iter().enumerate() {
        for &iu in &[i0u, i1u, i2u] {
            let vi = iu as usize;
            if vi >= v_len {
                continue;
            }
            let p = xform_pos[vi];
            if !p[0].is_finite() || !p[1].is_finite() || !p[2].is_finite() {
                continue;
            }
            let key = (
                (p[0] as f64 * inv_eps).round() as i64,
                (p[1] as f64 * inv_eps).round() as i64,
                (p[2] as f64 * inv_eps).round() as i64,
            );
            let next_id = pos_id.len();
            let pid = *pos_id.entry(key).or_insert(next_id);
            if let Some(&prev_ti) = first_tri_for_pos.get(&pid) {
                dsu.union(prev_ti, ti);
            } else {
                first_tri_for_pos.insert(pid, ti);
            }
        }
    }

    let mut comps_tris: HashMap<usize, Vec<usize>> = HashMap::new();
    for ti in 0..t_count {
        let root = dsu.find(ti);
        comps_tris.entry(root).or_default().push(ti);
    }

    let has_nrm = mesh.normals.len() == v_len;
    let has_uv = mesh.uvs.len() == v_len;
    let has_uv1 = mesh.uvs_1.len() == v_len;
    let has_tan = mesh.tangents.len() == v_len;
    let has_col = mesh.colors.len() == v_len;
    let attr_mask = (u8::from(has_nrm))
        | (u8::from(has_uv) << 1)
        | (u8::from(has_uv1) << 2)
        | (u8::from(has_tan) << 3)
        | (u8::from(has_col) << 4);

    // Sort groups by first triangle index for deterministic ordering
    let mut comp_lists: Vec<Vec<usize>> = comps_tris
        .into_values()
        .filter(|tris| tris.len() >= MIN_COMP_TRIS && tris.len() <= MAX_COMP_TRIS)
        .collect();
    comp_lists.sort_by_key(|v| v[0]);

    let mut out = Vec::with_capacity(comp_lists.len());
    for (ci, src_tris) in comp_lists.into_iter().enumerate() {
        if (ci & 1023) == 0 {
            cancel.check()?;
        }
        let mut remap: HashMap<u32, u32> = HashMap::with_capacity(src_tris.len() * 2);
        let mut positions = Vec::with_capacity(src_tris.len() * 2);
        let mut normals = if has_nrm { Vec::with_capacity(src_tris.len() * 2) } else { Vec::new() };
        let mut uvs = if has_uv { Vec::with_capacity(src_tris.len() * 2) } else { Vec::new() };
        let mut uvs_1 = if has_uv1 { Vec::with_capacity(src_tris.len() * 2) } else { Vec::new() };
        let mut tangents = if has_tan { Vec::with_capacity(src_tris.len() * 2) } else { Vec::new() };
        let mut colors = if has_col { Vec::with_capacity(src_tris.len() * 2) } else { Vec::new() };
        let mut local_indices = Vec::with_capacity(src_tris.len() * 3);
        let mut local_indices_rev = Vec::with_capacity(src_tris.len() * 3);

        let mut bad = false;
        for &ti in &src_tris {
            let b = ti * 3;
            let (i0, i1, i2) = if flip_world_winding {
                (mesh.indices[b], mesh.indices[b + 2], mesh.indices[b + 1])
            } else {
                (mesh.indices[b], mesh.indices[b + 1], mesh.indices[b + 2])
            };
            let mut tri_local = [0u32; 3];
            for (k, orig_v) in [i0, i1, i2].into_iter().enumerate() {
                let vi = orig_v as usize;
                if vi >= v_len {
                    bad = true;
                    break;
                }
                let lv = *remap.entry(orig_v).or_insert_with(|| {
                    let id = positions.len() as u32;
                    positions.push(xform_pos[vi]);
                    if has_nrm {
                        let n = mesh.normals[vi];
                        normals.push(match &nrm_mat {
                            Some(nm) => transform_normal_f32(nm, n),
                            None => n,
                        });
                    }
                    if has_uv {
                        uvs.push(mesh.uvs[vi]);
                    }
                    if has_uv1 {
                        uvs_1.push(mesh.uvs_1[vi]);
                    }
                    if has_tan {
                        let t = mesh.tangents[vi];
                        tangents.push(match world_mat {
                            Some(m) => transform_tangent_f32(m, t, flip_world_winding),
                            None => t,
                        });
                    }
                    if has_col {
                        colors.push(mesh.colors[vi]);
                    }
                    id
                });
                tri_local[k] = lv;
            }
            if bad {
                break;
            }
            local_indices.extend_from_slice(&tri_local);
            local_indices_rev.extend_from_slice(&[tri_local[0], tri_local[2], tri_local[1]]);
        }
        if bad || positions.len() < 3 {
            continue;
        }

        // Centroid, RMS radius, and covariance eigenvalues
        let vn = positions.len() as f64;
        let mut cx = 0.0f64;
        let mut cy = 0.0f64;
        let mut cz = 0.0f64;
        for p in &positions {
            cx += p[0] as f64;
            cy += p[1] as f64;
            cz += p[2] as f64;
        }
        let centroid = [cx / vn, cy / vn, cz / vn];
        let mut cov = [[0.0f64; 3]; 3];
        let mut r2_sum = 0.0f64;
        for p in &positions {
            let d = [
                p[0] as f64 - centroid[0],
                p[1] as f64 - centroid[1],
                p[2] as f64 - centroid[2],
            ];
            r2_sum += dot3(d, d);
            for r in 0..3 {
                for c in 0..3 {
                    cov[r][c] += d[r] * d[c];
                }
            }
        }
        let rms_radius = (r2_sum / vn).sqrt();
        if !rms_radius.is_finite() || rms_radius * mm_scale_override <= 0.1 {
            continue;
        }
        let (mut evals, eigvecs) = sym3_eigen(cov);
        let trace = (evals[0] + evals[1] + evals[2]).max(1e-18);
        for e in &mut evals {
            *e = (*e / trace).max(0.0);
        }

        let mut sorted_r = Vec::with_capacity(positions.len());
        let inv_rms = 1.0 / rms_radius;
        for p in &positions {
            let dx = p[0] as f64 - centroid[0];
            let dy = p[1] as f64 - centroid[1];
            let dz = p[2] as f64 - centroid[2];
            sorted_r.push((dx * dx + dy * dy + dz * dz).sqrt() * inv_rms);
        }
        sorted_r.sort_by(|a, b| a.total_cmp(b));
        let mut sorted_r_quantiles = [0.0f64; NUM_DIST_QUANTILES];
        let last_idx = sorted_r.len().saturating_sub(1);
        for (k, slot) in sorted_r_quantiles.iter_mut().enumerate() {
            let qi = k * last_idx / (NUM_DIST_QUANTILES - 1);
            *slot = sorted_r[qi];
        }
        let mut sig_a = [0i32; 2 + NUM_DIST_QUANTILES];
        let mut sig_b = [0i32; 2 + NUM_DIST_QUANTILES];
        let mut raw_sig = [0.0f64; 2 + NUM_DIST_QUANTILES];
        raw_sig[0] = evals[0];
        raw_sig[1] = evals[1];
        raw_sig[2..].copy_from_slice(&sorted_r_quantiles);
        for k in 0..raw_sig.len() {
            let v = raw_sig[k] * SIG_QUANT_SCALE;
            sig_a[k] = v.clamp(-1.0e9, 1.0e9).round() as i32;
            sig_b[k] = (v + 0.5).clamp(-1.0e9, 1.0e9).round() as i32;
        }

        out.push(ExtractedComp {
            scope,
            source_mesh_idx: mesh_idx,
            material_index: mesh.material_index,
            first_tri_idx: src_tris[0],
            src_tris,
            positions,
            normals,
            uvs,
            uvs_1,
            tangents,
            colors,
            local_indices,
            local_indices_rev,
            attr_mask,
            centroid,
            rms_radius,
            eigvals: evals,
            eigvecs,
            sorted_r_quantiles,
            sig_a,
            sig_b,
            mm_scale: mm_scale_override,
        });
    }
    Ok(out)
}

/// Verifies EVERY vertex (position <= 0.05 mm, normals, UVs, UV1, colors, tangents) for a
/// candidate transform `M = s * R, t` mapping `proto[i]` -> `cand[perm[i]]`.
fn verify_every_vertex(
    proto: &ExtractedComp,
    cand: &ExtractedComp,
    perm: &[usize],
    r: &[[f64; 3]; 3],
    s: f64,
    t: [f64; 3],
    mirrored: bool,
) -> Option<f64> {
    let vn = proto.positions.len();
    let has_nrm = (proto.attr_mask & 1) != 0;
    let has_uv = (proto.attr_mask & 2) != 0;
    let has_uv1 = (proto.attr_mask & 4) != 0;
    let has_tan = (proto.attr_mask & 8) != 0;
    let has_col = (proto.attr_mask & 16) != 0;
    let mm_scale = cand.mm_scale;
    let mut max_err_mm = 0.0f64;

    for (i, &j) in perm.iter().enumerate().take(vn) {
        let p = [
            proto.positions[i][0] as f64 - proto.centroid[0],
            proto.positions[i][1] as f64 - proto.centroid[1],
            proto.positions[i][2] as f64 - proto.centroid[2],
        ];
        let rp = mat3_mul_vec(r, p);
        let pred = [
            rp[0] * s + t[0],
            rp[1] * s + t[1],
            rp[2] * s + t[2],
        ];
        let cp = cand.positions[j];
        let dx = pred[0] - cp[0] as f64;
        let dy = pred[1] - cp[1] as f64;
        let dz = pred[2] - cp[2] as f64;
        let err_mm = (dx * dx + dy * dy + dz * dz).sqrt() * mm_scale;
        if !err_mm.is_finite() || err_mm > DEDUP_POS_TOL_MM {
            return None;
        }
        if err_mm > max_err_mm {
            max_err_mm = err_mm;
        }

        if has_nrm {
            let np = proto.normals[i];
            let rnp = mat3_mul_vec(r, [np[0] as f64, np[1] as f64, np[2] as f64]);
            let nc = cand.normals[j];
            let d = dot3(rnp, [nc[0] as f64, nc[1] as f64, nc[2] as f64]);
            if !d.is_finite() || d < DEDUP_NORMAL_MIN_DOT {
                return None;
            }
        }
        if has_uv {
            let a = proto.uvs[i];
            let b = cand.uvs[j];
            if (a[0] as f64 - b[0] as f64).abs() > DEDUP_UV_TOL
                || (a[1] as f64 - b[1] as f64).abs() > DEDUP_UV_TOL
            {
                return None;
            }
        }
        if has_uv1 {
            let a = proto.uvs_1[i];
            let b = cand.uvs_1[j];
            if (a[0] as f64 - b[0] as f64).abs() > DEDUP_UV_TOL
                || (a[1] as f64 - b[1] as f64).abs() > DEDUP_UV_TOL
            {
                return None;
            }
        }
        if has_col {
            let a = proto.colors[i];
            let b = cand.colors[j];
            for k in 0..4 {
                if (a[k] as f64 - b[k] as f64).abs() > DEDUP_COLOR_TOL {
                    return None;
                }
            }
        }
        if has_tan {
            let ta = proto.tangents[i];
            let tb = cand.tangents[j];
            let exp_w = if mirrored { -ta[3] } else { ta[3] };
            if (exp_w - tb[3]).abs() > 0.5 {
                return None;
            }
            let rta = mat3_mul_vec(r, [ta[0] as f64, ta[1] as f64, ta[2] as f64]);
            let d = dot3(rta, [tb[0] as f64, tb[1] as f64, tb[2] as f64]);
            if !d.is_finite() || d < DEDUP_TAN_MIN_DOT {
                return None;
            }
        }
    }
    Some(max_err_mm)
}

fn fit_identity_perm(
    proto: &ExtractedComp,
    cand: &ExtractedComp,
    mirrored: bool,
) -> Option<(GpuInstanceTrs, f64)> {
    let vn = proto.positions.len();
    let s = cand.rms_radius / proto.rms_radius;
    if !s.is_finite() || s <= 1e-5 {
        return None;
    }
    let mut h = [[0.0f64; 3]; 3];
    for i in 0..vn {
        let p = [
            proto.positions[i][0] as f64 - proto.centroid[0],
            proto.positions[i][1] as f64 - proto.centroid[1],
            proto.positions[i][2] as f64 - proto.centroid[2],
        ];
        let q = [
            cand.positions[i][0] as f64 - cand.centroid[0],
            cand.positions[i][1] as f64 - cand.centroid[1],
            cand.positions[i][2] as f64 - cand.centroid[2],
        ];
        for r in 0..3 {
            for c in 0..3 {
                h[r][c] += q[r] * p[c];
            }
        }
    }
    // Wait: kabsch expects H = sum (p * q^T) or (q * p^T)?
    // Check: minimizing sum |R p - q|^2 = max trace(R * sum p q^T) -> H = sum (q * p^T) gives R = U * V^T!
    let r = kabsch_orthogonal(&h, if mirrored { -1.0 } else { 1.0 });
    let perm: Vec<usize> = (0..vn).collect();
    let err_mm = verify_every_vertex(proto, cand, &perm, &r, s, cand.centroid, mirrored)?;
    let trs = decompose_ortho_scale_to_trs(&r, s, cand.centroid, mirrored);
    Some((trs, err_mm))
}

fn canonicalize_tri_key(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    // Preserve cyclic winding order while choosing minimum vertex index first
    if b <= a && b <= c {
        std::mem::swap(&mut a, &mut b);
        std::mem::swap(&mut b, &mut c);
    } else if c <= a && c <= b {
        std::mem::swap(&mut a, &mut c);
        std::mem::swap(&mut b, &mut c);
    }
    (a, b, c)
}

fn verify_topology_perm(
    proto_idx: &[u32],
    cand_idx: &[u32],
    perm: &[usize],
    mirrored: bool,
) -> bool {
    if proto_idx.len() != cand_idx.len() {
        return false;
    }
    let tc = proto_idx.len() / 3;
    let mut cand_set: HashSet<(u32, u32, u32)> = HashSet::with_capacity(tc);
    for tri in cand_idx.as_chunks::<3>().0 {
        cand_set.insert(canonicalize_tri_key(tri[0], tri[1], tri[2]));
    }
    for tri in proto_idx.as_chunks::<3>().0 {
        let a = perm[tri[0] as usize] as u32;
        let b = perm[tri[1] as usize] as u32;
        let c = perm[tri[2] as usize] as u32;
        let key = if mirrored {
            canonicalize_tri_key(a, c, b)
        } else {
            canonicalize_tri_key(a, b, c)
        };
        if !cand_set.contains(&key) {
            return false;
        }
    }
    true
}

fn try_match_general_pca(
    proto: &ExtractedComp,
    cand: &ExtractedComp,
) -> Option<(GpuInstanceTrs, bool, f64)> {
    let vn = proto.positions.len();
    if vn > 1_024 {
        return None;
    }
    let s = cand.rms_radius / proto.rms_radius;
    if !s.is_finite() || s <= 1e-5 {
        return None;
    }
    let tol_sq_local = ((DEDUP_POS_TOL_MM / cand.mm_scale.max(1e-6)) * 3.0).powi(2);
    let mut p_trans = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            p_trans[r][c] = proto.eigvecs[c][r];
        }
    }

    // Try all 8 sign flips of principal axes (4 proper det=+1, 4 improper det=-1)
    for &sx in &[1.0f64, -1.0] {
        for &sy in &[1.0f64, -1.0] {
            for &sz in &[1.0f64, -1.0] {
                let diag = [[sx, 0.0, 0.0], [0.0, sy, 0.0], [0.0, 0.0, sz]];
                let r_init = mat3_mul(&mat3_mul(&cand.eigvecs, &diag), &p_trans);
                let mirrored = mat3_det(&r_init) < 0.0;

                // Nearest-neighbor bijective permutation from transformed proto to cand
                let mut used = vec![false; vn];
                let mut perm = vec![0usize; vn];
                let mut ok = true;
                for i in 0..vn {
                    let p = [
                        proto.positions[i][0] as f64 - proto.centroid[0],
                        proto.positions[i][1] as f64 - proto.centroid[1],
                        proto.positions[i][2] as f64 - proto.centroid[2],
                    ];
                    let rp = mat3_mul_vec(&r_init, p);
                    let pred = [rp[0] * s + cand.centroid[0], rp[1] * s + cand.centroid[1], rp[2] * s + cand.centroid[2]];
                    let mut best_j = usize::MAX;
                    let mut best_d2 = tol_sq_local;
                    for j in 0..vn {
                        if used[j] {
                            continue;
                        }
                        let cp = cand.positions[j];
                        let dx = pred[0] - cp[0] as f64;
                        let dy = pred[1] - cp[1] as f64;
                        let dz = pred[2] - cp[2] as f64;
                        let d2 = dx * dx + dy * dy + dz * dz;
                        if d2 < best_d2 {
                            best_d2 = d2;
                            best_j = j;
                        }
                    }
                    if best_j == usize::MAX {
                        ok = false;
                        break;
                    }
                    used[best_j] = true;
                    perm[i] = best_j;
                }
                if !ok {
                    continue;
                }
                if !verify_topology_perm(&proto.local_indices, &cand.local_indices, &perm, mirrored) {
                    continue;
                }
                let mut h = [[0.0f64; 3]; 3];
                for i in 0..vn {
                    let p = [
                        proto.positions[i][0] as f64 - proto.centroid[0],
                        proto.positions[i][1] as f64 - proto.centroid[1],
                        proto.positions[i][2] as f64 - proto.centroid[2],
                    ];
                    let j = perm[i];
                    let q = [
                        cand.positions[j][0] as f64 - cand.centroid[0],
                        cand.positions[j][1] as f64 - cand.centroid[1],
                        cand.positions[j][2] as f64 - cand.centroid[2],
                    ];
                    for r in 0..3 {
                        for c in 0..3 {
                            h[r][c] += q[r] * p[c];
                        }
                    }
                }
                let r = kabsch_orthogonal(&h, if mirrored { -1.0 } else { 1.0 });
                if let Some(err_mm) =
                    verify_every_vertex(proto, cand, &perm, &r, s, cand.centroid, mirrored)
                {
                    let trs = decompose_ortho_scale_to_trs(&r, s, cand.centroid, mirrored);
                    return Some((trs, mirrored, err_mm));
                }
            }
        }
    }
    None
}

fn try_match_component(
    proto: &ExtractedComp,
    cand: &ExtractedComp,
) -> Option<(GpuInstanceTrs, bool, f64)> {
    if (proto.eigvals[0] - cand.eigvals[0]).abs() > EIGVAL_PREFILTER_TOL
        || (proto.eigvals[1] - cand.eigvals[1]).abs() > EIGVAL_PREFILTER_TOL
        || (proto.eigvals[2] - cand.eigvals[2]).abs() > EIGVAL_PREFILTER_TOL
    {
        return None;
    }
    let r_tol = (DEDUP_POS_TOL_MM / (cand.rms_radius * cand.mm_scale).max(1e-6)) * 2.5 + 1e-4;
    for k in 0..NUM_DIST_QUANTILES {
        if (proto.sorted_r_quantiles[k] - cand.sorted_r_quantiles[k]).abs() > r_tol {
            return None;
        }
    }

    // Fast path 1: identical vertex & triangle order (proper rotation + uniform scale)
    if proto.local_indices == cand.local_indices {
        if let Some((trs, err)) = fit_identity_perm(proto, cand, false) {
            return Some((trs, false, err));
        }
    }
    // Fast path 2: reversed winding index order (reflection + uniform scale)
    if proto.local_indices_rev == cand.local_indices {
        if let Some((trs, err)) = fit_identity_perm(proto, cand, true) {
            return Some((trs, true, err));
        }
    }
    // General path: PCA frame alignment + bijective vertex match + topology check
    try_match_general_pca(proto, cand)
}

fn raw_mesh_bytes(vert_count: usize, tri_count: usize) -> usize {
    vert_count * 32 + tri_count * 6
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

#[derive(Clone)]
struct NodeRefInfo {
    node_idx: usize,
    world: [f32; 16],
    animated: bool,
    has_gpu_inst: bool,
}

/// Deduplicates identical baked sub-parts inside static eligible meshes into
/// `EXT_mesh_gpu_instancing` nodes before simplification (`WorldError` + `preserve_instances` only).
/// Byte-deterministic across thread counts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn deduplicate_baked_subparts(
    scene: &mut StageScene,
    locked_set: &HashSet<usize>,
    animated_flags: &[bool],
    meters_per_unit: f32,
    min_instances: usize,
    cancel: &CancelToken,
) -> Result<DedupSummary, OptError> {
    cancel.check()?;
    let min_inst = min_instances.max(3);
    if scene.nodes.is_empty() || scene.meshes.is_empty() {
        return Ok(DedupSummary::default());
    }

    // Walk scene graph to find node refs, existing GPU instances, and non-affine nodes.
    let mut mesh_refs: Vec<Vec<NodeRefInfo>> = vec![Vec::new(); scene.meshes.len()];
    let mut existing_instances = 0usize;
    let mut existing_draw_calls = 0usize;
    let mut visited = HashSet::new();

    fn walk(
        scene: &StageScene,
        idx: usize,
        parent_mat: &[f32; 16],
        parent_anim: bool,
        visited: &mut HashSet<usize>,
        mesh_refs: &mut [Vec<NodeRefInfo>],
        existing_instances: &mut usize,
        existing_draw_calls: &mut usize,
    ) {
        if idx >= scene.nodes.len() || !visited.insert(idx) {
            return;
        }
        let nd = &scene.nodes[idx];
        let world = mul_mat4(parent_mat, &nd.matrix);
        let anim = parent_anim || nd.is_animated;
        if let Some(mi) = nd.mesh_index {
            if mi < mesh_refs.len() {
                let has_gpu_inst = !nd.gpu_instances.is_empty();
                if has_gpu_inst {
                    *existing_instances += nd.gpu_instances.len();
                    *existing_draw_calls += 1;
                } else {
                    *existing_draw_calls += 1;
                }
                mesh_refs[mi].push(NodeRefInfo {
                    node_idx: idx,
                    world,
                    animated: anim,
                    has_gpu_inst,
                });
            }
        }
        for &ch in &nd.children {
            walk(
                scene,
                ch,
                &world,
                anim,
                visited,
                mesh_refs,
                existing_instances,
                existing_draw_calls,
            );
        }
        visited.remove(&idx);
    }

    let roots = resolve_roots(scene);
    for &r in &roots {
        walk(
            scene,
            r,
            &IDENTITY_MAT4,
            false,
            &mut visited,
            &mut mesh_refs,
            &mut existing_instances,
            &mut existing_draw_calls,
        );
    }

    // Build eligible extraction tasks (deterministic order by mesh index)
    let mpu = if meters_per_unit.is_finite() && meters_per_unit > 0.0 {
        meters_per_unit as f64
    } else {
        1.0
    };
    let tasks: Vec<(usize, SpaceScope, Option<[f32; 16]>, f64)> = scene
        .meshes
        .iter()
        .enumerate()
        .filter_map(|(mi, mesh)| {
            if locked_set.contains(&mi)
                || animated_flags.get(mi).copied().unwrap_or(false)
                || mesh.has_skin_or_morph
                || mesh.tri_count() < MIN_COMP_TRIS * min_inst
            {
                return None;
            }
            let refs = &mesh_refs[mi];
            if refs.is_empty()
                || refs.iter().any(|r| r.animated || r.has_gpu_inst || !is_affine_mat4(&r.world))
            {
                return None;
            }
            if refs.len() == 1 && is_uniform_scale_mat4(&refs[0].world) {
                Some((mi, SpaceScope::World, Some(refs[0].world), mpu * 1000.0))
            } else {
                let max_sc = refs
                    .iter()
                    .map(|r| mat3_max_scale(&r.world))
                    .fold(1.0f64, f64::max);
                Some((mi, SpaceScope::LocalMesh(mi), None, mpu * max_sc * 1000.0))
            }
        })
        .collect();

    if tasks.is_empty() {
        return Ok(DedupSummary::default());
    }

    // Extract connected components in parallel; results remain ordered by `tasks` order.
    let extracted_per_mesh: Result<Vec<Vec<ExtractedComp>>, OptError> = tasks
        .par_iter()
        .map(|&(mi, scope, ref world_opt, mm_scale)| {
            cancel.check()?;
            extract_components_from_mesh(
                &scene.meshes[mi],
                mi,
                scope,
                world_opt.as_ref(),
                mm_scale,
                cancel,
            )
        })
        .collect();
    let extracted_per_mesh = extracted_per_mesh?;

    // Bucket components deterministically by (scope, material, vert_count, tri_count, attr_mask)
    let mut comps: Vec<ExtractedComp> = Vec::new();
    let mut buckets: HashMap<BucketKey, Vec<usize>> = HashMap::new();
    for list in extracted_per_mesh {
        for c in list {
            let key = BucketKey {
                scope: c.scope,
                material_index: c.material_index,
                vert_count: c.positions.len(),
                tri_count: c.src_tris.len(),
                attr_mask: c.attr_mask,
            };
            let idx = comps.len();
            buckets.entry(key).or_default().push(idx);
            comps.push(c);
        }
    }

    // Match within each bucket (only buckets with >= min_inst components can yield a group).
    let mut candidate_buckets: Vec<(BucketKey, Vec<usize>)> = buckets
        .into_iter()
        .filter(|(_, ids)| ids.len() >= min_inst)
        .collect();
    candidate_buckets.sort_by_key(|(_, ids)| (comps[ids[0]].source_mesh_idx, comps[ids[0]].first_tri_idx));

    struct CandidateGroup {
        proto_comp_idx: usize,
        members: Vec<(usize, GpuInstanceTrs, bool, f64)>, // (comp_idx, trs, mirrored, err_mm)
        saved_tris: usize,
        first_mesh_idx: usize,
        first_tri_idx: usize,
    }

    let total_scene_tris: usize = scene.meshes.iter().map(StageMesh::tri_count).sum();
    let min_saved_tris = if total_scene_tris > 100_000 {
        1_000
    } else {
        MIN_SAVED_TRIS
    };
    type GroupMember = (usize, GpuInstanceTrs, bool, f64);
    let groups_per_bucket: Result<Vec<Vec<CandidateGroup>>, OptError> = candidate_buckets
        .par_iter()
        .map(|(_, ids)| {
            cancel.check()?;
            let mut local_groups: Vec<(usize, Vec<GroupMember>)> = Vec::new();
            let mut grid_a: HashMap<[i32; 2 + NUM_DIST_QUANTILES], Vec<usize>> = HashMap::new();
            let mut grid_b: HashMap<[i32; 2 + NUM_DIST_QUANTILES], Vec<usize>> = HashMap::new();

            for (step, &cid) in ids.iter().enumerate() {
                if (step & 63) == 0 {
                    cancel.check()?;
                }
                let cand = &comps[cid];
                let mut matched = false;
                let mut tried = [usize::MAX; MAX_PROBES_PER_COMP];
                let mut tried_len = 0usize;

                'probe: for bin in [grid_a.get(&cand.sig_a), grid_b.get(&cand.sig_b)] {
                    let Some(list) = bin else {
                        continue;
                    };
                    for &gi in list {
                        if tried[..tried_len].contains(&gi) {
                            continue;
                        }
                        if tried_len >= MAX_PROBES_PER_COMP {
                            break 'probe;
                        }
                        tried[tried_len] = gi;
                        tried_len += 1;
                        let proto_id = local_groups[gi].0;
                        if let Some((trs, mirrored, err_mm)) =
                            try_match_component(&comps[proto_id], cand)
                        {
                            local_groups[gi].1.push((cid, trs, mirrored, err_mm));
                            matched = true;
                            break 'probe;
                        }
                    }
                }
                if !matched {
                    let id_trs = GpuInstanceTrs {
                        translation: [
                            cand.centroid[0] as f32,
                            cand.centroid[1] as f32,
                            cand.centroid[2] as f32,
                        ],
                        rotation: [0.0, 0.0, 0.0, 1.0],
                        scale: [1.0, 1.0, 1.0],
                    };
                    let gi = local_groups.len();
                    local_groups.push((cid, vec![(cid, id_trs, false, 0.0)]));
                    let ba = grid_a.entry(cand.sig_a).or_default();
                    if ba.len() < MAX_PROTOS_PER_BIN {
                        ba.push(gi);
                    }
                    let bb = grid_b.entry(cand.sig_b).or_default();
                    if bb.len() < MAX_PROTOS_PER_BIN {
                        bb.push(gi);
                    }
                }
            }

            let mut out = Vec::new();
            for (proto_id, members) in local_groups {
                let k = members.len();
                if k < min_inst {
                    continue;
                }
                let p = &comps[proto_id];
                let tp = p.src_tris.len();
                let vp = p.positions.len();
                let saved_tris = (k - 1) * tp;
                if saved_tris < min_saved_tris {
                    continue;
                }
                let baked_bytes = k.saturating_mul(raw_mesh_bytes(vp, tp));
                let inst_bytes = raw_mesh_bytes(vp, tp).saturating_add(k.saturating_mul(40));
                if inst_bytes >= baked_bytes {
                    continue;
                }
                out.push(CandidateGroup {
                    proto_comp_idx: proto_id,
                    members,
                    saved_tris,
                    first_mesh_idx: p.source_mesh_idx,
                    first_tri_idx: p.first_tri_idx,
                });
            }
            Ok(out)
        })
        .collect();

    let mut all_groups: Vec<CandidateGroup> = Vec::new();
    for g in groups_per_bucket? {
        all_groups.extend(g);
    }
    if all_groups.is_empty() {
        return Ok(DedupSummary::default());
    }

    // Deterministic priority order: biggest triangle savings first, then mesh/tri index.
    all_groups.sort_by_key(|g| {
        (
            std::cmp::Reverse(g.saved_tris),
            g.first_mesh_idx,
            g.first_tri_idx,
        )
    });

    // Apply Web limits greedily.
    let mut used_instances = existing_instances;
    let mut used_draws = existing_draw_calls;
    let mut summary = DedupSummary::default();
    let mut removed_tris: Vec<Vec<bool>> = scene
        .meshes
        .iter()
        .map(|m| vec![false; m.tri_count()])
        .collect();

    let mut new_proto_meshes: Vec<(StageMesh, Vec<GpuInstanceTrs>, SpaceScope, usize, f32)> = Vec::new();
    for group in all_groups {
        let p = &comps[group.proto_comp_idx];
        let mut pos_inst = Vec::new();
        let mut neg_inst = Vec::new();
        let mut group_max_err = 0.0f64;
        for &(_, trs, mirrored, err_mm) in &group.members {
            if err_mm > group_max_err {
                group_max_err = err_mm;
            }
            if mirrored {
                neg_inst.push(trs);
            } else {
                pos_inst.push(trs);
            }
        }
        let added_inst = match p.scope {
            SpaceScope::World => pos_inst.len() + neg_inst.len(),
            SpaceScope::LocalMesh(mi) => (pos_inst.len() + neg_inst.len()) * mesh_refs[mi].len(),
        };
        let added_draws = match p.scope {
            SpaceScope::World => usize::from(!pos_inst.is_empty()) + usize::from(!neg_inst.is_empty()),
            SpaceScope::LocalMesh(mi) => {
                (usize::from(!pos_inst.is_empty()) + usize::from(!neg_inst.is_empty()))
                    * mesh_refs[mi].len()
            }
        };
        let next_inst = used_instances.saturating_add(added_inst);
        let next_vram = (next_inst as u64).saturating_mul(64);
        if next_inst > WEB_STAGE_MAX_INSTANCES
            || next_vram > WEB_STAGE_MAX_INSTANCE_VRAM_BYTES
            || used_draws.saturating_add(added_draws) > WEB_STAGE_MAX_MESHES
        {
            continue;
        }
        used_instances = next_inst;
        used_draws = used_draws.saturating_add(added_draws);

        // Center prototype vertices at origin so translations sit accurately at each instance centroid.
        let centered_pos: Vec<[f32; 3]> = p
            .positions
            .iter()
            .map(|&v| {
                [
                    (v[0] as f64 - p.centroid[0]) as f32,
                    (v[1] as f64 - p.centroid[1]) as f32,
                    (v[2] as f64 - p.centroid[2]) as f32,
                ]
            })
            .collect();
        let src_name = scene.meshes[p.source_mesh_idx].name.clone();
        let proto_id = summary.groups_created;
        let proto_mesh = StageMesh {
            id: 0,
            name: format!("Inst_{src_name}_g{proto_id}"),
            positions: centered_pos,
            normals: p.normals.clone(),
            uvs: p.uvs.clone(),
            uvs_1: p.uvs_1.clone(),
            tangents: p.tangents.clone(),
            colors: p.colors.clone(),
            indices: p.local_indices.clone(),
            material_index: p.material_index,
            has_skin_or_morph: false,
        };
        let mut combined_inst = Vec::with_capacity(pos_inst.len() + neg_inst.len());
        combined_inst.extend(pos_inst);
        combined_inst.extend(neg_inst);
        new_proto_meshes.push((
            proto_mesh,
            combined_inst,
            p.scope,
            p.source_mesh_idx,
            group_max_err as f32,
        ));

        for &(cid, _, _, _) in &group.members {
            let mc = &comps[cid];
            let mask = &mut removed_tris[mc.source_mesh_idx];
            for &ti in &mc.src_tris {
                if ti < mask.len() {
                    mask[ti] = true;
                }
            }
        }
        summary.groups_created += 1;
        summary.instances_created += added_inst;
        summary.tris_deduped += group.saved_tris;
        if (group_max_err as f32) > summary.max_match_err_mm {
            summary.max_match_err_mm = group_max_err as f32;
        }
    }

    if new_proto_meshes.is_empty() {
        return Ok(DedupSummary::default());
    }

    // Compact remaining triangles in modified source meshes (drop meshes that became completely empty).
    let mut empty_meshes: HashSet<usize> = HashSet::new();
    for (mi, mask) in removed_tris.iter().enumerate() {
        if !mask.iter().any(|&r| r) {
            continue;
        }
        let m = &mut scene.meshes[mi];
        let v_len = m.positions.len();
        let has_nrm = m.normals.len() == v_len;
        let has_uv = m.uvs.len() == v_len;
        let has_uv1 = m.uvs_1.len() == v_len;
        let has_tan = m.tangents.len() == v_len;
        let has_col = m.colors.len() == v_len;
        let mut remap: Vec<u32> = vec![u32::MAX; v_len];
        let mut next_pos = Vec::new();
        let mut next_nrm = Vec::new();
        let mut next_uv = Vec::new();
        let mut next_uv1 = Vec::new();
        let mut next_tan = Vec::new();
        let mut next_col = Vec::new();
        let mut next_idx = Vec::new();
        for (ti, &rem) in mask.iter().enumerate() {
            if rem {
                continue;
            }
            let b = ti * 3;
            if (m.indices[b] as usize) >= v_len
                || (m.indices[b + 1] as usize) >= v_len
                || (m.indices[b + 2] as usize) >= v_len
            {
                continue;
            }
            for k in 0..3 {
                let ov = m.indices[b + k];
                let oi = ov as usize;
                let mut nv = remap[oi];
                if nv == u32::MAX {
                    nv = next_pos.len() as u32;
                    remap[oi] = nv;
                    next_pos.push(m.positions[oi]);
                    if has_nrm {
                        next_nrm.push(m.normals[oi]);
                    }
                    if has_uv {
                        next_uv.push(m.uvs[oi]);
                    }
                    if has_uv1 {
                        next_uv1.push(m.uvs_1[oi]);
                    }
                    if has_tan {
                        next_tan.push(m.tangents[oi]);
                    }
                    if has_col {
                        next_col.push(m.colors[oi]);
                    }
                }
                next_idx.push(nv);
            }
        }
        if next_idx.is_empty() {
            empty_meshes.insert(mi);
            m.positions.clear();
            m.normals.clear();
            m.uvs.clear();
            m.uvs_1.clear();
            m.tangents.clear();
            m.colors.clear();
            m.indices.clear();
        } else {
            m.positions = next_pos;
            m.normals = next_nrm;
            m.uvs = next_uv;
            m.uvs_1 = next_uv1;
            m.tangents = next_tan;
            m.colors = next_col;
            m.indices = next_idx;
        }
    }

    // Clear mesh_index on nodes referencing completely emptied meshes.
    for nd in &mut scene.nodes {
        if let Some(mi) = nd.mesh_index {
            if empty_meshes.contains(&mi) {
                nd.mesh_index = None;
            }
        }
    }

    // Append prototype meshes and EXT_mesh_gpu_instancing nodes.
    // Split positive-det and negative-det instances into separate nodes so each node has uniform
    // winding parity (matching LumiStage Web Importer.gltf & inspectImportPrecheck 1:1).
    let mut proto_nodes_to_add: Vec<(usize, Vec<GpuInstanceTrs>, String, SpaceScope)> = Vec::new();
    for (mut proto_mesh, instances, scope, _src_mi, err_mm) in new_proto_meshes {
        let new_mi = scene.meshes.len();
        proto_mesh.id = new_mi;
        let base_name = proto_mesh.name.clone();
        scene.meshes.push(proto_mesh);
        summary.prototype_err_mm.insert(new_mi, err_mm);

        let (pos_inst, neg_inst): (Vec<_>, Vec<_>) = instances
            .into_iter()
            .partition(|inst| (inst.scale[0] * inst.scale[1] * inst.scale[2]) >= 0.0);
        if !pos_inst.is_empty() {
            proto_nodes_to_add.push((new_mi, pos_inst, base_name.clone(), scope));
        }
        if !neg_inst.is_empty() {
            proto_nodes_to_add.push((
                new_mi,
                neg_inst,
                format!("{base_name}_mirrored"),
                scope,
            ));
        }
    }

    if !proto_nodes_to_add.is_empty() && scene.root_nodes.is_empty() {
        scene.root_nodes = roots.clone();
    }
    for (new_mi, insts, node_name, scope) in proto_nodes_to_add {
        match scope {
            SpaceScope::World => {
                let new_ni = scene.nodes.len();
                scene.nodes.push(StageNode {
                    name: node_name,
                    matrix: IDENTITY_MAT4,
                    mesh_index: Some(new_mi),
                    children: Vec::new(),
                    is_animated: false,
                    gpu_instances: insts,
                });
                scene.root_nodes.push(new_ni);
            }
            SpaceScope::LocalMesh(src_mi) => {
                for r in &mesh_refs[src_mi] {
                    let new_ni = scene.nodes.len();
                    scene.nodes.push(StageNode {
                        name: node_name.clone(),
                        matrix: IDENTITY_MAT4,
                        mesh_index: Some(new_mi),
                        children: Vec::new(),
                        is_animated: false,
                        gpu_instances: insts.clone(),
                    });
                    scene.nodes[r.node_idx].children.push(new_ni);
                }
            }
        }
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{trs_to_mat4, StageMaterial};

    fn make_asymmetric_prism(offset: [f32; 3], rot_y: f32, scale: f32, mirror_x: bool, uv_shift: f32, color: [f32; 4]) -> StageMesh {
        // 6-vertex asymmetric 8-triangle prism so rotation/reflection is unambiguous
        let base_pts: [[f32; 3]; 6] = [
            [0.0, 0.0, 0.0],
            [0.30, 0.0, 0.0],
            [0.05, 0.0, 0.18],
            [0.02, 0.45, 0.01],
            [0.22, 0.35, 0.03],
            [0.04, 0.28, 0.14],
        ];
        let tris: [u32; 24] = [
            0, 2, 1, 3, 4, 5,
            0, 1, 4, 0, 4, 3,
            1, 2, 5, 1, 5, 4,
            2, 0, 3, 2, 3, 5,
        ];
        let sx = if mirror_x { -scale } else { scale };
        let trs = GpuInstanceTrs {
            translation: offset,
            rotation: [0.0, (rot_y * 0.5).sin(), 0.0, (rot_y * 0.5).cos()],
            scale: [sx, scale, scale],
        };
        let m = trs_to_mat4(&trs);
        let positions: Vec<[f32; 3]> = base_pts.iter().map(|&p| transform_point(&m, p)).collect();
        let mut indices = tris.to_vec();
        if mirror_x {
            for t in indices.as_chunks_mut::<3>().0 {
                t.swap(1, 2);
            }
        }
        // Compute vertex normals from transformed oriented triangles
        let mut nrms = vec![[0.0f32; 3]; positions.len()];
        for &[a, b, c] in indices.as_chunks::<3>().0 {
            let (pa, pb, pc) = (positions[a as usize], positions[b as usize], positions[c as usize]);
            let ux = pb[0] - pa[0];
            let uy = pb[1] - pa[1];
            let uz = pb[2] - pa[2];
            let vx = pc[0] - pa[0];
            let vy = pc[1] - pa[1];
            let vz = pc[2] - pa[2];
            let nx = uy * vz - uz * vy;
            let ny = uz * vx - ux * vz;
            let nz = ux * vy - uy * vx;
            for &vi in &[a as usize, b as usize, c as usize] {
                nrms[vi][0] += nx;
                nrms[vi][1] += ny;
                nrms[vi][2] += nz;
            }
        }
        for n in &mut nrms {
            let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt().max(1e-6);
            *n = [n[0] / l, n[1] / l, n[2] / l];
        }
        let uvs = (0..6)
            .map(|i| [i as f32 * 0.1 + uv_shift, (i % 2) as f32 * 0.5])
            .collect();
        let colors = vec![color; 6];
        StageMesh {
            id: 0,
            name: "Part".to_string(),
            positions,
            normals: nrms,
            uvs,
            colors,
            indices,
            material_index: Some(0),
            ..Default::default()
        }
    }

    fn combine_meshes(name: &str, parts: &[StageMesh]) -> StageMesh {
        let mut out = StageMesh {
            id: 0,
            name: name.to_string(),
            material_index: Some(0),
            ..Default::default()
        };
        for p in parts {
            let base = out.positions.len() as u32;
            out.positions.extend_from_slice(&p.positions);
            out.normals.extend_from_slice(&p.normals);
            out.uvs.extend_from_slice(&p.uvs);
            out.colors.extend_from_slice(&p.colors);
            out.indices.extend(p.indices.iter().map(|i| i + base));
        }
        out
    }

    #[test]
    fn phase4_dedup_groups_rotated_scaled_mirrored_across_meshes() {
        let c = [1.0, 0.5, 0.2, 1.0];
        let p0 = make_asymmetric_prism([0.0, 0.0, 0.0], 0.0, 1.0, false, 0.0, c);
        let p1 = make_asymmetric_prism([2.0, 0.0, 0.0], 0.8, 1.5, false, 0.0, c);
        let p2 = make_asymmetric_prism([4.0, 1.0, 0.0], 1.7, 0.8, false, 0.0, c);
        let p3 = make_asymmetric_prism([6.0, 0.0, 1.0], 0.4, 1.2, true, 0.0, c); // mirrored!
        let m_a = combine_meshes("TreeA", &[p0, p1]);
        let mut m_b = combine_meshes("TreeB", &[p2, p3]);
        m_b.id = 1;

        let mut scene = StageScene {
            name: "DedupTest".to_string(),
            root_nodes: vec![0],
            nodes: vec![
                StageNode {
                    name: "Parent".to_string(),
                    matrix: [
                        1.0, 0.0, 0.0, 0.0,
                        0.0, 1.0, 0.0, 0.0,
                        0.0, 0.0, 1.0, 0.0,
                        5.0, 2.0, 0.0, 1.0,
                    ],
                    children: vec![1, 2],
                    ..Default::default()
                },
                StageNode {
                    name: "TreeA".to_string(),
                    mesh_index: Some(0),
                    ..Default::default()
                },
                StageNode {
                    name: "TreeB".to_string(),
                    mesh_index: Some(1),
                    ..Default::default()
                },
            ],
            meshes: vec![m_a, m_b],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let summary = deduplicate_baked_subparts(
            &mut scene,
            &HashSet::new(),
            &[false, false],
            1.0,
            3,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(summary.groups_created, 1);
        assert_eq!(summary.instances_created, 4);
        assert_eq!(summary.tris_deduped, 24);
        assert!(summary.max_match_err_mm <= 0.05);
        // Split into 2 parity nodes (3 positive + 1 mirrored)
        let inst_nodes: Vec<_> = scene.nodes.iter().filter(|n| !n.gpu_instances.is_empty()).collect();
        assert_eq!(inst_nodes.len(), 2);
        let counts: Vec<usize> = inst_nodes.iter().map(|n| n.gpu_instances.len()).collect();
        assert!(counts.contains(&3) && counts.contains(&1), "got counts {counts:?}");
    }

    #[test]
    fn phase4_dedup_rejects_nearmiss_uv_diff_and_color_diff() {
        let c = [1.0, 0.5, 0.2, 1.0];
        let base = make_asymmetric_prism([0.0, 0.0, 0.0], 0.0, 1.0, false, 0.0, c);
        // Near-miss: 0.5 mm (> 0.05 mm) vertex perturbation
        let mut nearmiss = make_asymmetric_prism([2.0, 0.0, 0.0], 0.0, 1.0, false, 0.0, c);
        nearmiss.positions[1][0] += 0.0005;
        // UV diff
        let uv_diff = make_asymmetric_prism([4.0, 0.0, 0.0], 0.0, 1.0, false, 0.05, c);
        // Color diff
        let col_diff = make_asymmetric_prism([6.0, 0.0, 0.0], 0.0, 1.0, false, 0.0, [0.1, 0.5, 0.2, 1.0]);
        let combined = combine_meshes("NoMatch", &[base, nearmiss, uv_diff, col_diff]);

        let mut scene = StageScene {
            name: "RejectTest".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "NoMatch".to_string(),
                mesh_index: Some(0),
                ..Default::default()
            }],
            meshes: vec![combined],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let summary = deduplicate_baked_subparts(
            &mut scene,
            &HashSet::new(),
            &[false],
            1.0,
            3,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(summary.groups_created, 0, "non-matching parts must never group");
    }

    #[test]
    fn phase4b_dedup_4000_unique_distorted_components_is_linear_and_cancellable() {
        // Build 4,000 asymmetric 6-vert 8-tri prisms with slight non-uniform stretch per component
        let mut combined = StageMesh {
            id: 0,
            name: "StressLeaves".to_string(),
            material_index: Some(0),
            ..Default::default()
        };
        let n = 4_000usize;
        for i in 0..n {
            let sx = 1.0f32;
            let sy = 0.70 + (i as f32 * 0.00015);
            let sz = 0.70 + (((i as u32).wrapping_mul(2654435761) >> 16) as f32 / 65536.0) * 0.60;
            let base = combined.positions.len() as u32;
            let ox = (i % 64) as f32 * 0.25;
            let oy = (i / 64) as f32 * 0.25;
            let pts: [[f32; 3]; 6] = [
                [0.0, 0.0, 0.0],
                [0.08 * sx, 0.0, 0.0],
                [0.015 * sx, 0.0, 0.05 * sz],
                [0.005 * sx, 0.12 * sy, 0.003 * sz],
                [0.06 * sx, 0.095 * sy, 0.008 * sz],
                [0.01 * sx, 0.075 * sy, 0.04 * sz],
            ];
            for p in pts {
                combined.positions.push([p[0] + ox, p[1] + oy, p[2]]);
                combined.normals.push([0.0, 1.0, 0.0]);
                combined.uvs.push([0.0, 0.0]);
            }
            for &idx in &[
                0u32, 2, 1, 3, 4, 5, 0, 1, 4, 0, 4, 3, 1, 2, 5, 1, 5, 4, 2, 0, 3, 2, 3, 5,
            ] {
                combined.indices.push(base + idx);
            }
        }
        let scene_template = StageScene {
            name: "Stress".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "StressLeaves".to_string(),
                mesh_index: Some(0),
                ..Default::default()
            }],
            meshes: vec![combined],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let t0 = std::time::Instant::now();
        let mut s_run = scene_template.clone();
        let summary = deduplicate_baked_subparts(
            &mut s_run,
            &HashSet::new(),
            &[false],
            1.0,
            3,
            &CancelToken::new(),
        )
        .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(summary.groups_created, 0);
        assert!(
            elapsed.as_secs_f64() < 2.0,
            "4,000 unique distorted components took {elapsed:?} (expected O(N) < 2s)"
        );

        let cancelled = CancelToken::new();
        cancelled.cancel();
        let mut s_cancel = scene_template;
        let err = deduplicate_baked_subparts(
            &mut s_cancel,
            &HashSet::new(),
            &[false],
            1.0,
            3,
            &cancelled,
        );
        assert!(matches!(err, Err(OptError::Cancelled)));
    }

    #[test]
    fn dedup_preserves_inferred_roots_when_root_nodes_empty() {
        let p0 = make_asymmetric_prism([0.0, 0.0, 0.0], 0.0, 1.0, false, 0.0, [1.0, 0.0, 0.0, 1.0]);
        let p1 = make_asymmetric_prism([1.0, 0.0, 0.0], 0.5, 1.0, false, 0.0, [1.0, 0.0, 0.0, 1.0]);
        let p2 = make_asymmetric_prism([2.0, 0.0, 0.0], 1.1, 1.0, false, 0.0, [1.0, 0.0, 0.0, 1.0]);
        let p3 = make_asymmetric_prism([3.0, 0.0, 0.0], 1.7, 1.0, false, 0.0, [1.0, 0.0, 0.0, 1.0]);
        let repeated = combine_meshes("Repeated", &[p0, p1, p2, p3]);
        let unique = StageMesh {
            id: 1,
            name: "UniqueHero".to_string(),
            positions: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![[0.0, 0.0]; 3],
            indices: vec![0, 1, 2],
            material_index: Some(0),
            ..Default::default()
        };
        let mut scene = StageScene {
            name: "EmptyRoots".to_string(),
            root_nodes: vec![],
            nodes: vec![
                StageNode {
                    name: "RepeatedNode".to_string(),
                    mesh_index: Some(0),
                    ..Default::default()
                },
                StageNode {
                    name: "HeroNode".to_string(),
                    mesh_index: Some(1),
                    ..Default::default()
                },
            ],
            meshes: vec![repeated, unique],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let summary = deduplicate_baked_subparts(
            &mut scene,
            &HashSet::new(),
            &[false, false],
            1.0,
            3,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(summary.groups_created, 1);
        assert!(
            scene.root_nodes.contains(&1),
            "original inferred root node 1 (HeroNode) must remain in root_nodes, got {:?}",
            scene.root_nodes
        );
        assert!(
            scene.root_nodes.len() >= 3,
            "expected original roots + prototype root, got {:?}",
            scene.root_nodes
        );
    }

    #[test]
    fn dedup_skips_malformed_oob_triangle_without_panicking() {
        let p0 = make_asymmetric_prism([0.0, 0.0, 0.0], 0.0, 1.0, false, 0.0, [0.2, 0.6, 0.9, 1.0]);
        let p1 = make_asymmetric_prism([1.0, 0.0, 0.0], 0.4, 1.0, false, 0.0, [0.2, 0.6, 0.9, 1.0]);
        let p2 = make_asymmetric_prism([2.0, 0.0, 0.0], 0.9, 1.0, false, 0.0, [0.2, 0.6, 0.9, 1.0]);
        let p3 = make_asymmetric_prism([3.0, 0.0, 0.0], 1.5, 1.0, false, 0.0, [0.2, 0.6, 0.9, 1.0]);
        let mut combined = combine_meshes("WithOob", &[p0, p1, p2, p3]);
        combined.indices.extend_from_slice(&[9999, 9998, 9997]);
        let mut scene = StageScene {
            name: "MalformedIdx".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "BadNode".to_string(),
                mesh_index: Some(0),
                ..Default::default()
            }],
            meshes: vec![combined],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let summary = deduplicate_baked_subparts(
            &mut scene,
            &HashSet::new(),
            &[false],
            1.0,
            3,
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(summary.groups_created, 1);
    }
}

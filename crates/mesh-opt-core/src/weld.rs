use crate::types::{OptError, StageMesh};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct WeldedMesh {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub indices: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WeldKey {
    px: i64,
    py: i64,
    pz: i64,
    nx: i32,
    ny: i32,
    nz: i32,
    u: i64,
    v: i64,
}

fn quant_i64(val: f32, inv_scale: f64) -> i64 {
    ((val as f64) * inv_scale).round().clamp(-9.0e15, 9.0e15) as i64
}

fn quant_i32(val: f32, inv_scale: f64) -> i32 {
    ((val as f64) * inv_scale).round().clamp(-1.0e7, 1.0e7) as i32
}

/// Seam-preserving vertex deduplication hashing quantized `(position, normal, uv)` tuples.
pub fn weld_mesh(mesh: &StageMesh, pos_quant: f32) -> Result<WeldedMesh, OptError> {
    if mesh.positions.is_empty() || mesh.indices.is_empty() || !mesh.indices.len().is_multiple_of(3) {
        return Err(OptError::InvalidGeometry(format!(
            "Mesh '{}' has invalid or empty triangle data.",
            mesh.name
        )));
    }
    let v_len = mesh.positions.len();
    let has_normals = mesh.normals.len() == v_len;
    let has_uvs = mesh.uvs.len() == v_len;

    let inv_pos = if pos_quant > 0.0 {
        1.0 / (pos_quant as f64)
    } else {
        1e4
    };
    let inv_norm = 1000.0;
    let inv_uv = 1e4;

    let mut map: HashMap<WeldKey, u32> = HashMap::with_capacity(v_len);
    let mut positions = Vec::with_capacity(v_len);
    let mut normals = Vec::with_capacity(v_len);
    let mut uvs = Vec::with_capacity(v_len);
    let mut indices = Vec::with_capacity(mesh.indices.len());

    for &src_idx in &mesh.indices {
        let vi = src_idx as usize;
        if vi >= v_len {
            return Err(OptError::InvalidGeometry(format!(
                "Mesh '{}' has out-of-bounds index {src_idx} (vertices={v_len}).",
                mesh.name
            )));
        }
        let p = mesh.positions[vi];
        if !p[0].is_finite() || !p[1].is_finite() || !p[2].is_finite() {
            return Err(OptError::InvalidGeometry(format!(
                "Mesh '{}' contains NaN or Infinity vertex positions.",
                mesh.name
            )));
        }
        let n_raw = if has_normals {
            mesh.normals[vi]
        } else {
            [0.0, 1.0, 0.0]
        };
        let n = if n_raw[0].is_finite() && n_raw[1].is_finite() && n_raw[2].is_finite() {
            let len = (n_raw[0] * n_raw[0] + n_raw[1] * n_raw[1] + n_raw[2] * n_raw[2]).sqrt();
            if len > 1e-6 {
                [n_raw[0] / len, n_raw[1] / len, n_raw[2] / len]
            } else {
                [0.0, 1.0, 0.0]
            }
        } else {
            [0.0, 1.0, 0.0]
        };
        let uv_raw = if has_uvs { mesh.uvs[vi] } else { [0.0, 0.0] };
        let uv = [
            if uv_raw[0].is_finite() { uv_raw[0] } else { 0.0 },
            if uv_raw[1].is_finite() { uv_raw[1] } else { 0.0 },
        ];

        let key = WeldKey {
            px: quant_i64(p[0], inv_pos),
            py: quant_i64(p[1], inv_pos),
            pz: quant_i64(p[2], inv_pos),
            nx: quant_i32(n[0], inv_norm),
            ny: quant_i32(n[1], inv_norm),
            nz: quant_i32(n[2], inv_norm),
            u: quant_i64(uv[0], inv_uv),
            v: quant_i64(uv[1], inv_uv),
        };

        let out_idx = match map.get(&key) {
            Some(&existing) => existing,
            None => {
                let next = positions.len() as u32;
                map.insert(key, next);
                positions.push(p);
                normals.push(n);
                uvs.push(uv);
                next
            }
        };
        indices.push(out_idx);
    }

    Ok(WeldedMesh {
        positions,
        normals,
        uvs,
        indices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weld_merges_shared_vertices_but_preserves_uv_seams_and_hard_normals() {
        let mesh = StageMesh {
            id: 0,
            name: "SeamQuad".to_string(),
            positions: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
                // Same position as vertex 1, same normal, DIFFERENT UV -> must NOT merge
                [1.0, 0.0, 0.0],
                // Exact duplicate of vertex 0 -> MUST merge
                [0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 6],
            uvs: vec![
                [0.0, 0.0],
                [1.0, 0.0],
                [0.0, 1.0],
                [0.5, 0.0],
                [0.0, 0.0],
                [0.0, 1.0],
            ],
            indices: vec![0, 1, 2, 4, 3, 5],
            material_index: None,
            has_skin_or_morph: false,
        };

        let welded = weld_mesh(&mesh, 1e-4).unwrap();
        assert_eq!(welded.positions.len(), 4);
        assert_eq!(welded.indices, vec![0, 1, 2, 0, 3, 2]);
    }
}

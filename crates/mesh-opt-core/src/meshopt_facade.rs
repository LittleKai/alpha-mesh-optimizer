use crate::types::OptError;
use meshopt::ffi;
use std::mem;
use std::sync::Once;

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
    pub indices: Vec<u32>,
    pub actual_error: f32,
}

pub type OptimizedMeshStreams = (Vec<[f32; 3]>, Vec<[f32; 3]>, Vec<[f32; 2]>, Vec<u32>);

/// Runs `meshopt_optimizeVertexCache` + `meshopt_optimizeVertexFetchRemap` across all 3 streams.
pub fn optimize_cache_and_fetch(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
) -> Result<OptimizedMeshStreams, OptError> {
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

    for (old_v, &dst_raw) in remap.iter().enumerate() {
        let dst = dst_raw as usize;
        if dst_raw == u32::MAX || dst >= unique {
            continue;
        }
        out_pos[dst] = positions[old_v];
        out_nrm[dst] = normals[old_v];
        out_uv[dst] = uvs[old_v];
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

    Ok((out_pos, out_nrm, out_uv, opt_indices))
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

    // Interleaved attributes [nx, ny, nz, u, v] matching v25-mesh-optimizer.js
    const ATTR_FLOATS: usize = 5;
    let weights: [f32; ATTR_FLOATS] = [0.5, 0.5, 0.5, 1.0, 1.0];
    let mut attrs = Vec::with_capacity(v_count * ATTR_FLOATS);
    for i in 0..v_count {
        attrs.push(normals[i][0]);
        attrs.push(normals[i][1]);
        attrs.push(normals[i][2]);
        attrs.push(uvs[i][0]);
        attrs.push(uvs[i][1]);
    }

    let options: u32 = if lock_border { 1 } else { 0 }; // meshopt_SimplifyLockBorder = 1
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
            vertex_lock.map_or(std::ptr::null(), |l| l.as_ptr()),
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
    for (old_v, &dst_raw) in remap.iter().enumerate() {
        if dst_raw == u32::MAX || (dst_raw as usize) >= unique {
            continue;
        }
        let dst = dst_raw as usize;
        compact_pos[dst] = positions[old_v];
        compact_nrm[dst] = normals[old_v];
        compact_uv[dst] = uvs[old_v];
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

    let (opt_pos, opt_nrm, opt_uv, opt_idx) =
        optimize_cache_and_fetch(&compact_pos, &compact_nrm, &compact_uv, &sim_indices)?;

    Ok(Some(CompactOptimizedMesh {
        positions: opt_pos,
        normals: opt_nrm,
        uvs: opt_uv,
        indices: opt_idx,
        actual_error: if actual_error.is_finite() { actual_error } else { 0.0 },
    }))
}

/// Checked sloppy QEM fallback (`meshopt_simplifySloppy`) used only as a final budget-convergence
/// pass on non-LED static geometry when attribute/border-preserving QEM stalls above Web caps.
pub fn simplify_sloppy_checked(
    positions: &[[f32; 3]],
    normals: &[[f32; 3]],
    uvs: &[[f32; 2]],
    indices: &[u32],
    target_index_count: usize,
    target_error: f32,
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
    if indices.iter().any(|&i| (i as usize) >= v_count) {
        return Err(OptError::InvalidMeshopt(
            "Input index buffer contains out-of-bounds vertex index.".to_string(),
        ));
    }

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
            target_error,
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
    for (old_v, &dst_raw) in remap.iter().enumerate() {
        if dst_raw == u32::MAX || (dst_raw as usize) >= unique {
            continue;
        }
        let dst = dst_raw as usize;
        compact_pos[dst] = positions[old_v];
        compact_nrm[dst] = normals[old_v];
        compact_uv[dst] = uvs[old_v];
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

    let (opt_pos, opt_nrm, opt_uv, opt_idx) =
        optimize_cache_and_fetch(&compact_pos, &compact_nrm, &compact_uv, &sim_indices)?;

    Ok(Some(CompactOptimizedMesh {
        positions: opt_pos,
        normals: opt_nrm,
        uvs: opt_uv,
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
}

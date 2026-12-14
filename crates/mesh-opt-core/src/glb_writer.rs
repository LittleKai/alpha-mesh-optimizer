use crate::meshopt_facade::{
    convert_indices_checked, encode_index_buffer_v1, encode_vertex_buffer_v0,
};
use crate::types::{
    AlphaMode, AlphaOptimizerStamp, EncodedTexture, OptError, StageMaterial, StageMesh, StageScene,
    MAX_MESHOPT_TOTAL_BYTES, MAX_MESHOPT_VIEW_BYTES,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const GLB_MAGIC: u32 = 0x4654_6C67;
const GLB_VERSION: u32 = 2;
const CHUNK_JSON: u32 = 0x4E4F_534A;
const CHUNK_BIN: u32 = 0x004E_4942;

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn compute_pos_bounds(positions: &[[f32; 3]]) -> ([f32; 3], [f32; 3]) {
    let mut min_v = [f32::INFINITY; 3];
    let mut max_v = [f32::NEG_INFINITY; 3];
    for p in positions {
        for k in 0..3 {
            min_v[k] = min_v[k].min(p[k]);
            max_v[k] = max_v[k].max(p[k]);
        }
    }
    if !min_v[0].is_finite() {
        ([0.0; 3], [0.0; 3])
    } else {
        (min_v, max_v)
    }
}

struct BinBuilder {
    parts: Vec<(usize, Vec<u8>)>,
    offset: usize,
}

impl BinBuilder {
    fn new() -> Self {
        Self {
            parts: Vec::new(),
            offset: 0,
        }
    }

    fn push(&mut self, bytes: Vec<u8>) -> (usize, usize) {
        let off = self.offset;
        let len = bytes.len();
        self.offset += align4(len);
        self.parts.push((off, bytes));
        (off, len)
    }
}

fn build_material_json(mat: &StageMaterial, tex_map: &HashMap<usize, usize>) -> Value {
    let mut pbr = json!({
        "baseColorFactor": mat.base_color_factor,
        "roughnessFactor": mat.roughness_factor.clamp(0.0, 1.0),
        "metallicFactor": mat.metallic_factor.clamp(0.0, 1.0),
    });
    if let Some(src_tex) = mat.base_color_texture {
        if let Some(&gltf_tex_idx) = tex_map.get(&src_tex) {
            pbr.as_object_mut()
                .unwrap()
                .insert("baseColorTexture".to_string(), json!({ "index": gltf_tex_idx }));
        }
    }

    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), json!(mat.name));
    obj.insert("pbrMetallicRoughness".to_string(), pbr);

    if mat.emissive_factor.iter().any(|&v| v > 1e-4) {
        obj.insert("emissiveFactor".to_string(), json!(mat.emissive_factor));
    }
    match mat.alpha_mode {
        AlphaMode::Opaque => {}
        AlphaMode::Mask => {
            obj.insert("alphaMode".to_string(), json!("MASK"));
            obj.insert("alphaCutoff".to_string(), json!(mat.alpha_cutoff.clamp(0.0, 1.0)));
        }
        AlphaMode::Blend => {
            obj.insert("alphaMode".to_string(), json!("BLEND"));
        }
    }
    if mat.double_sided {
        obj.insert("doubleSided".to_string(), json!(true));
    }
    Value::Object(obj)
}

const IDENTITY_MAT4: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0,
    0.0, 1.0, 0.0, 0.0,
    0.0, 0.0, 1.0, 0.0,
    0.0, 0.0, 0.0, 1.0,
];

fn is_identity_mat4(m: &[f32; 16]) -> bool {
    m.iter()
        .zip(IDENTITY_MAT4.iter())
        .all(|(a, b)| (a - b).abs() <= 1e-6)
}

pub fn encode_glb(
    scene: &StageScene,
    encoded_textures: &[Option<EncodedTexture>],
    max_view_bytes: usize,
    max_total_bytes: usize,
) -> Result<Vec<u8>, OptError> {
    let (bytes, _) =
        encode_glb_with_stamp(scene, encoded_textures, max_view_bytes, max_total_bytes, None)?;
    Ok(bytes)
}

pub fn encode_glb_with_stamp(
    scene: &StageScene,
    encoded_textures: &[Option<EncodedTexture>],
    max_view_bytes: usize,
    max_total_bytes: usize,
    stamp: Option<&AlphaOptimizerStamp>,
) -> Result<(Vec<u8>, usize), OptError> {
    encode_glb_with_options(
        scene,
        encoded_textures,
        max_view_bytes,
        max_total_bytes,
        stamp,
        true,
    )
}

/// Encodes a `StageScene` into GLB 2.0 either with `EXT_meshopt_compression` (`use_meshopt = true`)
/// or as standard Pure glTF 2.0 (`use_meshopt = false`, `extensionsRequired` omitted) compatible
/// with Blender, Windows 3D Viewer, DCC apps, and LumiStage Web.
pub fn encode_glb_with_options(
    scene: &StageScene,
    encoded_textures: &[Option<EncodedTexture>],
    max_view_bytes: usize,
    max_total_bytes: usize,
    stamp: Option<&AlphaOptimizerStamp>,
    use_meshopt: bool,
) -> Result<(Vec<u8>, usize), OptError> {
    if scene.meshes.is_empty() {
        return Err(OptError::InvalidGeometry(
            "No meshes available to encode into GLB.".to_string(),
        ));
    }

    let mut bin = BinBuilder::new();
    let mut buffer_views: Vec<Value> = Vec::new();
    let mut accessors: Vec<Value> = Vec::new();
    let mut gltf_meshes: Vec<Value> = Vec::new();
    let mut images: Vec<Value> = Vec::new();
    let mut textures: Vec<Value> = Vec::new();
    let mut tex_map: HashMap<usize, usize> = HashMap::new();
    let mut has_webp = false;

    let mut total_meshopt_decoded: usize = 0;
    let mut fallback_bytes: usize = 0;

    // 1. Pack textures first (uncompressed image blobs in buffer 0)
    for (src_idx, tex_opt) in encoded_textures.iter().enumerate() {
        let Some(tex) = tex_opt else { continue };
        if tex.bytes.is_empty() {
            continue;
        }
        let (off, len) = bin.push(tex.bytes.clone());
        let bv_idx = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": len,
        }));
        let img_idx = images.len();
        images.push(json!({
            "bufferView": bv_idx,
            "mimeType": tex.mime_type,
        }));
        let gltf_tex_idx = textures.len();
        if tex.is_webp {
            has_webp = true;
            textures.push(json!({
                "extensions": {
                    "EXT_texture_webp": {
                        "source": img_idx
                    }
                }
            }));
        } else {
            textures.push(json!({ "source": img_idx }));
        }
        tex_map.insert(src_idx, gltf_tex_idx);
    }

    // 2. Materials
    let mut materials: Vec<Value> = if scene.materials.is_empty() {
        vec![build_material_json(&StageMaterial::default(), &tex_map)]
    } else {
        scene
            .materials
            .iter()
            .map(|m| build_material_json(m, &tex_map))
            .collect()
    };

    // Helper closure to record compressed bufferView + enforce 64 MiB / 256 MiB gates
    let mut add_compressed_view = |bin: &mut BinBuilder,
                                   buffer_views: &mut Vec<Value>,
                                   mesh_name: &str,
                                   encoded: Vec<u8>,
                                   count: usize,
                                   byte_stride: usize,
                                   mode: &str|
     -> Result<usize, OptError> {
        let decoded_len = count.checked_mul(byte_stride).ok_or_else(|| {
            OptError::InvalidMeshopt("Meshopt decoded bufferView size overflow.".to_string())
        })?;
        if decoded_len > max_view_bytes {
            return Err(OptError::BufferViewCapExceeded {
                mesh: mesh_name.to_string(),
                bytes: decoded_len,
                limit: max_view_bytes,
            });
        }
        let next_total = total_meshopt_decoded
            .checked_add(decoded_len)
            .ok_or(OptError::TotalMeshoptCapExceeded {
                bytes: usize::MAX,
                limit: max_total_bytes,
            })?;
        if next_total > max_total_bytes {
            return Err(OptError::TotalMeshoptCapExceeded {
                bytes: next_total,
                limit: max_total_bytes,
            });
        }
        total_meshopt_decoded = next_total;
        fallback_bytes = fallback_bytes.saturating_add(decoded_len);

        let (off, len) = bin.push(encoded);
        let bv_idx = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 1,
            "byteLength": decoded_len,
            "byteStride": byte_stride,
            "extensions": {
                "EXT_meshopt_compression": {
                    "buffer": 0,
                    "byteOffset": off,
                    "byteLength": len,
                    "byteStride": byte_stride,
                    "count": count,
                    "mode": mode,
                    "filter": "NONE"
                }
            }
        }));
        Ok(bv_idx)
    };

    let add_raw_view = |bin: &mut BinBuilder,
                        buffer_views: &mut Vec<Value>,
                        bytes: Vec<u8>,
                        target: u32|
     -> usize {
        let (off, len) = bin.push(bytes);
        let bv_idx = buffer_views.len();
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": off,
            "byteLength": len,
            "target": target,
        }));
        bv_idx
    };

    // 3. Encode each mesh (either EXT_meshopt_compression or standard Pure glTF 2.0 raw streams)
    for (mi, mesh) in scene.meshes.iter().enumerate() {
        let v_count = mesh.positions.len();
        let idx_count = mesh.indices.len();
        if v_count == 0 || idx_count == 0 || !idx_count.is_multiple_of(3) {
            return Err(OptError::InvalidGeometry(format!(
                "Mesh '{}' (#{mi}) has empty or non-triangle geometry.",
                mesh.name
            )));
        }
        if mesh.normals.len() != v_count || mesh.uvs.len() != v_count {
            return Err(OptError::InvalidGeometry(format!(
                "Mesh '{}' (#{mi}) attribute stream length mismatch.",
                mesh.name
            )));
        }

        let (pos_bv, nrm_bv, uv_bv, idx_bv, idx_component_type) = if use_meshopt {
            let pos_enc = encode_vertex_buffer_v0(&mesh.positions)?;
            let pos_bv = add_compressed_view(
                &mut bin,
                &mut buffer_views,
                &mesh.name,
                pos_enc,
                v_count,
                12,
                "ATTRIBUTES",
            )?;
            let nrm_enc = encode_vertex_buffer_v0(&mesh.normals)?;
            let nrm_bv = add_compressed_view(
                &mut bin,
                &mut buffer_views,
                &mesh.name,
                nrm_enc,
                v_count,
                12,
                "ATTRIBUTES",
            )?;
            let uv_enc = encode_vertex_buffer_v0(&mesh.uvs)?;
            let uv_bv = add_compressed_view(
                &mut bin,
                &mut buffer_views,
                &mesh.name,
                uv_enc,
                v_count,
                8,
                "ATTRIBUTES",
            )?;

            // Strict u16 / u32 boundary: <= 65535 -> 5123 (stride 2), >= 65536 -> 5125 (stride 4)
            let use_u32 = v_count > 65_535;
            if !use_u32 {
                let _ = convert_indices_checked(&mesh.indices, v_count)?;
            }
            let idx_stride = if use_u32 { 4 } else { 2 };
            let idx_component_type = if use_u32 { 5125 } else { 5123 };
            let idx_enc = encode_index_buffer_v1(&mesh.indices, v_count)?;
            let idx_bv = add_compressed_view(
                &mut bin,
                &mut buffer_views,
                &mesh.name,
                idx_enc,
                idx_count,
                idx_stride,
                "TRIANGLES",
            )?;
            (pos_bv, nrm_bv, uv_bv, idx_bv, idx_component_type)
        } else {
            let mut pos_raw = Vec::with_capacity(v_count * 12);
            for p in &mesh.positions {
                pos_raw.extend_from_slice(&p[0].to_le_bytes());
                pos_raw.extend_from_slice(&p[1].to_le_bytes());
                pos_raw.extend_from_slice(&p[2].to_le_bytes());
            }
            let pos_bv = add_raw_view(&mut bin, &mut buffer_views, pos_raw, 34962);

            let mut nrm_raw = Vec::with_capacity(v_count * 12);
            for n in &mesh.normals {
                nrm_raw.extend_from_slice(&n[0].to_le_bytes());
                nrm_raw.extend_from_slice(&n[1].to_le_bytes());
                nrm_raw.extend_from_slice(&n[2].to_le_bytes());
            }
            let nrm_bv = add_raw_view(&mut bin, &mut buffer_views, nrm_raw, 34962);

            let mut uv_raw = Vec::with_capacity(v_count * 8);
            for uv in &mesh.uvs {
                uv_raw.extend_from_slice(&uv[0].to_le_bytes());
                uv_raw.extend_from_slice(&uv[1].to_le_bytes());
            }
            let uv_bv = add_raw_view(&mut bin, &mut buffer_views, uv_raw, 34962);

            let use_u32 = v_count > 65_535;
            let (idx_raw, idx_component_type) = if !use_u32 {
                let u16_indices = convert_indices_checked(&mesh.indices, v_count)?;
                let mut raw = Vec::with_capacity(idx_count * 2);
                for idx in u16_indices {
                    raw.extend_from_slice(&idx.to_le_bytes());
                }
                (raw, 5123)
            } else {
                let mut raw = Vec::with_capacity(idx_count * 4);
                for &idx in &mesh.indices {
                    if (idx as usize) >= v_count || idx == u32::MAX {
                        return Err(OptError::InvalidGeometry(format!(
                            "Mesh '{}' (#{mi}) has out-of-bounds u32 index {idx} for vertex_count {v_count}.",
                            mesh.name
                        )));
                    }
                    raw.extend_from_slice(&idx.to_le_bytes());
                }
                (raw, 5125)
            };
            let idx_bv = add_raw_view(&mut bin, &mut buffer_views, idx_raw, 34963);
            (pos_bv, nrm_bv, uv_bv, idx_bv, idx_component_type)
        };

        let (pmin, pmax) = compute_pos_bounds(&mesh.positions);
        let pos_acc = accessors.len();
        accessors.push(json!({
            "bufferView": pos_bv,
            "componentType": 5126,
            "count": v_count,
            "type": "VEC3",
            "min": pmin,
            "max": pmax
        }));

        let nrm_acc = accessors.len();
        accessors.push(json!({
            "bufferView": nrm_bv,
            "componentType": 5126,
            "count": v_count,
            "type": "VEC3"
        }));

        let uv_acc = accessors.len();
        accessors.push(json!({
            "bufferView": uv_bv,
            "componentType": 5126,
            "count": v_count,
            "type": "VEC2"
        }));

        let idx_acc = accessors.len();
        accessors.push(json!({
            "bufferView": idx_bv,
            "componentType": idx_component_type,
            "count": idx_count,
            "type": "SCALAR"
        }));

        let mat_idx = mesh
            .material_index
            .filter(|&m| m < materials.len())
            .unwrap_or_else(|| {
                if materials.is_empty() {
                    materials.push(build_material_json(&StageMaterial::default(), &tex_map));
                }
                0
            });

        gltf_meshes.push(json!({
            "name": mesh.name,
            "primitives": [{
                "attributes": {
                    "POSITION": pos_acc,
                    "NORMAL": nrm_acc,
                    "TEXCOORD_0": uv_acc
                },
                "indices": idx_acc,
                "material": mat_idx,
                "mode": 4
            }]
        }));
    }

    // 4. Preserve scene hierarchy & instancing when nodes exist, else emit flat nodes
    let mut gltf_nodes: Vec<Value> = Vec::new();
    let roots: Vec<usize> = if scene.nodes.is_empty() {
        for (mi, m) in scene.meshes.iter().enumerate() {
            gltf_nodes.push(json!({
                "name": m.name,
                "mesh": mi
            }));
        }
        (0..gltf_nodes.len()).collect()
    } else {
        for nd in &scene.nodes {
            let mut obj = serde_json::Map::new();
            obj.insert("name".to_string(), json!(nd.name));
            if !is_identity_mat4(&nd.matrix) {
                obj.insert("matrix".to_string(), json!(nd.matrix));
            }
            if let Some(mi) = nd.mesh_index {
                if mi < gltf_meshes.len() {
                    obj.insert("mesh".to_string(), json!(mi));
                }
            }
            if !nd.children.is_empty() {
                obj.insert("children".to_string(), json!(nd.children));
            }
            gltf_nodes.push(Value::Object(obj));
        }
        if scene.root_nodes.is_empty() {
            (0..gltf_nodes.len()).collect()
        } else {
            scene.root_nodes.clone()
        }
    };

    let mut ext_used: Vec<&str> = Vec::new();
    if use_meshopt {
        ext_used.push("EXT_meshopt_compression");
    }
    if has_webp {
        ext_used.push("EXT_texture_webp");
    }

    let mut asset_obj = serde_json::Map::new();
    asset_obj.insert("version".to_string(), json!("2.0"));
    asset_obj.insert(
        "generator".to_string(),
        json!("ALPHA Mesh Optimizer (T1 Native)"),
    );
    if let Some(st) = stamp {
        asset_obj.insert(
            "extras".to_string(),
            json!({
                "alphaMeshOptimizer": st
            }),
        );
    }

    let buffers_json = if use_meshopt {
        json!([
            { "byteLength": bin.offset },
            {
                "byteLength": fallback_bytes.max(4),
                "extensions": {
                    "EXT_meshopt_compression": { "fallback": true }
                }
            }
        ])
    } else {
        json!([{ "byteLength": bin.offset }])
    };

    let mut gltf_root = json!({
        "asset": Value::Object(asset_obj),
        "scene": 0,
        "scenes": [{ "nodes": roots }],
        "nodes": gltf_nodes,
        "meshes": gltf_meshes,
        "materials": materials,
        "accessors": accessors,
        "bufferViews": buffer_views,
        "buffers": buffers_json
    });
    if !ext_used.is_empty() {
        gltf_root
            .as_object_mut()
            .unwrap()
            .insert("extensionsUsed".to_string(), json!(ext_used));
    }
    if use_meshopt {
        gltf_root.as_object_mut().unwrap().insert(
            "extensionsRequired".to_string(),
            json!(["EXT_meshopt_compression"]),
        );
    }
    if !textures.is_empty() {
        gltf_root
            .as_object_mut()
            .unwrap()
            .insert("textures".to_string(), json!(textures));
    }
    if !images.is_empty() {
        gltf_root
            .as_object_mut()
            .unwrap()
            .insert("images".to_string(), json!(images));
    }

    let json_bytes = serde_json::to_vec(&gltf_root)
        .map_err(|e| OptError::InvalidGeometry(format!("Failed to serialize glTF JSON: {e}")))?;
    let json_chunk_len = align4(json_bytes.len());
    let bin_chunk_len = align4(bin.offset);
    let total_len = 12 + 8 + json_chunk_len + 8 + bin_chunk_len;

    let total_u32 = u32::try_from(total_len).map_err(|_| {
        OptError::InvalidGeometry("GLB total byte length exceeds 4 GiB GLB v2 limit.".to_string())
    })?;

    let mut out = vec![0u8; total_len];
    out[0..4].copy_from_slice(&GLB_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&GLB_VERSION.to_le_bytes());
    out[8..12].copy_from_slice(&total_u32.to_le_bytes());

    out[12..16].copy_from_slice(&(json_chunk_len as u32).to_le_bytes());
    out[16..20].copy_from_slice(&CHUNK_JSON.to_le_bytes());
    out[20..20 + json_bytes.len()].copy_from_slice(&json_bytes);
    for b in &mut out[20 + json_bytes.len()..20 + json_chunk_len] {
        *b = b' ';
    }

    let bin_hdr = 20 + json_chunk_len;
    out[bin_hdr..bin_hdr + 4].copy_from_slice(&(bin_chunk_len as u32).to_le_bytes());
    out[bin_hdr + 4..bin_hdr + 8].copy_from_slice(&CHUNK_BIN.to_le_bytes());
    let bin_data_off = bin_hdr + 8;
    for (off, bytes) in bin.parts {
        out[bin_data_off + off..bin_data_off + off + bytes.len()].copy_from_slice(&bytes);
    }

    Ok((out, total_meshopt_decoded))
}

pub fn encode_scene_glb(
    scene: &StageScene,
    encoded_textures: &[Option<EncodedTexture>],
) -> Result<Vec<u8>, OptError> {
    encode_glb(
        scene,
        encoded_textures,
        MAX_MESHOPT_VIEW_BYTES,
        MAX_MESHOPT_TOTAL_BYTES,
    )
}

pub fn encode_scene_glb_with_stamp(
    scene: &StageScene,
    encoded_textures: &[Option<EncodedTexture>],
    stamp: Option<&AlphaOptimizerStamp>,
) -> Result<(Vec<u8>, usize), OptError> {
    encode_scene_glb_with_options(scene, encoded_textures, stamp, true)
}

pub fn encode_scene_glb_with_options(
    scene: &StageScene,
    encoded_textures: &[Option<EncodedTexture>],
    stamp: Option<&AlphaOptimizerStamp>,
    use_meshopt: bool,
) -> Result<(Vec<u8>, usize), OptError> {
    encode_glb_with_options(
        scene,
        encoded_textures,
        MAX_MESHOPT_VIEW_BYTES,
        MAX_MESHOPT_TOTAL_BYTES,
        stamp,
        use_meshopt,
    )
}

pub fn write_bytes_atomic(out_path: &Path, bytes: &[u8]) -> Result<(), OptError> {
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(
        ".{}.{}.{}.tmp",
        out_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("alpha_out"),
        std::process::id(),
        nonce
    );
    let tmp_path: PathBuf = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(OptError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, out_path) {
        // Windows fs::rename overwrites in modern Rust std, but fallback if destination exists
        if out_path.exists() {
            let _ = fs::remove_file(out_path);
            if let Err(err2) = fs::rename(&tmp_path, out_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(OptError::Io(err2));
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(OptError::Io(err));
        }
    }

    Ok(())
}

pub fn write_glb_atomic(out_path: &Path, bytes: &[u8]) -> Result<(), OptError> {
    write_bytes_atomic(out_path, bytes)
}

pub fn is_valid_stage_mesh_ref(mesh: &StageMesh) -> bool {
    !mesh.positions.is_empty() && !mesh.indices.is_empty() && mesh.indices.len().is_multiple_of(3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meshopt_facade::decode_gltf_buffer;
    use crate::types::StageNode;

    fn make_stub_scene(vertex_count: usize) -> StageScene {
        let mut positions = Vec::with_capacity(vertex_count);
        for i in 0..vertex_count {
            positions.push([i as f32 * 0.01, (i % 7) as f32 * 0.1, 0.0]);
        }
        let normals = vec![[0.0, 0.0, 1.0]; vertex_count];
        let uvs = vec![[0.5, 0.5]; vertex_count];
        let indices = vec![0u32, 1, (vertex_count - 1) as u32];
        StageScene {
            name: "BoundaryTest".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "Root".to_string(),
                matrix: [
                    1.0, 0.0, 0.0, 0.0,
                    0.0, 1.0, 0.0, 0.0,
                    0.0, 0.0, 1.0, 0.0,
                    0.0, 0.0, 0.0, 1.0,
                ],
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
            }],
            meshes: vec![StageMesh {
                id: 0,
                name: "TestMesh".to_string(),
                positions,
                normals,
                uvs,
                indices,
                material_index: Some(0),
                has_skin_or_morph: false,
            }],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        }
    }

    fn parse_glb_chunks(glb: &[u8]) -> (Value, &[u8]) {
        assert_eq!(&glb[0..4], &GLB_MAGIC.to_le_bytes());
        assert_eq!(u32::from_le_bytes(glb[4..8].try_into().unwrap()), 2);
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        assert_eq!(&glb[16..20], &CHUNK_JSON.to_le_bytes());
        let json_val: Value = serde_json::from_slice(&glb[20..20 + json_len]).unwrap();
        let bin_hdr = 20 + json_len;
        let bin_len = u32::from_le_bytes(glb[bin_hdr..bin_hdr + 4].try_into().unwrap()) as usize;
        assert_eq!(&glb[bin_hdr + 4..bin_hdr + 8], &CHUNK_BIN.to_le_bytes());
        (json_val, &glb[bin_hdr + 8..bin_hdr + 8 + bin_len])
    }

    #[test]
    fn glb_switches_index_component_type_at_65535_vs_65536_and_decodes_cleanly() {
        let s16 = make_stub_scene(65_535);
        let glb16 = encode_scene_glb(&s16, &[]).unwrap();
        let (j16, bin16) = parse_glb_chunks(&glb16);
        let acc_idx16 = j16["meshes"][0]["primitives"][0]["indices"].as_u64().unwrap() as usize;
        assert_eq!(j16["accessors"][acc_idx16]["componentType"], 5123);
        let bv16_idx = j16["accessors"][acc_idx16]["bufferView"].as_u64().unwrap() as usize;
        let ext16 = &j16["bufferViews"][bv16_idx]["extensions"]["EXT_meshopt_compression"];
        assert_eq!(ext16["byteStride"], 2);
        let off = ext16["byteOffset"].as_u64().unwrap() as usize;
        let len = ext16["byteLength"].as_u64().unwrap() as usize;
        let dec16 = decode_gltf_buffer(&bin16[off..off + len], 3, 2, "TRIANGLES", "NONE", 1024).unwrap();
        assert_eq!(u16::from_le_bytes([dec16[4], dec16[5]]), 65_534);

        let s32 = make_stub_scene(65_536);
        let glb32 = encode_scene_glb(&s32, &[]).unwrap();
        let (j32, bin32) = parse_glb_chunks(&glb32);
        let acc_idx32 = j32["meshes"][0]["primitives"][0]["indices"].as_u64().unwrap() as usize;
        assert_eq!(j32["accessors"][acc_idx32]["componentType"], 5125);
        let bv32_idx = j32["accessors"][acc_idx32]["bufferView"].as_u64().unwrap() as usize;
        let ext32 = &j32["bufferViews"][bv32_idx]["extensions"]["EXT_meshopt_compression"];
        assert_eq!(ext32["byteStride"], 4);
        let off32 = ext32["byteOffset"].as_u64().unwrap() as usize;
        let len32 = ext32["byteLength"].as_u64().unwrap() as usize;
        let dec32 = decode_gltf_buffer(&bin32[off32..off32 + len32], 3, 4, "TRIANGLES", "NONE", 1024).unwrap();
        assert_eq!(u32::from_le_bytes(dec32[8..12].try_into().unwrap()), 65_535);
    }

    #[test]
    fn glb_enforces_64mib_and_256mib_caps() {
        let s = make_stub_scene(100);
        let err_view = encode_glb(&s, &[], 512, 100_000).unwrap_err();
        assert!(matches!(err_view, OptError::BufferViewCapExceeded { .. }));

        let err_total = encode_glb(&s, &[], 100_000, 1500).unwrap_err();
        assert!(matches!(err_total, OptError::TotalMeshoptCapExceeded { .. }));
    }

    #[test]
    fn encode_pure_gltf_universal_has_no_required_extensions_and_reingests_cleanly() {
        use crate::ingest::load_stage_scene;
        use crate::types::CancelToken;

        let s = make_stub_scene(12);
        let (bytes, decoded_meshopt) =
            encode_scene_glb_with_options(&s, &[], None, false).unwrap();
        assert_eq!(decoded_meshopt, 0);

        let (j, _bin) = parse_glb_chunks(&bytes);
        assert!(j.get("extensionsRequired").is_none());
        assert!(j.get("extensionsUsed").is_none());
        assert_eq!(j["buffers"].as_array().unwrap().len(), 1);

        let dir = std::env::temp_dir().join(format!(
            "mesh_opt_pure_gltf_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("universal.glb");
        fs::write(&path, &bytes).unwrap();
        let reloaded = load_stage_scene(&path, 64 * 1024 * 1024, &CancelToken::new()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(reloaded.meshes.len(), 1);
        assert_eq!(reloaded.meshes[0].positions.len(), 12);
        assert_eq!(reloaded.meshes[0].indices.len(), 3);
    }

    #[test]
    fn pure_gltf_switches_u16_u32_and_rejects_oob_u32_indices() {
        let s16 = make_stub_scene(65_535);
        let (glb16, _) = encode_scene_glb_with_options(&s16, &[], None, false).unwrap();
        let (j16, _) = parse_glb_chunks(&glb16);
        let acc16 = j16["meshes"][0]["primitives"][0]["indices"].as_u64().unwrap() as usize;
        assert_eq!(j16["accessors"][acc16]["componentType"], 5123);

        let s32 = make_stub_scene(65_536);
        let (glb32, _) = encode_scene_glb_with_options(&s32, &[], None, false).unwrap();
        let (j32, _) = parse_glb_chunks(&glb32);
        let acc32 = j32["meshes"][0]["primitives"][0]["indices"].as_u64().unwrap() as usize;
        assert_eq!(j32["accessors"][acc32]["componentType"], 5125);

        let mut s_oob = make_stub_scene(65_536);
        s_oob.meshes[0].indices[2] = 65_536;
        let err_oob = encode_scene_glb_with_options(&s_oob, &[], None, false).unwrap_err();
        assert!(matches!(err_oob, OptError::InvalidGeometry(_)));

        let mut s_restart = make_stub_scene(65_536);
        s_restart.meshes[0].indices[2] = u32::MAX;
        let err_restart = encode_scene_glb_with_options(&s_restart, &[], None, false).unwrap_err();
        assert!(matches!(err_restart, OptError::InvalidGeometry(_)));
    }
}

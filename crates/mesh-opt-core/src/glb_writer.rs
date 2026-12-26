use crate::meshopt_facade::{
    convert_indices_checked, encode_index_buffer_v1, encode_vertex_buffer_v0,
};
use crate::types::{
    AlphaMode, AlphaOptimizerStamp, EncodedTexture, OptError, StageMaterial, StageMesh,
    StageSampler, StageScene, TextureSlotInfo, MAX_MESHOPT_TOTAL_BYTES, MAX_MESHOPT_VIEW_BYTES,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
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

#[derive(Default)]
struct TextureRegistry {
    samplers: Vec<Value>,
    sampler_map: HashMap<StageSampler, usize>,
    textures: Vec<Value>,
    tex_map: HashMap<(usize, Option<StageSampler>), usize>,
    has_webp: bool,
    has_texture_transform: bool,
}

impl TextureRegistry {
    fn intern_sampler(&mut self, sampler: StageSampler) -> usize {
        if let Some(&idx) = self.sampler_map.get(&sampler) {
            return idx;
        }
        let mut obj = serde_json::Map::new();
        if let Some(mag) = sampler.mag_filter {
            obj.insert("magFilter".to_string(), json!(mag));
        }
        if let Some(min) = sampler.min_filter {
            obj.insert("minFilter".to_string(), json!(min));
        }
        if sampler.wrap_s != 10_497 {
            obj.insert("wrapS".to_string(), json!(sampler.wrap_s));
        }
        if sampler.wrap_t != 10_497 {
            obj.insert("wrapT".to_string(), json!(sampler.wrap_t));
        }
        let idx = self.samplers.len();
        self.samplers.push(Value::Object(obj));
        self.sampler_map.insert(sampler, idx);
        idx
    }

    fn intern_texture(
        &mut self,
        slot: &TextureSlotInfo,
        img_map: &HashMap<usize, (usize, bool)>,
    ) -> Option<usize> {
        let &(gltf_img_idx, is_webp) = img_map.get(&slot.image_index)?;
        let samp_opt = slot.sampler.filter(|s| !s.is_default());
        let key = (gltf_img_idx, samp_opt);
        if let Some(&tex_idx) = self.tex_map.get(&key) {
            return Some(tex_idx);
        }

        let mut obj = serde_json::Map::new();
        if let Some(samp) = samp_opt {
            let samp_idx = self.intern_sampler(samp);
            obj.insert("sampler".to_string(), json!(samp_idx));
        }
        if is_webp {
            self.has_webp = true;
            obj.insert(
                "extensions".to_string(),
                json!({
                    "EXT_texture_webp": {
                        "source": gltf_img_idx
                    }
                }),
            );
        } else {
            obj.insert("source".to_string(), json!(gltf_img_idx));
        }
        let tex_idx = self.textures.len();
        self.textures.push(Value::Object(obj));
        self.tex_map.insert(key, tex_idx);
        Some(tex_idx)
    }

    fn build_texture_info(
        &mut self,
        slot: &TextureSlotInfo,
        img_map: &HashMap<usize, (usize, bool)>,
        scalar_prop: Option<(&str, f32, f32)>,
    ) -> Option<Value> {
        let gltf_tex_idx = self.intern_texture(slot, img_map)?;
        let mut info = serde_json::Map::new();
        info.insert("index".to_string(), json!(gltf_tex_idx));
        if slot.tex_coord != 0 {
            info.insert("texCoord".to_string(), json!(slot.tex_coord));
        }
        if let Some((prop_name, val, default_val)) = scalar_prop {
            if (val - default_val).abs() > 1e-6 && val.is_finite() {
                info.insert(prop_name.to_string(), json!(val));
            }
        }
        if let Some(tr) = &slot.transform {
            if !tr.is_identity() {
                let mut tr_obj = serde_json::Map::new();
                if tr.offset.iter().all(|v| v.is_finite())
                    && tr.offset.iter().any(|&v| v.abs() > 1e-6)
                {
                    tr_obj.insert("offset".to_string(), json!(tr.offset));
                }
                if tr.rotation.is_finite() && tr.rotation.abs() > 1e-6 {
                    tr_obj.insert("rotation".to_string(), json!(tr.rotation));
                }
                if tr.scale.iter().all(|v| v.is_finite())
                    && ((tr.scale[0] - 1.0).abs() > 1e-6 || (tr.scale[1] - 1.0).abs() > 1e-6)
                {
                    tr_obj.insert("scale".to_string(), json!(tr.scale));
                }
                if let Some(tc) = tr.tex_coord {
                    tr_obj.insert("texCoord".to_string(), json!(tc));
                }
                if !tr_obj.is_empty() {
                    self.has_texture_transform = true;
                    info.insert(
                        "extensions".to_string(),
                        json!({ "KHR_texture_transform": Value::Object(tr_obj) }),
                    );
                }
            }
        }
        Some(Value::Object(info))
    }
}

fn build_material_json(
    mat: &StageMaterial,
    reg: &mut TextureRegistry,
    img_map: &HashMap<usize, (usize, bool)>,
) -> Value {
    let mut pbr = serde_json::Map::new();
    pbr.insert("baseColorFactor".to_string(), json!(mat.base_color_factor));
    pbr.insert(
        "roughnessFactor".to_string(),
        json!(mat.roughness_factor.clamp(0.0, 1.0)),
    );
    pbr.insert(
        "metallicFactor".to_string(),
        json!(mat.metallic_factor.clamp(0.0, 1.0)),
    );
    if let Some(slot) = &mat.base_color_texture {
        if let Some(info) = reg.build_texture_info(slot, img_map, None) {
            pbr.insert("baseColorTexture".to_string(), info);
        }
    }
    if let Some(slot) = &mat.metallic_roughness_texture {
        if let Some(info) = reg.build_texture_info(slot, img_map, None) {
            pbr.insert("metallicRoughnessTexture".to_string(), info);
        }
    }

    let mut obj = serde_json::Map::new();
    obj.insert("name".to_string(), json!(mat.name));
    obj.insert("pbrMetallicRoughness".to_string(), Value::Object(pbr));

    if let Some(slot) = &mat.normal_texture {
        if let Some(info) =
            reg.build_texture_info(slot, img_map, Some(("scale", mat.normal_scale, 1.0)))
        {
            obj.insert("normalTexture".to_string(), info);
        }
    }
    if let Some(slot) = &mat.occlusion_texture {
        if let Some(info) = reg.build_texture_info(
            slot,
            img_map,
            Some(("strength", mat.occlusion_strength, 1.0)),
        ) {
            obj.insert("occlusionTexture".to_string(), info);
        }
    }
    if let Some(slot) = &mat.emissive_texture {
        if let Some(info) = reg.build_texture_info(slot, img_map, None) {
            obj.insert("emissiveTexture".to_string(), info);
        }
    }
    if mat.emissive_factor.iter().any(|&v| v > 1e-4) {
        obj.insert("emissiveFactor".to_string(), json!(mat.emissive_factor));
    }
    match mat.alpha_mode {
        AlphaMode::Opaque => {}
        AlphaMode::Mask => {
            obj.insert("alphaMode".to_string(), json!("MASK"));
            obj.insert(
                "alphaCutoff".to_string(),
                json!(mat.alpha_cutoff.clamp(0.0, 1.0)),
            );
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
    let mut img_map: HashMap<usize, (usize, bool)> = HashMap::new();
    let mut tex_registry = TextureRegistry::default();

    let mut total_meshopt_decoded: usize = 0;
    let mut fallback_bytes: usize = 0;

    let default_mat_fallback = [StageMaterial::default()];
    let scene_materials: &[StageMaterial] = if scene.materials.is_empty() {
        &default_mat_fallback
    } else {
        &scene.materials
    };

    // 1. Reachability-based orphan image pruning: collect exact set of referenced images across
    //    all PBR material slots before packing any image blobs into BIN.
    let mut referenced_images: BTreeSet<usize> = BTreeSet::new();
    for mat in scene_materials {
        for slot in mat.texture_slots().into_iter().flatten() {
            if encoded_textures
                .get(slot.image_index)
                .and_then(|t| t.as_ref())
                .is_some_and(|t| !t.bytes.is_empty())
            {
                referenced_images.insert(slot.image_index);
            }
        }
    }

    for src_idx in referenced_images {
        let Some(tex) = encoded_textures.get(src_idx).and_then(|t| t.as_ref()) else {
            continue;
        };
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
        img_map.insert(src_idx, (img_idx, tex.is_webp));
    }

    // 2. Materials (emits glTF textures & samplers on demand for reachable images)
    let materials: Vec<Value> = scene_materials
        .iter()
        .map(|m| build_material_json(m, &mut tex_registry, &img_map))
        .collect();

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
        if mesh.normals.len() != v_count
            || mesh.uvs.len() != v_count
            || (!mesh.uvs_1.is_empty() && mesh.uvs_1.len() != v_count)
            || (!mesh.tangents.is_empty() && mesh.tangents.len() != v_count)
        {
            return Err(OptError::InvalidGeometry(format!(
                "Mesh '{}' (#{mi}) attribute stream length mismatch.",
                mesh.name
            )));
        }
        let has_uv1 = !mesh.uvs_1.is_empty();
        let has_tan = !mesh.tangents.is_empty();
        let has_col = !mesh.colors.is_empty() && mesh.colors.len() == v_count;

        let (pos_bv, nrm_bv, uv_bv, uv1_bv_opt, tan_bv_opt, idx_bv, idx_component_type) =
            if use_meshopt {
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
                let uv1_bv_opt = if has_uv1 {
                    let uv1_enc = encode_vertex_buffer_v0(&mesh.uvs_1)?;
                    Some(add_compressed_view(
                        &mut bin,
                        &mut buffer_views,
                        &mesh.name,
                        uv1_enc,
                        v_count,
                        8,
                        "ATTRIBUTES",
                    )?)
                } else {
                    None
                };
                let tan_bv_opt = if has_tan {
                    let tan_enc = encode_vertex_buffer_v0(&mesh.tangents)?;
                    Some(add_compressed_view(
                        &mut bin,
                        &mut buffer_views,
                        &mesh.name,
                        tan_enc,
                        v_count,
                        16,
                        "ATTRIBUTES",
                    )?)
                } else {
                    None
                };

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
                (
                    pos_bv,
                    nrm_bv,
                    uv_bv,
                    uv1_bv_opt,
                    tan_bv_opt,
                    idx_bv,
                    idx_component_type,
                )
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

                let uv1_bv_opt = if has_uv1 {
                    let mut uv1_raw = Vec::with_capacity(v_count * 8);
                    for uv in &mesh.uvs_1 {
                        uv1_raw.extend_from_slice(&uv[0].to_le_bytes());
                        uv1_raw.extend_from_slice(&uv[1].to_le_bytes());
                    }
                    Some(add_raw_view(&mut bin, &mut buffer_views, uv1_raw, 34962))
                } else {
                    None
                };

                let tan_bv_opt = if has_tan {
                    let mut tan_raw = Vec::with_capacity(v_count * 16);
                    for t in &mesh.tangents {
                        tan_raw.extend_from_slice(&t[0].to_le_bytes());
                        tan_raw.extend_from_slice(&t[1].to_le_bytes());
                        tan_raw.extend_from_slice(&t[2].to_le_bytes());
                        tan_raw.extend_from_slice(&t[3].to_le_bytes());
                    }
                    Some(add_raw_view(&mut bin, &mut buffer_views, tan_raw, 34962))
                } else {
                    None
                };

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
                (
                    pos_bv,
                    nrm_bv,
                    uv_bv,
                    uv1_bv_opt,
                    tan_bv_opt,
                    idx_bv,
                    idx_component_type,
                )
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

        let uv1_acc_opt = uv1_bv_opt.map(|bv| {
            let acc = accessors.len();
            accessors.push(json!({
                "bufferView": bv,
                "componentType": 5126,
                "count": v_count,
                "type": "VEC2"
            }));
            acc
        });

        let tan_acc_opt = tan_bv_opt.map(|bv| {
            let acc = accessors.len();
            accessors.push(json!({
                "bufferView": bv,
                "componentType": 5126,
                "count": v_count,
                "type": "VEC4"
            }));
            acc
        });

        let col_acc_opt = if has_col {
            let mut col_raw = Vec::with_capacity(v_count * 16);
            for c in &mesh.colors {
                col_raw.extend_from_slice(&c[0].to_le_bytes());
                col_raw.extend_from_slice(&c[1].to_le_bytes());
                col_raw.extend_from_slice(&c[2].to_le_bytes());
                col_raw.extend_from_slice(&c[3].to_le_bytes());
            }
            let col_bv = add_raw_view(&mut bin, &mut buffer_views, col_raw, 34962);
            let acc = accessors.len();
            accessors.push(json!({
                "bufferView": col_bv,
                "componentType": 5126,
                "count": v_count,
                "type": "VEC4"
            }));
            Some(acc)
        } else {
            None
        };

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
            .unwrap_or(0);

        let mut attrs_obj = serde_json::Map::new();
        attrs_obj.insert("POSITION".to_string(), json!(pos_acc));
        attrs_obj.insert("NORMAL".to_string(), json!(nrm_acc));
        attrs_obj.insert("TEXCOORD_0".to_string(), json!(uv_acc));
        if let Some(uv1_acc) = uv1_acc_opt {
            attrs_obj.insert("TEXCOORD_1".to_string(), json!(uv1_acc));
        }
        if let Some(tan_acc) = tan_acc_opt {
            attrs_obj.insert("TANGENT".to_string(), json!(tan_acc));
        }
        if let Some(col_acc) = col_acc_opt {
            attrs_obj.insert("COLOR_0".to_string(), json!(col_acc));
        }

        gltf_meshes.push(json!({
            "name": mesh.name,
            "primitives": [{
                "attributes": Value::Object(attrs_obj),
                "indices": idx_acc,
                "material": mat_idx,
                "mode": 4
            }]
        }));
    }

    // 4. Preserve scene hierarchy & instancing when nodes exist, else emit flat nodes
    let mut has_gpu_instancing = false;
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
                    if !nd.gpu_instances.is_empty() {
                        let ic = nd.gpu_instances.len();
                        let mut t_raw = Vec::with_capacity(ic * 12);
                        let mut r_raw = Vec::with_capacity(ic * 16);
                        let mut s_raw = Vec::with_capacity(ic * 12);
                        for inst in &nd.gpu_instances {
                            for v in inst.translation {
                                t_raw.extend_from_slice(&v.to_le_bytes());
                            }
                            for v in inst.rotation {
                                r_raw.extend_from_slice(&v.to_le_bytes());
                            }
                            for v in inst.scale {
                                s_raw.extend_from_slice(&v.to_le_bytes());
                            }
                        }
                        let t_bv = add_raw_view(&mut bin, &mut buffer_views, t_raw, 34962);
                        let r_bv = add_raw_view(&mut bin, &mut buffer_views, r_raw, 34962);
                        let s_bv = add_raw_view(&mut bin, &mut buffer_views, s_raw, 34962);
                        let t_acc = accessors.len();
                        accessors.push(json!({
                            "bufferView": t_bv,
                            "componentType": 5126,
                            "count": ic,
                            "type": "VEC3"
                        }));
                        let r_acc = accessors.len();
                        accessors.push(json!({
                            "bufferView": r_bv,
                            "componentType": 5126,
                            "count": ic,
                            "type": "VEC4"
                        }));
                        let s_acc = accessors.len();
                        accessors.push(json!({
                            "bufferView": s_bv,
                            "componentType": 5126,
                            "count": ic,
                            "type": "VEC3"
                        }));
                        obj.insert(
                            "extensions".to_string(),
                            json!({
                                "EXT_mesh_gpu_instancing": {
                                    "attributes": {
                                        "TRANSLATION": t_acc,
                                        "ROTATION": r_acc,
                                        "SCALE": s_acc
                                    }
                                }
                            }),
                        );
                        has_gpu_instancing = true;
                    }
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
    let mut ext_req: Vec<&str> = Vec::new();
    if use_meshopt {
        ext_used.push("EXT_meshopt_compression");
        ext_req.push("EXT_meshopt_compression");
    }
    if has_gpu_instancing {
        ext_used.push("EXT_mesh_gpu_instancing");
        ext_req.push("EXT_mesh_gpu_instancing");
    }
    if tex_registry.has_webp {
        ext_used.push("EXT_texture_webp");
    }
    if tex_registry.has_texture_transform {
        ext_used.push("KHR_texture_transform");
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
    if !ext_req.is_empty() {
        gltf_root
            .as_object_mut()
            .unwrap()
            .insert("extensionsRequired".to_string(), json!(ext_req));
    }
    if !tex_registry.samplers.is_empty() {
        gltf_root
            .as_object_mut()
            .unwrap()
            .insert("samplers".to_string(), json!(tex_registry.samplers));
    }
    if !tex_registry.textures.is_empty() {
        gltf_root
            .as_object_mut()
            .unwrap()
            .insert("textures".to_string(), json!(tex_registry.textures));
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
                gpu_instances: vec![],
            }],
            meshes: vec![StageMesh {
                id: 0,
                name: "TestMesh".to_string(),
                positions,
                normals,
                uvs,
                uvs_1: vec![],
                tangents: vec![],
                colors: vec![],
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

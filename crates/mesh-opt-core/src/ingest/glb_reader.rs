use crate::ingest::resolve_safe_relative_path;
use crate::meshopt_facade::decode_gltf_buffer;
use crate::types::{
    fnv1a_64, AlphaMode, CancelToken, GpuInstanceTrs, OptError, StageMaterial, StageMesh,
    StageNode, StageSampler, StageScene, TexturePayload, TextureSlotInfo, TextureTransformInfo,
    MAX_MESHOPT_TOTAL_BYTES, MAX_MESHOPT_VIEW_BYTES, MAX_TEXTURE_DIMENSION,
    MAX_TEXTURE_RGBA_BYTES,
};
use gltf::Gltf;
use image::ImageReader;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Cursor;
use std::path::Path;

fn decode_base64(input: &str) -> Result<Vec<u8>, OptError> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        if b == b'=' || b.is_ascii_whitespace() {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => {
                return Err(OptError::Ingest(
                    "Invalid base64 character in data URI.".to_string(),
                ))
            }
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn decode_data_uri(uri: &str) -> Result<(String, Vec<u8>), OptError> {
    let rest = uri.strip_prefix("data:").ok_or_else(|| {
        OptError::Ingest("Invalid data URI prefix.".to_string())
    })?;
    let (meta, payload) = rest.split_once(',').ok_or_else(|| {
        OptError::Ingest("Malformed data URI missing comma.".to_string())
    })?;
    let mime = meta
        .split(';')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream")
        .to_string();
    if meta.ends_with(";base64") || meta.contains(";base64;") {
        Ok((mime, decode_base64(payload)?))
    } else {
        Ok((mime, payload.as_bytes().to_vec()))
    }
}

fn inspect_texture_dimensions(bytes: &[u8]) -> Result<(u32, u32), OptError> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| OptError::TextureSafety(format!("Failed to guess image format: {e}")))?;
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| OptError::TextureSafety(format!("Failed to read image dimensions: {e}")))?;
    if w == 0 || h == 0 || w > MAX_TEXTURE_DIMENSION || h > MAX_TEXTURE_DIMENSION {
        return Err(OptError::TextureSafety(format!(
            "Texture dimensions {w}x{h} exceed safety cap ({MAX_TEXTURE_DIMENSION}x{MAX_TEXTURE_DIMENSION})."
        )));
    }
    let rgba_bytes = (w as u64) * (h as u64) * 4;
    if rgba_bytes > MAX_TEXTURE_RGBA_BYTES {
        return Err(OptError::TextureSafety(format!(
            "Texture decoded RGBA size ({rgba_bytes} bytes) exceeds 256 MiB cap."
        )));
    }
    Ok((w, h))
}

fn read_le_u16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn read_le_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn read_le_i16(b: &[u8]) -> i16 {
    i16::from_le_bytes([b[0], b[1]])
}

fn read_le_f32(b: &[u8]) -> f32 {
    f32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn decode_component_normalized(
    slice: &[u8],
    ctype: gltf::accessor::DataType,
    normalized: bool,
) -> f32 {
    use gltf::accessor::DataType;
    match ctype {
        DataType::F32 => read_le_f32(slice),
        DataType::I8 => {
            let v = slice[0] as i8 as f32;
            if normalized { (v / 127.0).max(-1.0) } else { v }
        }
        DataType::U8 => {
            let v = slice[0] as f32;
            if normalized { v / 255.0 } else { v }
        }
        DataType::I16 => {
            let v = read_le_i16(slice) as f32;
            if normalized { (v / 32767.0).max(-1.0) } else { v }
        }
        DataType::U16 => {
            let v = read_le_u16(slice) as f32;
            if normalized { v / 65535.0 } else { v }
        }
        DataType::U32 => {
            let v = read_le_u32(slice) as f64;
            if normalized { (v / 4_294_967_295.0) as f32 } else { v as f32 }
        }
    }
}

fn view_slice_and_stride<'a>(
    view: &gltf::buffer::View<'a>,
    buffers: &'a [Vec<u8>],
    decoded_views: &'a HashMap<usize, Vec<u8>>,
) -> Result<(&'a [u8], Option<usize>), OptError> {
    if let Some(dec) = decoded_views.get(&view.index()) {
        return Ok((dec.as_slice(), view.stride()));
    }
    let buf = buffers.get(view.buffer().index()).ok_or_else(|| {
        OptError::Ingest(format!("Missing buffer {} for bufferView {}.", view.buffer().index(), view.index()))
    })?;
    let off = view.offset();
    let end = off.checked_add(view.length()).ok_or_else(|| {
        OptError::Ingest("BufferView offset+length overflow.".to_string())
    })?;
    if end > buf.len() {
        return Err(OptError::Ingest(format!(
            "BufferView {} out of buffer bounds ({end} > {}).",
            view.index(),
            buf.len()
        )));
    }
    Ok((&buf[off..end], view.stride()))
}

fn read_accessor_floats(
    acc: &gltf::Accessor<'_>,
    buffers: &[Vec<u8>],
    decoded_views: &HashMap<usize, Vec<u8>>,
) -> Result<Vec<f32>, OptError> {
    let dim = acc.dimensions().multiplicity();
    let count = acc.count();
    let comp_size = acc.data_type().size();
    let mut out = vec![0.0f32; count * dim];

    if let Some(view) = acc.view() {
        let (slice, view_stride) = view_slice_and_stride(&view, buffers, decoded_views)?;
        let stride = view_stride.unwrap_or(comp_size * dim);
        let base = acc.offset();
        let needed = base + count.saturating_sub(1) * stride + comp_size * dim;
        if count > 0 && needed > slice.len() {
            return Err(OptError::Ingest(format!(
                "Accessor {} exceeds bufferView {} length ({needed} > {}).",
                acc.index(),
                view.index(),
                slice.len()
            )));
        }
        for i in 0..count {
            let row = base + i * stride;
            for k in 0..dim {
                let p = row + k * comp_size;
                out[i * dim + k] =
                    decode_component_normalized(&slice[p..p + comp_size], acc.data_type(), acc.normalized());
            }
        }
    } else if acc.sparse().is_none() {
        return Err(OptError::Ingest(format!(
            "Accessor {} has neither bufferView nor sparse data.",
            acc.index()
        )));
    }

    if let Some(sparse) = acc.sparse() {
        let s_count = sparse.count();
        let idx_info = sparse.indices();
        let val_info = sparse.values();
        let (idx_slice, idx_view_stride) =
            view_slice_and_stride(&idx_info.view(), buffers, decoded_views)?;
        let (val_slice, val_view_stride) =
            view_slice_and_stride(&val_info.view(), buffers, decoded_views)?;
        let idx_comp_size = match idx_info.index_type() {
            gltf::accessor::sparse::IndexType::U8 => 1,
            gltf::accessor::sparse::IndexType::U16 => 2,
            gltf::accessor::sparse::IndexType::U32 => 4,
        };
        let idx_stride = idx_view_stride.unwrap_or(idx_comp_size);
        let val_stride = val_view_stride.unwrap_or(comp_size * dim);

        if s_count > 0 {
            let idx_needed = (s_count - 1)
                .checked_mul(idx_stride)
                .and_then(|n| idx_info.offset().checked_add(n))
                .and_then(|n| n.checked_add(idx_comp_size))
                .ok_or_else(|| OptError::Ingest("Sparse index accessor offset overflow.".to_string()))?;
            if idx_needed > idx_slice.len() {
                return Err(OptError::Ingest(format!(
                    "Sparse index accessor {} exceeds bufferView length ({idx_needed} > {}).",
                    acc.index(),
                    idx_slice.len()
                )));
            }
            let elem_bytes = comp_size.checked_mul(dim).ok_or_else(|| {
                OptError::Ingest("Sparse value element byte size overflow.".to_string())
            })?;
            let val_needed = (s_count - 1)
                .checked_mul(val_stride)
                .and_then(|n| val_info.offset().checked_add(n))
                .and_then(|n| n.checked_add(elem_bytes))
                .ok_or_else(|| OptError::Ingest("Sparse value accessor offset overflow.".to_string()))?;
            if val_needed > val_slice.len() {
                return Err(OptError::Ingest(format!(
                    "Sparse value accessor {} exceeds bufferView length ({val_needed} > {}).",
                    acc.index(),
                    val_slice.len()
                )));
            }
        }

        for s in 0..s_count {
            let ioff = idx_info.offset() + s * idx_stride;
            let target = match idx_info.index_type() {
                gltf::accessor::sparse::IndexType::U8 => idx_slice[ioff] as usize,
                gltf::accessor::sparse::IndexType::U16 => read_le_u16(&idx_slice[ioff..ioff + 2]) as usize,
                gltf::accessor::sparse::IndexType::U32 => read_le_u32(&idx_slice[ioff..ioff + 4]) as usize,
            };
            if target < count {
                let voff = val_info.offset() + s * val_stride;
                for k in 0..dim {
                    let p = voff + k * comp_size;
                    out[target * dim + k] = decode_component_normalized(
                        &val_slice[p..p + comp_size],
                        acc.data_type(),
                        acc.normalized(),
                    );
                }
            }
        }
    }

    Ok(out)
}

fn read_accessor_indices(
    acc: &gltf::Accessor<'_>,
    buffers: &[Vec<u8>],
    decoded_views: &HashMap<usize, Vec<u8>>,
) -> Result<Vec<u32>, OptError> {
    use gltf::accessor::DataType;
    let view = acc.view().ok_or_else(|| {
        OptError::Ingest(format!("Index accessor {} missing bufferView.", acc.index()))
    })?;
    let (slice, view_stride) = view_slice_and_stride(&view, buffers, decoded_views)?;
    let comp_size = acc.data_type().size();
    let stride = view_stride.unwrap_or(comp_size);
    let base = acc.offset();
    let count = acc.count();
    let needed = base + count.saturating_sub(1) * stride + comp_size;
    if count > 0 && needed > slice.len() {
        return Err(OptError::Ingest(format!(
            "Index accessor {} exceeds bufferView bounds.",
            acc.index()
        )));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let p = base + i * stride;
        let idx = match acc.data_type() {
            DataType::U8 => slice[p] as u32,
            DataType::U16 => read_le_u16(&slice[p..p + 2]) as u32,
            DataType::U32 => read_le_u32(&slice[p..p + 4]),
            other => {
                return Err(OptError::Ingest(format!(
                    "Unsupported index component type {other:?}."
                )))
            }
        };
        out.push(idx);
    }
    Ok(out)
}

fn compute_area_weighted_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut nrms = vec![[0.0f32; 3]; positions.len()];
    for &[i0u, i1u, i2u] in indices.as_chunks::<3>().0 {
        let (i0, i1, i2) = (i0u as usize, i1u as usize, i2u as usize);
        if i0 >= positions.len() || i1 >= positions.len() || i2 >= positions.len() {
            continue;
        }
        let a = positions[i0];
        let b = positions[i1];
        let c = positions[i2];
        let ux = b[0] - a[0];
        let uy = b[1] - a[1];
        let uz = b[2] - a[2];
        let vx = c[0] - a[0];
        let vy = c[1] - a[1];
        let vz = c[2] - a[2];
        let nx = uy * vz - uz * vy;
        let ny = uz * vx - ux * vz;
        let nz = ux * vy - uy * vx;
        for &idx in &[i0, i1, i2] {
            nrms[idx][0] += nx;
            nrms[idx][1] += ny;
            nrms[idx][2] += nz;
        }
    }
    for n in &mut nrms {
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if len > 1e-6 {
            n[0] /= len;
            n[1] /= len;
            n[2] /= len;
        } else {
            *n = [0.0, 1.0, 0.0];
        }
    }
    nrms
}

fn is_supported_required_extension(ext: &str) -> bool {
    matches!(
        ext,
        "EXT_meshopt_compression"
            | "EXT_texture_webp"
            | "KHR_texture_transform"
            | "EXT_mesh_gpu_instancing"
            | "KHR_mesh_quantization"
            | "KHR_lights_punctual"
            | "KHR_xmp_json_ld"
            | "KHR_xmp"
    ) || ext.starts_with("KHR_materials_")
}

fn is_stripped_on_export_extension(ext: &str) -> bool {
    ext.starts_with("KHR_materials_")
        || matches!(ext, "KHR_lights_punctual" | "KHR_xmp_json_ld" | "KHR_xmp")
}

pub fn load_gltf_or_glb(path: &Path, cancel: &CancelToken) -> Result<StageScene, OptError> {
    cancel.check()?;
    let file_bytes = fs::read(path)?;
    let gltf = Gltf::from_slice_without_validation(&file_bytes).map_err(|e| {
        OptError::Ingest(format!("Invalid glTF/GLB file: {e}"))
    })?;

    if !gltf.document.as_json().asset.version.starts_with('2') {
        return Err(OptError::Ingest(format!(
            "Unsupported glTF version '{}': glTF 2.0 required.",
            gltf.document.as_json().asset.version
        )));
    }

    for ext in gltf
        .document
        .extensions_required()
        .chain(gltf.document.extensions_used())
    {
        if ext == "KHR_draco_mesh_compression" || ext == "KHR_texture_basisu" {
            return Err(OptError::ForbiddenGltfExtension(ext.to_string()));
        }
    }

    let mut stripped_exts: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for ext in gltf.document.extensions_required() {
        if !is_supported_required_extension(ext) {
            return Err(OptError::Ingest(format!(
                "Unsupported required glTF extension '{ext}': re-export without '{ext}' to prevent silent geometry loss."
            )));
        }
        if is_stripped_on_export_extension(ext) {
            stripped_exts.insert(ext.to_string());
        }
    }
    for ext in gltf.document.extensions_used() {
        if is_stripped_on_export_extension(ext) {
            stripped_exts.insert(ext.to_string());
        }
    }

    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let bin_blob = gltf.blob.as_deref();

    // Load buffers
    let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(gltf.buffers().len());
    for buf in gltf.buffers() {
        cancel.check()?;
        let is_meshopt_fallback = buf
            .extensions()
            .and_then(|e| e.get("EXT_meshopt_compression"))
            .and_then(|v| v.get("fallback"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        match buf.source() {
            gltf::buffer::Source::Bin => {
                if is_meshopt_fallback {
                    buffers.push(Vec::new());
                } else {
                    let b = bin_blob.ok_or_else(|| {
                        OptError::Ingest("GLB BIN buffer referenced but BIN chunk is missing.".to_string())
                    })?;
                    buffers.push(b.to_vec());
                }
            }
            gltf::buffer::Source::Uri(uri) => {
                if uri.starts_with("data:") {
                    let (_, decoded) = decode_data_uri(uri)?;
                    buffers.push(decoded);
                } else if is_meshopt_fallback {
                    buffers.push(Vec::new());
                } else {
                    let safe_path = resolve_safe_relative_path(base_dir, uri)?;
                    buffers.push(fs::read(safe_path)?);
                }
            }
        }
    }

    // Pre-decode EXT_meshopt_compression bufferViews
    let mut decoded_views: HashMap<usize, Vec<u8>> = HashMap::new();
    let mut total_meshopt_decoded: usize = 0;
    for view in gltf.views() {
        cancel.check()?;
        let Some(ext) = view.extensions().and_then(|e| e.get("EXT_meshopt_compression")) else {
            continue;
        };
        let count = ext.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let stride = ext.get("byteStride").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let src_buf_idx = ext.get("buffer").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let byte_offset = ext.get("byteOffset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let byte_len = ext.get("byteLength").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let mode = ext
            .get("mode")
            .and_then(|v| v.as_str())
            .unwrap_or("ATTRIBUTES");
        let filter = ext
            .get("filter")
            .and_then(|v| v.as_str())
            .unwrap_or("NONE");

        let expected = count.saturating_mul(stride);
        if total_meshopt_decoded.saturating_add(expected) > MAX_MESHOPT_TOTAL_BYTES {
            return Err(OptError::TotalMeshoptCapExceeded {
                bytes: total_meshopt_decoded.saturating_add(expected),
                limit: MAX_MESHOPT_TOTAL_BYTES,
            });
        }
        let src_buf = buffers.get(src_buf_idx).ok_or_else(|| {
            OptError::Ingest(format!("Missing Meshopt source buffer {src_buf_idx}."))
        })?;
        let end = byte_offset.checked_add(byte_len).ok_or_else(|| {
            OptError::Ingest("Meshopt byteOffset+byteLength overflow.".to_string())
        })?;
        if end > src_buf.len() {
            return Err(OptError::Ingest(
                "EXT_meshopt_compression range exceeds buffer length.".to_string(),
            ));
        }
        let dec = decode_gltf_buffer(
            &src_buf[byte_offset..end],
            count,
            stride,
            mode,
            filter,
            MAX_MESHOPT_VIEW_BYTES,
        )?;
        total_meshopt_decoded += dec.len();
        decoded_views.insert(view.index(), dec);
    }

    // Load images with safety checks
    let mut textures: Vec<TexturePayload> = Vec::with_capacity(gltf.images().len());
    for img in gltf.images() {
        cancel.check()?;
        let (raw_bytes, mime_hint, name_hint) = match img.source() {
            gltf::image::Source::View { view, mime_type } => {
                let (slice, _) = view_slice_and_stride(&view, &buffers, &decoded_views)?;
                (
                    slice.to_vec(),
                    mime_type.to_string(),
                    img.name().unwrap_or("EmbeddedTexture").to_string(),
                )
            }
            gltf::image::Source::Uri { uri, mime_type } => {
                if uri.starts_with("data:") {
                    let (d_mime, bytes) = decode_data_uri(uri)?;
                    (
                        bytes,
                        mime_type.map(str::to_string).unwrap_or(d_mime),
                        img.name().unwrap_or("DataTexture").to_string(),
                    )
                } else {
                    let safe_path = resolve_safe_relative_path(base_dir, uri)?;
                    let bytes = fs::read(&safe_path)?;
                    (
                        bytes,
                        mime_type.unwrap_or("application/octet-stream").to_string(),
                        img.name().unwrap_or(uri).to_string(),
                    )
                }
            }
        };
        let (width, height) = inspect_texture_dimensions(&raw_bytes)?;
        let content_hash = fnv1a_64(&raw_bytes);
        textures.push(TexturePayload {
            name: name_hint,
            mime_type: mime_hint,
            raw_bytes,
            width,
            height,
            content_hash,
            is_linear_data: false,
        });
    }

    let parse_texture_transform = |ext_val: Option<&serde_json::Value>| -> Option<TextureTransformInfo> {
        let obj = ext_val?.as_object()?;
        let finite_or = |v: Option<&serde_json::Value>, default: f32| -> f32 {
            v.and_then(|x| x.as_f64())
                .map(|x| x as f32)
                .filter(|x| x.is_finite())
                .unwrap_or(default)
        };
        let offset = obj
            .get("offset")
            .and_then(|v| v.as_array())
            .filter(|a| a.len() >= 2)
            .map(|a| [finite_or(a.first(), 0.0), finite_or(a.get(1), 0.0)])
            .unwrap_or([0.0, 0.0]);
        let rotation = finite_or(obj.get("rotation"), 0.0);
        let scale = obj
            .get("scale")
            .and_then(|v| v.as_array())
            .filter(|a| a.len() >= 2)
            .map(|a| [finite_or(a.first(), 1.0), finite_or(a.get(1), 1.0)])
            .unwrap_or([1.0, 1.0]);
        let tex_coord = obj
            .get("texCoord")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);
        let tr = TextureTransformInfo {
            offset,
            rotation,
            scale,
            tex_coord,
        };
        Some(tr)
    };

    let num_textures = textures.len();
    let build_slot = |tex: gltf::Texture<'_>,
                      tex_coord: u32,
                      ext_transform: Option<&serde_json::Value>|
     -> Option<TextureSlotInfo> {
        let webp_src = tex
            .extensions()
            .and_then(|e| e.get("EXT_texture_webp"))
            .and_then(|v| v.get("source"))
            .and_then(|v| v.as_u64())
            .map(|i| i as usize);
        let image_index = webp_src.unwrap_or_else(|| tex.source().index());
        if image_index >= num_textures {
            return None;
        }
        let s = tex.sampler();
        let sampler = if s.index().is_some() {
            let st = StageSampler {
                mag_filter: s.mag_filter().map(|f| f.as_gl_enum()),
                min_filter: s.min_filter().map(|f| f.as_gl_enum()),
                wrap_s: s.wrap_s().as_gl_enum(),
                wrap_t: s.wrap_t().as_gl_enum(),
            };
            if st.is_default() { None } else { Some(st) }
        } else {
            None
        };
        Some(TextureSlotInfo {
            image_index,
            tex_coord,
            sampler,
            transform: parse_texture_transform(ext_transform),
        })
    };

    // Load materials
    let mut materials: Vec<StageMaterial> = Vec::with_capacity(gltf.materials().len());
    for mat in gltf.materials() {
        let pbr = mat.pbr_metallic_roughness();
        let base_tex = pbr.base_color_texture().and_then(|info| {
            build_slot(
                info.texture(),
                info.tex_coord(),
                info.extension_value("KHR_texture_transform"),
            )
        });
        let (normal_tex, normal_scale) = match mat.normal_texture() {
            Some(info) => (
                build_slot(
                    info.texture(),
                    info.tex_coord(),
                    info.extension_value("KHR_texture_transform"),
                ),
                info.scale(),
            ),
            None => (None, 1.0),
        };
        let mr_tex = pbr.metallic_roughness_texture().and_then(|info| {
            build_slot(
                info.texture(),
                info.tex_coord(),
                info.extension_value("KHR_texture_transform"),
            )
        });
        let (occ_tex, occ_strength) = match mat.occlusion_texture() {
            Some(info) => (
                build_slot(
                    info.texture(),
                    info.tex_coord(),
                    info.extension_value("KHR_texture_transform"),
                ),
                info.strength(),
            ),
            None => (None, 1.0),
        };
        let emissive_tex = mat.emissive_texture().and_then(|info| {
            build_slot(
                info.texture(),
                info.tex_coord(),
                info.extension_value("KHR_texture_transform"),
            )
        });

        for slot in [&normal_tex, &mr_tex, &occ_tex].into_iter().flatten() {
            if let Some(payload) = textures.get_mut(slot.image_index) {
                payload.is_linear_data = true;
            }
        }

        let alpha_mode = match mat.alpha_mode() {
            gltf::material::AlphaMode::Opaque => AlphaMode::Opaque,
            gltf::material::AlphaMode::Mask => AlphaMode::Mask,
            gltf::material::AlphaMode::Blend => AlphaMode::Blend,
        };
        materials.push(StageMaterial {
            name: mat
                .name()
                .map(str::to_string)
                .unwrap_or_else(|| format!("Material_{}", mat.index().unwrap_or(0))),
            base_color_factor: pbr.base_color_factor(),
            roughness_factor: pbr.roughness_factor(),
            metallic_factor: pbr.metallic_factor(),
            emissive_factor: mat.emissive_factor(),
            alpha_mode,
            alpha_cutoff: mat.alpha_cutoff().unwrap_or(0.5),
            double_sided: mat.double_sided(),
            base_color_texture: base_tex,
            normal_texture: normal_tex,
            normal_scale,
            metallic_roughness_texture: mr_tex,
            occlusion_texture: occ_tex,
            occlusion_strength: occ_strength,
            emissive_texture: emissive_tex,
        });
    }
    if materials.is_empty() {
        materials.push(StageMaterial::default());
    }

    // Track animated nodes
    let mut animated_nodes: HashSet<usize> = HashSet::new();
    for anim in gltf.animations() {
        for ch in anim.channels() {
            animated_nodes.insert(ch.target().node().index());
        }
    }
    for skin in gltf.skins() {
        for j in skin.joints() {
            animated_nodes.insert(j.index());
        }
    }

    // Extract primitives -> StageMesh (one StageMesh per (gltf_mesh, primitive))
    let mut meshes: Vec<StageMesh> = Vec::new();
    let mut mesh_prim_map: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut has_morph_or_skin = gltf.skins().len() > 0;

    for g_mesh in gltf.meshes() {
        cancel.check()?;
        let base_name = g_mesh
            .name()
            .map(str::to_string)
            .unwrap_or_else(|| format!("Mesh_{}", g_mesh.index()));
        let mut prim_indices = Vec::new();
        let prim_count = g_mesh.primitives().len();

        for (pi, prim) in g_mesh.primitives().enumerate() {
            if prim
                .extensions()
                .and_then(|e| e.get("KHR_draco_mesh_compression"))
                .is_some()
            {
                return Err(OptError::ForbiddenGltfExtension(
                    "KHR_draco_mesh_compression".to_string(),
                ));
            }
            let Some(pos_acc) = prim.get(&gltf::Semantic::Positions) else {
                continue;
            };
            let pos_flat = read_accessor_floats(&pos_acc, &buffers, &decoded_views)?;
            let v_count = pos_acc.count();
            if v_count == 0 {
                continue;
            }
            let mut positions = Vec::with_capacity(v_count);
            for &[x, y, z] in pos_flat.as_chunks::<3>().0 {
                positions.push([x, y, z]);
            }

            let raw_indices = match prim.indices() {
                Some(idx_acc) => read_accessor_indices(&idx_acc, &buffers, &decoded_views)?,
                None => (0..v_count as u32).collect(),
            };
            let mut tri_indices = Vec::new();
            match prim.mode() {
                gltf::mesh::Mode::Triangles => {
                    for c in raw_indices.as_chunks::<3>().0 {
                        tri_indices.extend_from_slice(c);
                    }
                }
                gltf::mesh::Mode::TriangleStrip => {
                    for i in 2..raw_indices.len() {
                        if i % 2 == 0 {
                            tri_indices.extend_from_slice(&[
                                raw_indices[i - 2],
                                raw_indices[i - 1],
                                raw_indices[i],
                            ]);
                        } else {
                            tri_indices.extend_from_slice(&[
                                raw_indices[i - 1],
                                raw_indices[i - 2],
                                raw_indices[i],
                            ]);
                        }
                    }
                }
                gltf::mesh::Mode::TriangleFan => {
                    for i in 2..raw_indices.len() {
                        tri_indices.extend_from_slice(&[
                            raw_indices[0],
                            raw_indices[i - 1],
                            raw_indices[i],
                        ]);
                    }
                }
                _ => continue,
            }
            if tri_indices.is_empty() {
                continue;
            }

            let normals = if let Some(nrm_acc) = prim.get(&gltf::Semantic::Normals) {
                let n_flat = read_accessor_floats(&nrm_acc, &buffers, &decoded_views)?;
                let is_quantized = nrm_acc.data_type() != gltf::accessor::DataType::F32;
                let mut n = Vec::with_capacity(v_count);
                for &[nx, ny, nz] in n_flat.as_chunks::<3>().0 {
                    if is_quantized {
                        let len = (nx * nx + ny * ny + nz * nz).sqrt();
                        if len.is_finite() && len > 1e-6 {
                            n.push([nx / len, ny / len, nz / len]);
                        } else {
                            n.push([0.0, 1.0, 0.0]);
                        }
                    } else {
                        n.push([nx, ny, nz]);
                    }
                }
                n
            } else {
                compute_area_weighted_normals(&positions, &tri_indices)
            };

            let uvs = if let Some(uv_acc) = prim.get(&gltf::Semantic::TexCoords(0)) {
                let u_flat = read_accessor_floats(&uv_acc, &buffers, &decoded_views)?;
                let mut u = Vec::with_capacity(v_count);
                for &[u0, v0] in u_flat.as_chunks::<2>().0 {
                    u.push([u0, v0]);
                }
                u
            } else {
                vec![[0.0, 0.0]; v_count]
            };

            let uvs_1 = if let Some(uv1_acc) = prim.get(&gltf::Semantic::TexCoords(1)) {
                if uv1_acc.dimensions() == gltf::accessor::Dimensions::Vec2
                    && uv1_acc.count() == v_count
                {
                    let u1_flat = read_accessor_floats(&uv1_acc, &buffers, &decoded_views)?;
                    u1_flat.as_chunks::<2>().0.to_vec()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            let tangents = if let Some(tan_acc) = prim.get(&gltf::Semantic::Tangents) {
                if tan_acc.dimensions() == gltf::accessor::Dimensions::Vec4
                    && tan_acc.count() == v_count
                {
                    let t_flat = read_accessor_floats(&tan_acc, &buffers, &decoded_views)?;
                    let mut t_out = Vec::with_capacity(v_count);
                    for &[tx, ty, tz, tw] in t_flat.as_chunks::<4>().0 {
                        let len = (tx * tx + ty * ty + tz * tz).sqrt();
                        let (nx, ny, nz) = if len.is_finite() && len > 1e-6 {
                            (tx / len, ty / len, tz / len)
                        } else {
                            (1.0, 0.0, 0.0)
                        };
                        let w = if tw < 0.0 { -1.0 } else { 1.0 };
                        t_out.push([nx, ny, nz, w]);
                    }
                    t_out
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            let colors = if let Some(col_acc) = prim.get(&gltf::Semantic::Colors(0)) {
                if col_acc.count() == v_count {
                    match col_acc.dimensions() {
                        gltf::accessor::Dimensions::Vec4 => {
                            let c_flat = read_accessor_floats(&col_acc, &buffers, &decoded_views)?;
                            c_flat.as_chunks::<4>().0.to_vec()
                        }
                        gltf::accessor::Dimensions::Vec3 => {
                            let c_flat = read_accessor_floats(&col_acc, &buffers, &decoded_views)?;
                            c_flat
                                .as_chunks::<3>()
                                .0
                                .iter()
                                .map(|&[r, g, b]| [r, g, b, 1.0])
                                .collect()
                        }
                        _ => Vec::new(),
                    }
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            let has_skin_or_morph = prim.morph_targets().len() > 0
                || prim.get(&gltf::Semantic::Joints(0)).is_some();
            if has_skin_or_morph {
                has_morph_or_skin = true;
            }

            let mesh_name = if prim_count > 1 {
                format!("{base_name} / {pi}")
            } else {
                base_name.clone()
            };
            let id = meshes.len();
            meshes.push(StageMesh {
                id,
                name: mesh_name,
                positions,
                normals,
                uvs,
                uvs_1,
                tangents,
                colors,
                indices: tri_indices,
                material_index: prim.material().index().or(Some(0)),
                has_skin_or_morph,
            });
            prim_indices.push(id);
        }
        mesh_prim_map.insert(g_mesh.index(), prim_indices);
    }

    // Build StageNode hierarchy preserving transforms & mesh instancing (including EXT_mesh_gpu_instancing)
    let accessors_vec: Vec<gltf::Accessor<'_>> = gltf.accessors().collect();
    const MAX_GPU_INSTANCES_PER_NODE: usize = 500_000;
    let mut nodes: Vec<StageNode> = Vec::with_capacity(gltf.nodes().len());
    for nd in gltf.nodes() {
        let m4 = nd.transform().matrix();
        let flat = [
            m4[0][0], m4[0][1], m4[0][2], m4[0][3],
            m4[1][0], m4[1][1], m4[1][2], m4[1][3],
            m4[2][0], m4[2][1], m4[2][2], m4[2][3],
            m4[3][0], m4[3][1], m4[3][2], m4[3][3],
        ];
        let is_anim = animated_nodes.contains(&nd.index()) || nd.skin().is_some();
        if nd.skin().is_some() {
            has_morph_or_skin = true;
        }
        let mut gpu_instances = Vec::new();
        if let Some(ext_inst) = nd.extensions().and_then(|e| e.get("EXT_mesh_gpu_instancing")) {
            let attrs = ext_inst
                .get("attributes")
                .and_then(|v| v.as_object())
                .ok_or_else(|| {
                    OptError::Ingest(format!(
                        "EXT_mesh_gpu_instancing on node {} missing 'attributes' object.",
                        nd.index()
                    ))
                })?;
            let get_acc = |key: &str, expected: gltf::accessor::Dimensions| -> Result<Option<(usize, Vec<f32>)>, OptError> {
                let Some(val) = attrs.get(key) else {
                    return Ok(None);
                };
                let acc_idx = val.as_u64().ok_or_else(|| {
                    OptError::Ingest(format!(
                        "EXT_mesh_gpu_instancing '{key}' on node {} is not an accessor index.",
                        nd.index()
                    ))
                })? as usize;
                let acc = accessors_vec.get(acc_idx).ok_or_else(|| {
                    OptError::Ingest(format!(
                        "EXT_mesh_gpu_instancing '{key}' accessor {acc_idx} out of bounds."
                    ))
                })?;
                if acc.dimensions() != expected {
                    return Err(OptError::Ingest(format!(
                        "EXT_mesh_gpu_instancing '{key}' on node {} has invalid dimension {:?} (expected {expected:?}).",
                        nd.index(),
                        acc.dimensions()
                    )));
                }
                let cnt = acc.count();
                if cnt == 0 || cnt > MAX_GPU_INSTANCES_PER_NODE {
                    return Err(OptError::Ingest(format!(
                        "EXT_mesh_gpu_instancing '{key}' on node {} has invalid instance count {cnt}.",
                        nd.index()
                    )));
                }
                let floats = read_accessor_floats(acc, &buffers, &decoded_views)?;
                Ok(Some((cnt, floats)))
            };
            let t_opt = get_acc("TRANSLATION", gltf::accessor::Dimensions::Vec3)?;
            let r_opt = get_acc("ROTATION", gltf::accessor::Dimensions::Vec4)?;
            let s_opt = get_acc("SCALE", gltf::accessor::Dimensions::Vec3)?;
            let counts: Vec<usize> = [
                t_opt.as_ref().map(|x| x.0),
                r_opt.as_ref().map(|x| x.0),
                s_opt.as_ref().map(|x| x.0),
            ]
            .into_iter()
            .flatten()
            .collect();
            let Some(&inst_count) = counts.first() else {
                return Err(OptError::Ingest(format!(
                    "EXT_mesh_gpu_instancing on node {} has no TRANSLATION/ROTATION/SCALE attributes.",
                    nd.index()
                )));
            };
            if counts.iter().any(|&c| c != inst_count) {
                return Err(OptError::Ingest(format!(
                    "EXT_mesh_gpu_instancing on node {} has mismatched attribute accessor counts.",
                    nd.index()
                )));
            }
            gpu_instances.reserve(inst_count);
            for k in 0..inst_count {
                let translation = match &t_opt {
                    Some((_, d)) => {
                        let [x, y, z] = [d[k * 3], d[k * 3 + 1], d[k * 3 + 2]];
                        if x.is_finite() && y.is_finite() && z.is_finite() {
                            [x, y, z]
                        } else {
                            return Err(OptError::Ingest(format!(
                                "EXT_mesh_gpu_instancing TRANSLATION contains non-finite value on node {}.",
                                nd.index()
                            )));
                        }
                    }
                    None => [0.0, 0.0, 0.0],
                };
                let rotation = match &r_opt {
                    Some((_, d)) => {
                        let [qx, qy, qz, qw] = [d[k * 4], d[k * 4 + 1], d[k * 4 + 2], d[k * 4 + 3]];
                        let qlen = (qx * qx + qy * qy + qz * qz + qw * qw).sqrt();
                        if qlen.is_finite() && qlen > 1e-8 {
                            [qx / qlen, qy / qlen, qz / qlen, qw / qlen]
                        } else {
                            [0.0, 0.0, 0.0, 1.0]
                        }
                    }
                    None => [0.0, 0.0, 0.0, 1.0],
                };
                let scale = match &s_opt {
                    Some((_, d)) => {
                        let [sx, sy, sz] = [d[k * 3], d[k * 3 + 1], d[k * 3 + 2]];
                        if sx.is_finite() && sy.is_finite() && sz.is_finite() {
                            [sx, sy, sz]
                        } else {
                            return Err(OptError::Ingest(format!(
                                "EXT_mesh_gpu_instancing SCALE contains non-finite value on node {}.",
                                nd.index()
                            )));
                        }
                    }
                    None => [1.0, 1.0, 1.0],
                };
                gpu_instances.push(GpuInstanceTrs {
                    translation,
                    rotation,
                    scale,
                });
            }
        }
        let children: Vec<usize> = nd.children().map(|c| c.index()).collect();
        nodes.push(StageNode {
            name: nd
                .name()
                .map(str::to_string)
                .unwrap_or_else(|| format!("Node_{}", nd.index())),
            matrix: flat,
            mesh_index: None,
            children,
            is_animated: is_anim,
            gpu_instances,
        });
    }

    // Attach primitives to nodes (multi-primitive meshes spawn identity child nodes)
    let identity = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ];
    for nd in gltf.nodes() {
        let Some(g_mesh) = nd.mesh() else { continue };
        let Some(prims) = mesh_prim_map.get(&g_mesh.index()) else {
            continue;
        };
        if prims.is_empty() {
            continue;
        }
        let is_anim = nodes[nd.index()].is_animated;
        let inst_clone = if prims.len() > 1 {
            nodes[nd.index()].gpu_instances.clone()
        } else {
            Vec::new()
        };
        if is_anim {
            for &mi in prims {
                meshes[mi].has_skin_or_morph = true;
            }
        }
        nodes[nd.index()].mesh_index = Some(prims[0]);
        for &extra_mi in &prims[1..] {
            let child_idx = nodes.len();
            nodes.push(StageNode {
                name: meshes[extra_mi].name.clone(),
                matrix: identity,
                mesh_index: Some(extra_mi),
                children: Vec::new(),
                is_animated: is_anim,
                gpu_instances: inst_clone.clone(),
            });
            nodes[nd.index()].children.push(child_idx);
        }
    }

    let root_nodes: Vec<usize> = gltf
        .default_scene()
        .or_else(|| gltf.scenes().next())
        .map(|sc| sc.nodes().map(|n| n.index()).collect())
        .unwrap_or_else(|| (0..nodes.len()).collect());

    let has_animations = gltf.animations().len() > 0 || has_morph_or_skin;
    let mut warnings = Vec::new();
    if !stripped_exts.is_empty() {
        let joined: Vec<&str> = stripped_exts.iter().map(String::as_str).collect();
        warnings.push(format!(
            "Input uses glTF extension(s) not preserved on export ({}): geometry is preserved, but those material/lighting extension properties are stripped in the output GLB.",
            joined.join(", ")
        ));
    }
    if has_animations {
        let is_glb = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("glb"));
        let msg = if is_glb {
            "Input contains skins/animations/morph targets: GLB optimize preserves original hierarchy, skins, animation tracks, morph targets, and extras in-place (skipping simplification and static merge)."
        } else {
            "Input contains skins/animations/morph targets: T1 v1.0 targets static architectural stages and hard-locks animated meshes without preserving skeletal animation tracks."
        };
        warnings.push(msg.to_string());
    }

    if meshes.is_empty() {
        return Err(OptError::InvalidGeometry(
            "No valid triangle meshes found in glTF/GLB.".to_string(),
        ));
    }

    Ok(StageScene {
        name: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Stage")
            .to_string(),
        root_nodes,
        nodes,
        meshes,
        materials,
        textures,
        has_animations,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glb_writer::encode_scene_glb;

    #[test]
    fn reingests_already_meshopt_compressed_glb() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_reingest_glb");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let glb_path = dir.join("meshopt.glb");

        let src = StageScene {
            name: "MeshoptSrc".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "Node0".to_string(),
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
                name: "Mesh0".to_string(),
                positions: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
                normals: vec![[0.0, 0.0, 1.0]; 3],
                uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                uvs_1: vec![],
                tangents: vec![],
                colors: vec![],
                indices: vec![0, 1, 2],
                material_index: Some(0),
                has_skin_or_morph: false,
            }],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let bytes = encode_scene_glb(&src, &[]).unwrap();
        fs::write(&glb_path, bytes).unwrap();

        let loaded = load_gltf_or_glb(&glb_path, &CancelToken::new()).unwrap();
        assert_eq!(loaded.meshes.len(), 1);
        assert_eq!(loaded.meshes[0].tri_count(), 1);
        assert_eq!(loaded.meshes[0].positions.len(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_truncated_sparse_accessor_without_panicking() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_sparse_oob");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let gltf_path = dir.join("bad_sparse.gltf");
        // 2-byte bufferView 0 cannot hold 2 U16 sparse indices (needs 4 bytes)
        let gltf_json = r#"{
            "asset": {"version": "2.0"},
            "buffers": [{"uri": "data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", "byteLength": 24}],
            "bufferViews": [
                {"buffer": 0, "byteOffset": 0, "byteLength": 2},
                {"buffer": 0, "byteOffset": 0, "byteLength": 24}
            ],
            "accessors": [{
                "componentType": 5126,
                "count": 3,
                "type": "VEC3",
                "sparse": {
                    "count": 2,
                    "indices": {"bufferView": 0, "componentType": 5123},
                    "values": {"bufferView": 1}
                }
            }],
            "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}]
        }"#;
        fs::write(&gltf_path, gltf_json).unwrap();

        let res = load_gltf_or_glb(&gltf_path, &CancelToken::new());
        assert!(matches!(res, Err(OptError::Ingest(_))));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_malformed_secondary_attribute_dimensions_and_non_finite_transform() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_bad_secondary_attrs");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let gltf_path = dir.join("bad_secondary.gltf");
        // 3 vertices * VEC3 = 36 bytes; 3 indices * U16 = 6 bytes; 1x1 PNG texture
        let raw_bin: Vec<u8> = [
            0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0,
        ]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .chain([0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()))
        .collect();
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw_bin);
        let tiny_png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let gltf_json = format!(
            r#"{{
                "asset": {{"version": "2.0"}},
                "buffers": [{{"uri": "data:application/octet-stream;base64,{b64}", "byteLength": {}}}],
                "bufferViews": [
                    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
                    {{"buffer": 0, "byteOffset": 36, "byteLength": 6}}
                ],
                "accessors": [
                    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}},
                    {{"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}}
                ],
                "images": [{{"uri": "data:image/png;base64,{tiny_png_b64}"}}],
                "textures": [{{"source": 0}}],
                "materials": [{{
                    "pbrMetallicRoughness": {{
                        "baseColorTexture": {{
                            "index": 0,
                            "extensions": {{
                                "KHR_texture_transform": {{
                                    "offset": [1e40, 0.25],
                                    "rotation": 1e40,
                                    "scale": [1e40, 2.0]
                                }}
                            }}
                        }}
                    }}
                }}],
                "meshes": [{{
                    "primitives": [{{
                        "attributes": {{
                            "POSITION": 0,
                            "TEXCOORD_1": 0,
                            "TANGENT": 0
                        }},
                        "indices": 1,
                        "material": 0
                    }}]
                }}]
            }}"#,
            raw_bin.len()
        );
        fs::write(&gltf_path, gltf_json).unwrap();

        let scene = load_gltf_or_glb(&gltf_path, &CancelToken::new()).unwrap();
        assert!(scene.meshes[0].uvs_1.is_empty(), "non-VEC2 TEXCOORD_1 must be ignored");
        assert!(scene.meshes[0].tangents.is_empty(), "non-VEC4 TANGENT must be ignored");
        let tr = scene.materials[0]
            .base_color_texture
            .as_ref()
            .unwrap()
            .transform
            .unwrap();
        assert!(tr.offset.iter().all(|v| v.is_finite()) && tr.rotation.is_finite() && tr.scale.iter().all(|v| v.is_finite()));
        assert_eq!(tr.offset, [0.0, 0.25]);
        assert_eq!(tr.scale, [1.0, 2.0]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase4_ext_mesh_gpu_instancing_roundtrip_and_unknown_required_ext_rejected() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_phase4_inst_rt");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Unknown extensionsRequired MUST fail clearly instead of silently dropping geometry
        let bad_ext_path = dir.join("unknown_req.gltf");
        fs::write(
            &bad_ext_path,
            r#"{
                "asset": {"version": "2.0"},
                "extensionsUsed": ["EXT_made_up_geometry"],
                "extensionsRequired": ["EXT_made_up_geometry"],
                "buffers": [],
                "meshes": []
            }"#,
        )
        .unwrap();
        let err = load_gltf_or_glb(&bad_ext_path, &CancelToken::new()).unwrap_err();
        assert!(
            matches!(&err, OptError::Ingest(msg) if msg.contains("EXT_made_up_geometry")),
            "Expected Ingest error naming EXT_made_up_geometry, got: {err:?}"
        );

        // 2. EXT_mesh_gpu_instancing with normalized I16 ROTATION roundtrips through reader + writer
        let pos: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let idx: [u16; 3] = [0, 1, 2];
        let tr: [f32; 9] = [0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 4.0, 1.0, 0.0];
        // Normalized I16 quaternions: identity, 90deg Y, identity
        let s2 = (std::f32::consts::FRAC_1_SQRT_2 * 32767.0).round() as i16;
        let rot_i16: [i16; 12] = [0, 0, 0, 32767, 0, s2, 0, s2, 0, 0, 0, 32767];
        let sc: [f32; 9] = [1.0, 1.0, 1.0, 2.0, 2.0, 2.0, -1.0, 1.0, 1.0];

        let mut bin = Vec::new();
        let push_aligned = |bin: &mut Vec<u8>, bytes: &[u8]| -> (usize, usize) {
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let off = bin.len();
            bin.extend_from_slice(bytes);
            (off, bytes.len())
        };
        let to_bytes_f32 = |s: &[f32]| -> Vec<u8> { s.iter().flat_map(|f| f.to_le_bytes()).collect() };
        let to_bytes_u16 = |s: &[u16]| -> Vec<u8> { s.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let to_bytes_i16 = |s: &[i16]| -> Vec<u8> { s.iter().flat_map(|v| v.to_le_bytes()).collect() };

        let (p_o, p_l) = push_aligned(&mut bin, &to_bytes_f32(&pos));
        let (i_o, i_l) = push_aligned(&mut bin, &to_bytes_u16(&idx));
        let (t_o, t_l) = push_aligned(&mut bin, &to_bytes_f32(&tr));
        let (r_o, r_l) = push_aligned(&mut bin, &to_bytes_i16(&rot_i16));
        let (s_o, s_l) = push_aligned(&mut bin, &to_bytes_f32(&sc));
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bin);

        let inst_path = dir.join("inst_i16.gltf");
        let gltf_json = format!(
            r#"{{
                "asset": {{"version": "2.0"}},
                "extensionsUsed": ["EXT_mesh_gpu_instancing"],
                "extensionsRequired": ["EXT_mesh_gpu_instancing"],
                "buffers": [{{"uri": "data:application/octet-stream;base64,{b64}", "byteLength": {}}}],
                "bufferViews": [
                    {{"buffer": 0, "byteOffset": {p_o}, "byteLength": {p_l}}},
                    {{"buffer": 0, "byteOffset": {i_o}, "byteLength": {i_l}}},
                    {{"buffer": 0, "byteOffset": {t_o}, "byteLength": {t_l}}},
                    {{"buffer": 0, "byteOffset": {r_o}, "byteLength": {r_l}}},
                    {{"buffer": 0, "byteOffset": {s_o}, "byteLength": {s_l}}}
                ],
                "accessors": [
                    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}},
                    {{"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}},
                    {{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC3"}},
                    {{"bufferView": 3, "componentType": 5122, "normalized": true, "count": 3, "type": "VEC4"}},
                    {{"bufferView": 4, "componentType": 5126, "count": 3, "type": "VEC3"}}
                ],
                "meshes": [{{"name": "Tri", "primitives": [{{"attributes": {{"POSITION": 0}}, "indices": 1}}]}}],
                "nodes": [{{
                    "name": "InstTri",
                    "mesh": 0,
                    "extensions": {{
                        "EXT_mesh_gpu_instancing": {{
                            "attributes": {{"TRANSLATION": 2, "ROTATION": 3, "SCALE": 4}}
                        }}
                    }}
                }}],
                "scenes": [{{"nodes": [0]}}],
                "scene": 0
            }}"#,
            bin.len()
        );
        fs::write(&inst_path, gltf_json).unwrap();

        let scene = load_gltf_or_glb(&inst_path, &CancelToken::new()).unwrap();
        assert_eq!(scene.nodes[0].gpu_instances.len(), 3);
        assert_eq!(scene.nodes[0].gpu_instances[1].translation, [2.0, 0.0, 0.0]);
        assert!((scene.nodes[0].gpu_instances[1].rotation[1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3);
        assert_eq!(scene.nodes[0].gpu_instances[2].scale, [-1.0, 1.0, 1.0]);

        // Re-export with Meshopt + EXT_mesh_gpu_instancing and re-read
        let out_bytes = encode_scene_glb(&scene, &[]).unwrap();
        let out_path = dir.join("roundtrip.glb");
        fs::write(&out_path, &out_bytes).unwrap();
        let reloaded = load_gltf_or_glb(&out_path, &CancelToken::new()).unwrap();
        assert_eq!(reloaded.nodes[0].gpu_instances.len(), 3);
        assert_eq!(reloaded.nodes[0].gpu_instances[2].scale, [-1.0, 1.0, 1.0]);
        assert!((reloaded.nodes[0].gpu_instances[1].rotation[3] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase4b_accepts_quantization_normalized_and_unnormalized_plus_material_light_exts() {
        use base64::Engine;
        let dir = std::env::temp_dir().join("alpha_mesh_opt_phase4b_exts");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let push_aligned = |bin: &mut Vec<u8>, bytes: &[u8]| -> (usize, usize) {
            while !bin.len().is_multiple_of(4) {
                bin.push(0);
            }
            let off = bin.len();
            bin.extend_from_slice(bytes);
            (off, bytes.len())
        };

        // 1. KHR_mesh_quantization with:
        //    - Mesh 0: normalized I16 POSITION (stride 8) + normalized I8 NORMAL (stride 4) + normalized U16 TEXCOORD_0
        //    - Mesh 1: unnormalized I16 POSITION (normalized: false, stride 8) + unnormalized U16 TEXCOORD_0
        //    - Mesh 2: unnormalized U8 POSITION (normalized: false, stride 4)
        //    - Mesh 3: unnormalized I8 POSITION (normalized: false, stride 4)
        let mut bin = Vec::new();
        let pos_i16_norm: [i16; 12] = [0, 0, 0, 0, 32767, 0, 0, 0, 0, 32767, 0, 0];
        let nrm_i8_norm: [i8; 12] = [0, 0, 127, 0, 0, 0, 127, 0, 0, 0, 127, 0];
        let uv_u16_norm: [u16; 6] = [0, 0, 65535, 0, 0, 65535];
        let pos_i16_raw: [i16; 12] = [-100, 0, 0, 0, 300, 0, 0, 0, 0, 200, 50, 0];
        let uv_u16_raw: [u16; 6] = [0, 0, 2, 0, 0, 3];
        let pos_u8_raw: [u8; 12] = [0, 0, 0, 0, 10, 0, 0, 0, 0, 20, 0, 0];
        let pos_i8_raw: [i8; 12] = [-5, 0, 0, 0, 15, 0, 0, 0, 0, 25, 0, 0];
        let idx: [u16; 3] = [0, 1, 2];

        let (p0_o, p0_l) = push_aligned(&mut bin, &pos_i16_norm.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>());
        let (n0_o, n0_l) = push_aligned(&mut bin, &nrm_i8_norm.iter().map(|&v| v as u8).collect::<Vec<_>>());
        let (u0_o, u0_l) = push_aligned(&mut bin, &uv_u16_norm.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>());
        let (p1_o, p1_l) = push_aligned(&mut bin, &pos_i16_raw.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>());
        let (u1_o, u1_l) = push_aligned(&mut bin, &uv_u16_raw.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>());
        let (p2_o, p2_l) = push_aligned(&mut bin, &pos_u8_raw);
        let (p3_o, p3_l) = push_aligned(&mut bin, &pos_i8_raw.iter().map(|&v| v as u8).collect::<Vec<_>>());
        let (ix_o, ix_l) = push_aligned(&mut bin, &idx.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>());

        let b64 = base64::engine::general_purpose::STANDARD.encode(&bin);
        let q_path = dir.join("quant_all.gltf");
        fs::write(
            &q_path,
            format!(
                r#"{{
                    "asset": {{"version": "2.0"}},
                    "extensionsUsed": ["KHR_mesh_quantization", "KHR_materials_unlit", "KHR_materials_ior", "KHR_lights_punctual"],
                    "extensionsRequired": ["KHR_mesh_quantization", "KHR_materials_unlit", "KHR_materials_ior", "KHR_lights_punctual"],
                    "buffers": [{{"uri": "data:application/octet-stream;base64,{b64}", "byteLength": {}}}],
                    "bufferViews": [
                        {{"buffer": 0, "byteOffset": {p0_o}, "byteLength": {p0_l}, "byteStride": 8}},
                        {{"buffer": 0, "byteOffset": {n0_o}, "byteLength": {n0_l}, "byteStride": 4}},
                        {{"buffer": 0, "byteOffset": {u0_o}, "byteLength": {u0_l}}},
                        {{"buffer": 0, "byteOffset": {p1_o}, "byteLength": {p1_l}, "byteStride": 8}},
                        {{"buffer": 0, "byteOffset": {u1_o}, "byteLength": {u1_l}}},
                        {{"buffer": 0, "byteOffset": {p2_o}, "byteLength": {p2_l}, "byteStride": 4}},
                        {{"buffer": 0, "byteOffset": {p3_o}, "byteLength": {p3_l}, "byteStride": 4}},
                        {{"buffer": 0, "byteOffset": {ix_o}, "byteLength": {ix_l}}}
                    ],
                    "accessors": [
                        {{"bufferView": 0, "componentType": 5122, "normalized": true, "count": 3, "type": "VEC3"}},
                        {{"bufferView": 1, "componentType": 5120, "normalized": true, "count": 3, "type": "VEC3"}},
                        {{"bufferView": 2, "componentType": 5123, "normalized": true, "count": 3, "type": "VEC2"}},
                        {{"bufferView": 3, "componentType": 5122, "normalized": false, "count": 3, "type": "VEC3"}},
                        {{"bufferView": 4, "componentType": 5123, "normalized": false, "count": 3, "type": "VEC2"}},
                        {{"bufferView": 5, "componentType": 5121, "normalized": false, "count": 3, "type": "VEC3"}},
                        {{"bufferView": 6, "componentType": 5120, "normalized": false, "count": 3, "type": "VEC3"}},
                        {{"bufferView": 7, "componentType": 5123, "count": 3, "type": "SCALAR"}}
                    ],
                    "materials": [{{
                        "pbrMetallicRoughness": {{"baseColorFactor": [1, 1, 1, 1]}},
                        "extensions": {{"KHR_materials_unlit": {{}}, "KHR_materials_ior": {{"ior": 1.45}}}}
                    }}],
                    "meshes": [
                        {{"name": "NormI16", "primitives": [{{"attributes": {{"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}}, "indices": 7, "material": 0}}]}},
                        {{"name": "RawI16", "primitives": [{{"attributes": {{"POSITION": 3, "TEXCOORD_0": 4}}, "indices": 7, "material": 0}}]}},
                        {{"name": "RawU8", "primitives": [{{"attributes": {{"POSITION": 5}}, "indices": 7, "material": 0}}]}},
                        {{"name": "RawI8", "primitives": [{{"attributes": {{"POSITION": 6}}, "indices": 7, "material": 0}}]}}
                    ],
                    "nodes": [
                        {{"name": "N0", "mesh": 0, "scale": [4, 4, 4]}},
                        {{"name": "N1", "mesh": 1, "scale": [0.01, 0.01, 0.01]}},
                        {{"name": "N2", "mesh": 2}},
                        {{"name": "N3", "mesh": 3}}
                    ],
                    "scenes": [{{"nodes": [0, 1, 2, 3]}}],
                    "scene": 0
                }}"#,
                bin.len()
            ),
        )
        .unwrap();

        let scene = load_gltf_or_glb(&q_path, &CancelToken::new()).unwrap();
        assert_eq!(scene.meshes.len(), 4);
        assert_eq!(scene.meshes[0].positions[1], [1.0, 0.0, 0.0]);
        assert_eq!(scene.meshes[0].positions[2], [0.0, 1.0, 0.0]);
        assert!((scene.meshes[0].normals[0][2] - 1.0).abs() < 1e-5);
        assert_eq!(scene.meshes[0].uvs[1], [1.0, 0.0]);
        assert_eq!(scene.meshes[1].positions[0], [-100.0, 0.0, 0.0]);
        assert_eq!(scene.meshes[1].positions[1], [300.0, 0.0, 0.0]);
        assert_eq!(scene.meshes[1].positions[2], [0.0, 200.0, 50.0]);
        assert_eq!(scene.meshes[1].uvs[2], [0.0, 3.0]);
        assert_eq!(scene.meshes[2].positions[1], [10.0, 0.0, 0.0]);
        assert_eq!(scene.meshes[2].positions[2], [0.0, 20.0, 0.0]);
        assert_eq!(scene.meshes[3].positions[0], [-5.0, 0.0, 0.0]);
        assert_eq!(scene.meshes[3].positions[2], [0.0, 25.0, 0.0]);
        assert!(
            scene.warnings.iter().any(|w| {
                w.contains("KHR_materials_unlit")
                    && w.contains("KHR_materials_ior")
                    && w.contains("KHR_lights_punctual")
            }),
            "expected warning listing stripped extensions, got: {:?}",
            scene.warnings
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

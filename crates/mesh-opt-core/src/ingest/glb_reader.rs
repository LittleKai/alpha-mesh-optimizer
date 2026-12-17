use crate::ingest::resolve_safe_relative_path;
use crate::meshopt_facade::decode_gltf_buffer;
use crate::types::{
    fnv1a_64, AlphaMode, CancelToken, OptError, StageMaterial, StageMesh, StageNode,
    StageSampler, StageScene, TexturePayload, TextureSlotInfo, TextureTransformInfo,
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
                let mut n = Vec::with_capacity(v_count);
                for &[nx, ny, nz] in n_flat.as_chunks::<3>().0 {
                    n.push([nx, ny, nz]);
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
                indices: tri_indices,
                material_index: prim.material().index().or(Some(0)),
                has_skin_or_morph,
            });
            prim_indices.push(id);
        }
        mesh_prim_map.insert(g_mesh.index(), prim_indices);
    }

    // Build StageNode hierarchy preserving transforms & mesh instancing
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
    if has_animations {
        warnings.push(
            "Input contains skins/animations/morph targets: T1 v1.0 targets static architectural stages and hard-locks animated meshes without preserving skeletal animation tracks."
                .to_string(),
        );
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
            }],
            meshes: vec![StageMesh {
                id: 0,
                name: "Mesh0".to_string(),
                positions: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
                normals: vec![[0.0, 0.0, 1.0]; 3],
                uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                uvs_1: vec![],
                tangents: vec![],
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
}

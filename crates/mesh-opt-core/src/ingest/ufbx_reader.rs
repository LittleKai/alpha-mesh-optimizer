use crate::ingest::resolve_safe_relative_path;
use crate::types::{
    fnv1a_64, AlphaMode, CancelToken, OptError, StageMaterial, StageMesh, StageNode, StageScene,
    TexturePayload, TextureSlotInfo, MAX_TEXTURE_DIMENSION, MAX_TEXTURE_RGBA_BYTES,
};
use image::ImageReader;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::ptr;
use std::slice;

#[repr(C)]
struct AlphaUfbxScene {
    _private: [u8; 0],
}

type AlphaStreamReadFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> usize;
type AlphaStreamSkipFn = unsafe extern "C" fn(*mut c_void, usize) -> bool;
type AlphaStreamSizeFn = unsafe extern "C" fn(*mut c_void) -> u64;
type AlphaStreamCloseFn = unsafe extern "C" fn(*mut c_void);
type AlphaOpenFileFn = unsafe extern "C" fn(
    *mut c_void,
    *const u8,
    usize,
    *mut Option<AlphaStreamReadFn>,
    *mut Option<AlphaStreamSkipFn>,
    *mut Option<AlphaStreamSizeFn>,
    *mut Option<AlphaStreamCloseFn>,
    *mut *mut c_void,
) -> bool;

#[repr(C)]
struct AlphaUfbxStreamCallbacks {
    read_fn: Option<AlphaStreamReadFn>,
    skip_fn: Option<AlphaStreamSkipFn>,
    size_fn: Option<AlphaStreamSizeFn>,
    close_fn: Option<AlphaStreamCloseFn>,
    stream_user: *mut c_void,
    open_file_fn: Option<AlphaOpenFileFn>,
    open_file_user: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AlphaUfbxMeshPart {
    material_index: i32,
    tri_offset: u32,
    tri_count: u32,
}

#[repr(C)]
struct AlphaUfbxNodeInfo {
    name: *const u8,
    name_len: usize,
    parent_index: i32,
    mesh_index: i32,
    node_to_parent: [f32; 16],
    geometry_to_node: [f32; 16],
    visible: bool,
    is_root: bool,
    has_geometry_transform: bool,
    material_indices: *const i32,
    material_count: usize,
}

#[repr(C)]
struct AlphaUfbxMaterialInfo {
    name: *const u8,
    name_len: usize,
    base_color: [f32; 4],
    roughness: f32,
    metallic: f32,
    emissive: [f32; 3],
    opacity: f32,
    double_sided: bool,
    base_color_texture_index: i32,
}

#[repr(C)]
struct AlphaUfbxTextureInfo {
    filename: *const u8,
    filename_len: usize,
    relative_filename: *const u8,
    relative_filename_len: usize,
    content: *const u8,
    content_len: usize,
}

extern "C" {
    fn alpha_ufbx_load_stream(
        callbacks: *const AlphaUfbxStreamCallbacks,
        hint_filename: *const u8,
        hint_filename_len: usize,
        is_obj: bool,
        temp_mem_limit: u64,
        result_mem_limit: u64,
        err_buf: *mut u8,
        err_buf_len: usize,
    ) -> *mut AlphaUfbxScene;
    fn alpha_ufbx_free(scene: *mut AlphaUfbxScene);
    fn alpha_ufbx_has_animations(scene: *const AlphaUfbxScene) -> bool;
    fn alpha_ufbx_node_count(scene: *const AlphaUfbxScene) -> usize;
    fn alpha_ufbx_get_node(
        scene: *const AlphaUfbxScene,
        idx: usize,
        out: *mut AlphaUfbxNodeInfo,
    ) -> bool;
    fn alpha_ufbx_mesh_count(scene: *const AlphaUfbxScene) -> usize;
    fn alpha_ufbx_extract_mesh(
        scene: *const AlphaUfbxScene,
        mesh_idx: usize,
        out_name: *mut *const u8,
        out_name_len: *mut usize,
        out_has_deformers: *mut bool,
        out_positions: *mut *mut f32,
        out_normals: *mut *mut f32,
        out_uvs: *mut *mut f32,
        out_corner_count: *mut usize,
        out_parts: *mut *mut AlphaUfbxMeshPart,
        out_part_count: *mut usize,
    ) -> bool;
    fn alpha_ufbx_free_extracted_mesh(
        positions: *mut f32,
        normals: *mut f32,
        uvs: *mut f32,
        parts: *mut AlphaUfbxMeshPart,
    );
    fn alpha_ufbx_material_count(scene: *const AlphaUfbxScene) -> usize;
    fn alpha_ufbx_get_material(
        scene: *const AlphaUfbxScene,
        idx: usize,
        out: *mut AlphaUfbxMaterialInfo,
    ) -> bool;
    fn alpha_ufbx_texture_count(scene: *const AlphaUfbxScene) -> usize;
    fn alpha_ufbx_get_texture(
        scene: *const AlphaUfbxScene,
        idx: usize,
        out: *mut AlphaUfbxTextureInfo,
    ) -> bool;
}

struct SceneGuard(*mut AlphaUfbxScene);

impl Drop for SceneGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { alpha_ufbx_free(self.0) };
            self.0 = ptr::null_mut();
        }
    }
}

struct StreamState {
    reader: BufReader<File>,
    file_len: u64,
    cancel: CancelToken,
}

struct OpenFileCtx {
    base_dir: PathBuf,
    cancel: CancelToken,
}

unsafe extern "C" fn rust_stream_read(user: *mut c_void, data: *mut c_void, size: usize) -> usize {
    if user.is_null() || data.is_null() || size == 0 {
        return 0;
    }
    let state = &mut *(user as *mut StreamState);
    if state.cancel.is_cancelled() {
        return usize::MAX;
    }
    let buf = slice::from_raw_parts_mut(data as *mut u8, size);
    let mut total = 0;
    while total < size {
        if state.cancel.is_cancelled() {
            return usize::MAX;
        }
        match state.reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return usize::MAX,
        }
    }
    total
}

unsafe extern "C" fn rust_stream_skip(user: *mut c_void, size: usize) -> bool {
    if user.is_null() {
        return false;
    }
    let state = &mut *(user as *mut StreamState);
    if state.cancel.is_cancelled() {
        return false;
    }
    state.reader.seek(SeekFrom::Current(size as i64)).is_ok()
}

unsafe extern "C" fn rust_stream_size(user: *mut c_void) -> u64 {
    if user.is_null() {
        return u64::MAX;
    }
    let state = &*(user as *mut StreamState);
    state.file_len
}

unsafe extern "C" fn rust_stream_close(user: *mut c_void) {
    if !user.is_null() {
        drop(Box::from_raw(user as *mut StreamState));
    }
}

unsafe extern "C" fn rust_open_external_file(
    user: *mut c_void,
    path_ptr: *const u8,
    path_len: usize,
    out_read: *mut Option<AlphaStreamReadFn>,
    out_skip: *mut Option<AlphaStreamSkipFn>,
    out_size: *mut Option<AlphaStreamSizeFn>,
    out_close: *mut Option<AlphaStreamCloseFn>,
    out_stream_user: *mut *mut c_void,
) -> bool {
    if user.is_null() || path_ptr.is_null() || path_len == 0 {
        return false;
    }
    let ctx = &*(user as *const OpenFileCtx);
    if ctx.cancel.is_cancelled() {
        return false;
    }
    let raw = slice::from_raw_parts(path_ptr, path_len);
    let Ok(rel_str) = std::str::from_utf8(raw) else {
        return false;
    };
    let clean = rel_str.trim_matches('\0');
    // ufbx may pass a path resolved relative to hint_filename; extract suffix after base_dir or treat as relative
    let candidate = if let Ok(p) = resolve_safe_relative_path(&ctx.base_dir, clean) {
        p
    } else {
        // Check if clean already starts with base_dir
        let p_clean = Path::new(clean);
        let Ok(canon_base) = ctx.base_dir.canonicalize() else {
            return false;
        };
        let Ok(canon_p) = p_clean.canonicalize() else {
            return false;
        };
        if !canon_p.starts_with(&canon_base) {
            return false;
        }
        canon_p
    };

    let Ok(file) = File::open(&candidate) else {
        return false;
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let stream_box = Box::new(StreamState {
        reader: BufReader::with_capacity(64 * 1024, file),
        file_len,
        cancel: ctx.cancel.clone(),
    });
    *out_read = Some(rust_stream_read);
    *out_skip = Some(rust_stream_skip);
    *out_size = Some(rust_stream_size);
    *out_close = Some(rust_stream_close);
    *out_stream_user = Box::into_raw(stream_box) as *mut c_void;
    true
}

unsafe fn c_str_lossy(ptr: *const u8, len: usize, fallback: &str) -> String {
    if ptr.is_null() || len == 0 {
        return fallback.to_string();
    }
    let s = String::from_utf8_lossy(slice::from_raw_parts(ptr, len))
        .trim()
        .to_string();
    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}

fn mat3_det(m: &[f32; 16]) -> f32 {
    m[0] * (m[5] * m[10] - m[6] * m[9])
        - m[4] * (m[1] * m[10] - m[2] * m[9])
        + m[8] * (m[1] * m[6] - m[2] * m[5])
}

fn transform_pos(m: &[f32; 16], p: [f32; 3]) -> [f32; 3] {
    [
        m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12],
        m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13],
        m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14],
    ]
}

fn transform_normal(m: &[f32; 16], n: [f32; 3], flip: bool) -> [f32; 3] {
    let a00 = m[0];
    let a01 = m[4];
    let a02 = m[8];
    let a10 = m[1];
    let a11 = m[5];
    let a12 = m[9];
    let a20 = m[2];
    let a21 = m[6];
    let a22 = m[10];

    let c00 = a11 * a22 - a12 * a21;
    let c01 = a12 * a20 - a10 * a22;
    let c02 = a10 * a21 - a11 * a20;
    let c10 = a02 * a21 - a01 * a22;
    let c11 = a00 * a22 - a02 * a20;
    let c12 = a01 * a20 - a00 * a21;
    let c20 = a01 * a12 - a02 * a11;
    let c21 = a02 * a10 - a00 * a12;
    let c22 = a00 * a11 - a01 * a10;

    let sg = if flip { -1.0 } else { 1.0 };
    let tx = (c00 * n[0] + c01 * n[1] + c02 * n[2]) * sg;
    let ty = (c10 * n[0] + c11 * n[1] + c12 * n[2]) * sg;
    let tz = (c20 * n[0] + c21 * n[1] + c22 * n[2]) * sg;
    let len = (tx * tx + ty * ty + tz * tz).sqrt();
    if len > 1e-6 {
        [tx / len, ty / len, tz / len]
    } else {
        [0.0, 1.0, 0.0]
    }
}

fn transform_tangent(m: &[f32; 16], t: [f32; 4], flip: bool) -> [f32; 4] {
    let tx = m[0] * t[0] + m[4] * t[1] + m[8] * t[2];
    let ty = m[1] * t[0] + m[5] * t[1] + m[9] * t[2];
    let tz = m[2] * t[0] + m[6] * t[1] + m[10] * t[2];
    let len = (tx * tx + ty * ty + tz * tz).sqrt();
    let w = if flip { -t[3] } else { t[3] };
    if len > 1e-6 && len.is_finite() {
        [tx / len, ty / len, tz / len, w]
    } else {
        [1.0, 0.0, 0.0, w]
    }
}

fn bake_geometry_transform(mesh: &StageMesh, geom: &[f32; 16], new_id: usize) -> StageMesh {
    let det = mat3_det(geom);
    let flip = det < 0.0;
    let positions: Vec<[f32; 3]> = mesh.positions.iter().map(|&p| transform_pos(geom, p)).collect();
    let normals: Vec<[f32; 3]> = mesh
        .normals
        .iter()
        .map(|&n| transform_normal(geom, n, flip))
        .collect();
    let tangents: Vec<[f32; 4]> = mesh
        .tangents
        .iter()
        .map(|&t| transform_tangent(geom, t, flip))
        .collect();
    let mut indices = mesh.indices.clone();
    if flip {
        for tri in indices.as_chunks_mut::<3>().0 {
            tri.swap(1, 2);
        }
    }
    StageMesh {
        id: new_id,
        name: mesh.name.clone(),
        positions,
        normals,
        uvs: mesh.uvs.clone(),
        uvs_1: mesh.uvs_1.clone(),
        tangents,
        colors: mesh.colors.clone(),
        indices,
        material_index: mesh.material_index,
        has_skin_or_morph: mesh.has_skin_or_morph,
    }
}

fn inspect_dims(bytes: &[u8]) -> Result<(u32, u32), OptError> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| OptError::TextureSafety(format!("Failed to guess image format: {e}")))?;
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| OptError::TextureSafety(format!("Failed to read image dimensions: {e}")))?;
    if w == 0 || h == 0 || w > MAX_TEXTURE_DIMENSION || h > MAX_TEXTURE_DIMENSION {
        return Err(OptError::TextureSafety(format!(
            "Texture dimensions {w}x{h} exceed safety cap ({MAX_TEXTURE_DIMENSION})."
        )));
    }
    let rgba = (w as u64) * (h as u64) * 4;
    if rgba > MAX_TEXTURE_RGBA_BYTES {
        return Err(OptError::TextureSafety(format!(
            "Texture RGBA size ({rgba}) exceeds 256 MiB cap."
        )));
    }
    Ok((w, h))
}

pub fn load_fbx_or_obj(
    path: &Path,
    is_obj: bool,
    memory_limit_bytes: usize,
    cancel: &CancelToken,
) -> Result<StageScene, OptError> {
    cancel.check()?;
    let file = File::open(path)?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let stream_box = Box::new(StreamState {
        reader: BufReader::with_capacity(128 * 1024, file),
        file_len,
        cancel: cancel.clone(),
    });
    let stream_raw = Box::into_raw(stream_box) as *mut c_void;
    let mut open_ctx = OpenFileCtx {
        base_dir: base_dir.clone(),
        cancel: cancel.clone(),
    };

    let callbacks = AlphaUfbxStreamCallbacks {
        read_fn: Some(rust_stream_read),
        skip_fn: Some(rust_stream_skip),
        size_fn: Some(rust_stream_size),
        close_fn: Some(rust_stream_close),
        stream_user: stream_raw,
        open_file_fn: Some(rust_open_external_file),
        open_file_user: (&mut open_ctx as *mut OpenFileCtx) as *mut c_void,
    };

    let hint_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("model.fbx");
    let half_limit = (memory_limit_bytes / 2).max(16 * 1024 * 1024) as u64;
    let mut err_buf = [0u8; 512];

    let raw_scene = unsafe {
        alpha_ufbx_load_stream(
            &callbacks,
            hint_name.as_ptr(),
            hint_name.len(),
            is_obj,
            half_limit,
            half_limit,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    };

    if cancel.is_cancelled() {
        if !raw_scene.is_null() {
            unsafe { alpha_ufbx_free(raw_scene) };
        }
        return Err(OptError::Cancelled);
    }

    if raw_scene.is_null() {
        let nul_pos = err_buf.iter().position(|&b| b == 0).unwrap_or(err_buf.len());
        let msg = String::from_utf8_lossy(&err_buf[..nul_pos]).to_string();
        if msg.to_ascii_lowercase().contains("memory limit") {
            return Err(OptError::MemoryLimitExceeded(msg));
        }
        return Err(OptError::Ingest(if msg.is_empty() {
            "ufbx failed to parse input file.".to_string()
        } else {
            msg
        }));
    }

    let scene_guard = SceneGuard(raw_scene);
    let scene_ptr = scene_guard.0;
    let mut warnings: Vec<String> = Vec::new();

    // 1. Textures (embedded or strictly confined relative file)
    let tex_count = unsafe { alpha_ufbx_texture_count(scene_ptr) };
    let mut textures: Vec<TexturePayload> = Vec::new();
    let mut ufbx_tex_to_stage: HashMap<usize, usize> = HashMap::new();

    for ti in 0..tex_count {
        cancel.check()?;
        let mut info = std::mem::MaybeUninit::<AlphaUfbxTextureInfo>::uninit();
        let ok = unsafe { alpha_ufbx_get_texture(scene_ptr, ti, info.as_mut_ptr()) };
        if !ok {
            continue;
        }
        let info = unsafe { info.assume_init() };
        let bytes_opt: Option<(Vec<u8>, String)> = if !info.content.is_null() && info.content_len > 0
        {
            let slice = unsafe { slice::from_raw_parts(info.content, info.content_len) };
            let name = unsafe { c_str_lossy(info.relative_filename, info.relative_filename_len, "EmbeddedTex") };
            Some((slice.to_vec(), name))
        } else {
            let rel = unsafe { c_str_lossy(info.relative_filename, info.relative_filename_len, "") };
            let abs = unsafe { c_str_lossy(info.filename, info.filename_len, "") };
            let candidate = if !rel.is_empty() { rel } else { abs };
            if candidate.is_empty() {
                None
            } else if let Ok(safe_p) = resolve_safe_relative_path(&base_dir, &candidate) {
                fs::read(&safe_p).ok().map(|b| (b, candidate))
            } else {
                // Also try bare filename in base_dir for FBX files exported with foreign absolute texture paths
                let file_only = Path::new(&candidate)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                if !file_only.is_empty() {
                    if let Ok(safe_p) = resolve_safe_relative_path(&base_dir, file_only) {
                        fs::read(&safe_p).ok().map(|b| (b, file_only.to_string()))
                    } else {
                        warnings.push(format!("Skipped unsafe or missing external texture: {candidate}"));
                        None
                    }
                } else {
                    None
                }
            }
        };

        if let Some((raw_bytes, name)) = bytes_opt {
            match inspect_dims(&raw_bytes) {
                Ok((w, h)) => {
                    let hash = fnv1a_64(&raw_bytes);
                    let st_idx = textures.len();
                    textures.push(TexturePayload {
                        name,
                        mime_type: "application/octet-stream".to_string(),
                        raw_bytes,
                        width: w,
                        height: h,
                        content_hash: hash,
                        is_linear_data: false,
                    });
                    ufbx_tex_to_stage.insert(ti, st_idx);
                }
                Err(e) => {
                    warnings.push(format!("Skipped texture '{name}': {e}"));
                }
            }
        }
    }

    // 2. Materials
    let mat_count = unsafe { alpha_ufbx_material_count(scene_ptr) };
    let mut materials: Vec<StageMaterial> = Vec::with_capacity(mat_count.max(1));
    for mi in 0..mat_count {
        let mut minfo = std::mem::MaybeUninit::<AlphaUfbxMaterialInfo>::uninit();
        if !unsafe { alpha_ufbx_get_material(scene_ptr, mi, minfo.as_mut_ptr()) } {
            continue;
        }
        let minfo = unsafe { minfo.assume_init() };
        let name = unsafe { c_str_lossy(minfo.name, minfo.name_len, &format!("Material_{mi}")) };
        let base_tex = if minfo.base_color_texture_index >= 0 {
            ufbx_tex_to_stage
                .get(&(minfo.base_color_texture_index as usize))
                .copied()
                .map(TextureSlotInfo::new)
        } else {
            None
        };
        let alpha_mode = if minfo.opacity < 0.99 {
            AlphaMode::Blend
        } else {
            AlphaMode::Opaque
        };
        materials.push(StageMaterial {
            name,
            base_color_factor: minfo.base_color,
            roughness_factor: minfo.roughness,
            metallic_factor: minfo.metallic,
            emissive_factor: minfo.emissive,
            alpha_mode,
            alpha_cutoff: 0.5,
            double_sided: minfo.double_sided,
            base_color_texture: base_tex,
            ..Default::default()
        });
    }
    if materials.is_empty() {
        materials.push(StageMaterial::default());
    }

    // 3. Meshes (split by material part)
    let raw_mesh_count = unsafe { alpha_ufbx_mesh_count(scene_ptr) };
    let mut meshes: Vec<StageMesh> = Vec::new();
    let mut ufbx_mesh_parts_map: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut any_deformers = unsafe { alpha_ufbx_has_animations(scene_ptr) };

    for rmi in 0..raw_mesh_count {
        cancel.check()?;
        let mut name_ptr: *const u8 = ptr::null();
        let mut name_len: usize = 0;
        let mut has_def = false;
        let mut pos_ptr: *mut f32 = ptr::null_mut();
        let mut nrm_ptr: *mut f32 = ptr::null_mut();
        let mut uv_ptr: *mut f32 = ptr::null_mut();
        let mut corner_count: usize = 0;
        let mut parts_ptr: *mut AlphaUfbxMeshPart = ptr::null_mut();
        let mut part_count: usize = 0;

        let ok = unsafe {
            alpha_ufbx_extract_mesh(
                scene_ptr,
                rmi,
                &mut name_ptr,
                &mut name_len,
                &mut has_def,
                &mut pos_ptr,
                &mut nrm_ptr,
                &mut uv_ptr,
                &mut corner_count,
                &mut parts_ptr,
                &mut part_count,
            )
        };
        if !ok {
            return Err(OptError::Ingest(format!(
                "Failed extracting mesh #{rmi} from ufbx scene."
            )));
        }

        if has_def {
            any_deformers = true;
        }
        let base_name = unsafe { c_str_lossy(name_ptr, name_len, &format!("Mesh_{rmi}")) };

        if corner_count == 0 || part_count == 0 || pos_ptr.is_null() {
            unsafe {
                alpha_ufbx_free_extracted_mesh(pos_ptr, nrm_ptr, uv_ptr, parts_ptr);
            }
            continue;
        }

        let pos_slice = unsafe { slice::from_raw_parts(pos_ptr, corner_count * 3) };
        let nrm_slice = unsafe { slice::from_raw_parts(nrm_ptr, corner_count * 3) };
        let uv_slice = unsafe { slice::from_raw_parts(uv_ptr, corner_count * 2) };
        let parts_slice = unsafe { slice::from_raw_parts(parts_ptr, part_count) };

        let mut created = Vec::new();
        for (pi, part) in parts_slice.iter().enumerate() {
            let tri_start = part.tri_offset as usize;
            let tri_count = part.tri_count as usize;
            if tri_count == 0 {
                continue;
            }
            let c_start = tri_start * 3;
            let c_end = (tri_start + tri_count) * 3;
            if c_end > corner_count {
                continue;
            }
            let c_len = c_end - c_start;
            let mut positions = Vec::with_capacity(c_len);
            let mut normals = Vec::with_capacity(c_len);
            let mut uvs = Vec::with_capacity(c_len);
            for c in c_start..c_end {
                positions.push([
                    pos_slice[c * 3],
                    pos_slice[c * 3 + 1],
                    pos_slice[c * 3 + 2],
                ]);
                normals.push([
                    nrm_slice[c * 3],
                    nrm_slice[c * 3 + 1],
                    nrm_slice[c * 3 + 2],
                ]);
                uvs.push([uv_slice[c * 2], uv_slice[c * 2 + 1]]);
            }
            let indices: Vec<u32> = (0..c_len as u32).collect();
            let mat_idx = if part.material_index >= 0
                && (part.material_index as usize) < materials.len()
            {
                Some(part.material_index as usize)
            } else {
                Some(0)
            };
            let part_name = if part_count > 1 {
                format!("{base_name} / {pi}")
            } else {
                base_name.clone()
            };
            let id = meshes.len();
            meshes.push(StageMesh {
                id,
                name: part_name,
                positions,
                normals,
                uvs,
                uvs_1: Vec::new(),
                tangents: Vec::new(),
                colors: Vec::new(),
                indices,
                material_index: mat_idx,
                has_skin_or_morph: has_def,
            });
            created.push(id);
        }

        unsafe {
            alpha_ufbx_free_extracted_mesh(pos_ptr, nrm_ptr, uv_ptr, parts_ptr);
        }
        ufbx_mesh_parts_map.insert(rmi, created);
    }

    // 4. Nodes + geometry_to_node baking
    let node_count = unsafe { alpha_ufbx_node_count(scene_ptr) };
    let mut nodes: Vec<StageNode> = Vec::with_capacity(node_count);
    let mut raw_nodes_meta: Vec<(i32, i32, bool, [f32; 16], bool)> = Vec::with_capacity(node_count);

    for ni in 0..node_count {
        let mut ninfo = std::mem::MaybeUninit::<AlphaUfbxNodeInfo>::uninit();
        if !unsafe { alpha_ufbx_get_node(scene_ptr, ni, ninfo.as_mut_ptr()) } {
            continue;
        }
        let ninfo = unsafe { ninfo.assume_init() };
        let name = unsafe { c_str_lossy(ninfo.name, ninfo.name_len, &format!("Node_{ni}")) };
        nodes.push(StageNode {
            name,
            matrix: ninfo.node_to_parent,
            mesh_index: None,
            children: Vec::new(),
            is_animated: false,
            gpu_instances: Vec::new(),
        });
        raw_nodes_meta.push((
            ninfo.parent_index,
            ninfo.mesh_index,
            ninfo.has_geometry_transform,
            ninfo.geometry_to_node,
            ninfo.visible,
        ));
    }

    let mut root_nodes = Vec::new();
    let mut seen_children: HashSet<usize> = HashSet::new();
    for (ni, meta) in raw_nodes_meta.iter().enumerate() {
        let parent_idx = meta.0;
        if parent_idx >= 0 && (parent_idx as usize) < nodes.len() && parent_idx as usize != ni {
            if seen_children.insert(ni) {
                nodes[parent_idx as usize].children.push(ni);
            }
        } else {
            root_nodes.push(ni);
        }
    }

    let identity = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ];
    for (ni, &(_, raw_mesh_idx, has_geom_xf, geom_mat, visible)) in raw_nodes_meta.iter().enumerate() {
        if !visible || raw_mesh_idx < 0 {
            continue;
        }
        let Some(part_ids) = ufbx_mesh_parts_map.get(&(raw_mesh_idx as usize)) else {
            continue;
        };
        if part_ids.is_empty() {
            continue;
        }
        let need_bake = has_geom_xf || mat3_det(&geom_mat) < 0.0;
        let mut attached_ids = Vec::with_capacity(part_ids.len());
        for &pid in part_ids {
            if need_bake {
                let baked_id = meshes.len();
                let baked = bake_geometry_transform(&meshes[pid], &geom_mat, baked_id);
                meshes.push(baked);
                attached_ids.push(baked_id);
            } else {
                attached_ids.push(pid);
            }
        }
        nodes[ni].mesh_index = Some(attached_ids[0]);
        for &extra in &attached_ids[1..] {
            let child_idx = nodes.len();
            nodes.push(StageNode {
                name: meshes[extra].name.clone(),
                matrix: identity,
                mesh_index: Some(extra),
                children: Vec::new(),
                is_animated: false,
                gpu_instances: Vec::new(),
            });
            nodes[ni].children.push(child_idx);
        }
    }

    // Explicitly free ufbx AST now
    drop(scene_guard);

    // Compact meshes to only those referenced by visible nodes (drops unbaked originals & hidden meshes)
    let mut remap: Vec<Option<usize>> = vec![None; meshes.len()];
    let mut slots: Vec<Option<StageMesh>> = meshes.into_iter().map(Some).collect();
    let mut compact_meshes: Vec<StageMesh> = Vec::with_capacity(slots.len());
    for nd in &mut nodes {
        if let Some(old_mi) = nd.mesh_index {
            let new_mi = match remap.get(old_mi).and_then(|&v| v) {
                Some(existing) => existing,
                None => {
                    let Some(mut mesh) = slots.get_mut(old_mi).and_then(Option::take) else {
                        nd.mesh_index = None;
                        continue;
                    };
                    let idx = compact_meshes.len();
                    mesh.id = idx;
                    compact_meshes.push(mesh);
                    remap[old_mi] = Some(idx);
                    idx
                }
            };
            nd.mesh_index = Some(new_mi);
        }
    }
    meshes = compact_meshes;

    if meshes.is_empty() {
        return Err(OptError::InvalidGeometry(
            "No valid triangle meshes found in FBX/OBJ file.".to_string(),
        ));
    }

    if any_deformers {
        warnings.push(
            "Input contains skins/animations/morph targets: T1 v1.0 targets static architectural stages and hard-locks animated meshes without preserving skeletal animation tracks."
                .to_string(),
        );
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
        has_animations: any_deformers,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_orphan_unbaked_meshes_after_geometry_transform_baking() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_ufbx_orphan_bake");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fbx_path = dir.join("geom_xf.fbx");
        let fbx_ascii = r#"; FBX 7.4.0 project file
FBXHeaderExtension:  {
    FBXHeaderVersion: 1003
    FBXVersion: 7400
}
Objects:  {
    Geometry: 1001, "Geometry::Box", "Mesh" {
        Vertices: *12 {
            a: 0,0,0, 2,0,0, 2,2,0, 0,2,0
        }
        PolygonVertexIndex: *6 {
            a: 0,1,-3, 0,2,-4
        }
    }
    Model: 1002, "Model::BakedProp", "Mesh" {
        Version: 232
        Properties70:  {
            P: "GeometricTranslation", "Vector3D", "Vector", "",10,0,0
        }
    }
}
Connections:  {
    C: "OO",1001,1002
    C: "OO",1002,0
}
"#;
        fs::write(&fbx_path, fbx_ascii).unwrap();
        let scene = load_fbx_or_obj(&fbx_path, false, 64 * 1024 * 1024, &CancelToken::new()).unwrap();
        assert_eq!(scene.meshes.len(), 1, "unbaked raw mesh must be pruned");
        assert_eq!(scene.meshes[0].id, 0);
        let prop_node = scene.nodes.iter().find(|n| n.name == "BakedProp").expect("BakedProp node");
        assert_eq!(prop_node.mesh_index, Some(0));
        assert!((scene.meshes[0].positions[0][0] - 10.0).abs() < 1e-3);

        let _ = fs::remove_dir_all(&dir);
    }
}

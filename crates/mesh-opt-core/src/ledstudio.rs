use crate::analyze::analyze_scene;
use crate::glb_writer::write_bytes_atomic;
use crate::ingest::load_stage_scene;
use crate::meshopt_facade::{encode_index_bytes_v1, encode_vertex_bytes_v0};
use crate::pipeline::{ensure_distinct_paths, optimize_loaded_scene};
use crate::texture::process_textures_with_format;
use crate::types::{
    fnv1a_64, AlphaOptimizerStamp, AnalysisReport, CancelToken, JobConfig, OptError,
    OptimizationReport, ProgressEvent, StageScene, TexturePayload, MAX_MESHOPT_TOTAL_BYTES,
    MAX_MESHOPT_VIEW_BYTES, WEB_PROFILE_VERSION,
};
use aes_gcm::aead::{rand_core::RngCore, Aead, KeyInit, OsRng, Payload};
use aes_gcm::Aes256Gcm;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use pbkdf2::pbkdf2_hmac;
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const PAK_MAGIC: &[u8; 8] = b"LUMIPAK1";
const ENC_MAGIC: &[u8; 8] = b"LUMIENC1";
const KIND_PROJECT: u8 = 1;
const KIND_STAGEPACK: u8 = 2;
const FLAG_GZIP: u8 = 1;
const PAK_HEADER_BYTES: usize = 20;
const ENC_HEADER_BYTES: usize = 48;
const MIN_ITERATIONS: u32 = 10_000;
const MAX_ITERATIONS: u32 = 2_000_000;
const FALLBACK_SEED: u32 = 0x6d2b_79f5;
pub const MAX_LEDSTUDIO_BYTES: usize = 450 * 1024 * 1024;
const MAX_WEB_SAVE_BYTES: usize = 300 * 1024 * 1024;
const MAX_CUSTOM_CHAR_GLB_BYTES: usize = 16 * 1024 * 1024;

const GLB_MAGIC: u32 = 0x4654_6C67;
const CHUNK_JSON: u32 = 0x4E4F_534A;
const CHUNK_BIN: u32 = 0x004E_4942;

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerFormat {
    Plain,
    Gzip,
    LumiPak {
        kind: u8,
        compressed: bool,
    },
    LumiEnc {
        kind: u8,
        compressed: bool,
        iterations: u32,
    },
}

impl ContainerFormat {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Gzip => "gzip",
            Self::LumiPak { .. } => "LUMIPAK1",
            Self::LumiEnc { .. } => "LUMIENC1",
        }
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, OptError> {
        let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), seq));
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn xor_mask_bytes(src: &[u8], seed: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut s = if seed == 0 { FALLBACK_SEED } else { seed };
    for (i, &b) in src.iter().enumerate() {
        if (i & 3) == 0 {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
        }
        out.push(b ^ (((s >> ((i & 3) << 3)) & 0xff) as u8));
    }
    out
}

fn gunzip_bounded(bytes: &[u8], max_bytes: usize) -> Result<Vec<u8>, OptError> {
    let decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| OptError::LedStudio(format!("Failed to gunzip .ledstudio payload: {e}")))?;
    if out.len() > max_bytes {
        return Err(OptError::LedStudio(
            "Decompressed .ledstudio payload exceeds 450 MiB limit.".to_string(),
        ));
    }
    Ok(out)
}

fn gzip_bytes(bytes: &[u8]) -> Result<Vec<u8>, OptError> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(bytes)?;
    enc.finish().map_err(OptError::Io)
}

fn is_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

pub fn decode_container(
    bytes: &[u8],
    password: Option<&str>,
) -> Result<(String, ContainerFormat), OptError> {
    if bytes.len() > MAX_LEDSTUDIO_BYTES {
        return Err(OptError::LedStudio(
            "File size exceeds the 450 MiB .ledstudio limit.".to_string(),
        ));
    }

    if bytes.starts_with(ENC_MAGIC) {
        if bytes.len() < ENC_HEADER_BYTES + 16 {
            return Err(OptError::LedStudio(
                "Encrypted .ledstudio header is truncated or corrupted.".to_string(),
            ));
        }
        let kind = bytes[8];
        if kind == KIND_STAGEPACK {
            return Err(OptError::LedStudio(
                "This file is a Stage Performance Pack (.ledpack / .stagepack), not a .ledstudio stage project.".to_string(),
            ));
        }
        if kind != 0 && kind != KIND_PROJECT {
            return Err(OptError::LedStudio(
                "Container kind does not match a .ledstudio project.".to_string(),
            ));
        }
        let compressed = (bytes[9] & FLAG_GZIP) != 0;
        let iterations = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let plain_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        if plain_len > MAX_LEDSTUDIO_BYTES {
            return Err(OptError::LedStudio(
                "Declared .ledstudio payload size exceeds 450 MiB limit.".to_string(),
            ));
        }
        if !(MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations) {
            return Err(OptError::LedStudio(
                "Invalid AES-256 PBKDF2 iteration count in .ledstudio header.".to_string(),
            ));
        }
        let pw = password.unwrap_or("");
        if pw.is_empty() {
            return Err(OptError::PasswordRequired);
        }

        let header = &bytes[..ENC_HEADER_BYTES];
        let salt = &bytes[20..36];
        let iv = &bytes[36..48];
        let ciphertext = &bytes[ENC_HEADER_BYTES..];

        let mut key = [0u8; 32];
        pbkdf2_hmac::<Sha256>(pw.as_bytes(), salt, iterations, &mut key);
        let cipher_res = Aes256Gcm::new_from_slice(&key);
        key.fill(0);
        let cipher = cipher_res
            .map_err(|_| OptError::LedStudio("Failed to initialize AES-256-GCM key.".to_string()))?;
        let mut payload = cipher
            .decrypt(
                iv.into(),
                Payload {
                    msg: ciphertext,
                    aad: header,
                },
            )
            .map_err(|_| OptError::WrongPassword)?;

        if compressed {
            payload = gunzip_bounded(&payload, MAX_LEDSTUDIO_BYTES)?;
        }
        if payload.len() > MAX_LEDSTUDIO_BYTES {
            return Err(OptError::LedStudio(
                "Decoded .ledstudio payload exceeds 450 MiB limit.".to_string(),
            ));
        }
        let text = String::from_utf8(payload).map_err(|e| {
            OptError::LedStudio(format!("Decoded .ledstudio payload is not valid UTF-8: {e}"))
        })?;
        return Ok((
            text,
            ContainerFormat::LumiEnc {
                kind: if kind == 0 { KIND_PROJECT } else { kind },
                compressed,
                iterations,
            },
        ));
    }

    if bytes.starts_with(PAK_MAGIC) {
        if bytes.len() < PAK_HEADER_BYTES {
            return Err(OptError::LedStudio(
                "Protected LUMIPAK1 .ledstudio header is truncated or corrupted.".to_string(),
            ));
        }
        let kind = bytes[8];
        if kind == KIND_STAGEPACK {
            return Err(OptError::LedStudio(
                "This file is a Stage Performance Pack (.ledpack / .stagepack), not a .ledstudio stage project.".to_string(),
            ));
        }
        if kind != 0 && kind != KIND_PROJECT {
            return Err(OptError::LedStudio(
                "Container kind does not match a .ledstudio project.".to_string(),
            ));
        }
        let compressed = (bytes[9] & FLAG_GZIP) != 0;
        let seed = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let plain_len = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        if plain_len > MAX_LEDSTUDIO_BYTES {
            return Err(OptError::LedStudio(
                "Declared LUMIPAK1 payload size exceeds 450 MiB limit.".to_string(),
            ));
        }
        let mut payload = xor_mask_bytes(&bytes[PAK_HEADER_BYTES..], seed);
        if compressed {
            payload = gunzip_bounded(&payload, MAX_LEDSTUDIO_BYTES)?;
        }
        if payload.len() > MAX_LEDSTUDIO_BYTES {
            return Err(OptError::LedStudio(
                "Decompressed LUMIPAK1 payload exceeds 450 MiB limit.".to_string(),
            ));
        }
        let text = String::from_utf8(payload).map_err(|e| {
            OptError::LedStudio(format!("Decoded .ledstudio payload is not valid UTF-8: {e}"))
        })?;
        return Ok((
            text,
            ContainerFormat::LumiPak {
                kind: if kind == 0 { KIND_PROJECT } else { kind },
                compressed,
            },
        ));
    }

    if is_gzip(bytes) {
        let payload = gunzip_bounded(bytes, MAX_LEDSTUDIO_BYTES)?;
        let text = String::from_utf8(payload).map_err(|e| {
            OptError::LedStudio(format!("Gzipped .ledstudio payload is not valid UTF-8: {e}"))
        })?;
        return Ok((text, ContainerFormat::Gzip));
    }

    let text = String::from_utf8(bytes.to_vec()).map_err(|e| {
        OptError::LedStudio(format!(".ledstudio file is not valid UTF-8 JSON: {e}"))
    })?;
    Ok((text, ContainerFormat::Plain))
}

pub fn encode_container(
    json_text: &str,
    format: &ContainerFormat,
    password: Option<&str>,
) -> Result<Vec<u8>, OptError> {
    let plain_bytes = json_text.as_bytes();
    let plain_len = u32::try_from(plain_bytes.len()).map_err(|_| {
        OptError::LedStudio("Project JSON exceeds 4 GiB header field limit.".to_string())
    })?;

    match format {
        ContainerFormat::Plain => Ok(plain_bytes.to_vec()),
        ContainerFormat::Gzip => gzip_bytes(plain_bytes),
        ContainerFormat::LumiPak { kind, compressed } => {
            let prepared = if *compressed {
                gzip_bytes(plain_bytes)?
            } else {
                plain_bytes.to_vec()
            };
            let mut seed = OsRng.next_u32();
            if seed == 0 {
                seed = FALLBACK_SEED;
            }
            let masked = xor_mask_bytes(&prepared, seed);
            let mut out = Vec::with_capacity(PAK_HEADER_BYTES + masked.len());
            out.extend_from_slice(PAK_MAGIC);
            out.push(*kind);
            out.push(if *compressed { FLAG_GZIP } else { 0 });
            out.extend_from_slice(&[0u8, 0u8]);
            out.extend_from_slice(&seed.to_le_bytes());
            out.extend_from_slice(&plain_len.to_le_bytes());
            out.extend_from_slice(&masked);
            Ok(out)
        }
        ContainerFormat::LumiEnc {
            kind,
            compressed,
            iterations,
        } => {
            let pw = password.unwrap_or("");
            if pw.is_empty() {
                return Err(OptError::PasswordRequired);
            }
            let prepared = if *compressed {
                gzip_bytes(plain_bytes)?
            } else {
                plain_bytes.to_vec()
            };
            let mut salt = [0u8; 16];
            let mut iv = [0u8; 12];
            OsRng.fill_bytes(&mut salt);
            OsRng.fill_bytes(&mut iv);

            let mut header = [0u8; ENC_HEADER_BYTES];
            header[0..8].copy_from_slice(ENC_MAGIC);
            header[8] = *kind;
            header[9] = if *compressed { FLAG_GZIP } else { 0 };
            header[12..16].copy_from_slice(&iterations.to_le_bytes());
            header[16..20].copy_from_slice(&plain_len.to_le_bytes());
            header[20..36].copy_from_slice(&salt);
            header[36..48].copy_from_slice(&iv);

            let mut key = [0u8; 32];
            pbkdf2_hmac::<Sha256>(pw.as_bytes(), &salt, *iterations, &mut key);
            let cipher_res = Aes256Gcm::new_from_slice(&key);
            key.fill(0);
            let cipher = cipher_res.map_err(|_| {
                OptError::LedStudio("Failed to initialize AES-256-GCM key.".to_string())
            })?;
            let ciphertext = cipher
                .encrypt(
                    (&iv).into(),
                    Payload {
                        msg: &prepared,
                        aad: &header,
                    },
                )
                .map_err(|_| OptError::LedStudio("AES-256-GCM encryption failed.".to_string()))?;

            let mut out = Vec::with_capacity(ENC_HEADER_BYTES + ciphertext.len());
            out.extend_from_slice(&header);
            out.extend_from_slice(&ciphertext);
            Ok(out)
        }
    }
}

fn decode_data_url_bytes(data_url: &str, label: &str) -> Result<Vec<u8>, OptError> {
    if !data_url.starts_with("data:") {
        return Err(OptError::LedStudio(format!(
            "{label} does not contain a valid data: URL."
        )));
    }
    let Some(comma_idx) = data_url.find(',') else {
        return Err(OptError::LedStudio(format!(
            "{label} data URL is missing payload separator."
        )));
    };
    let meta = &data_url[..comma_idx];
    if !meta.to_ascii_lowercase().contains(";base64") {
        return Err(OptError::LedStudio(format!(
            "{label} data URL must be base64-encoded."
        )));
    }
    let b64_raw = &data_url[comma_idx + 1..];
    if b64_raw.bytes().any(|b| b.is_ascii_whitespace()) {
        let compact: String = b64_raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        BASE64_STD
            .decode(compact.as_bytes())
            .map_err(|e| OptError::LedStudio(format!("{label} base64 decode failed: {e}")))
    } else {
        BASE64_STD
            .decode(b64_raw.as_bytes())
            .map_err(|e| OptError::LedStudio(format!("{label} base64 decode failed: {e}")))
    }
}

fn sanitize_embedded_rel_path(raw: &str) -> Result<PathBuf, OptError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c < ' ') {
        return Err(OptError::PathSafety(format!(
            "Invalid embedded model file path '{raw}'."
        )));
    }
    let normalized = trimmed.replace('\\', "/");
    let stripped = normalized.trim_start_matches("./");
    if stripped.is_empty()
        || stripped.starts_with('/')
        || normalized.contains(':')
    {
        return Err(OptError::PathSafety(format!(
            "Absolute, drive-prefixed, or colon-containing embedded path '{raw}' is blocked."
        )));
    }

    let mut clean = PathBuf::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(OptError::PathSafety(format!(
                    "Path traversal in embedded model path '{raw}' is blocked."
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(OptError::PathSafety(format!(
            "Empty embedded model path '{raw}'."
        )));
    }
    Ok(clean)
}

fn extract_embedded_model(
    project: &Value,
    temp_dir: &Path,
) -> Result<(PathBuf, String, u64), OptError> {
    if project.get("format").and_then(Value::as_str) != Some("ALPHA_LED_STUDIO/0.2") {
        return Err(OptError::LedStudio(
            "Unsupported .ledstudio format version (expected ALPHA_LED_STUDIO/0.2).".to_string(),
        ));
    }
    let model = project
        .get("model")
        .and_then(Value::as_object)
        .ok_or_else(|| OptError::LedStudio("Missing 'model' section in .ledstudio.".to_string()))?;

    if model.get("demo").and_then(Value::as_bool) == Some(true) {
        return Err(OptError::LedStudio(
            "This project uses the built-in procedural demo stage (no external 3D model to optimize).".to_string(),
        ));
    }
    let files = model
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| OptError::LedStudio("Missing 'model.files' array in .ledstudio.".to_string()))?;

    if files.is_empty() {
        if model.get("blank").and_then(Value::as_bool) == Some(true) {
            return Err(OptError::LedStudio(
                "This project uses an empty blank stage (no 3D model to optimize).".to_string(),
            ));
        }
        return Err(OptError::LedStudio(
            "This .ledstudio project contains no embedded 3D model files.".to_string(),
        ));
    }

    let canon_root = temp_dir
        .canonicalize()
        .map_err(|e| OptError::PathSafety(format!("Invalid temp extraction directory: {e}")))?;

    let mut total_bytes: u64 = 0;
    let mut primary_model_path: Option<PathBuf> = None;
    let mut unsupported_dae = false;
    let mut unsupported_skp = false;

    for (idx, item) in files.iter().enumerate() {
        let obj = item.as_object().ok_or_else(|| {
            OptError::LedStudio(format!("model.files[{idx}] is not a valid object."))
        })?;
        let raw_path = obj
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| obj.get("name").and_then(Value::as_str))
            .ok_or_else(|| {
                OptError::LedStudio(format!("model.files[{idx}] is missing name/path."))
            })?;
        let rel = sanitize_embedded_rel_path(raw_path)?;
        let target = temp_dir.join(&rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
            let canon_parent = parent.canonicalize().map_err(|e| {
                OptError::PathSafety(format!("Failed to resolve extraction parent: {e}"))
            })?;
            if !canon_parent.starts_with(&canon_root) {
                return Err(OptError::PathSafety(format!(
                    "Embedded file '{raw_path}' escapes extraction root."
                )));
            }
        }

        let data_url = obj.get("data").and_then(Value::as_str).ok_or_else(|| {
            OptError::LedStudio(format!("model.files[{idx}] is missing data URL."))
        })?;
        let raw_bytes = decode_data_url_bytes(data_url, &format!("model.files[{idx}]"))?;
        total_bytes = total_bytes.saturating_add(raw_bytes.len() as u64);
        fs::write(&target, &raw_bytes)?;

        if let Some(ext) = target.extension().and_then(|e| e.to_str()) {
            let ext_l = ext.to_ascii_lowercase();
            if matches!(ext_l.as_str(), "glb" | "gltf" | "fbx" | "obj")
                && primary_model_path.is_none()
            {
                primary_model_path = Some(target);
            } else if ext_l == "dae" {
                unsupported_dae = true;
            } else if ext_l == "skp" {
                unsupported_skp = true;
            }
        }
    }

    let primary = match primary_model_path {
        Some(p) => p,
        None if unsupported_dae => return Err(OptError::UnsupportedDae),
        None if unsupported_skp => return Err(OptError::UnsupportedSkp),
        None => {
            return Err(OptError::LedStudio(
                "No supported 3D model (.glb, .gltf, .fbx, .obj) found inside model.files."
                    .to_string(),
            ))
        }
    };

    let embedded_name = model
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            primary
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("stage.glb")
                .to_string()
        });

    Ok((primary, embedded_name, total_bytes))
}

fn push_ref_variants(out: &mut HashSet<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let lower = trimmed.to_ascii_lowercase();
    out.insert(lower.clone());

    // Handle LumiStage meshRef140 format: "path|meshName|cx_cy_cz|idx"
    if lower.contains('|') {
        let parts: Vec<&str> = lower.split('|').collect();
        if parts.len() >= 2 {
            let name_part = parts[1].trim();
            if !name_part.is_empty() {
                out.insert(name_part.to_string());
            }
        }
        if let Some(last_seg) = parts[0].rsplit('/').next() {
            let seg = last_seg.trim();
            if !seg.is_empty() {
                out.insert(seg.to_string());
            }
        }
    }

    if let Some(last_seg) = lower.rsplit('/').next() {
        let seg = last_seg.trim();
        if !seg.is_empty() {
            out.insert(seg.to_string());
        }
    }
}

fn push_json_str(out: &mut HashSet<String>, val: Option<&Value>) {
    if let Some(s) = val.and_then(Value::as_str) {
        push_ref_variants(out, s);
    }
}

fn collect_project_protected_names(project: &Value) -> HashSet<String> {
    let mut out = HashSet::new();

    if let Some(screens) = project.get("screens").and_then(Value::as_array) {
        for s in screens {
            push_json_str(&mut out, s.get("mesh").and_then(|m| m.get("name")));
            push_json_str(&mut out, s.get("name"));
            push_json_str(&mut out, s.get("sourceMesh"));
        }
    }

    if let Some(lights) = project.get("lights").and_then(Value::as_array) {
        for l in lights {
            if let Some(m141) = l.get("fx141Meta").and_then(|f| f.get("mount141")) {
                push_json_str(&mut out, m141.get("meshRef"));
                push_json_str(&mut out, m141.get("layerName"));
            }
        }
    }

    if let Some(live) = project.get("live") {
        if let Some(mount) = live.get("mount136") {
            if let Some(atts) = mount.get("attachments") {
                match atts {
                    Value::Array(arr) => {
                        for item in arr {
                            push_json_str(&mut out, item.get("meshRef"));
                            push_json_str(&mut out, item.get("meshName"));
                            push_json_str(&mut out, item.get("layerName"));
                        }
                    }
                    Value::Object(map) => {
                        for item in map.values() {
                            push_json_str(&mut out, item.get("meshRef"));
                            push_json_str(&mut out, item.get("meshName"));
                            push_json_str(&mut out, item.get("layerName"));
                        }
                    }
                    _ => {}
                }
            }
            if let Some(layers) = mount.get("manualTrussLayers").and_then(Value::as_array) {
                for layer in layers {
                    push_json_str(&mut out, layer.get("name"));
                    push_json_str(&mut out, layer.get("meshRef"));
                    if let Some(refs) = layer.get("meshRefs").and_then(Value::as_array) {
                        for r in refs {
                            push_json_str(&mut out, Some(r));
                        }
                    }
                }
            }
        }

        if let Some(paths) = live
            .get("matrix143")
            .and_then(|m| m.get("paths"))
            .and_then(Value::as_array)
        {
            for p in paths {
                push_json_str(&mut out, p.get("sourceName"));
                push_json_str(&mut out, p.get("sourceMesh"));
                if let Some(srcs) = p.get("sourceMeshes").and_then(Value::as_array) {
                    for s in srcs {
                        push_json_str(&mut out, Some(s));
                    }
                }
            }
        }
    }

    out
}

fn find_project_locked_mesh_indices(
    scene: &StageScene,
    protected_names: &HashSet<String>,
) -> HashSet<usize> {
    let mut locked = HashSet::new();
    if protected_names.is_empty() {
        return locked;
    }
    let matches_name = |name: &str| -> bool {
        let lower = name.trim().to_ascii_lowercase();
        !lower.is_empty() && protected_names.contains(&lower)
    };

    for (mi, mesh) in scene.meshes.iter().enumerate() {
        if matches_name(&mesh.name) {
            locked.insert(mi);
        }
    }
    for nd in &scene.nodes {
        if let Some(mi) = nd.mesh_index {
            if mi < scene.meshes.len() && matches_name(&nd.name) {
                locked.insert(mi);
            }
        }
    }
    locked
}

fn is_video_data_url(data_url: &str) -> bool {
    data_url
        .trim_start()
        .as_bytes()
        .get(..11)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"data:video/"))
}

fn estimate_data_url_decoded_bytes(data_url: &str) -> u64 {
    let Some(comma_idx) = data_url.find(',') else {
        return 0;
    };
    let meta = &data_url[..comma_idx];
    if !meta.to_ascii_lowercase().contains(";base64") {
        return 0;
    }
    let payload = &data_url[comma_idx + 1..];
    let b64_len = payload
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .count() as u64;
    let pad = payload
        .bytes()
        .rev()
        .filter(|b| !b.is_ascii_whitespace())
        .take(2)
        .filter(|&b| b == b'=')
        .count() as u64;
    ((b64_len / 4) * 3).saturating_sub(pad)
}

fn summarize_embedded_videos(project: &Value) -> (usize, u64) {
    let Some(media) = project.get("media").and_then(Value::as_array) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in media {
        if let Some(data_url) = entry.get("data").and_then(Value::as_str) {
            if is_video_data_url(data_url) {
                count += 1;
                bytes = bytes.saturating_add(estimate_data_url_decoded_bytes(data_url));
            }
        }
    }
    (count, bytes)
}

fn replace_media_extension(name: &str, new_ext: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return format!("video.{new_ext}");
    }
    if let Some((stem, _)) = trimmed.rsplit_once('.') {
        if !stem.is_empty() {
            return format!("{stem}.{new_ext}");
        }
    }
    format!("{trimmed}.{new_ext}")
}

fn source_ext_from_media(name: &str, data_url: &str) -> &'static str {
    if let Some((_, ext)) = name.rsplit_once('.') {
        match ext.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" => return "mp4",
            "webm" => return "webm",
            "mov" => return "mov",
            "mkv" => return "mkv",
            "ogv" => return "ogv",
            "avi" => return "avi",
            _ => {}
        }
    }
    let header = data_url.split(',').next().unwrap_or("");
    let lower = header.to_ascii_lowercase();
    if lower.contains("video/webm") {
        "webm"
    } else if lower.contains("video/quicktime") {
        "mov"
    } else if lower.contains("video/x-matroska") {
        "mkv"
    } else {
        "mp4"
    }
}

/// Proportionally rescales and clamps `screens[].crop` pixel coordinates when an embedded
/// `project.media[]` video changes resolution, preserving exact LED UV mapping.
pub fn rescale_screen_crops(
    project: &mut Value,
    media_id: &str,
    orig_w: u32,
    orig_h: u32,
    new_w: u32,
    new_h: u32,
) -> usize {
    if orig_w == 0 || orig_h == 0 || new_w == 0 || new_h == 0 || (orig_w == new_w && orig_h == new_h)
    {
        return 0;
    }
    let Some(screens) = project.get_mut("screens").and_then(Value::as_array_mut) else {
        return 0;
    };
    let sx = f64::from(new_w) / f64::from(orig_w);
    let sy = f64::from(new_h) / f64::from(orig_h);
    let mut updated = 0usize;

    for screen in screens.iter_mut() {
        if screen.get("source").and_then(Value::as_str) != Some(media_id) {
            continue;
        }
        let Some(crop) = screen.get("crop").and_then(Value::as_array) else {
            continue;
        };
        if crop.len() != 4 {
            continue;
        }
        let (Some(x), Some(y), Some(cw), Some(ch)) = (
            crop[0].as_f64(),
            crop[1].as_f64(),
            crop[2].as_f64(),
            crop[3].as_f64(),
        ) else {
            continue;
        };
        let nx = (x * sx)
            .round()
            .clamp(0.0, f64::from(new_w.saturating_sub(1))) as u32;
        let ny = (y * sy)
            .round()
            .clamp(0.0, f64::from(new_h.saturating_sub(1))) as u32;
        let max_cw = new_w.saturating_sub(nx).max(1);
        let max_ch = new_h.saturating_sub(ny).max(1);
        let ncw = (cw * sx).round().clamp(1.0, f64::from(max_cw)) as u32;
        let nch = (ch * sy).round().clamp(1.0, f64::from(max_ch)) as u32;

        if let Some(obj) = screen.as_object_mut() {
            obj.insert("crop".to_string(), json!([nx, ny, ncw, nch]));
            updated += 1;
        }
    }

    updated
}

fn summarize_custom_characters(project: &Value) -> (usize, u64) {
    let Some(map) = project
        .get("live")
        .and_then(|l| l.get("customCharacters18"))
        .and_then(Value::as_object)
    else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for (id, entry) in map {
        if let Some(data_url) = entry.get("data").and_then(Value::as_str) {
            count += 1;
            if let Ok(decoded) = decode_data_url_bytes(data_url, id) {
                bytes = bytes.saturating_add(decoded.len() as u64);
            }
        }
    }
    (count, bytes)
}

pub fn analyze_ledstudio_file(
    path: &Path,
    memory_limit_bytes: usize,
    password: Option<&str>,
    cancel: &CancelToken,
) -> Result<AnalysisReport, OptError> {
    cancel.check()?;
    let file_bytes = fs::metadata(path)?.len();
    if file_bytes > MAX_LEDSTUDIO_BYTES as u64 {
        return Err(OptError::LedStudio(
            "File size exceeds the 450 MiB .ledstudio limit.".to_string(),
        ));
    }

    let raw_bytes = fs::read(path)?;
    let (json_text, container_fmt) = decode_container(&raw_bytes, password)?;
    drop(raw_bytes);

    let project: Value = serde_json::from_str(&json_text)
        .map_err(|e| OptError::LedStudio(format!("Invalid .ledstudio JSON: {e}")))?;
    drop(json_text);

    let temp_dir = TempDirGuard::new("alpha_mesh_opt_ls_analyze")?;
    let (model_path, embedded_name, embedded_bytes) =
        extract_embedded_model(&project, temp_dir.path())?;
    let scene = load_stage_scene(&model_path, memory_limit_bytes, cancel)?;

    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project.ledstudio")
        .to_string();

    let mut report = analyze_scene(&scene, &file_name, embedded_bytes);
    report.file_bytes = file_bytes;

    let protected_names = collect_project_protected_names(&project);
    let project_locked = find_project_locked_mesh_indices(&scene, &protected_names);
    for item in &mut report.meshes {
        if project_locked.contains(&item.index) && !item.hard_locked {
            item.auto_locked = true;
            item.lock_reason = "project_led_ref".to_string();
        }
    }

    let screen_count = project
        .get("screens")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let (custom_char_count, custom_char_bytes) = summarize_custom_characters(&project);
    let (video_count, video_bytes) = summarize_embedded_videos(&project);

    report.is_ledstudio = true;
    report.ledstudio_container = Some(container_fmt.label().to_string());
    report.embedded_model_name = Some(embedded_name);
    report.embedded_model_bytes = Some(embedded_bytes);
    report.project_screen_count = screen_count;
    report.custom_character_count = custom_char_count;
    report.custom_character_bytes = custom_char_bytes;
    report.video_count = video_count;
    report.video_bytes = video_bytes;

    Ok(report)
}

fn gltf_component_bytes(component_type: u64) -> Option<usize> {
    match component_type {
        5120 | 5121 => Some(1),
        5122 | 5123 => Some(2),
        5125 | 5126 => Some(4),
        _ => None,
    }
}

fn gltf_type_dim(ty: &str) -> Option<usize> {
    match ty {
        "SCALAR" => Some(1),
        "VEC2" => Some(2),
        "VEC3" => Some(3),
        "VEC4" | "MAT2" => Some(4),
        "MAT3" => Some(9),
        "MAT4" => Some(16),
        _ => None,
    }
}

fn ensure_json_string_array_contains(root: &mut Map<String, Value>, key: &str, item: &str) {
    let arr = root
        .entry(key.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(list) = arr.as_array_mut() {
        if !list.iter().any(|v| v.as_str() == Some(item)) {
            list.push(Value::String(item.to_string()));
        }
    }
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

pub(crate) struct PreservedGlbResult {
    pub bytes: Vec<u8>,
    pub used_meshopt: bool,
    pub decoded_meshopt_bytes: usize,
    pub image_dims: Vec<(usize, u32, u32)>,
}

fn parse_glb_chunks_ref(glb_bytes: &[u8]) -> Result<(&[u8], Option<&[u8]>), OptError> {
    if glb_bytes.len() < 20 {
        return Err(OptError::InvalidGeometry(
            "GLB is too short.".to_string(),
        ));
    }
    let magic = u32::from_le_bytes(glb_bytes[0..4].try_into().unwrap());
    let version = u32::from_le_bytes(glb_bytes[4..8].try_into().unwrap());
    let total_len = u32::from_le_bytes(glb_bytes[8..12].try_into().unwrap()) as usize;
    if magic != GLB_MAGIC || version != 2 || total_len > glb_bytes.len() {
        return Err(OptError::InvalidGeometry(
            "File is not a valid glTF 2.0 binary GLB.".to_string(),
        ));
    }

    let mut json_bytes: Option<&[u8]> = None;
    let mut bin_bytes: Option<&[u8]> = None;
    let mut off = 12usize;
    while off + 8 <= total_len {
        let len = u32::from_le_bytes(glb_bytes[off..off + 4].try_into().unwrap()) as usize;
        let ty = u32::from_le_bytes(glb_bytes[off + 4..off + 8].try_into().unwrap());
        let data_start = off + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            return Err(OptError::InvalidGeometry("GLB chunk overflow.".to_string()));
        };
        if data_end > total_len {
            return Err(OptError::InvalidGeometry("GLB chunk is truncated.".to_string()));
        }
        if ty == CHUNK_JSON && json_bytes.is_none() {
            json_bytes = Some(&glb_bytes[data_start..data_end]);
        } else if ty == CHUNK_BIN && bin_bytes.is_none() {
            bin_bytes = Some(&glb_bytes[data_start..data_end]);
        }
        off = data_end;
    }

    let Some(raw_json) = json_bytes else {
        return Err(OptError::InvalidGeometry("GLB missing JSON chunk.".to_string()));
    };
    Ok((raw_json, bin_bytes))
}

fn assemble_glb(raw_json: &[u8], bin_bytes: &[u8]) -> Result<Vec<u8>, OptError> {
    let json_chunk_len = align4(raw_json.len());
    let bin_chunk_len = align4(bin_bytes.len());
    let out_total = 12 + 8 + json_chunk_len + 8 + bin_chunk_len;
    let out_total_u32 = u32::try_from(out_total)
        .map_err(|_| OptError::InvalidGeometry("GLB exceeds 4 GiB limit.".to_string()))?;

    let mut out = vec![0u8; out_total];
    out[0..4].copy_from_slice(&GLB_MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&2u32.to_le_bytes());
    out[8..12].copy_from_slice(&out_total_u32.to_le_bytes());

    out[12..16].copy_from_slice(&(json_chunk_len as u32).to_le_bytes());
    out[16..20].copy_from_slice(&CHUNK_JSON.to_le_bytes());
    out[20..20 + raw_json.len()].copy_from_slice(raw_json);
    for b in &mut out[20 + raw_json.len()..20 + json_chunk_len] {
        *b = b' ';
    }

    let bin_hdr = 20 + json_chunk_len;
    out[bin_hdr..bin_hdr + 4].copy_from_slice(&(bin_chunk_len as u32).to_le_bytes());
    out[bin_hdr + 4..bin_hdr + 8].copy_from_slice(&CHUNK_BIN.to_le_bytes());
    out[bin_hdr + 8..bin_hdr + 8 + bin_bytes.len()].copy_from_slice(bin_bytes);
    Ok(out)
}

/// Reports `(uses_meshopt, decoded_meshopt_bytes)` from a GLB JSON chunk without decoding BIN.
pub(crate) fn inspect_glb_meshopt_usage(glb_bytes: &[u8]) -> (bool, usize) {
    let Ok((raw_json, _)) = parse_glb_chunks_ref(glb_bytes) else {
        return (false, 0);
    };
    let Ok(doc) = serde_json::from_slice::<Value>(raw_json) else {
        return (false, 0);
    };
    let mut used = false;
    let mut total = 0usize;
    if let Some(bvs) = doc.get("bufferViews").and_then(Value::as_array) {
        for bv in bvs {
            if bv
                .get("extensions")
                .and_then(|e| e.get("EXT_meshopt_compression"))
                .is_some()
            {
                used = true;
                total = total
                    .saturating_add(bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize);
            }
        }
    }
    (used, total)
}

/// Merges `alphaMeshOptimizer` into `asset.extras` of a GLB without dropping existing metadata
/// keys (such as `ai_source`, `made_with`, `title`) or modifying the BIN chunk.
pub(crate) fn stamp_glb_asset_extras(
    glb_bytes: &[u8],
    stamp: &AlphaOptimizerStamp,
) -> Result<Vec<u8>, OptError> {
    let (raw_json, bin_opt) = parse_glb_chunks_ref(glb_bytes)?;
    let bin_bytes = bin_opt.unwrap_or(&[]);
    let mut doc: Value = serde_json::from_slice(raw_json)
        .map_err(|e| OptError::InvalidGeometry(format!("Invalid GLB JSON: {e}")))?;
    let root = doc
        .as_object_mut()
        .ok_or_else(|| OptError::InvalidGeometry("GLB JSON root is not an object.".to_string()))?;
    let asset_obj = root
        .entry("asset".to_string())
        .or_insert_with(|| json!({ "version": "2.0" }))
        .as_object_mut()
        .ok_or_else(|| OptError::InvalidGeometry("GLB 'asset' field is not an object.".to_string()))?;
    match asset_obj.get_mut("extras") {
        Some(Value::Object(map)) => {
            map.insert("alphaMeshOptimizer".to_string(), json!(stamp));
        }
        None => {
            asset_obj.insert("extras".to_string(), json!({ "alphaMeshOptimizer": stamp }));
        }
        Some(_) => {
            return Ok(glb_bytes.to_vec());
        }
    }
    let raw_json_out = serde_json::to_vec(&doc)
        .map_err(|e| OptError::InvalidGeometry(format!("Failed to serialize GLB JSON: {e}")))?;
    assemble_glb(&raw_json_out, bin_bytes)
}

/// Surgically optimizes a self-contained GLB by re-encoding standalone image bufferViews
/// (WebP when `use_webp`, or JPEG/PNG when `!use_webp`) and optionally compressing eligible
/// standalone geometry bufferViews (`EXT_meshopt_compression` when `use_meshopt`), while
/// preserving `scenes`, `nodes` (TRS, `skin`, `extras`), `meshes` (`JOINTS_0`, `WEIGHTS_0`,
/// morph targets), `skins` (`inverseBindMatrices`), `animations`, and `asset.extras` intact.
/// Returns `Ok(Some(res))` only if the output is strictly smaller than `glb_bytes` and within
/// `max_output_bytes` (when specified).
pub(crate) fn optimize_glb_preserve_rig(
    glb_bytes: &[u8],
    max_tex_size: u32,
    webp_quality: f32,
    use_webp: bool,
    use_meshopt: bool,
    max_output_bytes: Option<usize>,
    cancel: &CancelToken,
) -> Result<Option<PreservedGlbResult>, OptError> {
    cancel.check()?;
    let (raw_json, bin_opt) = parse_glb_chunks_ref(glb_bytes)?;
    let Some(bin_chunk) = bin_opt else {
        return Ok(None);
    };

    let mut doc: Value = serde_json::from_slice(raw_json)
        .map_err(|e| OptError::InvalidGeometry(format!("Invalid character GLB JSON: {e}")))?;

    for arr_key in ["extensionsRequired", "extensionsUsed"] {
        if let Some(arr) = doc.get(arr_key).and_then(Value::as_array) {
            for ext in arr {
                if let Some(name) = ext.as_str() {
                    if matches!(
                        name,
                        "KHR_draco_mesh_compression" | "KHR_texture_basisu"
                    ) {
                        return Err(OptError::ForbiddenGltfExtension(name.to_string()));
                    }
                }
            }
        }
    }

    // Only optimize standard self-contained GLBs (buffer 0, plus optional meshopt fallback buffer 1).
    let buffers_len = doc.get("buffers").and_then(Value::as_array).map_or(0, Vec::len);
    if buffers_len == 0 || buffers_len > 2 {
        return Ok(None);
    }
    if buffers_len == 2 {
        let is_fallback = doc["buffers"][1]
            .get("extensions")
            .and_then(|e| e.get("EXT_meshopt_compression"))
            .and_then(|m| m.get("fallback"))
            .and_then(Value::as_bool)
            == Some(true);
        if !is_fallback {
            return Ok(None);
        }
    }
    if doc["buffers"][0].get("uri").is_some() {
        return Ok(None);
    }

    let bv_count = doc
        .get("bufferViews")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if bv_count == 0 {
        return Ok(None);
    }

    // Map bufferView references across images and accessors.
    let mut image_bvs: HashMap<usize, Vec<usize>> = HashMap::new();
    if let Some(images) = doc.get("images").and_then(Value::as_array) {
        for (img_idx, img) in images.iter().enumerate() {
            if let Some(bv) = img.get("bufferView").and_then(Value::as_u64) {
                image_bvs.entry(bv as usize).or_default().push(img_idx);
            }
        }
    }

    let mut sparse_bvs: HashSet<usize> = HashSet::new();
    let mut bv_accessors: HashMap<usize, Vec<usize>> = HashMap::new();
    if let Some(accessors) = doc.get("accessors").and_then(Value::as_array) {
        for (acc_idx, acc) in accessors.iter().enumerate() {
            if let Some(bv) = acc.get("bufferView").and_then(Value::as_u64) {
                bv_accessors.entry(bv as usize).or_default().push(acc_idx);
            }
            if let Some(sp) = acc.get("sparse") {
                if let Some(bv) = sp
                    .get("indices")
                    .and_then(|i| i.get("bufferView"))
                    .and_then(Value::as_u64)
                {
                    sparse_bvs.insert(bv as usize);
                }
                if let Some(bv) = sp
                    .get("values")
                    .and_then(|v| v.get("bufferView"))
                    .and_then(Value::as_u64)
                {
                    sparse_bvs.insert(bv as usize);
                }
            }
        }
    }

    // Record primitive index accessors -> vertex count of their POSITION accessor (TRIANGLES mode == 4 only),
    // and track accessors used as vertex attributes / morph targets for bufferView.byteStride compliance.
    let mut index_accessor_vcount: HashMap<usize, Option<usize>> = HashMap::new();
    let mut vertex_attr_accessors: HashSet<usize> = HashSet::new();
    if let Some(meshes) = doc.get("meshes").and_then(Value::as_array) {
        for mesh in meshes {
            let Some(prims) = mesh.get("primitives").and_then(Value::as_array) else {
                continue;
            };
            for prim in prims {
                if let Some(attrs) = prim.get("attributes").and_then(Value::as_object) {
                    for acc in attrs.values().filter_map(Value::as_u64) {
                        vertex_attr_accessors.insert(acc as usize);
                    }
                }
                if let Some(targets) = prim.get("targets").and_then(Value::as_array) {
                    for tgt in targets {
                        if let Some(tmap) = tgt.as_object() {
                            for acc in tmap.values().filter_map(Value::as_u64) {
                                vertex_attr_accessors.insert(acc as usize);
                            }
                        }
                    }
                }
                let Some(idx_acc) = prim.get("indices").and_then(Value::as_u64) else {
                    continue;
                };
                let prim_mode = prim.get("mode").and_then(Value::as_u64).unwrap_or(4);
                if prim_mode != 4 {
                    index_accessor_vcount.insert(idx_acc as usize, None);
                    continue;
                }
                let pos_vcount = prim
                    .get("attributes")
                    .and_then(|a| a.get("POSITION"))
                    .and_then(Value::as_u64)
                    .and_then(|p_acc| doc["accessors"][p_acc as usize]["count"].as_u64())
                    .map(|c| c as usize);
                let entry = index_accessor_vcount
                    .entry(idx_acc as usize)
                    .or_insert(pos_vcount);
                if *entry != pos_vcount {
                    *entry = None; // Ambiguous shared index buffer across primitives
                }
            }
        }
    }

    let mut linear_data_images: HashSet<usize> = HashSet::new();
    if let Some(mats) = doc.get("materials").and_then(Value::as_array) {
        let resolve_tex_img = |tex_idx: usize| -> Option<usize> {
            let tex = doc.get("textures")?.get(tex_idx)?;
            tex.get("extensions")
                .and_then(|e| e.get("EXT_texture_webp"))
                .and_then(|w| w.get("source"))
                .and_then(Value::as_u64)
                .or_else(|| tex.get("source").and_then(Value::as_u64))
                .map(|i| i as usize)
        };
        for mat in mats {
            let data_slots = [
                mat.get("normalTexture"),
                mat.get("occlusionTexture"),
                mat.get("pbrMetallicRoughness").and_then(|p| p.get("metallicRoughnessTexture")),
            ];
            for slot in data_slots.into_iter().flatten() {
                if let Some(ti) = slot.get("index").and_then(Value::as_u64) {
                    if let Some(img_idx) = resolve_tex_img(ti as usize) {
                        linear_data_images.insert(img_idx);
                    }
                }
            }
        }
    }

    // Track per-bufferView replacement payload.
    enum BvReplacement {
        KeepRaw(Vec<u8>),
        KeepExistingMeshopt {
            bytes: Vec<u8>,
            decoded_len: usize,
        },
        ReplaceImage {
            bytes: Vec<u8>,
            mime_type: String,
            is_webp: bool,
            width: u32,
            height: u32,
            image_indices: Vec<usize>,
        },
        ReplaceMeshopt {
            bytes: Vec<u8>,
            decoded_len: usize,
            count: usize,
            byte_stride: usize,
            mode: &'static str,
            is_vertex_attr: bool,
        },
    }

    let mut replacements: Vec<Option<BvReplacement>> = Vec::with_capacity(bv_count);
    let mut total_meshopt_decoded: usize = 0;

    let bvs_snapshot = doc["bufferViews"].as_array().cloned().unwrap_or_default();
    let accessors_snapshot = doc
        .get("accessors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for (bv_idx, bv) in bvs_snapshot.iter().enumerate() {
        cancel.check()?;
        if let Some(ext) = bv
            .get("extensions")
            .and_then(|e| e.get("EXT_meshopt_compression"))
        {
            if ext.get("buffer").and_then(Value::as_u64) != Some(0) {
                return Ok(None);
            }
            let off = ext.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let len = ext.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
            let decoded_len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
            if decoded_len == 0 || decoded_len > MAX_MESHOPT_VIEW_BYTES {
                return Ok(None);
            }
            if off.checked_add(len).is_none_or(|end| end > bin_chunk.len()) {
                return Err(OptError::InvalidGeometry(
                    "Existing EXT_meshopt_compression bufferView out of BIN bounds.".to_string(),
                ));
            }
            total_meshopt_decoded = total_meshopt_decoded.saturating_add(decoded_len);
            if total_meshopt_decoded > MAX_MESHOPT_TOTAL_BYTES {
                return Ok(None);
            }
            replacements.push(Some(BvReplacement::KeepExistingMeshopt {
                bytes: bin_chunk[off..off + len].to_vec(),
                decoded_len,
            }));
            continue;
        }

        if bv.get("buffer").and_then(Value::as_u64) != Some(0) {
            return Ok(None);
        }
        let raw_off = bv.get("byteOffset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let raw_len = bv.get("byteLength").and_then(Value::as_u64).unwrap_or(0) as usize;
        if raw_off.saturating_add(raw_len) > bin_chunk.len() {
            return Err(OptError::InvalidGeometry(
                "Character bufferView out of BIN bounds.".to_string(),
            ));
        }
        let raw_slice = &bin_chunk[raw_off..raw_off + raw_len];

        // 1. Check standalone image bufferView -> WebP (or JPEG/PNG in Universal mode)
        if let Some(img_indices) = image_bvs.get(&bv_idx) {
            if !bv_accessors.contains_key(&bv_idx) && !sparse_bvs.contains(&bv_idx) {
                let mime = doc["images"][img_indices[0]]
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png")
                    .to_string();
                let payload = TexturePayload {
                    name: format!("char_img_{bv_idx}"),
                    mime_type: mime,
                    raw_bytes: raw_slice.to_vec(),
                    width: 0,
                    height: 0,
                    content_hash: fnv1a_64(raw_slice),
                    is_linear_data: img_indices.iter().any(|idx| linear_data_images.contains(idx)),
                };
                match process_textures_with_format(
                    &[payload],
                    max_tex_size,
                    webp_quality,
                    false,
                    use_webp,
                    cancel,
                    |_, _| {},
                ) {
                    Ok(encoded) => {
                        if let Some(Some(enc)) = encoded.into_iter().next() {
                            if enc.bytes.len() < raw_len {
                                replacements.push(Some(BvReplacement::ReplaceImage {
                                    bytes: enc.bytes,
                                    mime_type: enc.mime_type,
                                    is_webp: enc.is_webp,
                                    width: enc.width,
                                    height: enc.height,
                                    image_indices: img_indices.clone(),
                                }));
                                continue;
                            }
                        }
                    }
                    Err(OptError::Cancelled) => return Err(OptError::Cancelled),
                    Err(_) => {}
                }
            }
            replacements.push(Some(BvReplacement::KeepRaw(raw_slice.to_vec())));
            continue;
        }

        // 2. Check eligible standalone geometry accessor bufferView -> EXT_meshopt_compression
        let acc_list = bv_accessors.get(&bv_idx);
        let eligible_single = use_meshopt
            && !sparse_bvs.contains(&bv_idx)
            && acc_list.is_some_and(|list| list.len() == 1)
            && raw_len > 0
            && raw_len <= MAX_MESHOPT_VIEW_BYTES;

        if eligible_single {
            let acc_idx = acc_list.unwrap()[0];
            let acc = &accessors_snapshot[acc_idx];
            let acc_offset = acc.get("byteOffset").and_then(Value::as_u64).unwrap_or(0);
            let is_sparse = acc.get("sparse").is_some();
            if acc_offset == 0 && !is_sparse {
                let comp_type = acc.get("componentType").and_then(Value::as_u64).unwrap_or(0);
                let count = acc.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
                let ty = acc.get("type").and_then(Value::as_str).unwrap_or("");
                let bv_stride = bv.get("byteStride").and_then(Value::as_u64).map(|s| s as usize);

                if let Some(vcount_opt) = index_accessor_vcount.get(&acc_idx).copied() {
                    if let Some(vcount) = vcount_opt {
                        if ty == "SCALAR"
                            && (comp_type == 5123 || comp_type == 5125)
                            && count > 0
                            && count.is_multiple_of(3)
                            && vcount > 0
                        {
                            let stride = if comp_type == 5123 { 2 } else { 4 };
                            if bv_stride.is_none_or(|s| s == stride)
                                && count.checked_mul(stride) == Some(raw_len)
                            {
                                if let Ok(enc) =
                                    encode_index_bytes_v1(raw_slice, count, stride, vcount)
                                {
                                    if enc.len() < raw_len
                                        && total_meshopt_decoded + raw_len
                                            <= MAX_MESHOPT_TOTAL_BYTES
                                    {
                                        total_meshopt_decoded += raw_len;
                                        replacements.push(Some(BvReplacement::ReplaceMeshopt {
                                            bytes: enc,
                                            decoded_len: raw_len,
                                            count,
                                            byte_stride: stride,
                                            mode: "TRIANGLES",
                                            is_vertex_attr: false,
                                        }));
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                } else if let (Some(cb), Some(dim)) =
                    (gltf_component_bytes(comp_type), gltf_type_dim(ty))
                {
                    let stride = cb * dim;
                    if (4..=256).contains(&stride)
                        && stride.is_multiple_of(4)
                        && count > 0
                        && bv_stride.is_none_or(|s| s == stride)
                        && count.checked_mul(stride) == Some(raw_len)
                    {
                        if let Ok(enc) = encode_vertex_bytes_v0(raw_slice, count, stride) {
                            if enc.len() < raw_len
                                && total_meshopt_decoded + raw_len <= MAX_MESHOPT_TOTAL_BYTES
                            {
                                total_meshopt_decoded += raw_len;
                                replacements.push(Some(BvReplacement::ReplaceMeshopt {
                                    bytes: enc,
                                    decoded_len: raw_len,
                                    count,
                                    byte_stride: stride,
                                    mode: "ATTRIBUTES",
                                    is_vertex_attr: vertex_attr_accessors.contains(&acc_idx),
                                }));
                                continue;
                            }
                        }
                    }
                }
            }
        }

        replacements.push(Some(BvReplacement::KeepRaw(raw_slice.to_vec())));
    }

    // Rebuild BIN chunk and patch JSON bufferViews / images / textures / buffers / extensions.
    let mut new_bin: Vec<u8> = Vec::new();
    let mut fallback_bytes: usize = 0;
    let mut used_meshopt = false;
    let mut replaced_images = false;
    let mut webp_image_indices: HashSet<usize> = HashSet::new();
    let mut non_webp_image_updates: HashMap<usize, String> = HashMap::new();
    let mut image_dims: Vec<(usize, u32, u32)> = Vec::new();

    for (bv_idx, rep_opt) in replacements.into_iter().enumerate() {
        let Some(rep) = rep_opt else { continue };
        let bv_obj = doc["bufferViews"][bv_idx].as_object_mut().ok_or_else(|| {
            OptError::InvalidGeometry("Invalid bufferView entry in character GLB.".to_string())
        })?;

        match rep {
            BvReplacement::KeepRaw(bytes) => {
                let offset = new_bin.len();
                let len = bytes.len();
                new_bin.extend_from_slice(&bytes);
                new_bin.resize(align4(new_bin.len()), 0);
                bv_obj.insert("buffer".to_string(), json!(0));
                bv_obj.insert("byteOffset".to_string(), json!(offset));
                bv_obj.insert("byteLength".to_string(), json!(len));
            }
            BvReplacement::KeepExistingMeshopt { bytes, decoded_len } => {
                used_meshopt = true;
                fallback_bytes = fallback_bytes.saturating_add(decoded_len);
                let offset = new_bin.len();
                let len = bytes.len();
                new_bin.extend_from_slice(&bytes);
                new_bin.resize(align4(new_bin.len()), 0);
                bv_obj.remove("byteOffset");
                bv_obj.insert("buffer".to_string(), json!(1));
                if let Some(ext) = bv_obj
                    .get_mut("extensions")
                    .and_then(|e| e.get_mut("EXT_meshopt_compression"))
                    .and_then(Value::as_object_mut)
                {
                    ext.insert("buffer".to_string(), json!(0));
                    ext.insert("byteOffset".to_string(), json!(offset));
                    ext.insert("byteLength".to_string(), json!(len));
                }
            }
            BvReplacement::ReplaceImage {
                bytes,
                mime_type,
                is_webp,
                width,
                height,
                image_indices,
            } => {
                replaced_images = true;
                let offset = new_bin.len();
                let len = bytes.len();
                new_bin.extend_from_slice(&bytes);
                new_bin.resize(align4(new_bin.len()), 0);
                bv_obj.insert("buffer".to_string(), json!(0));
                bv_obj.insert("byteOffset".to_string(), json!(offset));
                bv_obj.insert("byteLength".to_string(), json!(len));
                for img_i in image_indices {
                    image_dims.push((img_i, width, height));
                    if is_webp {
                        webp_image_indices.insert(img_i);
                    } else {
                        non_webp_image_updates.insert(img_i, mime_type.clone());
                    }
                }
            }
            BvReplacement::ReplaceMeshopt {
                bytes,
                decoded_len,
                count,
                byte_stride,
                mode,
                is_vertex_attr,
            } => {
                used_meshopt = true;
                fallback_bytes = fallback_bytes.saturating_add(decoded_len);
                let offset = new_bin.len();
                let len = bytes.len();
                new_bin.extend_from_slice(&bytes);
                new_bin.resize(align4(new_bin.len()), 0);
                bv_obj.remove("byteOffset");
                bv_obj.insert("buffer".to_string(), json!(1));
                bv_obj.insert("byteLength".to_string(), json!(decoded_len));
                if mode == "ATTRIBUTES" && is_vertex_attr {
                    bv_obj.insert("byteStride".to_string(), json!(byte_stride));
                }
                let mut exts = bv_obj
                    .remove("extensions")
                    .and_then(|v| match v {
                        Value::Object(m) => Some(m),
                        _ => None,
                    })
                    .unwrap_or_default();
                exts.insert(
                    "EXT_meshopt_compression".to_string(),
                    json!({
                        "buffer": 0,
                        "byteOffset": offset,
                        "byteLength": len,
                        "byteStride": byte_stride,
                        "count": count,
                        "mode": mode,
                        "filter": "NONE"
                    }),
                );
                bv_obj.insert("extensions".to_string(), Value::Object(exts));
            }
        }
    }

    if !used_meshopt && !replaced_images {
        return Ok(None);
    }

    for &img_i in &webp_image_indices {
        if let Some(img_obj) = doc["images"][img_i].as_object_mut() {
            img_obj.insert("mimeType".to_string(), json!("image/webp"));
        }
    }
    for (img_i, mime_type) in &non_webp_image_updates {
        if let Some(img_obj) = doc["images"][*img_i].as_object_mut() {
            img_obj.insert("mimeType".to_string(), json!(mime_type));
        }
    }
    if !webp_image_indices.is_empty() || !non_webp_image_updates.is_empty() {
        if let Some(textures) = doc.get_mut("textures").and_then(Value::as_array_mut) {
            for tex in textures {
                let Some(tex_obj) = tex.as_object_mut() else {
                    continue;
                };
                let src = tex_obj
                    .get("extensions")
                    .and_then(|e| e.get("EXT_texture_webp"))
                    .and_then(|w| w.get("source"))
                    .and_then(Value::as_u64)
                    .or_else(|| tex_obj.get("source").and_then(Value::as_u64))
                    .map(|n| n as usize);
                if let Some(src_idx) = src {
                    if webp_image_indices.contains(&src_idx) {
                        tex_obj.remove("source");
                        let mut exts = tex_obj
                            .remove("extensions")
                            .and_then(|v| match v {
                                Value::Object(m) => Some(m),
                                _ => None,
                            })
                            .unwrap_or_default();
                        exts.insert("EXT_texture_webp".to_string(), json!({ "source": src_idx }));
                        tex_obj.insert("extensions".to_string(), Value::Object(exts));
                    } else if non_webp_image_updates.contains_key(&src_idx) {
                        if let Some(Value::Object(exts)) = tex_obj.get_mut("extensions") {
                            exts.remove("EXT_texture_webp");
                            if exts.is_empty() {
                                tex_obj.remove("extensions");
                            }
                        }
                        tex_obj.insert("source".to_string(), json!(src_idx));
                    }
                }
            }
        }
    }

    let any_tex_webp = doc
        .get("textures")
        .and_then(Value::as_array)
        .is_some_and(|textures| {
            textures.iter().any(|t| {
                t.get("extensions")
                    .and_then(|e| e.get("EXT_texture_webp"))
                    .is_some()
            })
        });

    let root = doc.as_object_mut().ok_or_else(|| {
        OptError::InvalidGeometry("Character GLB JSON root is not an object.".to_string())
    })?;
    if any_tex_webp {
        ensure_json_string_array_contains(root, "extensionsUsed", "EXT_texture_webp");
    } else if !non_webp_image_updates.is_empty() {
        for key in ["extensionsUsed", "extensionsRequired"] {
            if let Some(Value::Array(arr)) = root.get_mut(key) {
                arr.retain(|v| v.as_str() != Some("EXT_texture_webp"));
                if arr.is_empty() {
                    root.remove(key);
                }
            }
        }
    }
    if used_meshopt {
        ensure_json_string_array_contains(root, "extensionsUsed", "EXT_meshopt_compression");
        ensure_json_string_array_contains(root, "extensionsRequired", "EXT_meshopt_compression");
        root.insert(
            "buffers".to_string(),
            json!([
                { "byteLength": new_bin.len() },
                {
                    "byteLength": fallback_bytes.max(4),
                    "extensions": { "EXT_meshopt_compression": { "fallback": true } }
                }
            ]),
        );
    } else {
        root.insert("buffers".to_string(), json!([{ "byteLength": new_bin.len() }]));
    }

    let raw_json_out = serde_json::to_vec(&doc)
        .map_err(|e| OptError::InvalidGeometry(format!("Failed to serialize character GLB: {e}")))?;
    let out = assemble_glb(&raw_json_out, &new_bin)?;

    if out.len() >= glb_bytes.len() || max_output_bytes.is_some_and(|cap| out.len() > cap) {
        return Ok(None);
    }
    Ok(Some(PreservedGlbResult {
        bytes: out,
        used_meshopt,
        decoded_meshopt_bytes: if used_meshopt { fallback_bytes } else { 0 },
        image_dims,
    }))
}

/// Surgically optimizes an embedded rigged character GLB by converting textures to WebP
/// (`EXT_texture_webp`) and compressing eligible standalone bufferViews (`EXT_meshopt_compression`)
/// while preserving `scenes`, `nodes`, `meshes`, `skins`, `animations`, `JOINTS_0`, and `WEIGHTS_0` intact.
/// Returns `Ok(Some(new_glb))` only if the output is strictly smaller than `glb_bytes` and <= 16 MiB.
pub fn optimize_rigged_character_glb(
    glb_bytes: &[u8],
    max_tex_size: u32,
    webp_quality: f32,
    cancel: &CancelToken,
) -> Result<Option<Vec<u8>>, OptError> {
    Ok(optimize_glb_preserve_rig(
        glb_bytes,
        max_tex_size,
        webp_quality,
        true,
        true,
        Some(MAX_CUSTOM_CHAR_GLB_BYTES),
        cancel,
    )?
    .map(|r| r.bytes))
}

fn optimized_glb_filename(embedded_name: &str, in_path: &Path) -> String {
    let source = Path::new(embedded_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| in_path.file_stem().and_then(|s| s.to_str()))
        .unwrap_or("stage");
    let clean: String = source
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('_');
    let stem = if trimmed.is_empty() { "stage" } else { trimmed };
    if stem.ends_with("-optimized") {
        format!("{stem}.glb")
    } else {
        format!("{stem}-optimized.glb")
    }
}

/// Checks whether a `.ledstudio` project JSON contains any `sourceKey`-dependent surfaces,
/// anchored lights, or director stage edits/deletions that rely on legacy per-node mesh indexing
/// (Phase 2 P0.1 contract).
fn project_has_dependent_source_keys(project: &Value) -> bool {
    fn contains_source_key(v: &Value) -> bool {
        match v {
            Value::Object(map) => {
                if map
                    .get("sourceKey")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return true;
                }
                map.values().any(contains_source_key)
            }
            Value::Array(arr) => arr.iter().any(contains_source_key),
            _ => false,
        }
    }
    for key in [
        "surfaces",
        "screens",
        "ledScreens",
        "lights",
        "stageEdits",
        "meshEdits",
        "model",
    ] {
        if let Some(val) = project.get(key) {
            if contains_source_key(val) {
                return true;
            }
        }
    }
    for ptr in ["/live/director/edits", "/director/edits"] {
        if project
            .pointer(ptr)
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty())
        {
            return true;
        }
    }
    for ptr in ["/live/director/deletedKeys", "/director/deletedKeys"] {
        if project
            .pointer(ptr)
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            return true;
        }
    }
    false
}

pub fn optimize_ledstudio_file<F>(
    in_path: &Path,
    out_path: &Path,
    config: &JobConfig,
    cancel: &CancelToken,
    on_progress: &mut F,
) -> Result<OptimizationReport, OptError>
where
    F: FnMut(ProgressEvent) + Send,
{
    let started = Instant::now();
    cancel.check()?;
    if !config.drop_meshes.is_empty() {
        return Err(OptError::LedStudio(
            "dropMeshes is not supported on .ledstudio projects because mesh indices are referenced by project surfaces/edits.".to_string(),
        ));
    }
    ensure_distinct_paths(in_path, out_path)?;
    let disk_input_bytes = fs::metadata(in_path)?.len();
    if disk_input_bytes > MAX_LEDSTUDIO_BYTES as u64 {
        return Err(OptError::LedStudio(
            "File size exceeds the 450 MiB .ledstudio limit.".to_string(),
        ));
    }

    on_progress(ProgressEvent {
        phase: "unpack_ledstudio".to_string(),
        done: 0,
        total: 1,
        message: "Unpacking .ledstudio project...".to_string(),
    });
    let raw_bytes = fs::read(in_path)?;
    let (json_text, container_fmt) = decode_container(&raw_bytes, config.password.as_deref())?;
    drop(raw_bytes);

    let mut project: Value = serde_json::from_str(&json_text)
        .map_err(|e| OptError::LedStudio(format!("Invalid .ledstudio JSON: {e}")))?;
    drop(json_text);

    // Preflight FFmpeg BEFORE running expensive 3D mesh/texture optimization so missing FFmpeg
    // fails immediately rather than at 90% after all 3D work completes.
    let export_glb_only = out_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("glb"));
    if !export_glb_only && config.optimize_videos && summarize_embedded_videos(&project).0 > 0 {
        let ff_dir = config
            .video_config
            .as_ref()
            .and_then(|vc| vc.ffmpeg_dir.as_deref());
        let _ = crate::video::runner::require_ffmpeg(ff_dir)?;
    }

    let temp_dir = TempDirGuard::new("alpha_mesh_opt_ls_opt")?;
    let (model_path, embedded_name, embedded_bytes) =
        extract_embedded_model(&project, temp_dir.path())?;

    on_progress(ProgressEvent {
        phase: "ingest".to_string(),
        done: 0,
        total: 1,
        message: format!("Loading embedded stage model ({embedded_name})..."),
    });
    let scene = load_stage_scene(&model_path, config.memory_limit_bytes, cancel)?;
    drop(temp_dir);
    cancel.check()?;

    let protected_names = collect_project_protected_names(&project);
    let project_locked = find_project_locked_mesh_indices(&scene, &protected_names);

    let mut stage_cfg = config.clone();
    let mut instancing_fallback_warning: Option<String> = None;
    let mut pre_adjustments: Vec<String> = Vec::new();
    if !export_glb_only {
        // .ledstudio packages are consumed exclusively by LumiStage Web, so keep Meshopt+WebP
        if stage_cfg.export_compat != crate::types::ExportCompatMode::Meshopt {
            stage_cfg.export_compat = crate::types::ExportCompatMode::Meshopt;
            pre_adjustments.push(
                "exportCompat -> meshopt (.ledstudio requires LumiStage Web format)".to_string(),
            );
        }
        if stage_cfg.preserve_instances && project_has_dependent_source_keys(&project) {
            stage_cfg.preserve_instances = false;
            instancing_fallback_warning = Some(
                "Skipped preserveInstances on .ledstudio with dependent sourceKey surfaces/edits to preserve legacy mesh indices.".to_string(),
            );
            pre_adjustments.push(
                "preserveInstances -> false (.ledstudio contains sourceKey references requiring legacy mesh indices)".to_string(),
            );
        }
    }

    let mut out = optimize_loaded_scene(
        scene,
        &embedded_name,
        embedded_bytes,
        &project_locked,
        &stage_cfg,
        cancel,
        on_progress,
    )?;
    if !pre_adjustments.is_empty() {
        pre_adjustments.extend(out.config_adjustments);
        out.config_adjustments = pre_adjustments;
    }
    if let Some(w) = instancing_fallback_warning {
        out.warnings.push(w);
    }

    if export_glb_only {
        let output_bytes = out.glb_bytes.len() as u64;
        write_bytes_atomic(out_path, &out.glb_bytes)?;

        let byte_savings_pct = if embedded_bytes > 0 {
            ((1.0 - (output_bytes as f64 / embedded_bytes as f64)) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let tri_savings_pct = if out.before_tris > 0 {
            ((1.0 - (out.after_tris as f64 / out.before_tris as f64)) * 1000.0).round() / 10.0
        } else {
            0.0
        };

        on_progress(ProgressEvent {
            phase: "done".to_string(),
            done: 1,
            total: 1,
            message: "Done".to_string(),
        });

        return Ok(OptimizationReport {
            input_path: in_path.to_string_lossy().into_owned(),
            output_path: out_path.to_string_lossy().into_owned(),
            input_bytes: embedded_bytes,
            output_bytes,
            byte_savings_pct,
            before_tris: out.before_tris,
            after_tris: out.after_tris,
            tri_savings_pct,
            before_mesh_count: out.before_mesh_count,
            mesh_count: out.mesh_count,
            texture_count: out.texture_count,
            elapsed_ms: started.elapsed().as_millis() as u64,
            exceeds_web_tri_cap: out.exceeds_web_tri_cap,
            post_heavy: out.post_heavy,
            post_reasons: out.post_reasons,
            warnings: out.warnings,
            mesh_results: out.mesh_results,
            is_ledstudio: true,
            output_kind: "glb".to_string(),
            characters_optimized: 0,
            character_bytes_before: 0,
            character_bytes_after: 0,
            videos_optimized: 0,
            video_bytes_before: 0,
            video_bytes_after: 0,
            crops_rescaled: 0,
            web_ready: out.web_ready,
            web_blocking_reasons: out.web_blocking_reasons,
            decoded_meshopt_bytes: out.decoded_meshopt_bytes,
            passes_run: out.passes_run,
            used_meshopt: out.used_meshopt,
            preserved_instances: out.preserved_instances,
            unique_tris: out.unique_tris,
            draw_calls: out.draw_calls,
            instanced_groups: out.instanced_groups,
            total_instances: out.total_instances,
            instance_vram_bytes: out.instance_vram_bytes,
            effective_config: out.effective_config,
            profile_version: WEB_PROFILE_VERSION,
            config_adjustments: out.config_adjustments,
            quality: out.quality,
            simplify_engine: out.simplify_engine,
        });
    }

    // Repack .ledstudio keeping every field untouched except model.name, model.files,
    // optional model.instancing (Phase 2), and optionally live.customCharacters18[id].data.
    let opt_model_name = optimized_glb_filename(&embedded_name, in_path);
    let model_b64 = BASE64_STD.encode(&out.glb_bytes);
    let model_data_url = format!("data:model/gltf-binary;base64,{model_b64}");

    let model_obj = project
        .get_mut("model")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| OptError::LedStudio("Missing 'model' object in .ledstudio.".to_string()))?;
    model_obj.insert("name".to_string(), Value::String(opt_model_name.clone()));
    model_obj.insert(
        "files".to_string(),
        json!([{
            "name": opt_model_name,
            "path": opt_model_name,
            "data": model_data_url
        }]),
    );
    if out.preserved_instances && out.instanced_groups > 0 {
        model_obj.insert(
            "instancing".to_string(),
            json!({
                "v": 1,
                "minInstances": stage_cfg.instance_min_count.max(2)
            }),
        );
    } else {
        model_obj.remove("instancing");
    }

    let mut characters_optimized = 0usize;
    let mut character_bytes_before = 0u64;
    let mut character_bytes_after = 0u64;

    if config.optimize_characters {
        if let Some(cc_map) = project
            .get_mut("live")
            .and_then(|l| l.get_mut("customCharacters18"))
            .and_then(Value::as_object_mut)
        {
            let total_chars = cc_map.len();
            let mut done_chars = 0usize;
            for (cid, entry) in cc_map.iter_mut() {
                cancel.check()?;
                done_chars += 1;
                on_progress(ProgressEvent {
                    phase: "characters".to_string(),
                    done: done_chars,
                    total: total_chars.max(1),
                    message: format!("Optimizing custom character {done_chars}/{total_chars}..."),
                });
                let Some(data_url) = entry.get("data").and_then(Value::as_str).map(str::to_string)
                else {
                    continue;
                };
                let Ok(raw_char_glb) = decode_data_url_bytes(&data_url, cid) else {
                    out.warnings
                        .push(format!("Skipped character '{cid}': invalid GLB data URL."));
                    continue;
                };
                let before_len = raw_char_glb.len() as u64;
                character_bytes_before = character_bytes_before.saturating_add(before_len);

                match optimize_rigged_character_glb(
                    &raw_char_glb,
                    config.max_tex_size,
                    config.webp_quality,
                    cancel,
                ) {
                    Ok(Some(opt_char_glb)) => {
                        let after_len = opt_char_glb.len() as u64;
                        character_bytes_after = character_bytes_after.saturating_add(after_len);
                        let b64 = BASE64_STD.encode(&opt_char_glb);
                        if let Some(obj) = entry.as_object_mut() {
                            obj.insert(
                                "data".to_string(),
                                Value::String(format!("data:model/gltf-binary;base64,{b64}")),
                            );
                        }
                        characters_optimized += 1;
                    }
                    Ok(None) => {
                        character_bytes_after = character_bytes_after.saturating_add(before_len);
                    }
                    Err(OptError::Cancelled) => return Err(OptError::Cancelled),
                    Err(err) => {
                        character_bytes_after = character_bytes_after.saturating_add(before_len);
                        out.warnings.push(format!(
                            "Kept original character '{cid}' untouched ({err})."
                        ));
                    }
                }
            }
        }
    }

    let mut videos_optimized = 0usize;
    let mut video_bytes_before = 0u64;
    let mut video_bytes_after = 0u64;
    let mut crops_rescaled = 0usize;

    if config.optimize_videos {
        let video_cfg = config.video_config.clone().unwrap_or_default();
        let (total_videos, _) = summarize_embedded_videos(&project);
        if total_videos > 0 {
            let vid_tmp_dir = TempDirGuard::new("alpha_mesh_opt_ls_vid")?;
            let mut crop_updates: Vec<(String, u32, u32, u32, u32)> = Vec::new();
            let mut done_videos = 0usize;

            if let Some(media_arr) = project.get_mut("media").and_then(Value::as_array_mut) {
                for (idx, item) in media_arr.iter_mut().enumerate() {
                    cancel.check()?;
                    let Some(data_url) = item.get("data").and_then(Value::as_str).map(str::to_string)
                    else {
                        continue;
                    };
                    if !is_video_data_url(&data_url) {
                        continue;
                    }
                    done_videos += 1;
                    let media_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let media_name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("video.mp4")
                        .to_string();

                    on_progress(ProgressEvent {
                        phase: "videos".to_string(),
                        done: done_videos.saturating_sub(1).saturating_mul(100),
                        total: total_videos.max(1).saturating_mul(100),
                        message: format!(
                            "Compressing embedded video {done_videos}/{total_videos} ({media_name})..."
                        ),
                    });

                    let Ok(raw_video) = decode_data_url_bytes(&data_url, &format!("media[{idx}]"))
                    else {
                        out.warnings.push(format!(
                            "Skipped embedded video '{media_name}': invalid base64 data URL."
                        ));
                        continue;
                    };
                    let before_len = raw_video.len() as u64;
                    video_bytes_before = video_bytes_before.saturating_add(before_len);

                    let in_ext = source_ext_from_media(&media_name, &data_url);
                    let out_ext = video_cfg.codec.container_ext();
                    let tmp_in = vid_tmp_dir.path().join(format!("in_{idx}.{in_ext}"));
                    let tmp_out = vid_tmp_dir.path().join(format!("out_{idx}.{out_ext}"));
                    fs::write(&tmp_in, &raw_video)?;
                    drop(raw_video);

                    let pre_info = crate::video::runner::require_ffmpeg(
                        video_cfg.ffmpeg_dir.as_deref(),
                    )
                    .and_then(|(_, _, fp)| {
                        crate::video::probe_video_with_cancel(&fp, &tmp_in, Some(cancel))
                    });

                    let (pre_info_opt, source_needs_compat_fix) = match pre_info {
                        Ok(info) => {
                            let incompatible_codec = !info
                                .video_codec
                                .as_deref()
                                .is_some_and(|c| {
                                    matches!(
                                        c.to_ascii_lowercase().as_str(),
                                        "h264" | "vp8" | "vp9"
                                    )
                                });
                            let strip_audio_change = video_cfg.strip_audio && info.has_audio;
                            let needs_fix =
                                incompatible_codec || info.is_hdr_or_10bit || strip_audio_change;
                            (Some(info), needs_fix)
                        }
                        Err(OptError::Cancelled) => {
                            let _ = fs::remove_file(&tmp_in);
                            return Err(OptError::Cancelled);
                        }
                        Err(_) => (None, false),
                    };

                    let video_res = crate::video::optimize_video_file_with_info(
                        &tmp_in,
                        &tmp_out,
                        &video_cfg,
                        pre_info_opt.as_ref(),
                        cancel,
                        |ev| {
                            if ev.phase == "video_encode" {
                                on_progress(ProgressEvent {
                                    phase: "videos".to_string(),
                                    done: done_videos
                                        .saturating_sub(1)
                                        .saturating_mul(100)
                                        .saturating_add(ev.done.min(99)),
                                    total: total_videos.max(1).saturating_mul(100),
                                    message: format!(
                                        "Video {done_videos}/{total_videos} ({media_name}): {}",
                                        ev.message
                                    ),
                                });
                            }
                        },
                    );

                    let _ = fs::remove_file(&tmp_in);

                    match video_res {
                        Ok(vrep) => {
                            let res_reduced = vrep.after_width < vrep.before_width
                                || vrep.after_height < vrep.before_height;
                            let should_adopt = vrep.output_bytes > 0
                                && (vrep.output_bytes < before_len
                                    || source_needs_compat_fix
                                    || res_reduced);
                            if should_adopt {
                                let opt_bytes = fs::read(&tmp_out)?;
                                let _ = fs::remove_file(&tmp_out);
                                let b64 = BASE64_STD.encode(&opt_bytes);
                                let new_name = replace_media_extension(&media_name, out_ext);
                                if let Some(obj) = item.as_object_mut() {
                                    // Preserve media[].id verbatim; update data URL & extension.
                                    obj.insert("name".to_string(), Value::String(new_name));
                                    obj.insert(
                                        "data".to_string(),
                                        Value::String(format!(
                                            "data:{};base64,{b64}",
                                            video_cfg.codec.mime_type()
                                        )),
                                    );
                                }
                                video_bytes_after =
                                    video_bytes_after.saturating_add(opt_bytes.len() as u64);
                                videos_optimized += 1;
                                if !media_id.is_empty()
                                    && (vrep.before_width != vrep.after_width
                                        || vrep.before_height != vrep.after_height)
                                {
                                    crop_updates.push((
                                        media_id,
                                        vrep.before_width,
                                        vrep.before_height,
                                        vrep.after_width,
                                        vrep.after_height,
                                    ));
                                }
                            } else {
                                let _ = fs::remove_file(&tmp_out);
                                video_bytes_after = video_bytes_after.saturating_add(before_len);
                                out.warnings.push(format!(
                                    "Kept original embedded video '{media_name}' (already compact: {before_len} bytes)."
                                ));
                            }
                        }
                        Err(OptError::Cancelled) => {
                            let _ = fs::remove_file(&tmp_out);
                            return Err(OptError::Cancelled);
                        }
                        Err(err) => {
                            let _ = fs::remove_file(&tmp_out);
                            // If FFmpeg itself is missing, fail loudly so user isn't misled.
                            let msg = err.to_string();
                            if msg.contains("FFmpeg not found") || msg.contains("FFprobe not found")
                            {
                                return Err(err);
                            }
                            video_bytes_after = video_bytes_after.saturating_add(before_len);
                            out.warnings.push(format!(
                                "Kept original embedded video '{media_name}' untouched ({msg})."
                            ));
                        }
                    }
                }
            }

            for (mid, ow, oh, nw, nh) in crop_updates {
                crops_rescaled += rescale_screen_crops(&mut project, &mid, ow, oh, nw, nh);
            }
        }
    }

    cancel.check()?;
    on_progress(ProgressEvent {
        phase: "pack_ledstudio".to_string(),
        done: 0,
        total: 1,
        message: "Repacking .ledstudio project...".to_string(),
    });
    let out_json = serde_json::to_string(&project)
        .map_err(|e| OptError::LedStudio(format!("Failed to serialize .ledstudio JSON: {e}")))?;
    drop(project);
    let out_bytes = encode_container(&out_json, &container_fmt, config.password.as_deref())?;
    drop(out_json);

    let output_bytes = out_bytes.len() as u64;
    write_bytes_atomic(out_path, &out_bytes)?;

    if out_bytes.len() > MAX_WEB_SAVE_BYTES {
        out.warnings.push(format!(
            "Repacked .ledstudio is {:.1} MB (> 300 MB browser Save limit in ALPHA LED Studio; desktop/web Open supports up to 450 MB).",
            out_bytes.len() as f64 / 1_048_576.0
        ));
    }
    if out_bytes.len() > MAX_LEDSTUDIO_BYTES {
        out.warnings.push(
            "Repacked .ledstudio exceeds 450 MB limit; consider stripping textures or exporting .glb only."
                .to_string(),
        );
    }

    let byte_savings_pct = if disk_input_bytes > 0 {
        ((1.0 - (output_bytes as f64 / disk_input_bytes as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let tri_savings_pct = if out.before_tris > 0 {
        ((1.0 - (out.after_tris as f64 / out.before_tris as f64)) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    on_progress(ProgressEvent {
        phase: "done".to_string(),
        done: 1,
        total: 1,
        message: "Done".to_string(),
    });

    Ok(OptimizationReport {
        input_path: in_path.to_string_lossy().into_owned(),
        output_path: out_path.to_string_lossy().into_owned(),
        input_bytes: disk_input_bytes,
        output_bytes,
        byte_savings_pct,
        before_tris: out.before_tris,
        after_tris: out.after_tris,
        tri_savings_pct,
        before_mesh_count: out.before_mesh_count,
        mesh_count: out.mesh_count,
        texture_count: out.texture_count,
        elapsed_ms: started.elapsed().as_millis() as u64,
        exceeds_web_tri_cap: out.exceeds_web_tri_cap,
        post_heavy: out.post_heavy,
        post_reasons: out.post_reasons,
        warnings: out.warnings,
        mesh_results: out.mesh_results,
        is_ledstudio: true,
        output_kind: "ledstudio".to_string(),
        characters_optimized,
        character_bytes_before,
        character_bytes_after,
        videos_optimized,
        video_bytes_before,
        video_bytes_after,
        crops_rescaled,
        web_ready: out.web_ready,
        web_blocking_reasons: out.web_blocking_reasons,
        decoded_meshopt_bytes: out.decoded_meshopt_bytes,
        passes_run: out.passes_run,
        used_meshopt: out.used_meshopt,
        preserved_instances: out.preserved_instances,
        unique_tris: out.unique_tris,
        draw_calls: out.draw_calls,
        instanced_groups: out.instanced_groups,
        total_instances: out.total_instances,
        instance_vram_bytes: out.instance_vram_bytes,
        effective_config: out.effective_config,
        profile_version: WEB_PROFILE_VERSION,
        config_adjustments: out.config_adjustments,
        quality: out.quality,
        simplify_engine: out.simplify_engine,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{analyze_file_with_password, optimize_file};
    use image::{ImageBuffer, Rgba};
    use std::io::Cursor;

    fn make_png_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut img = ImageBuffer::<Rgba<u8>, Vec<u8>>::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([
                ((x * 7 + y) % 255) as u8,
                ((y * 11 + x * 3) % 255) as u8,
                ((x ^ y) % 255) as u8,
                255,
            ]);
        }
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn push_padded_bytes(bin: &mut Vec<u8>, data: &[u8]) -> (usize, usize) {
        let off = bin.len();
        bin.extend_from_slice(data);
        bin.resize(align4(bin.len()), 0);
        (off, data.len())
    }

    fn build_glb_from_parts(gltf: Value, bin: Vec<u8>) -> Vec<u8> {
        let json_raw = serde_json::to_vec(&gltf).unwrap();
        let json_len = align4(json_raw.len());
        let bin_len = align4(bin.len());
        let total = 12 + 8 + json_len + 8 + bin_len;
        let mut out = vec![0u8; total];
        out[0..4].copy_from_slice(&GLB_MAGIC.to_le_bytes());
        out[4..8].copy_from_slice(&2u32.to_le_bytes());
        out[8..12].copy_from_slice(&(total as u32).to_le_bytes());
        out[12..16].copy_from_slice(&(json_len as u32).to_le_bytes());
        out[16..20].copy_from_slice(&CHUNK_JSON.to_le_bytes());
        out[20..20 + json_raw.len()].copy_from_slice(&json_raw);
        for b in &mut out[20 + json_raw.len()..20 + json_len] {
            *b = b' ';
        }
        let bh = 20 + json_len;
        out[bh..bh + 4].copy_from_slice(&(bin_len as u32).to_le_bytes());
        out[bh + 4..bh + 8].copy_from_slice(&CHUNK_BIN.to_le_bytes());
        out[bh + 8..bh + 8 + bin.len()].copy_from_slice(&bin);
        out
    }

    fn parse_glb_json_only(glb: &[u8]) -> Value {
        let json_len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        serde_json::from_slice(&glb[20..20 + json_len]).unwrap()
    }

    fn build_stage_glb(with_non_led_screen_name: &str) -> Vec<u8> {
        // Mesh 0: dense sphere-like grid (200 tris), Mesh 1: 8x4 planar backdrop named `with_non_led_screen_name` (32 tris)
        let mut bin = Vec::new();
        let mut pos0 = Vec::new();
        let mut nrm0 = Vec::new();
        let mut uv0 = Vec::new();
        let mut idx0 = Vec::new();
        let n = 10u32;
        for y in 0..=n {
            for x in 0..=n {
                let fx = x as f32 / n as f32;
                let fy = y as f32 / n as f32;
                let z = 0.2 * (fx * std::f32::consts::TAU).sin() * (fy * std::f32::consts::TAU).cos();
                pos0.extend_from_slice(&[fx * 4.0, fy * 4.0, z]);
                nrm0.extend_from_slice(&[0.0, 0.0, 1.0]);
                uv0.extend_from_slice(&[fx, fy]);
            }
        }
        for y in 0..n {
            for x in 0..n {
                let a = y * (n + 1) + x;
                let b = a + 1;
                let c = a + n + 1;
                let d = c + 1;
                idx0.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }

        let mut pos1 = Vec::new();
        let mut nrm1 = Vec::new();
        let mut uv1 = Vec::new();
        let mut idx1 = Vec::new();
        for y in 0..=4u32 {
            for x in 0..=4u32 {
                let fx = x as f32 / 4.0;
                let fy = y as f32 / 4.0;
                // Thick box-like depth (1.0m) so heuristic does NOT mark it planar,
                // proving project_led_ref lock actually triggers!
                let z = if (x + y) % 2 == 0 { 0.0 } else { 0.5 };
                pos1.extend_from_slice(&[fx * 4.0, fy * 2.0, z]);
                nrm1.extend_from_slice(&[0.0, 0.0, 1.0]);
                uv1.extend_from_slice(&[fx, fy]);
            }
        }
        for y in 0..4u32 {
            for x in 0..4u32 {
                let a = y * 5 + x;
                let b = a + 1;
                let c = a + 5;
                let d = c + 1;
                idx1.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }

        let to_bytes_f32 = |v: &[f32]| -> Vec<u8> {
            v.iter().flat_map(|f| f.to_le_bytes()).collect()
        };
        let to_bytes_u32 = |v: &[u32]| -> Vec<u8> {
            v.iter().flat_map(|i| i.to_le_bytes()).collect()
        };

        let (o0, l0) = push_padded_bytes(&mut bin, &to_bytes_f32(&pos0));
        let (o1, l1) = push_padded_bytes(&mut bin, &to_bytes_f32(&nrm0));
        let (o2, l2) = push_padded_bytes(&mut bin, &to_bytes_f32(&uv0));
        let (o3, l3) = push_padded_bytes(&mut bin, &to_bytes_u32(&idx0));
        let (o4, l4) = push_padded_bytes(&mut bin, &to_bytes_f32(&pos1));
        let (o5, l5) = push_padded_bytes(&mut bin, &to_bytes_f32(&nrm1));
        let (o6, l6) = push_padded_bytes(&mut bin, &to_bytes_f32(&uv1));
        let (o7, l7) = push_padded_bytes(&mut bin, &to_bytes_u32(&idx1));

        let gltf = json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0, 1] }],
            "nodes": [
                { "name": "CarvedArch", "mesh": 0 },
                { "name": with_non_led_screen_name, "mesh": 1 }
            ],
            "meshes": [
                { "name": "CarvedArch", "primitives": [{ "attributes": { "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2 }, "indices": 3, "material": 0 }] },
                { "name": with_non_led_screen_name, "primitives": [{ "attributes": { "POSITION": 4, "NORMAL": 5, "TEXCOORD_0": 6 }, "indices": 7, "material": 0 }] }
            ],
            "materials": [{ "name": "MatA", "pbrMetallicRoughness": { "baseColorFactor": [1.0, 1.0, 1.0, 1.0] } }],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": pos0.len() / 3, "type": "VEC3", "min": [0.0, 0.0, -0.3], "max": [4.0, 4.0, 0.3] },
                { "bufferView": 1, "componentType": 5126, "count": nrm0.len() / 3, "type": "VEC3" },
                { "bufferView": 2, "componentType": 5126, "count": uv0.len() / 2, "type": "VEC2" },
                { "bufferView": 3, "componentType": 5125, "count": idx0.len(), "type": "SCALAR" },
                { "bufferView": 4, "componentType": 5126, "count": pos1.len() / 3, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [4.0, 2.0, 0.5] },
                { "bufferView": 5, "componentType": 5126, "count": nrm1.len() / 3, "type": "VEC3" },
                { "bufferView": 6, "componentType": 5126, "count": uv1.len() / 2, "type": "VEC2" },
                { "bufferView": 7, "componentType": 5125, "count": idx1.len(), "type": "SCALAR" }
            ],
            "bufferViews": [
                { "buffer": 0, "byteOffset": o0, "byteLength": l0 },
                { "buffer": 0, "byteOffset": o1, "byteLength": l1 },
                { "buffer": 0, "byteOffset": o2, "byteLength": l2 },
                { "buffer": 0, "byteOffset": o3, "byteLength": l3 },
                { "buffer": 0, "byteOffset": o4, "byteLength": l4 },
                { "buffer": 0, "byteOffset": o5, "byteLength": l5 },
                { "buffer": 0, "byteOffset": o6, "byteLength": l6 },
                { "buffer": 0, "byteOffset": o7, "byteLength": l7 }
            ],
            "buffers": [{ "byteLength": bin.len() }]
        });
        build_glb_from_parts(gltf, bin)
    }

    fn build_rigged_character_glb() -> Vec<u8> {
        let mut bin = Vec::new();
        // Repeat enough vertices so Meshopt compression strictly shrinks bufferViews.
        let vcount = 128usize;
        let mut pos = Vec::with_capacity(vcount * 3);
        let mut nrm = Vec::with_capacity(vcount * 3);
        let mut uv = Vec::with_capacity(vcount * 2);
        let mut joints = Vec::with_capacity(vcount * 4);
        let mut weights = Vec::with_capacity(vcount * 4);
        for i in 0..vcount {
            let f = i as f32 * 0.01;
            pos.extend_from_slice(&[f, (i % 4) as f32 * 0.4, 0.0]);
            nrm.extend_from_slice(&[0.0, 0.0, 1.0]);
            uv.extend_from_slice(&[f.fract(), 0.5]);
            joints.extend_from_slice(&[0u8, 1u8, 0u8, 0u8]);
            weights.extend_from_slice(&[0.7f32, 0.3f32, 0.0, 0.0]);
        }
        let mut idx = Vec::new();
        for t in 0..120u16 {
            idx.extend_from_slice(&[t, (t + 1) % vcount as u16, (t + 2) % vcount as u16]);
        }
        let ibm: [f32; 32] = [
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, -0.5, 0.0, 1.0,
        ];
        let anim_in: [f32; 2] = [0.0, 1.0];
        let anim_out: [f32; 6] = [0.0, 0.0, 0.0, 0.0, 0.2, 0.0];
        let png = make_png_bytes(128, 128);

        let f32b = |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
        let u16b = |v: &[u16]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };

        let (o0, l0) = push_padded_bytes(&mut bin, &f32b(&pos));
        let (o1, l1) = push_padded_bytes(&mut bin, &f32b(&nrm));
        let (o2, l2) = push_padded_bytes(&mut bin, &f32b(&uv));
        let (o3, l3) = push_padded_bytes(&mut bin, &joints);
        let (o4, l4) = push_padded_bytes(&mut bin, &f32b(&weights));
        let (o5, l5) = push_padded_bytes(&mut bin, &u16b(&idx));
        let (o6, l6) = push_padded_bytes(&mut bin, &f32b(&ibm));
        let (o7, l7) = push_padded_bytes(&mut bin, &f32b(&anim_in));
        let (o8, l8) = push_padded_bytes(&mut bin, &f32b(&anim_out));
        let (o9, l9) = push_padded_bytes(&mut bin, &png);

        let gltf = json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0, 1] }],
            "nodes": [
                { "name": "DancerBody", "mesh": 0, "skin": 0 },
                { "name": "RootBone", "children": [2] },
                { "name": "SpineBone", "translation": [0.0, 0.5, 0.0] }
            ],
            "skins": [{ "joints": [1, 2], "inverseBindMatrices": 6 }],
            "animations": [{
                "name": "Idle",
                "samplers": [{ "input": 7, "output": 8, "interpolation": "LINEAR" }],
                "channels": [{ "sampler": 0, "target": { "node": 2, "path": "translation" } }]
            }],
            "meshes": [{
                "name": "DancerMesh",
                "primitives": [{
                    "attributes": { "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2, "JOINTS_0": 3, "WEIGHTS_0": 4 },
                    "indices": 5,
                    "material": 0
                }]
            }],
            "materials": [{
                "name": "DancerMat",
                "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } }
            }],
            "textures": [{ "source": 0 }],
            "images": [{ "bufferView": 9, "mimeType": "image/png" }],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": vcount, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [1.3, 1.2, 0.0] },
                { "bufferView": 1, "componentType": 5126, "count": vcount, "type": "VEC3" },
                { "bufferView": 2, "componentType": 5126, "count": vcount, "type": "VEC2" },
                { "bufferView": 3, "componentType": 5121, "count": vcount, "type": "VEC4" },
                { "bufferView": 4, "componentType": 5126, "count": vcount, "type": "VEC4" },
                { "bufferView": 5, "componentType": 5123, "count": idx.len(), "type": "SCALAR" },
                { "bufferView": 6, "componentType": 5126, "count": 2, "type": "MAT4" },
                { "bufferView": 7, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0.0], "max": [1.0] },
                { "bufferView": 8, "componentType": 5126, "count": 2, "type": "VEC3" }
            ],
            "bufferViews": [
                { "buffer": 0, "byteOffset": o0, "byteLength": l0 },
                { "buffer": 0, "byteOffset": o1, "byteLength": l1 },
                { "buffer": 0, "byteOffset": o2, "byteLength": l2 },
                { "buffer": 0, "byteOffset": o3, "byteLength": l3 },
                { "buffer": 0, "byteOffset": o4, "byteLength": l4 },
                { "buffer": 0, "byteOffset": o5, "byteLength": l5 },
                { "buffer": 0, "byteOffset": o6, "byteLength": l6 },
                { "buffer": 0, "byteOffset": o7, "byteLength": l7 },
                { "buffer": 0, "byteOffset": o8, "byteLength": l8 },
                { "buffer": 0, "byteOffset": o9, "byteLength": l9 }
            ],
            "buffers": [{ "byteLength": bin.len() }]
        });
        build_glb_from_parts(gltf, bin)
    }

    fn make_sample_project_json(stage_glb: &[u8], char_glb: Option<&[u8]>) -> Value {
        let stage_url = format!(
            "data:model/gltf-binary;base64,{}",
            BASE64_STD.encode(stage_glb)
        );
        let mut live = json!({
            "show": { "tracks": [], "clips": [], "people": [] },
            "mount136": {
                "attachments": [{ "meshRef": "|BackdropPanel|0.00_0.00_0.00|1" }]
            }
        });
        if let Some(ch) = char_glb {
            live["customCharacters18"] = json!({
                "custom_dancer_1": {
                    "name": "Dancer 1",
                    "height": 1.72,
                    "data": format!("data:model/gltf-binary;base64,{}", BASE64_STD.encode(ch))
                }
            });
        }
        json!({
            "format": "ALPHA_LED_STUDIO/0.2",
            "schemaVersion": 2,
            "appVersion": "15.1.0",
            "projectName": "TestShow",
            "coordinates": { "unit": "m" },
            "model": {
                "name": "stage.glb",
                "demo": false,
                "blank": false,
                "files": [{ "name": "stage.glb", "path": "stage.glb", "data": stage_url }]
            },
            "media": [{ "id": "m1", "name": "clip.mp4", "data": "data:video/mp4;base64,AAAA" }],
            "screens": [{
                "id": "scr_1",
                "name": "BackdropPanel",
                "w": 1920,
                "h": 1080,
                "mesh": { "name": "BackdropPanel", "p": "0", "uv": "0" }
            }],
            "master": { "width": 3840, "height": 1080 },
            "lights": [{ "id": "l1", "name": "Beam 1" }],
            "live": live
        })
    }

    #[test]
    fn container_roundtrips_plain_gzip_lumipak_and_lumienc() {
        let sample = r#"{"format":"ALPHA_LED_STUDIO/0.2","ok":true}"#;
        for fmt in [
            ContainerFormat::Plain,
            ContainerFormat::Gzip,
            ContainerFormat::LumiPak {
                kind: KIND_PROJECT,
                compressed: true,
            },
            ContainerFormat::LumiPak {
                kind: KIND_PROJECT,
                compressed: false,
            },
            ContainerFormat::LumiEnc {
                kind: KIND_PROJECT,
                compressed: true,
                iterations: 10_000,
            },
        ] {
            let pw = matches!(fmt, ContainerFormat::LumiEnc { .. }).then_some("Secret#2026");
            let encoded = encode_container(sample, &fmt, pw).unwrap();
            let (decoded, detected) = decode_container(&encoded, pw).unwrap();
            assert_eq!(decoded, sample);
            assert_eq!(detected, fmt);
        }

        let enc = encode_container(
            sample,
            &ContainerFormat::LumiEnc {
                kind: KIND_PROJECT,
                compressed: true,
                iterations: 10_000,
            },
            Some("pw123"),
        )
        .unwrap();
        assert!(matches!(
            decode_container(&enc, None).unwrap_err(),
            OptError::PasswordRequired
        ));
        assert!(matches!(
            decode_container(&enc, Some("wrong")).unwrap_err(),
            OptError::WrongPassword
        ));

        let stagepack = encode_container(
            sample,
            &ContainerFormat::LumiPak {
                kind: KIND_STAGEPACK,
                compressed: true,
            },
            None,
        )
        .unwrap();
        assert!(matches!(
            decode_container(&stagepack, None).unwrap_err(),
            OptError::LedStudio(_)
        ));
    }

    #[test]
    fn rejects_embedded_path_traversal_and_unsupported_variants() {
        let dir = TempDirGuard::new("alpha_ls_sec").unwrap();
        let bad_proj = json!({
            "format": "ALPHA_LED_STUDIO/0.2",
            "model": {
                "name": "bad.glb",
                "files": [{ "name": "../escape.glb", "path": "../escape.glb", "data": "data:model/gltf-binary;base64,AAAA" }]
            }
        });
        assert!(matches!(
            extract_embedded_model(&bad_proj, dir.path()).unwrap_err(),
            OptError::PathSafety(_)
        ));

        let demo_proj = json!({
            "format": "ALPHA_LED_STUDIO/0.2",
            "model": { "name": "Demo", "demo": true, "files": [] }
        });
        assert!(matches!(
            extract_embedded_model(&demo_proj, dir.path()).unwrap_err(),
            OptError::LedStudio(_)
        ));

        let dae_proj = json!({
            "format": "ALPHA_LED_STUDIO/0.2",
            "model": {
                "name": "stage.dae",
                "files": [{ "name": "stage.dae", "path": "stage.dae", "data": "data:text/xml;base64,PD94bWw+PC94bWw+" }]
            }
        });
        assert!(matches!(
            extract_embedded_model(&dae_proj, dir.path()).unwrap_err(),
            OptError::UnsupportedDae
        ));

        assert!(matches!(
            sanitize_embedded_rel_path("stage.glb:ads_stream").unwrap_err(),
            OptError::PathSafety(_)
        ));
    }

    #[test]
    fn ledstudio_pipeline_locks_project_refs_preserves_json_and_handles_characters() {
        let dir = TempDirGuard::new("alpha_ls_pipe").unwrap();
        let stage_glb = build_stage_glb("BackdropPanel");
        let char_glb = build_rigged_character_glb();
        let project = make_sample_project_json(&stage_glb, Some(&char_glb));
        let proj_bytes = encode_container(
            &serde_json::to_string(&project).unwrap(),
            &ContainerFormat::LumiPak {
                kind: KIND_PROJECT,
                compressed: true,
            },
            None,
        )
        .unwrap();

        let in_path = dir.path().join("show.ledstudio");
        let out_default = dir.path().join("show-optimized.ledstudio");
        let out_with_chars = dir.path().join("show-chars.ledstudio");
        let out_glb_only = dir.path().join("show-stage.glb");
        fs::write(&in_path, &proj_bytes).unwrap();

        let analysis =
            analyze_file_with_password(&in_path, 256 * 1024 * 1024, None, &CancelToken::new())
                .unwrap();
        assert!(analysis.is_ledstudio);
        assert_eq!(analysis.ledstudio_container.as_deref(), Some("LUMIPAK1"));
        assert_eq!(analysis.project_screen_count, 1);
        assert_eq!(analysis.custom_character_count, 1);
        let backdrop_item = analysis
            .meshes
            .iter()
            .find(|m| m.name == "BackdropPanel")
            .unwrap();
        assert!(backdrop_item.auto_locked);
        assert_eq!(backdrop_item.lock_reason, "project_led_ref");

        // 1. Default optimization (optimize_characters = false, merge_static = true)
        let cfg_default = JobConfig {
            ratio: 0.4,
            target_error: 0.05,
            merge_static_by_material: true,
            optimize_characters: false,
            ..Default::default()
        };
        let rep1 = optimize_file(&in_path, &out_default, &cfg_default, &CancelToken::new(), |_| {})
            .unwrap();
        assert!(rep1.is_ledstudio);
        assert_eq!(rep1.output_kind, "ledstudio");
        assert_eq!(rep1.characters_optimized, 0);
        assert!(rep1.after_tris < rep1.before_tris);

        let (dec1_txt, dec1_fmt) =
            decode_container(&fs::read(&out_default).unwrap(), None).unwrap();
        assert!(matches!(dec1_fmt, ContainerFormat::LumiPak { .. }));
        let dec1_json: Value = serde_json::from_str(&dec1_txt).unwrap();
        // Non-model sections remain identical; BackdropPanel stays separate & locked at 32 tris
        assert_eq!(dec1_json["screens"], project["screens"]);
        assert_eq!(dec1_json["media"], project["media"]);
        assert_eq!(dec1_json["lights"], project["lights"]);
        assert_eq!(
            dec1_json["live"]["customCharacters18"],
            project["live"]["customCharacters18"]
        );

        let re_analysis =
            analyze_file_with_password(&out_default, 256 * 1024 * 1024, None, &CancelToken::new())
                .unwrap();
        assert_eq!(
            re_analysis
                .meshes
                .iter()
                .find(|m| m.name == "BackdropPanel")
                .unwrap()
                .tris,
            32
        );

        // 2. With optimize_characters = true: character shrinks & retains skins/animations/JOINTS_0
        let cfg_chars = JobConfig {
            ratio: 0.4,
            target_error: 0.05,
            optimize_characters: true,
            ..Default::default()
        };
        let rep2 = optimize_file(&in_path, &out_with_chars, &cfg_chars, &CancelToken::new(), |_| {})
            .unwrap();
        assert_eq!(rep2.characters_optimized, 1);
        assert!(rep2.character_bytes_after < rep2.character_bytes_before);

        let (dec2_txt, _) = decode_container(&fs::read(&out_with_chars).unwrap(), None).unwrap();
        let dec2_json: Value = serde_json::from_str(&dec2_txt).unwrap();
        let char_url = dec2_json["live"]["customCharacters18"]["custom_dancer_1"]["data"]
            .as_str()
            .unwrap();
        let opt_char_bytes = decode_data_url_bytes(char_url, "opt_char").unwrap();
        let opt_char_json = parse_glb_json_only(&opt_char_bytes);
        assert!(opt_char_json["skins"].as_array().unwrap().len() == 1);
        assert!(opt_char_json["animations"].as_array().unwrap().len() == 1);
        assert!(opt_char_json["meshes"][0]["primitives"][0]["attributes"]["JOINTS_0"].is_u64());
        assert!(opt_char_json["meshes"][0]["primitives"][0]["attributes"]["WEIGHTS_0"].is_u64());
        assert_eq!(opt_char_json["images"][0]["mimeType"], "image/webp");

        // 3. Extract-only GLB output from .ledstudio
        let rep3 = optimize_file(&in_path, &out_glb_only, &cfg_default, &CancelToken::new(), |_| {})
            .unwrap();
        assert!(rep3.is_ledstudio);
        assert_eq!(rep3.output_kind, "glb");
        assert_eq!(&fs::read(&out_glb_only).unwrap()[0..4], b"glTF");
    }

    #[test]
    fn preserves_non_triangle_strip_indices_and_omits_non_vertex_bytestride() {
        let mut bin = Vec::new();
        let vcount = 128usize;
        let mut pos = Vec::with_capacity(vcount * 3);
        let mut nrm = Vec::with_capacity(vcount * 3);
        let mut uv = Vec::with_capacity(vcount * 2);
        let mut joints = Vec::with_capacity(vcount * 4);
        let mut weights = Vec::with_capacity(vcount * 4);
        for i in 0..vcount {
            let f = i as f32 * 0.01;
            pos.extend_from_slice(&[f, (i % 4) as f32 * 0.4, 0.0]);
            nrm.extend_from_slice(&[0.0, 0.0, 1.0]);
            uv.extend_from_slice(&[f.fract(), 0.5]);
            joints.extend_from_slice(&[0u8, 1u8, 0u8, 0u8]);
            weights.extend_from_slice(&[0.7f32, 0.3f32, 0.0, 0.0]);
        }
        // Index count divisible by 3 (120) on TRIANGLE_STRIP (mode: 5) must NOT use TRIANGLES meshopt
        let strip_idx: Vec<u16> = (0..120u16).map(|i| i % vcount as u16).collect();
        // Make inverseBindMatrices large/repetitive enough to compress via ATTRIBUTES v0
        let mut ibm = Vec::with_capacity(64 * 16);
        for _ in 0..64 {
            ibm.extend_from_slice(&[
                1.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ]);
        }
        let mut anim_in = Vec::with_capacity(64);
        let mut anim_out = Vec::with_capacity(64 * 3);
        for i in 0..64 {
            anim_in.push(i as f32 * 0.1);
            anim_out.extend_from_slice(&[0.0f32, 0.2, 0.0]);
        }
        let f32b = |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
        let u16b = |v: &[u16]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };

        let (o0, l0) = push_padded_bytes(&mut bin, &f32b(&pos));
        let (o1, l1) = push_padded_bytes(&mut bin, &f32b(&nrm));
        let (o2, l2) = push_padded_bytes(&mut bin, &f32b(&uv));
        let (o3, l3) = push_padded_bytes(&mut bin, &joints);
        let (o4, l4) = push_padded_bytes(&mut bin, &f32b(&weights));
        let (o5, l5) = push_padded_bytes(&mut bin, &u16b(&strip_idx));
        let (o6, l6) = push_padded_bytes(&mut bin, &f32b(&ibm));
        let (o7, l7) = push_padded_bytes(&mut bin, &f32b(&anim_in));
        let (o8, l8) = push_padded_bytes(&mut bin, &f32b(&anim_out));

        let joint_nodes: Vec<Value> = (1..=64)
            .map(|i| json!({ "name": format!("Bone{i}"), "translation": [0.0, 0.05, 0.0] }))
            .collect();
        let mut nodes = vec![json!({ "name": "DancerBody", "mesh": 0, "skin": 0 })];
        nodes.extend(joint_nodes);
        let joint_indices: Vec<usize> = (1..=64).collect();

        let gltf = json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0, 1] }],
            "nodes": nodes,
            "skins": [{ "joints": joint_indices, "inverseBindMatrices": 6 }],
            "animations": [{
                "name": "Idle",
                "samplers": [{ "input": 7, "output": 8, "interpolation": "LINEAR" }],
                "channels": [{ "sampler": 0, "target": { "node": 2, "path": "translation" } }]
            }],
            "meshes": [{
                "name": "StripMesh",
                "primitives": [{
                    "attributes": { "POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2, "JOINTS_0": 3, "WEIGHTS_0": 4 },
                    "indices": 5,
                    "mode": 5
                }]
            }],
            "accessors": [
                { "bufferView": 0, "componentType": 5126, "count": vcount, "type": "VEC3" },
                { "bufferView": 1, "componentType": 5126, "count": vcount, "type": "VEC3" },
                { "bufferView": 2, "componentType": 5126, "count": vcount, "type": "VEC2" },
                { "bufferView": 3, "componentType": 5121, "count": vcount, "type": "VEC4" },
                { "bufferView": 4, "componentType": 5126, "count": vcount, "type": "VEC4" },
                { "bufferView": 5, "componentType": 5123, "count": strip_idx.len(), "type": "SCALAR" },
                { "bufferView": 6, "componentType": 5126, "count": 64, "type": "MAT4" },
                { "bufferView": 7, "componentType": 5126, "count": 64, "type": "SCALAR" },
                { "bufferView": 8, "componentType": 5126, "count": 64, "type": "VEC3" }
            ],
            "bufferViews": [
                { "buffer": 0, "byteOffset": o0, "byteLength": l0 },
                { "buffer": 0, "byteOffset": o1, "byteLength": l1 },
                { "buffer": 0, "byteOffset": o2, "byteLength": l2 },
                { "buffer": 0, "byteOffset": o3, "byteLength": l3 },
                { "buffer": 0, "byteOffset": o4, "byteLength": l4 },
                { "buffer": 0, "byteOffset": o5, "byteLength": l5 },
                { "buffer": 0, "byteOffset": o6, "byteLength": l6 },
                { "buffer": 0, "byteOffset": o7, "byteLength": l7 },
                { "buffer": 0, "byteOffset": o8, "byteLength": l8 }
            ],
            "buffers": [{ "byteLength": bin.len() }]
        });
        let glb = build_glb_from_parts(gltf, bin);
        let opt = optimize_rigged_character_glb(&glb, 2048, 0.80, &CancelToken::new())
            .unwrap()
            .expect("character GLB should optimize");
        let out_json = parse_glb_json_only(&opt);

        // BufferView 5 (TRIANGLE_STRIP indices) must remain uncompressed raw bytes
        assert!(out_json["bufferViews"][5]
            .get("extensions")
            .and_then(|e| e.get("EXT_meshopt_compression"))
            .is_none());
        // BufferView 0 (POSITION vertex attribute) is compressed and carries byteStride
        assert!(out_json["bufferViews"][0]["extensions"]["EXT_meshopt_compression"].is_object());
        assert_eq!(out_json["bufferViews"][0]["byteStride"], 12);
        // BufferView 6 (inverseBindMatrices) & 8 (anim output) must NOT carry top-level bufferView.byteStride
        assert!(out_json["bufferViews"][6]["extensions"]["EXT_meshopt_compression"].is_object());
        assert!(out_json["bufferViews"][6].get("byteStride").is_none());
        assert!(out_json["bufferViews"][8].get("byteStride").is_none());
    }

    #[test]
    fn reoptimizes_single_buffer_existing_meshopt_character_glb_cleanly() {
        // 1-buffer GLB containing an existing EXT_meshopt_compression bufferView + PNG texture
        let mut raw_pos = Vec::with_capacity(64 * 12);
        for i in 0..64 {
            for f in [i as f32 * 0.01, 0.0f32, 0.0f32] {
                raw_pos.extend_from_slice(&f.to_le_bytes());
            }
        }
        let encoded_pos = encode_vertex_bytes_v0(&raw_pos, 64, 12).unwrap();
        let png = make_png_bytes(128, 128);

        let mut bin = vec![0u8; 16]; // non-zero initial offset
        let (meshopt_off, meshopt_len) = push_padded_bytes(&mut bin, &encoded_pos);
        let (img_off, img_len) = push_padded_bytes(&mut bin, &png);

        let gltf = json!({
            "asset": { "version": "2.0" },
            "extensionsUsed": ["EXT_meshopt_compression"],
            "extensionsRequired": ["EXT_meshopt_compression"],
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "name": "DancerBody", "mesh": 0 }],
            "meshes": [{
                "name": "DancerMesh",
                "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }]
            }],
            "materials": [{
                "name": "Mat",
                "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } }
            }],
            "textures": [{ "source": 0 }],
            "images": [{ "bufferView": 1, "mimeType": "image/png" }],
            "accessors": [{ "bufferView": 0, "componentType": 5126, "count": 64, "type": "VEC3" }],
            "bufferViews": [
                {
                    "buffer": 0,
                    "byteOffset": 999,
                    "byteLength": raw_pos.len(),
                    "byteStride": 12,
                    "extensions": {
                        "EXT_meshopt_compression": {
                            "buffer": 0,
                            "byteOffset": meshopt_off,
                            "byteLength": meshopt_len,
                            "byteStride": 12,
                            "count": 64,
                            "mode": "ATTRIBUTES",
                            "filter": "NONE"
                        }
                    }
                },
                { "buffer": 0, "byteOffset": img_off, "byteLength": img_len }
            ],
            "buffers": [{ "byteLength": bin.len() }]
        });
        let glb = build_glb_from_parts(gltf, bin);
        let opt = optimize_rigged_character_glb(&glb, 2048, 0.80, &CancelToken::new())
            .unwrap()
            .expect("1-buffer meshopt character GLB should optimize texture");
        let out_json = parse_glb_json_only(&opt);

        assert_eq!(out_json["buffers"].as_array().unwrap().len(), 2);
        assert!(out_json["buffers"][1]["byteLength"].as_u64().unwrap() >= 4);
        assert_eq!(out_json["bufferViews"][0]["buffer"], 1);
        assert!(out_json["bufferViews"][0].get("byteOffset").is_none());
        assert_eq!(out_json["images"][0]["mimeType"], "image/webp");
    }

    #[test]
    fn job_config_redacts_password_in_debug_and_skips_serializing() {
        let cfg = JobConfig {
            password: Some("TopSecret#99".to_string()),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("TopSecret#99"));
        assert!(dbg.contains("<redacted>"));
        let json_str = serde_json::to_string(&cfg).unwrap();
        assert!(!json_str.contains("TopSecret#99"));
        assert!(!json_str.contains("\"password\""));
    }

    #[test]
    fn rescales_and_clamps_screen_crops_on_video_downscale() {
        let mut proj = json!({
            "media": [
                { "id": "media_main", "name": "stage4k.mov", "data": "data:video/quicktime;base64,AAAA" },
                { "id": "media_img", "name": "logo.png", "data": "data:image/png;base64,BBBB" }
            ],
            "screens": [
                { "id": "s1", "source": "media_main", "crop": [0, 0, 3840, 2160] },
                { "id": "s2", "source": "media_main", "crop": [1920, 540, 1920, 1080] },
                { "id": "s3", "source": "media_main", "crop": [3839, 2159, 10, 10] },
                { "id": "s4", "source": "media_img", "crop": [100, 100, 500, 500] }
            ]
        });

        let (vcnt, vbytes) = summarize_embedded_videos(&proj);
        assert_eq!(vcnt, 1);
        assert_eq!(vbytes, 3);

        let updated = rescale_screen_crops(&mut proj, "media_main", 3840, 2160, 1920, 1080);
        assert_eq!(updated, 3);
        assert_eq!(proj["screens"][0]["crop"], json!([0, 0, 1920, 1080]));
        assert_eq!(proj["screens"][1]["crop"], json!([960, 270, 960, 540]));
        // Edge pixel safely clamped inside [0, 1919] and [0, 1079] with >=1 size
        assert_eq!(proj["screens"][2]["crop"], json!([1919, 1079, 1, 1]));
        // Unrelated image screen untouched
        assert_eq!(proj["screens"][3]["crop"], json!([100, 100, 500, 500]));
    }

    #[test]
    fn is_video_data_url_handles_multibyte_utf8_without_panicking() {
        assert!(!is_video_data_url("🎬🎬🎬"));
        assert!(!is_video_data_url("tên_tệp_ảnh_sân_khấu"));
        assert!(!is_video_data_url("   data:image/png;base64,AAAA"));
        assert!(is_video_data_url("  DATA:VIDEO/mp4;base64,AAAA"));
    }

    #[test]
    fn ledstudio_embedded_video_compresses_and_rescales_crops_when_ffmpeg_installed() {
        let status = crate::video::detect_ffmpeg(None);
        let Some(ff) = status.ffmpeg_path.as_deref() else {
            return;
        };
        let dir = TempDirGuard::new("alpha_mesh_opt_ls_vid_e2e").unwrap();
        let raw_vid = dir.path().join("raw_4k.mp4");
        let mut gen = std::process::Command::new(ff);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            gen.creation_flags(0x0800_0000);
        }
        let ok = gen
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=2560x1440:rate=60:duration=1",
                "-c:v",
                if status.has_x264 {
                    "libx264"
                } else if status.has_openh264 {
                    "libopenh264"
                } else {
                    "mpeg4"
                },
                "-b:v",
                "8000k",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&raw_vid)
            .stdin(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return;
        }
        let vid_bytes = fs::read(&raw_vid).unwrap();
        let vid_b64 = BASE64_STD.encode(&vid_bytes);

        let obj_bytes = b"o StageFloor\nv 0 0 0\nv 4 0 0\nv 4 0 4\nv 0 0 4\nf 1 2 3\nf 1 3 4\n";
        let obj_b64 = BASE64_STD.encode(obj_bytes);

        let proj = json!({
            "format": "ALPHA_LED_STUDIO/0.2",
            "schemaVersion": 2,
            "model": {
                "name": "stage.obj",
                "files": [{
                    "name": "stage.obj",
                    "path": "stage.obj",
                    "data": format!("data:text/plain;base64,{obj_b64}")
                }]
            },
            "media": [{
                "id": "media_led_01",
                "name": "backdrop_4k.mov",
                "data": format!("data:video/quicktime;base64,{vid_b64}")
            }],
            "screens": [
                { "id": "scr_full", "name": "LED_MAIN", "source": "media_led_01", "crop": [0, 0, 2560, 1440] },
                { "id": "scr_quad", "name": "LED_RIGHT", "source": "media_led_01", "crop": [1280, 720, 1280, 720] }
            ]
        });

        let in_ls = dir.path().join("stage_with_video.ledstudio");
        let out_ls = dir.path().join("stage_with_video_opt.ledstudio");
        fs::write(&in_ls, serde_json::to_vec(&proj).unwrap()).unwrap();

        let cancel = CancelToken::new();
        let analysis = analyze_file_with_password(&in_ls, 512 * 1024 * 1024, None, &cancel)
            .expect("analyze ledstudio ok");
        assert_eq!(analysis.video_count, 1);
        assert!(analysis.video_bytes > 0);

        let cfg = JobConfig {
            optimize_videos: true,
            video_config: Some(crate::video::VideoJobConfig {
                max_height: 720,
                max_fps: 30,
                crf: 28,
                strip_audio: true,
                hw_accel: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let report =
            optimize_file(&in_ls, &out_ls, &cfg, &cancel, |_| {}).expect("optimize ledstudio ok");
        assert_eq!(report.videos_optimized, 1);
        assert_eq!(report.crops_rescaled, 2);
        assert!(report.video_bytes_after < report.video_bytes_before);

        let out_raw = fs::read(&out_ls).unwrap();
        let (out_text, _) = decode_container(&out_raw, None).unwrap();
        let out_json: Value = serde_json::from_str(&out_text).unwrap();
        assert_eq!(out_json["media"][0]["id"], "media_led_01");
        assert_eq!(out_json["media"][0]["name"], "backdrop_4k.mp4");
        assert!(out_json["media"][0]["data"]
            .as_str()
            .unwrap()
            .starts_with("data:video/mp4;base64,"));
        assert_eq!(out_json["screens"][0]["crop"], json!([0, 0, 1280, 720]));
        assert_eq!(out_json["screens"][1]["crop"], json!([640, 360, 640, 360]));
    }

    #[test]
    fn review_f01_f02_ledstudio_sourcekey_guard_and_stale_instancing_removal() {
        use crate::types::{StageMaterial, StageMesh, StageNode};
        let dir = TempDirGuard::new("ls_f01_f02").unwrap();
        // Build a valid GLB with 4 repeated chair nodes sharing 1 mesh (128 tris)
        let chair = StageMesh {
            id: 0,
            name: "ChairProto".to_string(),
            positions: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            indices: vec![0, 1, 2, 0, 2, 3],
            material_index: Some(0),
            has_skin_or_morph: false,
            ..Default::default()
        };
        let mut nodes = Vec::new();
        let mut roots = Vec::new();
        for i in 0..4 {
            let m = [
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                i as f32 * 2.0, 0.0, 0.0, 1.0,
            ];
            roots.push(nodes.len());
            nodes.push(StageNode {
                name: format!("Chair_{i}"),
                matrix: m,
                mesh_index: Some(0),
                children: vec![],
                is_animated: false,
                gpu_instances: vec![],
            });
        }
        let scene = StageScene {
            name: "InstStage".to_string(),
            root_nodes: roots,
            nodes,
            meshes: vec![chair],
            materials: vec![StageMaterial {
                name: "ChairMat".to_string(),
                ..Default::default()
            }],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let (glb_bytes, _) =
            crate::glb_writer::encode_scene_glb_with_options(&scene, &[], None, false).unwrap();
        let glb_b64 = BASE64_STD.encode(&glb_bytes);

        let make_proj = |extra_instancing: bool, lights: Value, live: Value| -> Value {
            let mut model = json!({
                "name": "stage.glb",
                "files": [{
                    "name": "stage.glb",
                    "path": "stage.glb",
                    "data": format!("data:model/gltf-binary;base64,{glb_b64}")
                }]
            });
            if extra_instancing {
                model["instancing"] = json!({ "v": 1, "minInstances": 3 });
            }
            json!({
                "format": "ALPHA_LED_STUDIO/0.2",
                "schemaVersion": 2,
                "model": model,
                "media": [],
                "screens": [],
                "lights": lights,
                "live": live
            })
        };

        let run_case = |name: &str, proj: Value, preserve: bool| -> (OptimizationReport, Value) {
            let in_ls = dir.path().join(format!("{name}_in.ledstudio"));
            let out_ls = dir.path().join(format!("{name}_out.ledstudio"));
            fs::write(&in_ls, serde_json::to_vec(&proj).unwrap()).unwrap();
            let cfg = JobConfig {
                preserve_instances: preserve,
                fit_web_budget: true,
                instance_min_count: 3,
                ..Default::default()
            };
            let rep = optimize_file(&in_ls, &out_ls, &cfg, &CancelToken::new(), |_| {}).unwrap();
            let out_raw = fs::read(&out_ls).unwrap();
            let (out_text, _) = decode_container(&out_raw, None).unwrap();
            let out_json: Value = serde_json::from_str(&out_text).unwrap();
            (rep, out_json)
        };

        // Case A: clean project with preserve_instances=true writes model.instancing
        let (rep_clean, json_clean) = run_case("clean", make_proj(false, json!([]), json!({})), true);
        assert!(rep_clean.preserved_instances);
        assert_eq!(rep_clean.instanced_groups, 1);
        assert_eq!(json_clean["model"]["instancing"], json!({ "v": 1, "minInstances": 3 }));

        // Case B: lights[*].sourceKey must disable preserve_instances AND clear stale model.instancing
        let (rep_light, json_light) = run_case(
            "lights_sk",
            make_proj(true, json!([{ "id": "l1", "sourceKey": "/Chair_0/ChairProto/0::0" }]), json!({})),
            true,
        );
        assert!(!rep_light.preserved_instances, "lights[*].sourceKey must trigger fallback");
        assert!(json_light["model"].get("instancing").is_none(), "stale model.instancing must be removed on fallback");

        // Case C: live.director.edits must disable preserve_instances AND clear stale model.instancing
        let (rep_edits, json_edits) = run_case(
            "dir_edits",
            make_proj(
                true,
                json!([]),
                json!({ "director": { "edits": { "/Chair_0/ChairProto/0::0": [1,0,0,0,0,1,0,0,0,0,1,0,1,0,0,1] }, "deletedKeys": [] } }),
            ),
            true,
        );
        assert!(!rep_edits.preserved_instances, "live.director.edits must trigger fallback");
        assert!(json_edits["model"].get("instancing").is_none(), "stale model.instancing must be removed on edits fallback");

        // Case D: live.director.deletedKeys must disable preserve_instances AND clear stale model.instancing
        let (rep_del, json_del) = run_case(
            "dir_del",
            make_proj(
                true,
                json!([]),
                json!({ "director": { "edits": {}, "deletedKeys": ["/Chair_0/ChairProto/0::0"] } }),
            ),
            true,
        );
        assert!(!rep_del.preserved_instances, "live.director.deletedKeys must trigger fallback");
        assert!(json_del["model"].get("instancing").is_none(), "stale model.instancing must be removed on deletedKeys fallback");

        // Case E: preserve_instances=false must remove stale model.instancing even on clean project
        let (rep_off, json_off) = run_case("off_stale", make_proj(true, json!([]), json!({})), false);
        assert!(!rep_off.preserved_instances);
        assert!(json_off["model"].get("instancing").is_none(), "stale model.instancing must be removed when preserve_instances=false");
    }

    #[test]
    fn phase2_ledstudio_quality_gate_and_rejects_drop_meshes() {
        let dir = TempDirGuard::new("alpha_mesh_opt_ls_p2").unwrap();
        let mesh = crate::types::StageMesh {
            id: 0,
            name: "StageProp".to_string(),
            positions: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
                [0.0, 1.0, 0.0],
                [0.0, 0.0, 1.0],
                [1.0, 0.0, 1.0],
                [1.0, 1.0, 1.0],
                [0.0, 1.0, 1.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 8],
            uvs: vec![[0.0, 0.0]; 8],
            indices: vec![
                0, 2, 1, 0, 3, 2,
                4, 5, 6, 4, 6, 7,
                0, 1, 5, 0, 5, 4,
                3, 6, 2, 3, 7, 6,
                0, 4, 7, 0, 7, 3,
                1, 2, 6, 1, 6, 5,
            ],
            material_index: Some(0),
            has_skin_or_morph: false,
            ..Default::default()
        };
        let scene = StageScene {
            name: "LsP2".to_string(),
            root_nodes: vec![0],
            nodes: vec![crate::types::StageNode {
                name: "StageProp".to_string(),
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
            meshes: vec![mesh],
            materials: vec![crate::types::StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let (glb_bytes, _) =
            crate::glb_writer::encode_scene_glb_with_options(&scene, &[], None, false).unwrap();
        let proj = json!({
            "format": "ALPHA_LED_STUDIO/0.2",
            "schemaVersion": 2,
            "model": {
                "name": "stage.glb",
                "files": [{
                    "name": "stage.glb",
                    "path": "stage.glb",
                    "data": format!("data:model/gltf-binary;base64,{}", BASE64_STD.encode(&glb_bytes))
                }]
            },
            "media": [],
            "screens": [],
            "lights": [],
            "live": {}
        });
        let in_ls = dir.path().join("in.ledstudio");
        let out_ls = dir.path().join("out.ledstudio");
        fs::write(&in_ls, serde_json::to_vec(&proj).unwrap()).unwrap();

        // drop_meshes must be rejected on .ledstudio
        let mut cfg_drop = JobConfig::web_profile();
        cfg_drop.drop_meshes.insert(0);
        let err = optimize_file(&in_ls, &out_ls, &cfg_drop, &CancelToken::new(), |_| {})
            .expect_err("dropMeshes must be rejected for .ledstudio");
        assert!(matches!(err, OptError::LedStudio(_)), "expected OptError::LedStudio, got {err:?}");

        // Normal .ledstudio optimization runs through quality gate and stamps embedded GLB
        let cfg_ok = JobConfig::web_profile();
        let rep = optimize_file(&in_ls, &out_ls, &cfg_ok, &CancelToken::new(), |_| {}).unwrap();
        assert!(rep.quality.measured_mesh_count >= 1);
        let out_raw = fs::read(&out_ls).unwrap();
        let (out_text, _) = decode_container(&out_raw, None).unwrap();
        let out_json: Value = serde_json::from_str(&out_text).unwrap();
        let data_url = out_json["model"]["files"][0]["data"].as_str().unwrap();
        let embedded = decode_data_url_bytes(data_url, "model").unwrap();
        let jlen = u32::from_le_bytes(embedded[12..16].try_into().unwrap()) as usize;
        let gltf: Value = serde_json::from_slice(&embedded[20..20 + jlen]).unwrap();
        assert!(
            gltf["asset"]["extras"]["alphaMeshOptimizer"].get("qualityStatus").is_some(),
            "embedded GLB stamp must record qualityStatus"
        );
    }
}

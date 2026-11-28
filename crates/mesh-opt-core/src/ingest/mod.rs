pub mod glb_reader;
pub mod ufbx_reader;

use crate::types::{CancelToken, OptError, StageScene};
use std::path::{Component, Path, PathBuf};

/// Resolves a relative external URI/path strictly within `base_dir`, blocking traversal & URLs.
pub fn resolve_safe_relative_path(base_dir: &Path, raw_uri: &str) -> Result<PathBuf, OptError> {
    let trimmed = raw_uri.trim();
    if trimmed.is_empty() {
        return Err(OptError::PathSafety("Empty external URI.".to_string()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("ftp://")
    {
        return Err(OptError::PathSafety(format!(
            "Remote or scheme URI '{trimmed}' is blocked in offline mode."
        )));
    }

    let decoded = percent_decode_basic(trimmed);
    let normalized = decoded.replace('\\', "/");
    let rel_path = Path::new(&normalized);
    if rel_path.is_absolute() || normalized.starts_with('/') || has_windows_drive_prefix(&normalized)
    {
        return Err(OptError::PathSafety(format!(
            "Absolute external path '{trimmed}' is not allowed."
        )));
    }
    for comp in rel_path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(OptError::PathSafety(format!(
                "Path traversal in external URI '{trimmed}' is blocked."
            )));
        }
    }

    let joined = base_dir.join(rel_path);
    let canon_base = base_dir
        .canonicalize()
        .map_err(|e| OptError::PathSafety(format!("Invalid base directory: {e}")))?;
    let canon_target = joined.canonicalize().map_err(|e| {
        OptError::PathSafety(format!("External dependency '{trimmed}' not found: {e}"))
    })?;
    if !canon_target.starts_with(&canon_base) {
        return Err(OptError::PathSafety(format!(
            "External URI '{trimmed}' escapes source directory."
        )));
    }
    Ok(canon_target)
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn percent_decode_basic(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn load_stage_scene(
    path: &Path,
    memory_limit_bytes: usize,
    cancel: &CancelToken,
) -> Result<StageScene, OptError> {
    cancel.check()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "glb" | "gltf" => glb_reader::load_gltf_or_glb(path, cancel),
        "fbx" => ufbx_reader::load_fbx_or_obj(path, false, memory_limit_bytes, cancel),
        "obj" => ufbx_reader::load_fbx_or_obj(path, true, memory_limit_bytes, cancel),
        "skp" => Err(OptError::UnsupportedSkp),
        "dae" => Err(OptError::UnsupportedDae),
        other => Err(OptError::UnsupportedFormat(other.to_string())),
    }
}

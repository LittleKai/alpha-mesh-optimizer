use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub const MAX_MESHOPT_VIEW_BYTES: usize = 67_108_864; // 64 MiB
pub const MAX_MESHOPT_TOTAL_BYTES: usize = 268_435_456; // 256 MiB
pub const WEB_IMPORT_MAX_TRIS: usize = 1_500_000;
pub const WEB_STAGE_MAX_TRIS: usize = 250_000;
pub const WEB_STAGE_TARGET_TRIS: usize = 235_000;
/// Safe ceiling below LumiStage Web's stamped safety limit (`600,000` tris) used when a scene's
/// irreducible structural geometry floors (e.g. thousands of multi-bar chairs) exceed 250k tris.
pub const WEB_STAGE_STAMPED_SAFE_TRIS: usize = 575_000;
pub const WEB_STAGE_STAMPED_TARGET_TRIS: usize = 540_000;
/// GPU Instancing limits mirroring `IMPORT_HARD_LIMITS.stage` / `IMPORT_WEIGHT_LIMITS.stage` in LumiStage Web Phase 1.
pub const DEFAULT_INSTANCE_MIN_COUNT: usize = 3;
/// Version of the single-source-of-truth Web mesh optimization profile shared across Core, Bridge, CLI, App, and Web.
pub const WEB_PROFILE_VERSION: u32 = 4;
/// Calibrated strict per-mesh quality-gate thresholds (5–15 mm surface p95 cap after Phase 3 visual review;
/// feature-edge p95 allows 2× the surface cap so organic creases do not starve main hero bodies).
pub const QUALITY_P95_MIN_MM: f32 = 5.0;
pub const QUALITY_P95_MAX_MM: f32 = 15.0;
pub const QUALITY_P95_REL_EXTENT: f32 = 0.02;
pub const QUALITY_EDGE_P95_FACTOR: f32 = 2.0;
pub const QUALITY_PRUNED_LIMIT_MM: f32 = 30.0;
pub const QUALITY_LOST_COMP_MIN_TRIS: usize = 4;

pub fn quality_p95_threshold_mm(world_extent_m: f32) -> f32 {
    let ext_mm = world_extent_m.max(0.0) * 1000.0;
    (ext_mm * QUALITY_P95_REL_EXTENT).clamp(QUALITY_P95_MIN_MM, QUALITY_P95_MAX_MM)
}

pub fn quality_edge_p95_threshold_mm(surface_threshold_mm: f32) -> f32 {
    surface_threshold_mm * QUALITY_EDGE_P95_FACTOR
}
pub const WEB_STAGE_SMOOTH_RENDERED_TRIS: usize = 2_500_000;
pub const WEB_STAGE_TARGET_RENDERED_TRIS: usize = 2_200_000;
pub const WEB_STAGE_MAX_RENDERED_TRIS: usize = 4_000_000;
pub const WEB_STAGE_MAX_INSTANCES: usize = 100_000;
pub const WEB_STAGE_MAX_INSTANCE_VRAM_BYTES: u64 = 16 * 1024 * 1024;
pub const WEB_STAGE_MAX_MESHES: usize = 250;
pub const WEB_STAGE_MAX_BYTES: u64 = 30 * 1024 * 1024;
pub const WEB_STAGE_MAX_TEX_VRAM_BYTES: u64 = 128 * 1024 * 1024;
pub const WEB_STAGE_MAX_MESHOPT_DECODED_BYTES: usize = 96 * 1024 * 1024;
pub const WEB_STAGE_MAX_TEX_DIM: u32 = 2048;
pub const WEB_STAGE_HARD_TEX_DIM: u32 = 4096;
pub const WEB_STAGE_EXTREME_TRIS_PER_M2: f64 = 10_000.0;
pub const WEB_STAGE_EXTREME_MIN_TRIS: usize = 100_000;
pub const MAX_TEXTURE_DIMENSION: u32 = 16_384;
pub const MAX_TEXTURE_RGBA_BYTES: u64 = 268_435_456; // 256 MiB

#[derive(Debug, Error)]
pub enum OptError {
    #[error("Unsupported format (.skp): Export SketchUp files to .glb or .fbx first before optimizing.")]
    UnsupportedSkp,
    #[error("Unsupported format (.dae): Collada > 80 MB is deferred to v1.1; export to .glb or .fbx first.")]
    UnsupportedDae,
    #[error("Unsupported file extension: {0}")]
    UnsupportedFormat(String),
    #[error("Forbidden glTF extension '{0}': re-export without Draco or KTX2/BasisU compression.")]
    ForbiddenGltfExtension(String),
    #[error("Invalid input geometry: {0}")]
    InvalidGeometry(String),
    #[error("Invalid Meshopt parameters: {0}")]
    InvalidMeshopt(String),
    #[error("Meshopt bufferView cap exceeded on mesh '{mesh}': {bytes} bytes > {limit} bytes (64 MiB). Try a lower triangle ratio or split the mesh.")]
    BufferViewCapExceeded {
        mesh: String,
        bytes: usize,
        limit: usize,
    },
    #[error("Aggregate Meshopt decoded size cap exceeded: {bytes} bytes > {limit} bytes (256 MiB). Try a lower triangle ratio.")]
    TotalMeshoptCapExceeded { bytes: usize, limit: usize },
    #[error("Memory limit exceeded while loading scene: {0}")]
    MemoryLimitExceeded(String),
    #[error("Texture safety check failed: {0}")]
    TextureSafety(String),
    #[error("Path safety error: {0}")]
    PathSafety(String),
    #[error("Refusing to overwrite input file in-place: choose a different output path.")]
    SameInputOutputPath,
    #[error("Optimization cancelled by user.")]
    Cancelled,
    #[error("Ingest failed: {0}")]
    Ingest(String),
    #[error("PASSWORD_REQUIRED: This .ledstudio file is encrypted with AES-256-GCM. Enter the password to unlock it.")]
    PasswordRequired,
    #[error("WRONG_PASSWORD: Incorrect password or corrupted .ledstudio file.")]
    WrongPassword,
    #[error("LED Studio project error: {0}")]
    LedStudio(String),
    #[error("Video optimization error: {0}")]
    Video(String),
    #[error("Bridge error: {0}")]
    Bridge(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn from_arc(flag: Arc<AtomicBool>) -> Self {
        Self { flag }
    }

    pub fn arc(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> Result<(), OptError> {
        if self.is_cancelled() {
            Err(OptError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JobOwner {
    Gui,
    Bridge,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveJobInfo {
    pub id: String,
    pub owner: JobOwner,
    pub kind: String,
    pub filename: String,
}

struct ActiveJobEntry {
    info: ActiveJobInfo,
    cancel: CancelToken,
}

#[derive(Clone, Default)]
pub struct JobSlot {
    inner: Arc<Mutex<Option<ActiveJobEntry>>>,
}

pub struct ActiveJobGuard {
    slot: Arc<Mutex<Option<ActiveJobEntry>>>,
    id: String,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.slot.lock() {
            if guard.as_ref().is_some_and(|e| e.info.id == self.id) {
                *guard = None;
            }
        }
    }
}

impl JobSlot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn acquire(
        &self,
        id: impl Into<String>,
        owner: JobOwner,
        kind: impl Into<String>,
        filename: impl Into<String>,
    ) -> Result<(CancelToken, ActiveJobGuard), Option<ActiveJobInfo>> {
        let mut guard = self.inner.lock().map_err(|_| None)?;
        if let Some(existing) = guard.as_ref() {
            return Err(Some(existing.info.clone()));
        }
        let job_id = id.into();
        let cancel = CancelToken::new();
        let info = ActiveJobInfo {
            id: job_id.clone(),
            owner,
            kind: kind.into(),
            filename: filename.into(),
        };
        *guard = Some(ActiveJobEntry {
            info,
            cancel: cancel.clone(),
        });
        Ok((
            cancel,
            ActiveJobGuard {
                slot: Arc::clone(&self.inner),
                id: job_id,
            },
        ))
    }

    pub fn cancel_by_owner(&self, owner: JobOwner) -> bool {
        if let Ok(guard) = self.inner.lock() {
            if let Some(entry) = guard.as_ref() {
                if entry.info.owner == owner {
                    entry.cancel.cancel();
                    return true;
                }
            }
        }
        false
    }

    pub fn cancel_by_id(&self, id: &str, owner: JobOwner) -> bool {
        if let Ok(guard) = self.inner.lock() {
            if let Some(entry) = guard.as_ref() {
                if entry.info.id == id && entry.info.owner == owner {
                    entry.cancel.cancel();
                    return true;
                }
            }
        }
        false
    }

    pub fn snapshot(&self) -> Option<ActiveJobInfo> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|e| e.info.clone()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum AlphaMode {
    #[default]
    Opaque,
    Mask,
    Blend,
}

#[derive(Debug, Clone, Default)]
pub struct TexturePayload {
    pub name: String,
    pub mime_type: String,
    pub raw_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub content_hash: u64,
    /// True when referenced by linear data slots (`normalTexture`, `metallicRoughnessTexture`, `occlusionTexture`).
    pub is_linear_data: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedTexture {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub is_webp: bool,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StageSampler {
    pub mag_filter: Option<u32>,
    pub min_filter: Option<u32>,
    pub wrap_s: u32,
    pub wrap_t: u32,
}

impl Default for StageSampler {
    fn default() -> Self {
        Self {
            mag_filter: None,
            min_filter: None,
            wrap_s: 10_497, // GL_REPEAT
            wrap_t: 10_497, // GL_REPEAT
        }
    }
}

impl StageSampler {
    pub fn is_default(&self) -> bool {
        self.mag_filter.is_none()
            && self.min_filter.is_none()
            && self.wrap_s == 10_497
            && self.wrap_t == 10_497
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextureTransformInfo {
    pub offset: [f32; 2],
    pub rotation: f32,
    pub scale: [f32; 2],
    pub tex_coord: Option<u32>,
}

impl Default for TextureTransformInfo {
    fn default() -> Self {
        Self {
            offset: [0.0, 0.0],
            rotation: 0.0,
            scale: [1.0, 1.0],
            tex_coord: None,
        }
    }
}

impl TextureTransformInfo {
    pub fn is_identity(&self) -> bool {
        self.offset.iter().all(|&v| v.abs() <= 1e-6)
            && self.rotation.abs() <= 1e-6
            && (self.scale[0] - 1.0).abs() <= 1e-6
            && (self.scale[1] - 1.0).abs() <= 1e-6
            && self.tex_coord.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TextureSlotInfo {
    pub image_index: usize,
    pub tex_coord: u32,
    pub sampler: Option<StageSampler>,
    pub transform: Option<TextureTransformInfo>,
}

impl TextureSlotInfo {
    pub fn new(image_index: usize) -> Self {
        Self {
            image_index,
            tex_coord: 0,
            sampler: None,
            transform: None,
        }
    }

    pub fn normalized_key(&self) -> TextureSlotKey {
        TextureSlotKey {
            image_index: self.image_index,
            tex_coord: self.tex_coord,
            sampler: self.sampler.filter(|s| !s.is_default()),
            transform: self
                .transform
                .filter(|t| !t.is_identity())
                .map(|t| TextureTransformKey {
                    offset: [canon_f32_bits(t.offset[0]), canon_f32_bits(t.offset[1])],
                    rotation: canon_f32_bits(t.rotation),
                    scale: [canon_f32_bits(t.scale[0]), canon_f32_bits(t.scale[1])],
                    tex_coord: t.tex_coord,
                }),
        }
    }
}

#[inline]
fn canon_f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextureTransformKey {
    pub offset: [u32; 2],
    pub rotation: u32,
    pub scale: [u32; 2],
    pub tex_coord: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextureSlotKey {
    pub image_index: usize,
    pub tex_coord: u32,
    pub sampler: Option<StageSampler>,
    pub transform: Option<TextureTransformKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MaterialDedupKey {
    pub base_color_factor: [u32; 4],
    pub roughness_factor: u32,
    pub metallic_factor: u32,
    pub emissive_factor: [u32; 3],
    pub alpha_mode: u8,
    pub alpha_cutoff: u32,
    pub double_sided: bool,
    pub base_color_texture: Option<TextureSlotKey>,
    pub normal_texture: Option<TextureSlotKey>,
    pub normal_scale: u32,
    pub metallic_roughness_texture: Option<TextureSlotKey>,
    pub occlusion_texture: Option<TextureSlotKey>,
    pub occlusion_strength: u32,
    pub emissive_texture: Option<TextureSlotKey>,
}

#[derive(Debug, Clone)]
pub struct StageMaterial {
    pub name: String,
    pub base_color_factor: [f32; 4],
    pub roughness_factor: f32,
    pub metallic_factor: f32,
    pub emissive_factor: [f32; 3],
    pub alpha_mode: AlphaMode,
    pub alpha_cutoff: f32,
    pub double_sided: bool,
    pub base_color_texture: Option<TextureSlotInfo>,
    pub normal_texture: Option<TextureSlotInfo>,
    pub normal_scale: f32,
    pub metallic_roughness_texture: Option<TextureSlotInfo>,
    pub occlusion_texture: Option<TextureSlotInfo>,
    pub occlusion_strength: f32,
    pub emissive_texture: Option<TextureSlotInfo>,
}

impl StageMaterial {
    pub fn has_any_texture(&self) -> bool {
        self.base_color_texture.is_some()
            || self.normal_texture.is_some()
            || self.metallic_roughness_texture.is_some()
            || self.occlusion_texture.is_some()
            || self.emissive_texture.is_some()
    }

    pub fn texture_slots(&self) -> [Option<&TextureSlotInfo>; 5] {
        [
            self.base_color_texture.as_ref(),
            self.normal_texture.as_ref(),
            self.metallic_roughness_texture.as_ref(),
            self.occlusion_texture.as_ref(),
            self.emissive_texture.as_ref(),
        ]
    }

    pub fn texture_slots_mut(&mut self) -> [&mut Option<TextureSlotInfo>; 5] {
        [
            &mut self.base_color_texture,
            &mut self.normal_texture,
            &mut self.metallic_roughness_texture,
            &mut self.occlusion_texture,
            &mut self.emissive_texture,
        ]
    }

    pub fn linear_data_slots(&self) -> [Option<&TextureSlotInfo>; 3] {
        [
            self.normal_texture.as_ref(),
            self.metallic_roughness_texture.as_ref(),
            self.occlusion_texture.as_ref(),
        ]
    }

    pub fn dedup_key(&self) -> MaterialDedupKey {
        MaterialDedupKey {
            base_color_factor: self.base_color_factor.map(canon_f32_bits),
            roughness_factor: canon_f32_bits(self.roughness_factor),
            metallic_factor: canon_f32_bits(self.metallic_factor),
            emissive_factor: self.emissive_factor.map(canon_f32_bits),
            alpha_mode: match self.alpha_mode {
                AlphaMode::Opaque => 0,
                AlphaMode::Mask => 1,
                AlphaMode::Blend => 2,
            },
            alpha_cutoff: canon_f32_bits(self.alpha_cutoff),
            double_sided: self.double_sided,
            base_color_texture: self.base_color_texture.as_ref().map(TextureSlotInfo::normalized_key),
            normal_texture: self.normal_texture.as_ref().map(TextureSlotInfo::normalized_key),
            normal_scale: canon_f32_bits(self.normal_scale),
            metallic_roughness_texture: self
                .metallic_roughness_texture
                .as_ref()
                .map(TextureSlotInfo::normalized_key),
            occlusion_texture: self.occlusion_texture.as_ref().map(TextureSlotInfo::normalized_key),
            occlusion_strength: canon_f32_bits(self.occlusion_strength),
            emissive_texture: self.emissive_texture.as_ref().map(TextureSlotInfo::normalized_key),
        }
    }
}

impl Default for StageMaterial {
    fn default() -> Self {
        Self {
            name: "DefaultMaterial".to_string(),
            base_color_factor: [0.65, 0.67, 0.70, 1.0],
            roughness_factor: 0.65,
            metallic_factor: 0.0,
            emissive_factor: [0.0, 0.0, 0.0],
            alpha_mode: AlphaMode::Opaque,
            alpha_cutoff: 0.5,
            double_sided: false,
            base_color_texture: None,
            normal_texture: None,
            normal_scale: 1.0,
            metallic_roughness_texture: None,
            occlusion_texture: None,
            occlusion_strength: 1.0,
            emissive_texture: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StageMesh {
    pub id: usize,
    pub name: String,
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    pub uvs_1: Vec<[f32; 2]>,
    pub tangents: Vec<[f32; 4]>,
    /// Optional vertex colors (`COLOR_0`, RGBA float32 linear). Empty when absent.
    pub colors: Vec<[f32; 4]>,
    pub indices: Vec<u32>,
    pub material_index: Option<usize>,
    pub has_skin_or_morph: bool,
}

impl StageMesh {
    pub fn tri_count(&self) -> usize {
        self.indices.len() / 3
    }
}

/// Per-instance transform for `EXT_mesh_gpu_instancing` nodes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuInstanceTrs {
    pub translation: [f32; 3],
    /// Unit quaternion `[x, y, z, w]`.
    pub rotation: [f32; 4],
    pub scale: [f32; 3],
}

impl Default for GpuInstanceTrs {
    fn default() -> Self {
        Self {
            translation: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0, 1.0, 1.0],
        }
    }
}

/// Builds a column-major 4x4 matrix from a `GpuInstanceTrs` (`T * R * S`).
pub fn trs_to_mat4(tr: &GpuInstanceTrs) -> [f32; 16] {
    let [qx, qy, qz, qw] = tr.rotation;
    let qlen = (qx * qx + qy * qy + qz * qz + qw * qw).sqrt();
    let (x, y, z, w) = if qlen.is_finite() && qlen > 1e-8 {
        (qx / qlen, qy / qlen, qz / qlen, qw / qlen)
    } else {
        (0.0, 0.0, 0.0, 1.0)
    };
    let (sx, sy, sz) = (tr.scale[0], tr.scale[1], tr.scale[2]);
    let x2 = x + x;
    let y2 = y + y;
    let z2 = z + z;
    let xx = x * x2;
    let xy = x * y2;
    let xz = x * z2;
    let yy = y * y2;
    let yz = y * z2;
    let zz = z * z2;
    let wx = w * x2;
    let wy = w * y2;
    let wz = w * z2;
    [
        (1.0 - (yy + zz)) * sx,
        (xy + wz) * sx,
        (xz - wy) * sx,
        0.0,
        (xy - wz) * sy,
        (1.0 - (xx + zz)) * sy,
        (yz + wx) * sy,
        0.0,
        (xz + wy) * sz,
        (yz - wx) * sz,
        (1.0 - (xx + yy)) * sz,
        0.0,
        tr.translation[0],
        tr.translation[1],
        tr.translation[2],
        1.0,
    ]
}

#[derive(Debug, Clone)]
pub struct StageNode {
    pub name: String,
    /// Column-major 4x4 local transform relative to parent node.
    pub matrix: [f32; 16],
    pub mesh_index: Option<usize>,
    pub children: Vec<usize>,
    pub is_animated: bool,
    /// Optional `EXT_mesh_gpu_instancing` per-instance transforms local to this node.
    pub gpu_instances: Vec<GpuInstanceTrs>,
}

impl Default for StageNode {
    fn default() -> Self {
        Self {
            name: String::new(),
            matrix: [
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ],
            mesh_index: None,
            children: Vec::new(),
            is_animated: false,
            gpu_instances: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StageScene {
    pub name: String,
    pub root_nodes: Vec<usize>,
    pub nodes: Vec<StageNode>,
    pub meshes: Vec<StageMesh>,
    pub materials: Vec<StageMaterial>,
    pub textures: Vec<TexturePayload>,
    pub has_animations: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportCompatMode {
    /// Emit Pure glTF 2.0 (Blender + 3D Viewer + Web) when <= 30 MB; auto-switch to Meshopt+WebP if > 30 MB.
    #[default]
    Auto,
    /// Always emit Pure glTF 2.0 (no EXT_meshopt_compression, JPEG/PNG textures) for universal DCC + Web compatibility.
    Universal,
    /// Always emit EXT_meshopt_compression + EXT_texture_webp for minimum Web/CDN file size.
    Meshopt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SimplifyEngine {
    Legacy,
    #[default]
    WorldError,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshProfile {
    pub ratio: f32,
    pub target_error: f32,
    pub max_tex_size: u32,
    pub webp_quality: f32,
    pub strip_textures: bool,
    pub use_auto_locks: bool,
    pub merge_static_by_material: bool,
    pub preserve_instances: bool,
    pub instance_min_count: usize,
    pub fit_web_budget: bool,
    pub export_compat: ExportCompatMode,
    #[serde(default)]
    pub shape_first: bool,
}

impl MeshProfile {
    pub fn web() -> Self {
        JobConfig::web_profile().to_profile()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebProfileInfo {
    pub version: u32,
    pub profile: MeshProfile,
}

impl WebProfileInfo {
    pub fn current() -> Self {
        Self {
            version: WEB_PROFILE_VERSION,
            profile: MeshProfile::web(),
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobConfig {
    pub ratio: f32,
    pub target_error: f32,
    /// 0 = Keep original textures, > 0 = max edge in px (e.g. 2048 or 1024)
    pub max_tex_size: u32,
    /// 0.0..=1.0 (e.g. 0.80)
    pub webp_quality: f32,
    pub strip_textures: bool,
    #[serde(default = "default_true")]
    pub use_auto_locks: bool,
    #[serde(default)]
    pub merge_static_by_material: bool,
    #[serde(default)]
    pub preserve_instances: bool,
    #[serde(default = "default_instance_min_count")]
    pub instance_min_count: usize,
    #[serde(default)]
    pub fit_web_budget: bool,
    #[serde(default)]
    pub export_compat: ExportCompatMode,
    #[serde(default)]
    pub simplify_engine: SimplifyEngine,
    #[serde(default)]
    pub shape_first: bool,
    #[serde(default)]
    pub drop_meshes: HashSet<usize>,
    pub locked_meshes: HashSet<usize>,
    pub memory_limit_bytes: usize,
    #[serde(default, skip_serializing)]
    pub password: Option<String>,
    #[serde(default)]
    pub optimize_characters: bool,
    #[serde(default)]
    pub optimize_videos: bool,
    #[serde(default)]
    pub video_config: Option<crate::video::VideoJobConfig>,
}

impl std::fmt::Debug for JobConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobConfig")
            .field("ratio", &self.ratio)
            .field("target_error", &self.target_error)
            .field("max_tex_size", &self.max_tex_size)
            .field("webp_quality", &self.webp_quality)
            .field("strip_textures", &self.strip_textures)
            .field("use_auto_locks", &self.use_auto_locks)
            .field("merge_static_by_material", &self.merge_static_by_material)
            .field("preserve_instances", &self.preserve_instances)
            .field("instance_min_count", &self.instance_min_count)
            .field("fit_web_budget", &self.fit_web_budget)
            .field("export_compat", &self.export_compat)
            .field("simplify_engine", &self.simplify_engine)
            .field("shape_first", &self.shape_first)
            .field("drop_meshes", &self.drop_meshes)
            .field("locked_meshes", &self.locked_meshes)
            .field("memory_limit_bytes", &self.memory_limit_bytes)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("optimize_characters", &self.optimize_characters)
            .field("optimize_videos", &self.optimize_videos)
            .field("video_config", &self.video_config)
            .finish()
    }
}

fn default_true() -> bool {
    true
}

fn default_instance_min_count() -> usize {
    DEFAULT_INSTANCE_MIN_COUNT
}

impl Default for JobConfig {
    fn default() -> Self {
        Self {
            ratio: 0.5,
            target_error: 0.02,
            max_tex_size: 2048,
            webp_quality: 0.80,
            strip_textures: false,
            use_auto_locks: true,
            merge_static_by_material: false,
            preserve_instances: false,
            instance_min_count: DEFAULT_INSTANCE_MIN_COUNT,
            fit_web_budget: false,
            export_compat: ExportCompatMode::Auto,
            simplify_engine: SimplifyEngine::WorldError,
            shape_first: false,
            drop_meshes: HashSet::new(),
            locked_meshes: HashSet::new(),
            memory_limit_bytes: 2 * 1024 * 1024 * 1024,
            password: None,
            optimize_characters: false,
            optimize_videos: false,
            video_config: None,
        }
    }
}

impl JobConfig {
    pub fn web_profile() -> Self {
        Self {
            ratio: 1.0,
            target_error: 0.02,
            max_tex_size: 2048,
            webp_quality: 0.80,
            strip_textures: false,
            use_auto_locks: true,
            merge_static_by_material: true,
            preserve_instances: true,
            instance_min_count: DEFAULT_INSTANCE_MIN_COUNT,
            fit_web_budget: true,
            export_compat: ExportCompatMode::Auto,
            ..Self::default()
        }
    }

    pub fn to_profile(&self) -> MeshProfile {
        MeshProfile {
            ratio: self.ratio,
            target_error: self.target_error,
            max_tex_size: self.max_tex_size,
            webp_quality: self.webp_quality,
            strip_textures: self.strip_textures,
            use_auto_locks: self.use_auto_locks,
            merge_static_by_material: self.merge_static_by_material,
            preserve_instances: self.preserve_instances,
            instance_min_count: self.instance_min_count,
            fit_web_budget: self.fit_web_budget,
            export_compat: self.export_compat,
            shape_first: self.shape_first,
        }
    }
}

fn default_web_profile_version() -> u32 {
    WEB_PROFILE_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEvent {
    pub phase: String,
    pub done: usize,
    pub total: usize,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HotspotItem {
    pub name: String,
    pub tris: usize,
    pub area_m2: f64,
    pub tris_per_m2: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshAnalysisItem {
    pub index: usize,
    pub name: String,
    pub tris: usize,
    pub vertex_count: usize,
    pub hard_locked: bool,
    pub auto_locked: bool,
    pub lock_reason: String,
    pub min_extent_m: f32,
    pub max_extent_m: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisReport {
    pub file_name: String,
    pub file_bytes: u64,
    pub total_tris: usize,
    pub unique_tris: usize,
    pub mesh_count: usize,
    pub unique_mesh_count: usize,
    pub texture_count: usize,
    pub max_tex_dim: u32,
    #[serde(default)]
    pub est_tex_vram_bytes: u64,
    pub surface_area_m2: f64,
    pub footprint_area_m2: f64,
    pub max_extent_m: f64,
    /// Bulk-geometry extent (1st-99th percentile across rendered triangles) used for unit detection.
    #[serde(default)]
    pub bulk_max_extent_m: f64,
    pub tris_per_m2: u64,
    pub meshes_per_m2: f64,
    pub scale_anomaly: Option<String>,
    pub heavy: bool,
    pub exceeds_web_tri_cap: bool,
    pub has_animations: bool,
    pub recommended_ratio_pct: u32,
    pub recommended_target_error: f32,
    pub recommended_merge_static: bool,
    pub hotspots: Vec<HotspotItem>,
    pub reasons: Vec<String>,
    pub warnings: Vec<String>,
    pub meshes: Vec<MeshAnalysisItem>,
    #[serde(default)]
    pub is_ledstudio: bool,
    #[serde(default)]
    pub ledstudio_container: Option<String>,
    #[serde(default)]
    pub embedded_model_name: Option<String>,
    #[serde(default)]
    pub embedded_model_bytes: Option<u64>,
    #[serde(default)]
    pub project_screen_count: usize,
    #[serde(default)]
    pub custom_character_count: usize,
    #[serde(default)]
    pub custom_character_bytes: u64,
    #[serde(default)]
    pub video_count: usize,
    #[serde(default)]
    pub video_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshOptResultItem {
    pub index: usize,
    pub name: String,
    pub before_tris: usize,
    pub after_tris: usize,
    pub actual_error: f32,
    pub skipped: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QualityStatus {
    #[default]
    Ok,
    Degraded,
}

fn default_one_f32() -> f32 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeshQualityItem {
    pub index: usize,
    pub name: String,
    pub orig_tris: usize,
    pub opt_tris: usize,
    pub world_extent_m: f32,
    pub p50_mm: f32,
    pub p95_mm: f32,
    pub p99_mm: f32,
    pub max_mm: f32,
    pub fwd_p95_mm: f32,
    pub rev_p95_mm: f32,
    pub threshold_mm: f32,
    pub normal_p95_deg: f32,
    #[serde(default)]
    pub edge_p95_mm: f32,
    #[serde(default)]
    pub edge_normal_p95_deg: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uv_p95: Option<f32>,
    pub lost_components: usize,
    #[serde(default)]
    pub lost_minor_components: usize,
    #[serde(default)]
    pub prior_p95_mm: f32,
    #[serde(default)]
    pub unchecked_components: usize,
    #[serde(default = "default_one_f32")]
    pub area_ratio: f32,
    pub degraded: bool,
    pub post_merge: bool,
    pub restored_original: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrunedMeshInfo {
    pub index: usize,
    pub name: String,
    pub orig_tris: usize,
    pub reason: String,
    #[serde(default)]
    pub world_extent_m: f32,
    #[serde(default)]
    pub instance_count: usize,
    #[serde(default)]
    pub degraded: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityReport {
    pub status: QualityStatus,
    pub max_p95_mm: f32,
    #[serde(default)]
    pub max_edge_p95_mm: f32,
    pub max_error_mm: f32,
    pub degraded_mesh_count: usize,
    #[serde(default)]
    pub measured_mesh_count: usize,
    #[serde(default)]
    pub post_merge_degraded_count: usize,
    #[serde(default)]
    pub post_merge_measured_count: usize,
    #[serde(default)]
    pub unchecked_components: usize,
    pub worst_meshes: Vec<MeshQualityItem>,
    pub pruned_meshes: Vec<PrunedMeshInfo>,
    pub reasons: Vec<String>,
    pub measure_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizationReport {
    pub input_path: String,
    pub output_path: String,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub byte_savings_pct: f64,
    pub before_tris: usize,
    pub after_tris: usize,
    pub tri_savings_pct: f64,
    pub before_mesh_count: usize,
    pub mesh_count: usize,
    pub texture_count: usize,
    pub elapsed_ms: u64,
    pub exceeds_web_tri_cap: bool,
    pub post_heavy: bool,
    pub post_reasons: Vec<String>,
    pub warnings: Vec<String>,
    pub mesh_results: Vec<MeshOptResultItem>,
    #[serde(default)]
    pub is_ledstudio: bool,
    #[serde(default)]
    pub output_kind: String,
    #[serde(default)]
    pub characters_optimized: usize,
    #[serde(default)]
    pub character_bytes_before: u64,
    #[serde(default)]
    pub character_bytes_after: u64,
    #[serde(default)]
    pub videos_optimized: usize,
    #[serde(default)]
    pub video_bytes_before: u64,
    #[serde(default)]
    pub video_bytes_after: u64,
    #[serde(default)]
    pub crops_rescaled: usize,
    #[serde(default)]
    pub web_ready: bool,
    #[serde(default)]
    pub web_blocking_reasons: Vec<String>,
    #[serde(default)]
    pub decoded_meshopt_bytes: usize,
    #[serde(default)]
    pub passes_run: u32,
    #[serde(default)]
    pub used_meshopt: bool,
    #[serde(default)]
    pub preserved_instances: bool,
    #[serde(default)]
    pub unique_tris: usize,
    #[serde(default)]
    pub draw_calls: usize,
    #[serde(default)]
    pub instanced_groups: usize,
    #[serde(default)]
    pub total_instances: usize,
    #[serde(default)]
    pub instance_vram_bytes: u64,
    #[serde(default = "MeshProfile::web")]
    pub effective_config: MeshProfile,
    #[serde(default = "default_web_profile_version")]
    pub profile_version: u32,
    #[serde(default)]
    pub config_adjustments: Vec<String>,
    #[serde(default)]
    pub quality: QualityReport,
    #[serde(default)]
    pub simplify_engine: SimplifyEngine,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlphaOptimizerStamp {
    pub schema: u32,
    pub tool_version: String,
    pub web_ready: bool,
    pub fit_web_budget: bool,
    pub expanded_tris: usize,
    pub draw_calls: usize,
    pub decoded_meshopt_bytes: usize,
    pub max_tex_dim: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_instances: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique_tris: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendered_tris: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instanced_groups: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_instances: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_vram_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_status: Option<QualityStatus>,
}

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

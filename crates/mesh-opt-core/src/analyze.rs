use crate::types::{
    trs_to_mat4, AnalysisReport, EncodedTexture, HotspotItem, MeshAnalysisItem, StageMaterial,
    StageMesh, StageScene, TexturePayload, WEB_IMPORT_MAX_TRIS, WEB_STAGE_EXTREME_MIN_TRIS,
    WEB_STAGE_EXTREME_TRIS_PER_M2, WEB_STAGE_HARD_TEX_DIM, WEB_STAGE_MAX_BYTES,
    WEB_STAGE_MAX_MESHES, WEB_STAGE_MAX_MESHOPT_DECODED_BYTES, WEB_STAGE_MAX_TEX_DIM,
    WEB_STAGE_MAX_TEX_VRAM_BYTES, WEB_STAGE_MAX_TRIS,
    WEB_STAGE_SMOOTH_RENDERED_TRIS, WEB_STAGE_TARGET_TRIS,
};
use std::collections::HashSet;

pub(crate) const STAGE_TRIS_LIMIT: usize = WEB_STAGE_MAX_TRIS;
const STAGE_BYTES_LIMIT: u64 = WEB_STAGE_MAX_BYTES;
pub(crate) const STAGE_MESHES_LIMIT: usize = WEB_STAGE_MAX_MESHES;
const STAGE_TEX_DIM_LIMIT: u32 = WEB_STAGE_MAX_TEX_DIM + 1;
const STAGE_TRIS_PER_M2_LIMIT: f64 = 3000.0;
const STAGE_MIN_TRIS_FOR_DENSITY: usize = 80_000;
const STAGE_HOTSPOT_TRIS_PER_M2: f64 = 15_000.0;
const STAGE_HOTSPOT_MIN_TRIS: usize = 10_000;
const STAGE_HOTSPOT_MIN_AREA_M2: f64 = 0.05;
pub(crate) const STAGE_MESHES_PER_M2_LIMIT: f64 = 1.5;
pub(crate) const STAGE_MIN_MESHES_FOR_DENSITY: usize = 100;
const STAGE_MIN_EXTENT_M: f64 = 0.5;
const STAGE_MAX_EXTENT_M: f64 = 500.0;

fn mul_mat4(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for c in 0..4 {
        for r in 0..4 {
            out[c * 4 + r] = a[r] * b[c * 4]
                + a[4 + r] * b[c * 4 + 1]
                + a[8 + r] * b[c * 4 + 2]
                + a[12 + r] * b[c * 4 + 3];
        }
    }
    out
}

fn transform_point(m: &[f32; 16], p: [f32; 3]) -> [f32; 3] {
    let w = m[3] * p[0] + m[7] * p[1] + m[11] * p[2] + m[15];
    let inv_w = if w.abs() > 1e-6 { 1.0 / w } else { 1.0 };
    [
        (m[0] * p[0] + m[4] * p[1] + m[8] * p[2] + m[12]) * inv_w,
        (m[1] * p[0] + m[5] * p[1] + m[9] * p[2] + m[13]) * inv_w,
        (m[2] * p[0] + m[6] * p[1] + m[10] * p[2] + m[14]) * inv_w,
    ]
}

fn mesh_local_extents(mesh: &StageMesh) -> ([f32; 3], [f32; 3], f32, f32) {
    let mut mn = [f32::INFINITY; 3];
    let mut mx = [f32::NEG_INFINITY; 3];
    for p in &mesh.positions {
        for k in 0..3 {
            if p[k].is_finite() {
                mn[k] = mn[k].min(p[k]);
                mx[k] = mx[k].max(p[k]);
            }
        }
    }
    if !mn[0].is_finite() {
        return ([0.0; 3], [0.0; 3], 0.0, 0.0);
    }
    let sx = (mx[0] - mn[0]).max(0.0);
    let sy = (mx[1] - mn[1]).max(0.0);
    let sz = (mx[2] - mn[2]).max(0.0);
    (mn, mx, sx.min(sy).min(sz), sx.max(sy).max(sz))
}

pub(crate) fn is_led_named(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(token, "led" | "screen" | "display" | "panel" | "manhinh") {
            return true;
        }
        if let Some(rest) = token.strip_prefix("led") {
            if rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
        if let Some(rest) = token.strip_prefix("screen") {
            if rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
        if let Some(rest) = token.strip_prefix("panel") {
            if rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    lower.contains("man hinh") || lower.contains("màn hình")
}

pub(crate) fn is_structural_hardware_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            token,
            "cab"
                | "cabinet"
                | "cabinets"
                | "psu"
                | "power"
                | "handle"
                | "handles"
                | "bracket"
                | "brackets"
                | "mast"
                | "masts"
                | "bay"
                | "bays"
                | "truss"
                | "trusses"
                | "support"
                | "supports"
                | "jack"
                | "jacks"
                | "pad"
                | "pads"
                | "base"
                | "bases"
                | "ballast"
                | "rail"
                | "rails"
                | "raker"
                | "rakers"
                | "frame"
                | "frames"
                | "clamp"
                | "clamps"
                | "strut"
                | "struts"
                | "beam"
                | "beams"
                | "pipe"
                | "pipes"
                | "tube"
                | "tubes"
                | "cable"
                | "cables"
                | "wire"
                | "wires"
                | "mount"
                | "mounts"
                | "housing"
                | "foot"
                | "feet"
                | "leg"
                | "legs"
                | "post"
                | "posts"
                | "pole"
                | "poles"
                | "brace"
                | "braces"
                | "tie"
                | "ties"
                | "bolt"
                | "bolts"
                | "nut"
                | "nuts"
                | "screw"
                | "screws"
                | "rack"
                | "rig"
                | "rigging"
                | "stair"
                | "stairs"
                | "flybar"
                | "anchor"
                | "hinge"
                | "latch"
                | "clip"
                | "bumper"
                | "handrail"
                | "guardrail"
                | "plate"
                | "flange"
                | "connector"
                | "joiner"
                | "coupler"
                | "spigot"
                | "pin"
                | "motor"
                | "hoist"
                | "chain"
                | "sling"
                | "shackle"
                | "sleeve"
                | "collar"
                | "outrigger"
                | "stabilizer"
                | "reservation"
                | "chassis"
                | "bezel"
                | "casing"
                | "skirt"
                | "structure"
                | "subframe"
                | "backing"
        ) {
            return true;
        }
    }
    false
}

pub(crate) fn has_display_face_token(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            token,
            "face"
                | "art"
                | "artwork"
                | "screen"
                | "display"
                | "canvas"
                | "video"
                | "visual"
                | "content"
                | "emission"
                | "emissive"
                | "surface"
                | "wall"
                | "backdrop"
                | "banner"
                | "billboard"
                | "signage"
                | "monitor"
                | "manhinh"
                | "hienthi"
        ) {
            return true;
        }
        if let Some(rest) = token.strip_prefix("screen") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
        if let Some(rest) = token.strip_prefix("face") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    lower.contains("man hinh") || lower.contains("màn hình")
}

pub(crate) fn has_explicit_screen_token(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            token,
            "screen"
                | "display"
                | "wall"
                | "backdrop"
                | "billboard"
                | "signage"
                | "monitor"
                | "manhinh"
                | "hienthi"
        ) {
            return true;
        }
        if let Some(rest) = token.strip_prefix("screen") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    lower.contains("man hinh") || lower.contains("màn hình")
}

/// Distinguishes real LED display faces (planar OR curved) from structural hardware
/// assemblies that happen to carry an `LED_*` prefix (cabinets, PSUs, handles, rails,
/// brackets, back masts/trusses, supports, ballast blocks).
pub(crate) fn is_led_display_surface(
    mesh: &StageMesh,
    node_name: &str,
    material: Option<&StageMaterial>,
) -> bool {
    let led_named = is_led_named(&mesh.name) || is_led_named(node_name);
    if !led_named {
        return false;
    }

    let has_emissive = material.is_some_and(|m| {
        m.emissive_texture.is_some() || m.emissive_factor.iter().any(|&v| v > 1e-4)
    });
    let has_tex = material.is_some_and(StageMaterial::has_any_texture);
    let mat_display = material.is_some_and(|m| has_display_face_token(&m.name));
    let name_face = has_display_face_token(&mesh.name) || has_display_face_token(node_name);
    let has_hw = is_structural_hardware_name(&mesh.name) || is_structural_hardware_name(node_name);

    if has_hw {
        if (name_face || mat_display) && (has_emissive || has_tex) {
            return true;
        }
        let explicit_screen =
            has_explicit_screen_token(&mesh.name) || has_explicit_screen_token(node_name);
        if explicit_screen {
            let (_, _, min_ext, max_ext) = mesh_local_extents(mesh);
            if max_ext > 1e-4 && (min_ext / max_ext) < 0.08 {
                return true;
            }
        }
        return false;
    }

    true
}

/// Classifies a mesh into `(hard_locked, auto_locked, reason)` with full node/material context.
pub fn classify_mesh_lock_with_context(
    mesh: &StageMesh,
    node_name: &str,
    material: Option<&StageMaterial>,
    node_animated: bool,
) -> (bool, bool, &'static str) {
    let tris = mesh.tri_count();
    if mesh.has_skin_or_morph || node_animated {
        return (true, true, "animated");
    }
    if tris < 24 {
        return (true, true, "small");
    }

    let (_, _, min_ext, max_ext) = mesh_local_extents(mesh);
    let is_led_face = is_led_display_surface(mesh, node_name, material);
    let has_emissive = material.is_some_and(|m| {
        m.emissive_texture.is_some() || m.emissive_factor.iter().any(|&v| v > 1e-4)
    });
    let has_tex = material.is_some_and(StageMaterial::has_any_texture);
    let has_hw = is_structural_hardware_name(&mesh.name) || is_structural_hardware_name(node_name);

    if max_ext > 1e-4 {
        let flatness = min_ext / max_ext;
        if is_led_face && flatness < 0.08 {
            return (false, true, "led_named_planar");
        }
        // Protect curved LED display surfaces that carry emissive/artwork texture signals
        if is_led_face
            && (has_emissive || has_tex)
            && (has_display_face_token(&mesh.name)
                || has_display_face_token(node_name)
                || material.is_some_and(|m| has_display_face_token(&m.name)))
        {
            return (false, true, "led_named_planar");
        }
        if !has_hw && tris <= 64 && flatness < 0.03 && max_ext >= 0.4 {
            let mut min_u = f32::INFINITY;
            let mut max_u = f32::NEG_INFINITY;
            let mut min_v = f32::INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            let mut all_unit = !mesh.uvs.is_empty();
            for uv in &mesh.uvs {
                if !(uv[0] >= -0.01 && uv[0] <= 1.01 && uv[1] >= -0.01 && uv[1] <= 1.01) {
                    all_unit = false;
                    break;
                }
                min_u = min_u.min(uv[0]);
                max_u = max_u.max(uv[0]);
                min_v = min_v.min(uv[1]);
                max_v = max_v.max(uv[1]);
            }
            let has_uv_span = all_unit && ((max_u - min_u) > 1e-3 || (max_v - min_v) > 1e-3);
            if has_uv_span {
                return (false, true, "planar_panel");
            }
        }
    }
    (false, false, "none")
}

fn lock_reason_priority(reason: &str) -> u8 {
    match reason {
        "animated" => 4,
        "led_named_planar" => 3,
        "planar_panel" => 2,
        "small" => 1,
        _ => 0,
    }
}

/// Classifies a mesh across all referencing node names so instanced meshes shared by
/// both structural and LED display nodes never lose lock due to node traversal order.
pub fn classify_mesh_lock_for_nodes(
    mesh: &StageMesh,
    node_names: &[String],
    material: Option<&StageMaterial>,
    node_animated: bool,
) -> (bool, bool, &'static str) {
    if node_names.is_empty() {
        return classify_mesh_lock_with_context(mesh, "", material, node_animated);
    }
    let mut best = (false, false, "none");
    let mut best_prio = 0u8;
    for name in node_names {
        let candidate = classify_mesh_lock_with_context(mesh, name, material, node_animated);
        let prio = lock_reason_priority(candidate.2);
        if prio > best_prio {
            best = candidate;
            best_prio = prio;
            if best_prio == 4 {
                break;
            }
        }
    }
    best
}

/// Classifies a mesh into `(hard_locked, auto_locked, reason)`.
pub fn classify_mesh_lock(mesh: &StageMesh, node_animated: bool) -> (bool, bool, &'static str) {
    classify_mesh_lock_with_context(mesh, "", None, node_animated)
}

/// Estimates decoded WebGL2 texture VRAM (`Math.round(w * h * 4 * 1.33)` per image with mipmaps),
/// matching `assessImportWeight` in `tools/led-stage-studio/js/core/02-mapping-spatial.js`.
pub(crate) fn estimate_texture_vram_bytes(textures: &[TexturePayload]) -> u64 {
    let mut total: u64 = 0;
    for t in textures {
        if t.width > 0 && t.height > 0 {
            let vram = ((t.width as f64) * (t.height as f64) * 4.0 * 1.33).round() as u64;
            total = total.saturating_add(vram);
        }
    }
    total
}

pub(crate) fn estimate_encoded_texture_vram_bytes(encoded: &[Option<EncodedTexture>]) -> u64 {
    let mut total: u64 = 0;
    for enc in encoded.iter().flatten() {
        if enc.width > 0 && enc.height > 0 {
            let vram = ((enc.width as f64) * (enc.height as f64) * 4.0 * 1.33).round() as u64;
            total = total.saturating_add(vram);
        }
    }
    total
}

/// Collects per-mesh `(animated_flags, unique_node_names, instance_counts)` by traversing
/// the scene hierarchy with ancestor animation propagation.
pub(crate) fn collect_mesh_node_metadata(
    scene: &StageScene,
) -> (Vec<bool>, Vec<Vec<String>>, Vec<usize>) {
    let n = scene.meshes.len();
    let mut animated = vec![false; n];
    let mut node_names: Vec<Vec<String>> = vec![Vec::new(); n];
    let mut inst_counts = vec![0usize; n];

    if scene.nodes.is_empty() {
        for i in 0..n {
            inst_counts[i] = 1;
            if !scene.meshes[i].name.is_empty() {
                node_names[i].push(scene.meshes[i].name.clone());
            }
        }
        return (animated, node_names, inst_counts);
    }

    let roots: Vec<usize> = if !scene.root_nodes.is_empty() {
        scene.root_nodes.clone()
    } else {
        let mut is_child = vec![false; scene.nodes.len()];
        for nd in &scene.nodes {
            for &c in &nd.children {
                if c < is_child.len() {
                    is_child[c] = true;
                }
            }
        }
        let r: Vec<usize> = (0..scene.nodes.len()).filter(|i| !is_child[*i]).collect();
        if r.is_empty() {
            (0..scene.nodes.len()).collect()
        } else {
            r
        }
    };

    fn walk(
        scene: &StageScene,
        idx: usize,
        parent_anim: bool,
        visited: &mut HashSet<usize>,
        animated: &mut [bool],
        node_names: &mut [Vec<String>],
        inst_counts: &mut [usize],
    ) {
        if idx >= scene.nodes.len() || !visited.insert(idx) {
            return;
        }
        let nd = &scene.nodes[idx];
        let is_anim = parent_anim || nd.is_animated;
        if let Some(mi) = nd.mesh_index {
            if mi < animated.len() {
                inst_counts[mi] += nd.gpu_instances.len().max(1);
                if is_anim {
                    animated[mi] = true;
                }
                if !nd.name.is_empty() && !node_names[mi].iter().any(|existing| existing == &nd.name) {
                    node_names[mi].push(nd.name.clone());
                }
            }
        }
        for &c in &nd.children {
            walk(scene, c, is_anim, visited, animated, node_names, inst_counts);
        }
        visited.remove(&idx);
    }

    let mut visited = HashSet::new();
    for r in roots {
        walk(
            scene,
            r,
            false,
            &mut visited,
            &mut animated,
            &mut node_names,
            &mut inst_counts,
        );
    }
    (animated, node_names, inst_counts)
}

/// Computes the maximum linear world-space scale factor across all scene nodes referencing each mesh.
pub(crate) fn collect_mesh_world_scales(scene: &StageScene) -> Vec<f32> {
    let n = scene.meshes.len();
    let mut max_scales = vec![0.0f32; n];
    if scene.nodes.is_empty() {
        max_scales.fill(1.0);
        return max_scales;
    }

    const IDENTITY: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ];

    let roots: Vec<usize> = if !scene.root_nodes.is_empty() {
        scene.root_nodes.clone()
    } else {
        let mut is_child = vec![false; scene.nodes.len()];
        for nd in &scene.nodes {
            for &c in &nd.children {
                if c < is_child.len() {
                    is_child[c] = true;
                }
            }
        }
        let r: Vec<usize> = (0..scene.nodes.len()).filter(|i| !is_child[*i]).collect();
        if r.is_empty() {
            (0..scene.nodes.len()).collect()
        } else {
            r
        }
    };

    fn mat3_max_axis_scale(m: &[f32; 16]) -> f32 {
        let sx = (m[0] * m[0] + m[1] * m[1] + m[2] * m[2]).sqrt();
        let sy = (m[4] * m[4] + m[5] * m[5] + m[6] * m[6]).sqrt();
        let sz = (m[8] * m[8] + m[9] * m[9] + m[10] * m[10]).sqrt();
        let s = sx.max(sy).max(sz);
        if s.is_finite() && s > 1e-6 { s } else { 0.0 }
    }

    fn walk_scale(
        scene: &StageScene,
        idx: usize,
        parent: &[f32; 16],
        visited: &mut HashSet<usize>,
        max_scales: &mut [f32],
    ) {
        if idx >= scene.nodes.len() || !visited.insert(idx) {
            return;
        }
        let nd = &scene.nodes[idx];
        let world = mul_mat4(parent, &nd.matrix);
        if let Some(mi) = nd.mesh_index {
            if mi < max_scales.len() {
                if nd.gpu_instances.is_empty() {
                    let sc = mat3_max_axis_scale(&world);
                    if sc > max_scales[mi] {
                        max_scales[mi] = sc;
                    }
                } else {
                    for inst in &nd.gpu_instances {
                        let inst_world = mul_mat4(&world, &trs_to_mat4(inst));
                        let sc = mat3_max_axis_scale(&inst_world);
                        if sc > max_scales[mi] {
                            max_scales[mi] = sc;
                        }
                    }
                }
            }
        }
        for &c in &nd.children {
            walk_scale(scene, c, &world, visited, max_scales);
        }
        visited.remove(&idx);
    }

    let mut visited = HashSet::new();
    for r in roots {
        walk_scale(scene, r, &IDENTITY, &mut visited, &mut max_scales);
    }
    for s in &mut max_scales {
        if *s <= 1e-6 {
            *s = 1.0;
        }
    }
    max_scales
}

/// Evaluates whether the scene violates ALPHA LED Studio Web hard-import gates.
/// Mirrors `IMPORT_HARD_LIMITS.stage` in `tools/led-stage-studio/js/core/02-mapping-spatial.js`.
pub fn evaluate_web_hard_block(
    report: &AnalysisReport,
    decoded_meshopt_bytes: usize,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if report.file_bytes > WEB_STAGE_MAX_BYTES {
        reasons.push(format!(
            "{:.1} MB (> {} MB Web limit)",
            report.file_bytes as f64 / 1_048_576.0,
            WEB_STAGE_MAX_BYTES / 1_048_576
        ));
    }
    if decoded_meshopt_bytes > WEB_STAGE_MAX_MESHOPT_DECODED_BYTES {
        reasons.push(format!(
            "Meshopt decoded ~{:.1} MiB (> {} MiB Web limit)",
            decoded_meshopt_bytes as f64 / 1_048_576.0,
            WEB_STAGE_MAX_MESHOPT_DECODED_BYTES / 1_048_576
        ));
    }
    if report.total_tris > WEB_STAGE_MAX_TRIS {
        reasons.push(format!(
            "{} triangles (> {} Web limit)",
            report.total_tris, WEB_STAGE_MAX_TRIS
        ));
    }
    if report.mesh_count > WEB_STAGE_MAX_MESHES {
        reasons.push(format!(
            "{} sub-meshes (> {} Web limit)",
            report.mesh_count, WEB_STAGE_MAX_MESHES
        ));
    }
    if report.max_tex_dim >= WEB_STAGE_HARD_TEX_DIM {
        reasons.push(format!(
            "texture {}px (>= 4K exceeds Web <= {}px limit)",
            report.max_tex_dim, WEB_STAGE_MAX_TEX_DIM
        ));
    }
    if report.est_tex_vram_bytes > WEB_STAGE_MAX_TEX_VRAM_BYTES {
        reasons.push(format!(
            "estimated texture VRAM ~{} MiB (> {} MiB Web limit)",
            (report.est_tex_vram_bytes as f64 / 1_048_576.0).round() as u64,
            WEB_STAGE_MAX_TEX_VRAM_BYTES / 1_048_576
        ));
    }
    if report.scale_anomaly.is_none()
        && report.total_tris >= WEB_STAGE_EXTREME_MIN_TRIS
        && (report.tris_per_m2 as f64) > WEB_STAGE_EXTREME_TRIS_PER_M2
    {
        reasons.push(format!(
            "extreme density ~{} tris/m² (> {})",
            report.tris_per_m2, WEB_STAGE_EXTREME_TRIS_PER_M2 as u64
        ));
    }
    reasons
}

/// Instancing-aware Web hard-block evaluator mirroring `IMPORT_HARD_LIMITS.stage` in LumiStage Web Phase 1.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_web_hard_block_instanced(
    report: &AnalysisReport,
    decoded_meshopt_bytes: usize,
    unique_tris: usize,
    rendered_tris: usize,
    draw_calls: usize,
    total_instances: usize,
    instance_vram_bytes: u64,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if report.file_bytes > WEB_STAGE_MAX_BYTES {
        reasons.push(format!(
            "{:.1} MB (> {} MB Web limit)",
            report.file_bytes as f64 / 1_048_576.0,
            WEB_STAGE_MAX_BYTES / 1_048_576
        ));
    }
    if decoded_meshopt_bytes > WEB_STAGE_MAX_MESHOPT_DECODED_BYTES {
        reasons.push(format!(
            "Meshopt decoded ~{:.1} MiB (> {} MiB Web limit)",
            decoded_meshopt_bytes as f64 / 1_048_576.0,
            WEB_STAGE_MAX_MESHOPT_DECODED_BYTES / 1_048_576
        ));
    }
    if unique_tris > WEB_STAGE_MAX_TRIS {
        reasons.push(format!(
            "{unique_tris} unique GPU triangles (> {WEB_STAGE_MAX_TRIS} Web limit)"
        ));
    }
    if rendered_tris > crate::types::WEB_STAGE_MAX_RENDERED_TRIS {
        reasons.push(format!(
            "{rendered_tris} rendered triangles (> {} Web instanced limit)",
            crate::types::WEB_STAGE_MAX_RENDERED_TRIS
        ));
    }
    if draw_calls > WEB_STAGE_MAX_MESHES {
        reasons.push(format!(
            "{draw_calls} draw calls (> {WEB_STAGE_MAX_MESHES} Web limit)"
        ));
    }
    if total_instances > crate::types::WEB_STAGE_MAX_INSTANCES {
        reasons.push(format!(
            "{total_instances} GPU instances (> {} Web limit)",
            crate::types::WEB_STAGE_MAX_INSTANCES
        ));
    }
    if instance_vram_bytes > crate::types::WEB_STAGE_MAX_INSTANCE_VRAM_BYTES {
        reasons.push(format!(
            "instance matrix VRAM ~{:.1} MiB (> {} MiB Web limit)",
            instance_vram_bytes as f64 / 1_048_576.0,
            crate::types::WEB_STAGE_MAX_INSTANCE_VRAM_BYTES / 1_048_576
        ));
    }
    if report.max_tex_dim >= WEB_STAGE_HARD_TEX_DIM {
        reasons.push(format!(
            "texture {}px (>= 4K exceeds Web <= {}px limit)",
            report.max_tex_dim, WEB_STAGE_MAX_TEX_DIM
        ));
    }
    if report.est_tex_vram_bytes > WEB_STAGE_MAX_TEX_VRAM_BYTES {
        reasons.push(format!(
            "estimated texture VRAM ~{} MiB (> {} MiB Web limit)",
            (report.est_tex_vram_bytes as f64 / 1_048_576.0).round() as u64,
            WEB_STAGE_MAX_TEX_VRAM_BYTES / 1_048_576
        ));
    }
    reasons
}

/// Instancing-aware post-export weight evaluator mirroring `assessImportWeight` /
/// `IMPORT_WEIGHT_LIMITS.stage` in `tools/led-stage-studio/js/core/02-mapping-spatial.js`.
/// Does NOT relax any Web threshold.
pub fn evaluate_post_weight_instanced(
    report: &AnalysisReport,
    unique_tris: usize,
    rendered_tris: usize,
    draw_calls: usize,
    instanced_groups: usize,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if unique_tris > STAGE_TRIS_LIMIT {
        reasons.push(format!(
            "{unique_tris} unique triangles (> {STAGE_TRIS_LIMIT})"
        ));
    }
    if instanced_groups > 0 && rendered_tris > WEB_STAGE_SMOOTH_RENDERED_TRIS {
        reasons.push(format!(
            "{rendered_tris} instanced rendered tris (> {WEB_STAGE_SMOOTH_RENDERED_TRIS})"
        ));
    }
    if report.file_bytes > STAGE_BYTES_LIMIT {
        reasons.push(format!(
            "{:.1} MB (> {} MB)",
            report.file_bytes as f64 / 1_048_576.0,
            STAGE_BYTES_LIMIT / 1_048_576
        ));
    }
    if draw_calls > STAGE_MESHES_LIMIT {
        reasons.push(format!(
            "{draw_calls} draw calls (> {STAGE_MESHES_LIMIT})"
        ));
    }
    if report.max_tex_dim >= STAGE_TEX_DIM_LIMIT {
        if report.max_tex_dim >= WEB_STAGE_HARD_TEX_DIM {
            reasons.push(format!("texture {}px (>= 4K)", report.max_tex_dim));
        } else {
            reasons.push(format!("texture {}px (> 2K)", report.max_tex_dim));
        }
    }
    if report.scale_anomaly.is_none() {
        let unique_tris_per_m2 = if report.surface_area_m2 > 0.0 {
            unique_tris as f64 / report.surface_area_m2
        } else {
            0.0
        };
        if report.surface_area_m2 > 0.0
            && unique_tris >= STAGE_MIN_TRIS_FOR_DENSITY
            && unique_tris_per_m2 > STAGE_TRIS_PER_M2_LIMIT
        {
            reasons.push(format!(
                "density ~{} tris/m² (> {})",
                unique_tris_per_m2.round() as u64,
                STAGE_TRIS_PER_M2_LIMIT as u64
            ));
        }
        let dc_per_m2 = if report.footprint_area_m2 > 0.0 {
            draw_calls as f64 / report.footprint_area_m2
        } else {
            0.0
        };
        if report.footprint_area_m2 >= 1.0
            && draw_calls >= STAGE_MIN_MESHES_FOR_DENSITY
            && dc_per_m2 > STAGE_MESHES_PER_M2_LIMIT
        {
            reasons.push(format!("fragmentation {:.2} draw calls/m²", dc_per_m2));
        }
        if let Some(top) = report.hotspots.first() {
            reasons.push(format!(
                "{} hotspot(s) (top '{}': ~{} tris/m²)",
                report.hotspots.len(),
                top.name,
                top.tris_per_m2
            ));
        }
    }
    reasons
}

fn collect_world_instances(scene: &StageScene) -> Vec<(usize, [f32; 16])> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let identity = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 1.0, 0.0, 0.0,
        0.0, 0.0, 1.0, 0.0,
        0.0, 0.0, 0.0, 1.0,
    ];

    fn walk(
        scene: &StageScene,
        node_idx: usize,
        parent: &[f32; 16],
        visited: &mut HashSet<usize>,
        out: &mut Vec<(usize, [f32; 16])>,
    ) {
        if node_idx >= scene.nodes.len() || !visited.insert(node_idx) {
            return;
        }
        let nd = &scene.nodes[node_idx];
        let world = mul_mat4(parent, &nd.matrix);
        if let Some(mi) = nd.mesh_index {
            if mi < scene.meshes.len() {
                if nd.gpu_instances.is_empty() {
                    out.push((mi, world));
                } else {
                    out.reserve(nd.gpu_instances.len());
                    for inst in &nd.gpu_instances {
                        out.push((mi, mul_mat4(&world, &trs_to_mat4(inst))));
                    }
                }
            }
        }
        for &c in &nd.children {
            walk(scene, c, &world, visited, out);
        }
        visited.remove(&node_idx);
    }

    if scene.nodes.is_empty() {
        for (mi, _) in scene.meshes.iter().enumerate() {
            out.push((mi, identity));
        }
    } else {
        for &r in &scene.root_nodes {
            walk(scene, r, &identity, &mut visited, &mut out);
        }
    }
    out
}

/// Computes the symmetric 1st-99th percentile axis extent across rendered triangles so sparse
/// giant floors/backdrops cannot hijack unit/scale inference. Mirrors Web `computeBulkBoundsForWeight`.
fn compute_bulk_world_extent_m(scene: &StageScene, instances: &[(usize, [f32; 16])]) -> Option<f64> {
    let total_tris: usize = instances
        .iter()
        .map(|&(mi, _)| scene.meshes[mi].tri_count())
        .sum();
    if total_tris == 0 {
        return None;
    }
    let step = (total_tris / 66_667).max(1);
    let cap = (total_tris / step + 1) * 3;
    let mut xs = Vec::with_capacity(cap.min(250_000));
    let mut ys = Vec::with_capacity(cap.min(250_000));
    let mut zs = Vec::with_capacity(cap.min(250_000));
    let mut tri_idx = 0usize;

    for &(mi, ref world) in instances {
        let mesh = &scene.meshes[mi];
        let v_len = mesh.positions.len();
        for &[i0u, i1u, i2u] in mesh.indices.as_chunks::<3>().0 {
            let take = tri_idx.is_multiple_of(step);
            tri_idx += 1;
            if !take {
                continue;
            }
            for &iu in &[i0u, i1u, i2u] {
                let i = iu as usize;
                if i < v_len {
                    let wp = transform_point(world, mesh.positions[i]);
                    if wp[0].is_finite() && wp[1].is_finite() && wp[2].is_finite() {
                        xs.push(wp[0] as f64);
                        ys.push(wp[1] as f64);
                        zs.push(wp[2] as f64);
                    }
                }
            }
        }
    }

    let n = xs.len();
    if n < 2 {
        return None;
    }
    xs.sort_unstable_by(f64::total_cmp);
    ys.sort_unstable_by(f64::total_cmp);
    zs.sort_unstable_by(f64::total_cmp);
    let lo = n / 100;
    let hi = n - 1 - lo;
    let sx = (xs[hi] - xs[lo]).max(0.0);
    let sy = (ys[hi] - ys[lo]).max(0.0);
    let sz = (zs[hi] - zs[lo]).max(0.0);
    Some(sx.max(sy).max(sz))
}

fn mat3_uniform_scale_sq(m: &[f32; 16]) -> Option<f64> {
    let sx2 = (m[0] as f64) * (m[0] as f64) + (m[1] as f64) * (m[1] as f64) + (m[2] as f64) * (m[2] as f64);
    let sy2 = (m[4] as f64) * (m[4] as f64) + (m[5] as f64) * (m[5] as f64) + (m[6] as f64) * (m[6] as f64);
    let sz2 = (m[8] as f64) * (m[8] as f64) + (m[9] as f64) * (m[9] as f64) + (m[10] as f64) * (m[10] as f64);
    let mx = sx2.max(sy2).max(sz2);
    let mn = sx2.min(sy2).min(sz2);
    if mx > 1e-12 && (mx - mn) <= mx * 1e-3 {
        Some(sx2)
    } else {
        None
    }
}

pub fn analyze_scene(scene: &StageScene, file_name: &str, file_bytes: u64) -> AnalysisReport {
    let (animated_mesh_flags, mesh_node_names, _) = collect_mesh_node_metadata(scene);

    let instances = collect_world_instances(scene);
    let mut total_tris: usize = 0;
    let mut total_area_m2: f64 = 0.0;
    let mut min_w = [f64::INFINITY; 3];
    let mut max_w = [f64::NEG_INFINITY; 3];
    let mut has_bounds = false;
    let mut hotspot_candidates: Vec<HotspotItem> = Vec::new();

    // Cache local AABB & surface area per mesh so 40k+ GPU instances run in milliseconds.
    let mut local_bounds_cache: Vec<([f32; 3], [f32; 3], f64)> =
        Vec::with_capacity(scene.meshes.len());
    for mesh in &scene.meshes {
        let (mn, mx, _, _) = mesh_local_extents(mesh);
        let mut area = 0.0f64;
        for &[i0u, i1u, i2u] in mesh.indices.as_chunks::<3>().0 {
            let (i0, i1, i2) = (i0u as usize, i1u as usize, i2u as usize);
            if i0 >= mesh.positions.len() || i1 >= mesh.positions.len() || i2 >= mesh.positions.len()
            {
                continue;
            }
            let a = mesh.positions[i0];
            let b = mesh.positions[i1];
            let c = mesh.positions[i2];
            let ux = (b[0] - a[0]) as f64;
            let uy = (b[1] - a[1]) as f64;
            let uz = (b[2] - a[2]) as f64;
            let vx = (c[0] - a[0]) as f64;
            let vy = (c[1] - a[1]) as f64;
            let vz = (c[2] - a[2]) as f64;
            let nx = uy * vz - uz * vy;
            let ny = uz * vx - ux * vz;
            let nz = ux * vy - uy * vx;
            area += 0.5 * (nx * nx + ny * ny + nz * nz).sqrt();
        }
        local_bounds_cache.push((mn, mx, area));
    }

    for &(mi, ref world) in &instances {
        let mesh = &scene.meshes[mi];
        let m_tris = mesh.tri_count();
        total_tris += m_tris;

        let (lmin, lmax, local_area) = local_bounds_cache[mi];
        if lmin[0].is_finite() {
            for &x in &[lmin[0], lmax[0]] {
                for &y in &[lmin[1], lmax[1]] {
                    for &z in &[lmin[2], lmax[2]] {
                        let wp = transform_point(world, [x, y, z]);
                        if wp[0].is_finite() && wp[1].is_finite() && wp[2].is_finite() {
                            has_bounds = true;
                            for k in 0..3 {
                                min_w[k] = min_w[k].min(wp[k] as f64);
                                max_w[k] = max_w[k].max(wp[k] as f64);
                            }
                        }
                    }
                }
            }
        }

        let mesh_area = if let Some(s2) = mat3_uniform_scale_sq(world) {
            local_area * s2
        } else {
            let mut area = 0.0f64;
            for &[i0u, i1u, i2u] in mesh.indices.as_chunks::<3>().0 {
                let (i0, i1, i2) = (i0u as usize, i1u as usize, i2u as usize);
                if i0 >= mesh.positions.len()
                    || i1 >= mesh.positions.len()
                    || i2 >= mesh.positions.len()
                {
                    continue;
                }
                let a = transform_point(world, mesh.positions[i0]);
                let b = transform_point(world, mesh.positions[i1]);
                let c = transform_point(world, mesh.positions[i2]);
                let ux = (b[0] - a[0]) as f64;
                let uy = (b[1] - a[1]) as f64;
                let uz = (b[2] - a[2]) as f64;
                let vx = (c[0] - a[0]) as f64;
                let vy = (c[1] - a[1]) as f64;
                let vz = (c[2] - a[2]) as f64;
                let nx = uy * vz - uz * vy;
                let ny = uz * vx - ux * vz;
                let nz = ux * vy - uy * vx;
                area += 0.5 * (nx * nx + ny * ny + nz * nz).sqrt();
            }
            area
        };
        if mesh_area > 0.0 {
            total_area_m2 += mesh_area;
        }
        if m_tris >= STAGE_HOTSPOT_MIN_TRIS && mesh_area >= STAGE_HOTSPOT_MIN_AREA_M2 {
            let dens = m_tris as f64 / mesh_area;
            if dens > STAGE_HOTSPOT_TRIS_PER_M2 {
                hotspot_candidates.push(HotspotItem {
                    name: mesh.name.chars().take(80).collect(),
                    tris: m_tris,
                    area_m2: (mesh_area * 100.0).round() / 100.0,
                    tris_per_m2: dens.round() as u64,
                });
            }
        }
    }

    let span_x = if has_bounds { (max_w[0] - min_w[0]).max(0.0) } else { 0.0 };
    let span_y = if has_bounds { (max_w[1] - min_w[1]).max(0.0) } else { 0.0 };
    let span_z = if has_bounds { (max_w[2] - min_w[2]).max(0.0) } else { 0.0 };
    let max_extent_m = span_x.max(span_y).max(span_z);
    let bulk_max_extent_m = compute_bulk_world_extent_m(scene, &instances).unwrap_or(max_extent_m);
    let footprint_area_m2 = span_x * span_z;

    let scale_anomaly = if has_bounds && max_extent_m > 0.0 {
        if bulk_max_extent_m > STAGE_MAX_EXTENT_M {
            Some("too_large".to_string())
        } else if max_extent_m < STAGE_MIN_EXTENT_M {
            Some("too_small".to_string())
        } else {
            None
        }
    } else {
        None
    };

    let tris_per_m2 = if total_area_m2 > 0.0 {
        total_tris as f64 / total_area_m2
    } else {
        0.0
    };
    let mesh_count = instances.len();
    let meshes_per_m2 = if footprint_area_m2 > 0.0 {
        mesh_count as f64 / footprint_area_m2
    } else {
        0.0
    };

    let hotspots = if scale_anomaly.is_some() {
        Vec::new()
    } else {
        hotspot_candidates.sort_by_key(|a| std::cmp::Reverse(a.tris_per_m2));
        hotspot_candidates.truncate(3);
        hotspot_candidates
    };

    let max_tex_dim = scene
        .textures
        .iter()
        .map(|t| t.width.max(t.height))
        .max()
        .unwrap_or(0);
    let est_tex_vram_bytes = estimate_texture_vram_bytes(&scene.textures);

    let mut reasons = Vec::new();
    if total_tris > STAGE_TRIS_LIMIT {
        reasons.push(format!("{total_tris} triangles (> {STAGE_TRIS_LIMIT})"));
    }
    if file_bytes > STAGE_BYTES_LIMIT {
        reasons.push(format!(
            "{:.1} MB (> {} MB)",
            file_bytes as f64 / 1_048_576.0,
            STAGE_BYTES_LIMIT / 1_048_576
        ));
    }
    if mesh_count > STAGE_MESHES_LIMIT {
        reasons.push(format!("{mesh_count} sub-meshes (> {STAGE_MESHES_LIMIT})"));
    }
    if max_tex_dim >= STAGE_TEX_DIM_LIMIT {
        if max_tex_dim >= WEB_STAGE_HARD_TEX_DIM {
            reasons.push(format!("texture {max_tex_dim}px (>= 4K)"));
        } else {
            reasons.push(format!("texture {max_tex_dim}px (> 2K)"));
        }
    }
    if scale_anomaly.is_none() {
        if total_area_m2 > 0.0
            && total_tris >= STAGE_MIN_TRIS_FOR_DENSITY
            && tris_per_m2 > STAGE_TRIS_PER_M2_LIMIT
        {
            reasons.push(format!(
                "density ~{} tris/m² (> {})",
                tris_per_m2.round() as u64,
                STAGE_TRIS_PER_M2_LIMIT as u64
            ));
        }
        if footprint_area_m2 >= 1.0
            && mesh_count >= STAGE_MIN_MESHES_FOR_DENSITY
            && meshes_per_m2 > STAGE_MESHES_PER_M2_LIMIT
        {
            reasons.push(format!("fragmentation {:.2} meshes/m²", meshes_per_m2));
        }
        if let Some(top) = hotspots.first() {
            reasons.push(format!(
                "{} hotspot(s) (top '{}': ~{} tris/m²)",
                hotspots.len(),
                top.name,
                top.tris_per_m2
            ));
        }
    }

    let meshes: Vec<MeshAnalysisItem> = scene
        .meshes
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mat = m.material_index.and_then(|mi| scene.materials.get(mi));
            let (hard_locked, auto_locked, reason) = classify_mesh_lock_for_nodes(
                m,
                &mesh_node_names[i],
                mat,
                animated_mesh_flags[i],
            );
            let (_, _, min_e, max_e) = mesh_local_extents(m);
            MeshAnalysisItem {
                index: i,
                name: m.name.clone(),
                tris: m.tri_count(),
                vertex_count: m.positions.len(),
                hard_locked,
                auto_locked,
                lock_reason: reason.to_string(),
                min_extent_m: min_e,
                max_extent_m: max_e,
            }
        })
        .collect();

    let unique_tris: usize = scene.meshes.iter().map(StageMesh::tri_count).sum();

    let recommended_merge_static = mesh_count > STAGE_MESHES_LIMIT
        || (scale_anomaly.is_none()
            && footprint_area_m2 >= 1.0
            && mesh_count >= STAGE_MIN_MESHES_FOR_DENSITY
            && meshes_per_m2 > STAGE_MESHES_PER_M2_LIMIT);

    let recommended_ratio_pct: u32 = if total_tris <= STAGE_TRIS_LIMIT {
        let high_density = scale_anomaly.is_none()
            && (!hotspots.is_empty()
                || (total_area_m2 > 0.0
                    && total_tris >= STAGE_MIN_TRIS_FOR_DENSITY
                    && tris_per_m2 > STAGE_TRIS_PER_M2_LIMIT));
        if high_density {
            70
        } else {
            85
        }
    } else {
        // Target <= 235k tris with 0.85 headroom for QEM early-stops / locked LED parts.
        let raw = ((WEB_STAGE_TARGET_TRIS as f64) / (total_tris as f64)) * 0.85 * 100.0;
        let stepped = ((raw / 5.0).floor() as i32) * 5;
        stepped.clamp(10, 50) as u32
    };
    let recommended_target_error: f32 = if total_tris > STAGE_TRIS_LIMIT && recommended_ratio_pct <= 40 {
        0.05
    } else {
        0.02
    };

    AnalysisReport {
        file_name: file_name.to_string(),
        file_bytes,
        total_tris,
        unique_tris,
        mesh_count,
        unique_mesh_count: scene.meshes.len(),
        texture_count: scene.textures.len(),
        max_tex_dim,
        est_tex_vram_bytes,
        surface_area_m2: (total_area_m2 * 100.0).round() / 100.0,
        footprint_area_m2: (footprint_area_m2 * 100.0).round() / 100.0,
        max_extent_m: (max_extent_m * 1000.0).round() / 1000.0,
        bulk_max_extent_m: (bulk_max_extent_m * 1000.0).round() / 1000.0,
        tris_per_m2: tris_per_m2.round() as u64,
        meshes_per_m2: (meshes_per_m2 * 100.0).round() / 100.0,
        scale_anomaly,
        heavy: !reasons.is_empty(),
        exceeds_web_tri_cap: total_tris > WEB_IMPORT_MAX_TRIS,
        has_animations: scene.has_animations,
        recommended_ratio_pct,
        recommended_target_error,
        recommended_merge_static,
        hotspots,
        reasons,
        warnings: scene.warnings.clone(),
        meshes,
        is_ledstudio: false,
        ledstudio_container: None,
        embedded_model_name: None,
        embedded_model_bytes: None,
        project_screen_count: 0,
        custom_character_count: 0,
        custom_character_bytes: 0,
        video_count: 0,
        video_bytes: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::load_stage_scene;
    use crate::types::{CancelToken, OptError, StageMaterial, StageNode};
    use std::fs;
    use std::path::Path;

    #[test]
    fn rejects_skp_with_guided_error() {
        let err = load_stage_scene(
            Path::new("stage.skp"),
            256 * 1024 * 1024,
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(matches!(err, OptError::UnsupportedSkp));
    }

    #[test]
    fn loads_obj_with_vietnamese_unicode_path_and_analyzes_locks() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_phase2_vn");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let obj_path = dir.join("sân khấu thử.obj");
        let mut obj = String::from("o Main_LED_Screen\n");
        obj.push_str("v 0 0 0\nv 8 0 0\nv 8 4 0\nv 0 4 0\n");
        obj.push_str("vt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\n");
        obj.push_str("f 1/1 2/2 3/3\nf 1/1 3/3 4/4\n");
        fs::write(&obj_path, obj).unwrap();

        let scene = load_stage_scene(&obj_path, 256 * 1024 * 1024, &CancelToken::new()).unwrap();
        assert_eq!(scene.meshes.len(), 1);
        assert_eq!(scene.meshes[0].tri_count(), 2);

        let report = analyze_scene(&scene, "sân khấu thử.obj", 256);
        assert_eq!(report.total_tris, 2);
        assert!(report.meshes[0].hard_locked);
        assert_eq!(report.meshes[0].lock_reason, "small");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ufbx_memory_limit_aborts_gracefully() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_mem_cap");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let obj_path = dir.join("tiny_mem.obj");
        let mut obj = String::from("o Cube\n");
        for i in 0..500 {
            obj.push_str(&format!("v {} 0 0\n", i));
        }
        fs::write(&obj_path, obj).unwrap();

        // Extremely tight 1024-byte memory limit triggers MemoryLimitExceeded or Ingest cleanly without panic
        let res = crate::ingest::ufbx_reader::load_fbx_or_obj(
            &obj_path,
            true,
            1024,
            &CancelToken::new(),
        );
        assert!(res.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_gltf_path_traversal_and_draco() {
        let dir = std::env::temp_dir().join("alpha_mesh_opt_sec");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let traversal_gltf = dir.join("bad_uri.gltf");
        fs::write(
            &traversal_gltf,
            r#"{"asset":{"version":"2.0"},"buffers":[{"uri":"../secret.bin","byteLength":12}]}"#,
        )
        .unwrap();
        let err = load_stage_scene(&traversal_gltf, 64 * 1024 * 1024, &CancelToken::new()).unwrap_err();
        assert!(matches!(err, OptError::PathSafety(_)));

        let draco_gltf = dir.join("draco.gltf");
        fs::write(
            &draco_gltf,
            r#"{"asset":{"version":"2.0"},"extensionsRequired":["KHR_draco_mesh_compression"]}"#,
        )
        .unwrap();
        let err2 = load_stage_scene(&draco_gltf, 64 * 1024 * 1024, &CancelToken::new()).unwrap_err();
        assert!(matches!(err2, OptError::ForbiddenGltfExtension(_)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_minimal_binary_fbx_header_or_full_roundtrip() {
        // Construct a minimal valid ASCII FBX 7.4 cube so ufbx parses a real FBX scene
        let dir = std::env::temp_dir().join("alpha_mesh_opt_fbx");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fbx_path = dir.join("stage_prop.fbx");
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
    Model: 1002, "Model::StageProp", "Mesh" {
        Version: 232
    }
}
Connections:  {
    C: "OO",1001,1002
    C: "OO",1002,0
}
"#;
        fs::write(&fbx_path, fbx_ascii).unwrap();
        let scene = load_stage_scene(&fbx_path, 64 * 1024 * 1024, &CancelToken::new()).unwrap();
        assert_eq!(scene.meshes.len(), 1);
        assert_eq!(scene.meshes[0].tri_count(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn analyze_detects_planar_led_panel() {
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        // 8x4m planar LED wall with 32 tris (flatness 0.05/8.0 < 0.08)
        for i in 0..=4 {
            for j in 0..=4 {
                let u = j as f32 / 4.0;
                let v = i as f32 / 4.0;
                positions.push([u * 8.0, v * 4.0, 0.02]);
                normals.push([0.0, 0.0, 1.0]);
                uvs.push([u, v]);
            }
        }
        for i in 0..4u32 {
            for j in 0..4u32 {
                let a = i * 5 + j;
                let b = a + 1;
                let c = a + 5;
                let d = c + 1;
                indices.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }
        let scene = StageScene {
            name: "LEDStage".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "Main_LED_Wall".to_string(),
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
                name: "Main_LED_Wall".to_string(),
                positions,
                normals,
                uvs,
                indices,
                material_index: Some(0),
                has_skin_or_morph: false,
                ..Default::default()
            }],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let report = analyze_scene(&scene, "led.glb", 1024);
        assert!(report.meshes[0].auto_locked);
        assert!(!report.meshes[0].hard_locked);
        assert_eq!(report.meshes[0].lock_reason, "led_named_planar");
    }

    #[test]
    fn distinguishes_led_display_surfaces_from_led_prefixed_hardware() {
        let make_box_mesh = |name: &str, tris: usize| StageMesh {
            id: 0,
            name: name.to_string(),
            positions: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [2.0, 2.0, 0.0], [0.0, 2.0, 0.04]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            indices: (0..tris).flat_map(|_| [0u32, 1, 2]).collect(),
            material_index: Some(0),
            has_skin_or_morph: false,
            ..Default::default()
        };
        let steel_mat = StageMaterial {
            name: "steel".to_string(),
            ..Default::default()
        };
        let art_mat = StageMaterial {
            name: "art_main_left".to_string(),
            emissive_factor: [0.7, 0.7, 0.7],
            base_color_texture: Some(crate::types::TextureSlotInfo::new(0)),
            ..Default::default()
        };

        // Hardware assemblies prefixed with LED_ must NOT be treated as display surfaces
        assert!(!is_led_display_surface(
            &make_box_mesh("MESH_LED_MAIN_LEFT_CAB_00_01_PSU", 12),
            "LED_MAIN_LEFT_CAB_00_01_PSU",
            Some(&steel_mat)
        ));
        assert!(!is_led_display_surface(
            &make_box_mesh("MESH_LED_MAIN_LEFT_CAB_00_01_HANDLES", 168),
            "LED_MAIN_LEFT_CAB_00_01_HANDLES",
            Some(&steel_mat)
        ));
        assert!(!is_led_display_surface(
            &make_box_mesh("MESH_LED_MAIN_LEFT_HORIZONTAL_RAIL_1", 2048),
            "LED_MAIN_LEFT_HORIZONTAL_RAIL_1",
            Some(&steel_mat)
        ));
        assert!(!is_led_display_surface(
            &make_box_mesh("TRUSS_MODULE_042", 3680),
            "LED_MAIN_LEFT_BACK_MAST_0_BAY_00",
            Some(&steel_mat)
        ));

        // Real LED screens (flat OR curved with emissive/texture) MUST be protected
        let mut curved_art = make_box_mesh("MESH_LED_MAIN_LEFT_ART", 101);
        curved_art.positions = vec![[0.0, 0.0, 0.0], [5.0, 0.0, 2.5], [5.0, 4.5, 2.5], [0.0, 4.5, 0.0]];
        assert!(is_led_display_surface(
            &curved_art,
            "LED_MAIN_LEFT_ART_FACE",
            Some(&art_mat)
        ));
        let (_, auto_locked, reason) = classify_mesh_lock_with_context(
            &curved_art,
            "LED_MAIN_LEFT_ART_FACE",
            Some(&art_mat),
            false,
        );
        assert!(auto_locked);
        assert_eq!(reason, "led_named_planar");

        assert!(is_led_display_surface(
            &make_box_mesh("Main_LED_Wall", 32),
            "Main_LED_Wall",
            None
        ));
    }

    #[test]
    fn f3_untextured_led_back_screen_and_riser_fascia_remain_protected() {
        let make_planar = |name: &str, tris: usize| StageMesh {
            id: 0,
            name: name.to_string(),
            positions: vec![[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [4.0, 2.0, 0.0], [0.0, 2.0, 0.02]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            indices: (0..tris).flat_map(|_| [0u32, 1, 2]).collect(),
            material_index: Some(0),
            has_skin_or_morph: false,
            ..Default::default()
        };
        let plain_mat = StageMaterial::default();

        for name in [
            "LED_BACK_SCREEN",
            "LED_REAR_WALL",
            "LED_RISER_FASCIA",
            "Catwalk LED Trim L",
            "LED_FRAME_SCREEN",
        ] {
            let mesh = make_planar(name, 32);
            assert!(
                is_led_display_surface(&mesh, name, Some(&plain_mat)),
                "Untextured LED surface '{name}' must stay protected"
            );
            let (_, auto_locked, reason) =
                classify_mesh_lock_with_context(&mesh, name, Some(&plain_mat), false);
            assert!(auto_locked, "'{name}' must be auto-locked");
            assert_eq!(reason, "led_named_planar");
        }

        // Non-screen hardware assemblies must still stay unprotected
        assert!(!is_led_display_surface(
            &make_planar("LED_CAB_BACK_FACE", 32),
            "LED_CAB_BACK_FACE",
            Some(&plain_mat)
        ));
    }

    #[test]
    fn f4_instanced_mesh_locks_regardless_of_node_order_and_propagates_ancestor_anim() {
        let identity = [
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        let quad_mesh = StageMesh {
            id: 0,
            name: "Shared_Quad".to_string(),
            positions: vec![[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [4.0, 2.0, 0.0], [0.0, 2.0, 0.01]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            indices: (0..40).flat_map(|_| [0u32, 1, 2]).collect(),
            material_index: None,
            has_skin_or_morph: false,
            ..Default::default()
        };
        let child_mesh = StageMesh {
            id: 1,
            name: "Rig_Child".to_string(),
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 1.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            uvs: vec![[0.0, 0.0]; 4],
            indices: (0..40).flat_map(|_| [0u32, 1, 2]).collect(),
            material_index: None,
            has_skin_or_morph: false,
            ..Default::default()
        };

        // Node 0 is structural frame, node 1 is LED screen -> shared mesh 0 must STILL lock
        let scene = StageScene {
            name: "OrderTest".to_string(),
            root_nodes: vec![0, 1, 2],
            nodes: vec![
                StageNode {
                    name: "Stage_Frame".to_string(),
                    matrix: identity,
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "LED_MAIN_SCREEN".to_string(),
                    matrix: identity,
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "Animated_Parent".to_string(),
                    matrix: identity,
                    mesh_index: None,
                    children: vec![3],
                    is_animated: true,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "Static_Child".to_string(),
                    matrix: identity,
                    mesh_index: Some(1),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
            ],
            meshes: vec![quad_mesh, child_mesh],
            materials: vec![],
            textures: vec![],
            has_animations: true,
            warnings: vec![],
        };
        let report = analyze_scene(&scene, "order.glb", 1024);
        assert!(report.meshes[0].auto_locked);
        assert_eq!(report.meshes[0].lock_reason, "led_named_planar");
        assert!(report.meshes[1].hard_locked);
        assert_eq!(report.meshes[1].lock_reason, "animated");
    }

    #[test]
    fn f2_evaluate_web_hard_block_enforces_128mib_tex_vram_gate() {
        let make_tex = |w: u32, h: u32, hash: u64| TexturePayload {
            name: format!("tex_{hash}"),
            mime_type: "image/webp".to_string(),
            raw_bytes: vec![0u8; 16],
            width: w,
            height: h,
            content_hash: hash,
            is_linear_data: false,
        };
        let scene_over = StageScene {
            name: "HighVram".to_string(),
            root_nodes: vec![],
            nodes: vec![],
            meshes: vec![StageMesh {
                id: 0,
                name: "Stage".to_string(),
                positions: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0]],
                normals: vec![[0.0, 0.0, 1.0]; 3],
                uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
                indices: vec![0, 1, 2],
                material_index: None,
                has_skin_or_morph: false,
                ..Default::default()
            }],
            materials: vec![],
            // 7 x 2048x2048 ~= 149 MiB > 128 MiB Web limit even though file_bytes is 4 MB
            textures: (0..7).map(|i| make_tex(2048, 2048, i + 1)).collect(),
            has_animations: false,
            warnings: vec![],
        };
        let report_over = analyze_scene(&scene_over, "vram.glb", 4 * 1024 * 1024);
        assert!(report_over.est_tex_vram_bytes > WEB_STAGE_MAX_TEX_VRAM_BYTES);
        let reasons = evaluate_web_hard_block(&report_over, 1024);
        assert!(
            reasons.iter().any(|r| r.contains("VRAM")),
            "Expected VRAM blocking reason, got: {reasons:?}"
        );

        let mut scene_ok = scene_over;
        scene_ok.textures = (0..7).map(|i| make_tex(1024, 1024, i + 1)).collect();
        let report_ok = analyze_scene(&scene_ok, "vram_ok.glb", 4 * 1024 * 1024);
        assert!(report_ok.est_tex_vram_bytes <= WEB_STAGE_MAX_TEX_VRAM_BYTES);
        assert!(evaluate_web_hard_block(&report_ok, 1024).is_empty());
    }

    #[test]
    fn collect_mesh_world_scales_ignores_zero_scale_and_planar_rejects_nan_or_zero_span_uv() {
        let make_scale = |s: f32| [
            s, 0.0, 0.0, 0.0,
            0.0, s, 0.0, 0.0,
            0.0, 0.0, s, 0.0,
            0.0, 0.0, 0.0, 1.0,
        ];
        let planar_32 = |uv_mode: u8| {
            // 4x4 planar grid = 32 tris (in [24, 64] so it reaches planar_panel check)
            let mut positions = Vec::new();
            let mut normals = Vec::new();
            let mut uvs = Vec::new();
            let mut indices = Vec::new();
            for y in 0..=4 {
                for x in 0..=4 {
                    let fx = x as f32 * 0.5;
                    let fy = y as f32 * 0.5;
                    positions.push([fx, fy, 0.0]);
                    normals.push([0.0, 0.0, 1.0]);
                    let uv = match uv_mode {
                        0 => [x as f32 / 4.0, y as f32 / 4.0], // valid unit span
                        1 => [0.0, 0.0],                       // zero span
                        _ => {
                            if x == 0 && y == 0 {
                                [f32::NAN, 0.0]
                            } else {
                                [x as f32 / 4.0, y as f32 / 4.0]
                            }
                        }
                    };
                    uvs.push(uv);
                }
            }
            for y in 0..4u32 {
                for x in 0..4u32 {
                    let a = y * 5 + x;
                    let b = a + 1;
                    let c = a + 5;
                    let d = c + 1;
                    indices.extend_from_slice(&[a, b, d, a, d, c]);
                }
            }
            StageMesh {
                id: 0,
                name: "StageFloor".to_string(),
                positions,
                normals,
                uvs,
                indices,
                material_index: None,
                has_skin_or_morph: false,
                ..Default::default()
            }
        };

        let scene = StageScene {
            name: "ZeroScaleMix".to_string(),
            root_nodes: vec![0, 1],
            nodes: vec![
                StageNode {
                    name: "ValidMm".to_string(),
                    matrix: make_scale(0.001),
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
                StageNode {
                    name: "HiddenZero".to_string(),
                    matrix: make_scale(0.0),
                    mesh_index: Some(0),
                    children: vec![],
                    is_animated: false,
                    gpu_instances: vec![],
                },
            ],
            meshes: vec![planar_32(0), planar_32(1)],
            materials: vec![],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };

        let scales = collect_mesh_world_scales(&scene);
        assert!(
            (scales[0] - 0.001).abs() < 1e-6,
            "Zero-scale sibling must not clobber valid 0.001 scale, got {}",
            scales[0]
        );
        assert!(
            (scales[1] - 1.0).abs() < 1e-6,
            "Unreferenced mesh should fall back to 1.0, got {}",
            scales[1]
        );

        let valid_uv_mesh = planar_32(0);
        let (_, auto_valid, reason_valid) =
            classify_mesh_lock_with_context(&valid_uv_mesh, "", None, false);
        assert!(auto_valid && reason_valid == "planar_panel");

        let zero_span_mesh = planar_32(1);
        let (_, auto_zero, reason_zero) =
            classify_mesh_lock_with_context(&zero_span_mesh, "", None, false);
        assert!(!auto_zero && reason_zero == "none");

        let nan_uv_mesh = planar_32(2);
        let (_, auto_nan, reason_nan) =
            classify_mesh_lock_with_context(&nan_uv_mesh, "", None, false);
        assert!(
            !auto_nan && reason_nan == "none",
            "NaN UV must not be classified as planar_panel, got ({auto_nan}, {reason_nan})"
        );
    }

    #[test]
    fn evaluate_post_weight_instanced_matches_web_scorer() {
        let base_report = AnalysisReport {
            file_name: "instanced.glb".to_string(),
            file_bytes: 10 * 1024 * 1024,
            total_tris: 2_200_000,
            unique_tris: 91_429,
            mesh_count: 6_016,
            unique_mesh_count: 88,
            texture_count: 2,
            max_tex_dim: 2048,
            est_tex_vram_bytes: 32 * 1024 * 1024,
            surface_area_m2: 2_000.0,
            footprint_area_m2: 500.0,
            max_extent_m: 35.0,
            tris_per_m2: 1_100,
            meshes_per_m2: 2.85,
            scale_anomaly: None,
            heavy: true,
            exceeds_web_tri_cap: true,
            has_animations: false,
            recommended_ratio_pct: 10,
            recommended_target_error: 0.05,
            recommended_merge_static: true,
            hotspots: vec![],
            reasons: vec!["legacy".to_string()],
            warnings: vec![],
            meshes: vec![],
            is_ledstudio: false,
            ledstudio_container: None,
            embedded_model_name: None,
            embedded_model_bytes: None,
            project_screen_count: 0,
            custom_character_count: 0,
            custom_character_bytes: 0,
            video_count: 0,
            video_bytes: 0,
            bulk_max_extent_m: 0.0,
        };

        assert!(evaluate_post_weight_instanced(&base_report, 91_429, 2_199_998, 88, 24).is_empty());

        let over_rendered =
            evaluate_post_weight_instanced(&base_report, 91_429, 2_600_000, 88, 24);
        assert_eq!(over_rendered.len(), 1);
        assert!(over_rendered[0].contains("rendered tris"));

        let over_draws =
            evaluate_post_weight_instanced(&base_report, 91_429, 2_199_998, 251, 24);
        assert_eq!(over_draws.len(), 1);
        assert!(over_draws[0].contains("draw calls"));

        let over_unique =
            evaluate_post_weight_instanced(&base_report, 260_000, 2_199_998, 88, 24);
        assert_eq!(over_unique.len(), 1);
        assert!(over_unique[0].contains("unique triangles"));
    }

    #[test]
    fn phase4_bulk_extent_ignores_giant_floor_and_detects_real_cm_mm() {
        let make_grid_mesh = |id: usize, name: &str, half: f32, subs: usize| -> StageMesh {
            let mut positions = Vec::new();
            let mut normals = Vec::new();
            let mut uvs = Vec::new();
            let mut indices = Vec::new();
            for i in 0..=subs {
                for j in 0..=subs {
                    let u = i as f32 / subs as f32;
                    let v = j as f32 / subs as f32;
                    positions.push([(u * 2.0 - 1.0) * half, v * half, 0.0]);
                    normals.push([0.0, 0.0, 1.0]);
                    uvs.push([u, v]);
                }
            }
            let st = (subs + 1) as u32;
            for i in 0..subs as u32 {
                for j in 0..subs as u32 {
                    let a = i * st + j;
                    indices.extend_from_slice(&[a, a + 1, a + st, a + 1, a + st + 1, a + st]);
                }
            }
            StageMesh {
                id,
                name: name.to_string(),
                positions,
                normals,
                uvs,
                indices,
                material_index: Some(0),
                ..Default::default()
            }
        };

        // 15 m booth (800 tris) + 2000 m 2-tri floor -> NOT too_large
        let booth_scene = StageScene {
            name: "BoothFloor".to_string(),
            root_nodes: vec![0, 1],
            nodes: vec![
                StageNode {
                    name: "Booth".to_string(),
                    mesh_index: Some(0),
                    ..Default::default()
                },
                StageNode {
                    name: "San_Chup_Vo_Han".to_string(),
                    mesh_index: Some(1),
                    ..Default::default()
                },
            ],
            meshes: vec![
                make_grid_mesh(0, "Booth", 7.5, 20),
                make_grid_mesh(1, "San_Chup_Vo_Han", 1000.0, 1),
            ],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let rep_booth = analyze_scene(&booth_scene, "booth.glb", 1024);
        assert!(rep_booth.max_extent_m > 1900.0);
        assert!(
            rep_booth.bulk_max_extent_m < 20.0,
            "bulk_max_extent_m={}",
            rep_booth.bulk_max_extent_m
        );
        assert_eq!(rep_booth.scale_anomaly, None);

        // Real cm-scale file (1200 units wide) -> too_large
        let cm_scene = StageScene {
            name: "CmStage".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "Stage".to_string(),
                mesh_index: Some(0),
                ..Default::default()
            }],
            meshes: vec![make_grid_mesh(0, "Stage", 600.0, 10)],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let rep_cm = analyze_scene(&cm_scene, "cm.glb", 1024);
        assert_eq!(rep_cm.scale_anomaly.as_deref(), Some("too_large"));
        assert!(rep_cm.bulk_max_extent_m > 1000.0 && rep_cm.bulk_max_extent_m < 1300.0);

        // Real mm-scale file (12000 units wide) -> too_large, > 5000
        let mm_scene = StageScene {
            name: "MmStage".to_string(),
            root_nodes: vec![0],
            nodes: vec![StageNode {
                name: "Stage".to_string(),
                mesh_index: Some(0),
                ..Default::default()
            }],
            meshes: vec![make_grid_mesh(0, "Stage", 6000.0, 10)],
            materials: vec![StageMaterial::default()],
            textures: vec![],
            has_animations: false,
            warnings: vec![],
        };
        let rep_mm = analyze_scene(&mm_scene, "mm.glb", 1024);
        assert_eq!(rep_mm.scale_anomaly.as_deref(), Some("too_large"));
        assert!(rep_mm.bulk_max_extent_m > 10_000.0);
    }
}

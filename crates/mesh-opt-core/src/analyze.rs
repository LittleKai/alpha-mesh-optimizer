use crate::types::{
    AnalysisReport, HotspotItem, MeshAnalysisItem, StageMesh, StageScene, WEB_IMPORT_MAX_TRIS,
};
use std::collections::HashSet;

pub(crate) const STAGE_TRIS_LIMIT: usize = 250_000;
const STAGE_BYTES_LIMIT: u64 = 50 * 1024 * 1024;
pub(crate) const STAGE_MESHES_LIMIT: usize = 250;
const STAGE_TEX_DIM_LIMIT: u32 = 4096;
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

/// Classifies a mesh into `(hard_locked, auto_locked, reason)`.
pub fn classify_mesh_lock(mesh: &StageMesh, node_animated: bool) -> (bool, bool, &'static str) {
    let tris = mesh.tri_count();
    if mesh.has_skin_or_morph || node_animated {
        return (true, true, "animated");
    }
    if tris < 24 {
        return (true, true, "small");
    }

    let (_, _, min_ext, max_ext) = mesh_local_extents(mesh);
    if max_ext > 1e-4 {
        let flatness = min_ext / max_ext;
        if is_led_named(&mesh.name) && flatness < 0.08 {
            return (false, true, "led_named_planar");
        }
        if tris <= 64 && flatness < 0.03 {
            let uvs_in_unit = !mesh.uvs.is_empty()
                && mesh
                    .uvs
                    .iter()
                    .all(|uv| uv[0] >= -0.01 && uv[0] <= 1.01 && uv[1] >= -0.01 && uv[1] <= 1.01);
            if uvs_in_unit {
                return (false, true, "planar_panel");
            }
        }
    }
    (false, false, "none")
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
                out.push((mi, world));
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

pub fn analyze_scene(scene: &StageScene, file_name: &str, file_bytes: u64) -> AnalysisReport {
    let mut animated_mesh_flags = vec![false; scene.meshes.len()];
    for nd in &scene.nodes {
        if nd.is_animated {
            if let Some(mi) = nd.mesh_index {
                if mi < animated_mesh_flags.len() {
                    animated_mesh_flags[mi] = true;
                }
            }
        }
    }

    let instances = collect_world_instances(scene);
    let mut total_tris: usize = 0;
    let mut total_area_m2: f64 = 0.0;
    let mut min_w = [f64::INFINITY; 3];
    let mut max_w = [f64::NEG_INFINITY; 3];
    let mut has_bounds = false;
    let mut hotspot_candidates: Vec<HotspotItem> = Vec::new();

    for &(mi, ref world) in &instances {
        let mesh = &scene.meshes[mi];
        let m_tris = mesh.tri_count();
        total_tris += m_tris;

        let mut world_pts: Vec<[f32; 3]> = Vec::with_capacity(mesh.positions.len());
        for &p in &mesh.positions {
            let wp = transform_point(world, p);
            if wp[0].is_finite() && wp[1].is_finite() && wp[2].is_finite() {
                has_bounds = true;
                for k in 0..3 {
                    min_w[k] = min_w[k].min(wp[k] as f64);
                    max_w[k] = max_w[k].max(wp[k] as f64);
                }
            }
            world_pts.push(wp);
        }

        let mut mesh_area = 0.0f64;
        for &[i0u, i1u, i2u] in mesh.indices.as_chunks::<3>().0 {
            let (i0, i1, i2) = (i0u as usize, i1u as usize, i2u as usize);
            if i0 >= world_pts.len() || i1 >= world_pts.len() || i2 >= world_pts.len() {
                continue;
            }
            let a = world_pts[i0];
            let b = world_pts[i1];
            let c = world_pts[i2];
            let ux = (b[0] - a[0]) as f64;
            let uy = (b[1] - a[1]) as f64;
            let uz = (b[2] - a[2]) as f64;
            let vx = (c[0] - a[0]) as f64;
            let vy = (c[1] - a[1]) as f64;
            let vz = (c[2] - a[2]) as f64;
            let nx = uy * vz - uz * vy;
            let ny = uz * vx - ux * vz;
            let nz = ux * vy - uy * vx;
            mesh_area += 0.5 * (nx * nx + ny * ny + nz * nz).sqrt();
        }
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
    let footprint_area_m2 = span_x * span_z;

    let scale_anomaly = if has_bounds && max_extent_m > 0.0 {
        if max_extent_m > STAGE_MAX_EXTENT_M {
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

    let mut reasons = Vec::new();
    if total_tris > STAGE_TRIS_LIMIT {
        reasons.push(format!("{total_tris} triangles (> {STAGE_TRIS_LIMIT})"));
    }
    if file_bytes > STAGE_BYTES_LIMIT {
        reasons.push(format!(
            "{:.1} MB (> 50 MB)",
            file_bytes as f64 / 1_048_576.0
        ));
    }
    if mesh_count > STAGE_MESHES_LIMIT {
        reasons.push(format!("{mesh_count} sub-meshes (> {STAGE_MESHES_LIMIT})"));
    }
    if max_tex_dim >= STAGE_TEX_DIM_LIMIT {
        reasons.push(format!("texture {max_tex_dim}px (>= 4K)"));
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
            let (hard_locked, auto_locked, reason) = classify_mesh_lock(m, animated_mesh_flags[i]);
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
        // Target ~215k tris with 0.82 headroom for QEM early-stops / locked LED parts.
        let raw = (215_000.0 / (total_tris as f64)) * 0.82 * 100.0;
        let stepped = ((raw / 5.0).floor() as i32) * 5;
        stepped.clamp(15, 50) as u32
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
        surface_area_m2: (total_area_m2 * 100.0).round() / 100.0,
        footprint_area_m2: (footprint_area_m2 * 100.0).round() / 100.0,
        max_extent_m: (max_extent_m * 1000.0).round() / 1000.0,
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
}

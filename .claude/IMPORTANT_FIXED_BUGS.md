# Important Fixed Bugs — ALPHA Mesh Optimizer

**Last Updated:** 2026-12-31

## Mục đích

Lỗi **quan trọng, khó phát hiện, hoặc dễ tái phát**, kèm quy tắc để không lặp lại. Đặc điểm chung: **không ném exception, không báo lỗi** — chỉ lặng lẽ cho ra kết quả sai hoặc hỏng tương thích.

---

## 🚪 CỬA RA — file này KHÔNG chỉ được phép dài thêm

Một bẫy chỉ cần nằm ở đây **chừng nào chưa có rào chắn bằng code + test khoá hoàn toàn**.

> **Bẫy đã có rào chắn ⇒ chuyển phần kể chuyện xuống `.claude/archive/FIXED_BUGS_guarded.md`, ở lại đúng một dòng `✅` trong Bảng bẫy + tên hàm/test rào chắn.**

| Mức | Nghĩa là gì | Văn xuôi ở đâu |
|---|---|---|
| ✅ | **Mọi** Do-Not-Repeat của bẫy đã bị một hàm cưỡng chế **và có test mang tên `bug_<N>`** | `.claude/archive/` |
| 🔶 | Rào chắn lo được một phần, phần còn lại phụ thuộc quy ước gọi hoặc ngữ cảnh ngoài Rust | ở lại, rút gọn |
| ❌ | Chưa có gì chặn | ở lại, đủ dài |

---

## 🚫 KHÔNG ĐƯỢC GHI VÀO ĐÂY

Một dòng sai ở đây được đọc lại ở mọi session và có thể đóng băng thành lý do để từ chối một cách làm đúng.

| Không ghi | Ghi ở đâu thay thế |
|---|---|
| **Lỗi môi trường** — app chưa mở, cổng bận, timeout tạm thời, sai đường dẫn venv/conda | `SMOKE_TEST_CHECKLIST.md` — ghi cách sửa, không ghi triệu chứng |
| **Khẳng định phủ định về công cụ** — "tool X không chạy được Y", "API Z hỏng" | Không ghi. Giới hạn thật thì ghi điều kiện chính xác + cách thay thế đã chạy được |
| **Lỗi tạm thời tự hết** khi chạy lại trong cùng phiên | Không ghi, trừ khi tìm ra điều kiện tái hiện |
| **Chuỗi thử thất bại viết thành "cách làm khuyến nghị"** | Chỉ ghi cách đã chạy và có bằng chứng kiểm chứng, không kể ngõ cụt |
| **Nhật ký một task; số đo, tên riêng tạm thời** | `PROJECT_SUMMARY.md` |
| **Thứ tài liệu khác đã dạy** — quy ước code, checklist bàn giao | `SMOKE_TEST_CHECKLIST.md` |

**Phép thử một dòng trước khi thêm entry:** bỏ tên dự án, ngày, lời người dùng — câu luật còn cứu được lần sau không? Không ⇒ không thuộc file này.

---

## Bảng bẫy

| # | Bẫy | Rào chắn trong code | Văn xuôi ở đâu |
|---|---|---|---|
| 1 | GLB chứa `EXT_meshopt_compression` bị `gltf` validator từ chối khi re-ingest | 🔶 một phần: `crates/mesh-opt-core/src/ingest/glb_reader.rs::load_gltf_or_glb` | dưới đây |
| 2 | `meshopt` wrap index `65536 -> 0u16` và lỗi `calc_uv_offset_and_scale` ở biên `[0, 1]` | 🔶 một phần: `crates/mesh-opt-core/src/meshopt_facade.rs::convert_indices_checked` | dưới đây |
| 3 | `ufbx` giữ mesh gốc chưa bake transform làm nhân đôi / lệch tam giác và panic khi sparse accessor cắt cụt | 🔶 một phần: `crates/mesh-opt-core/src/ingest/ufbx_reader.rs::bake_geometry_transform` | dưới đây |
| 4 | Mismatched `@tauri-apps/api` `2.13+` với crate `tauri 2.12.x` gây gãy build / IPC | 🔶 một phần: `package.json` | dưới đây |
| 5 | Gọi script `.ps1` in-process trong PowerShell giữ nguyên `$LASTEXITCODE` cũ của lệnh trước | 🔶 một phần: `.agents/skills/build-and-release/scripts/release.ps1` | dưới đây |
| 6 | Khớp token `"led"` thô khóa nhầm phụ kiện kết cấu (`CAB`/`PSU`/`HANDLES`/`RAIL`/`BACK_MAST`) khỏi gộp & giảm lưới khiến số mesh kẹt vượt ngưỡng Web 250 | ✅ `analyze.rs::is_led_display_surface`, `pipeline.rs::optimize_loaded_scene` (`fit_web_budget`), test `distinguishes_led_display_surfaces_from_led_prefixed_hardware` | dưới đây |
| 7 | `fit_web_budget` chạy QEM/sloppy sau `merge` (75 m AABB) + `Kind_Locked` trên phần cứng flat-shaded + `simplifySloppy` / trượt guard cộng dồn xén khung ghế đa thanh thành lưỡi kim và nhận nhầm `planar_panel` trên UV `[0,0]` | ✅ `weld.rs::weld_mesh`, `meshopt_facade.rs::{simplify_with_options_checked,preserves_ref_bounds_and_area,count_structural_components}`, `pipeline.rs::{run_local_qem_convergence_pass,compact_pruned_meshes}`, tests `bug_7_*` + `structural_chair_frame_survives_web_budget_and_prunes_micro_hardware` | dưới đây |
| 8 | Probe HW `64×64` làm trượt `h264_amf` + `h264_mf` thiếu `-hw_encoding 1`/`-quality` chạy CPU MFT Constrained Baseline (bỏ qua `libx264`) và nâng khống bitrate video/audio | ✅ `detect.rs::hw_verify_args_for_profile`, `presets.rs::{append_hw_h264_flags,openh264_target_kbps,build_encode_plan}`, tests `bug_8_*` | dưới đây |
| 9 | `h264_amf -rc cqp -qp_i q -qp_p q` (0 B-frame) làm phình +42% video bitrate thấp & `-qvbr_quality_level` ngược chiều CRF trên driver AMD mới; `-maxrate` thiếu `-bufsize`, thiếu `-g`, 2-pass hỏng LGPL/rò `.log`/`.mbtree` | ✅ `detect.rs::{hw_verify_args_for_profile,classify_amf_qvbr_polarity}`, `presets.rs::{map_amf_qvbr_level,should_auto_route_low_bitrate_to_x264,can_stream_copy_remux,build_encode_plan_for_run}`, `runner.rs::TempFileGuard`, tests `bug_9_*` | dưới đây |
| 10 | Mặc định profile bị chép nhiều nơi giữa lõi Rust, Bridge, CLI, App desktop và Web gây lệch đầu ra trên cùng một file | ✅ `types.rs::{WEB_PROFILE_VERSION,MeshProfile,WebProfileInfo,JobConfig::web_profile}`, `bridge.rs::BridgeMeshOptions::into_job_config`, `src-tauri/src/lib.rs::{get_web_profile,OptimizeRequest::into_job_config}`, `capabilities.meshProfileVersion`, tests `bug_10_*` | dưới đây |
| 11 | Sàn chụp / nền trời ít tam giác trải rộng (`2000 m`) làm `infer_meters_per_unit` suy nhầm hệ cm (`×0.01`), nghiền nát chi tiết thật nhưng vẫn báo `ok` | 🔶 một phần: `analyze.rs::compute_bulk_world_extent_m`, `pipeline.rs::infer_meters_per_unit`, test `phase4_bulk_extent_ignores_giant_floor_and_detects_real_cm_mm` | dưới đây |
| 12 | `glb_reader.rs` bỏ qua `EXT_mesh_gpu_instancing`, từ chối nhầm `KHR_mesh_quantization`/`KHR_materials_*`/`KHR_lights_punctual` và chuẩn hóa lại cả normal `F32` làm lệch bit `Legacy` | 🔶 một phần: `ingest/glb_reader.rs::load_gltf_or_glb`, `glb_writer.rs::encode_glb_with_options`, tests `phase4_ext_mesh_gpu_instancing_roundtrip_and_unknown_required_ext_rejected`, `phase4b_accepts_quantization_normalized_and_unnormalized_plus_material_light_exts` | dưới đây |
| 13 | Đo sai số p95 theo diện tích bị mặt phẳng lớn áp đảo làm lọt viền gãy/răng cưa (`Song_Vong_Phai_Vien_Vang`: `p95=0.0007 mm`, `max=59.1 mm`) và lọt pháp tuyến dải hẹp | ✅ `types.rs::{QUALITY_EDGE_P95_FACTOR,quality_edge_p95_threshold_mm}`, `quality.rs::{extract_feature_edges,sample_feature_edges,eval_edge_direction}`, `world_error.rs::{is_imperceptible_quality,prune_pareto_frontier,greedy_upgrade_in_headroom}`, tests `phase4b_feature_edge_and_strip_normal_catch_thin_pedestal_rim`, `phase4c_edge_p95_limit_is_two_times_surface_threshold`, `phase4b_pareto_frontier_keeps_rim_max_mm_improvement_when_area_p95_is_tiny`, `phase4b_gap_probes_find_intermediate_passing_level_for_flat_open_border_mesh` | dưới đây |
| 14 | `instancing.rs` quét tuyến tính `local_groups` trong cùng bucket gây chậm bậc hai `O(N^2)` khi nhiều mảnh cùng `(V, T, mat)` nhưng méo khác nhau (`N=16k`: `59.9 s`) | ✅ `instancing.rs::deduplicate_baked_subparts` (dual shifted hash `eigvals` + quantiles `d_i/rms`, `r_tol` prefilter, cap `16/bin` & `16 probes`, inner `cancel.check()?`), test `phase4b_dedup_4000_unique_distorted_components_is_linear_and_cancellable` | dưới đây |
| 15 | `optimize_file` chạy GLB có `skins`/`animations`/`morph targets` qua `StageScene` tĩnh làm mất sạch `skins`, `inverseBindMatrices`, `JOINTS_0`/`WEIGHTS_0`, `animations`, `node.extras`, `asset.extras` dù vẫn exit `0` | 🔶 `.glb` đã chặn: `pipeline.rs::optimize_glb_preserving_rig`, `ledstudio.rs::{optimize_glb_preserve_rig,stamp_glb_asset_extras}`, test `rigged_animated_glb_roundtrip_preserves_skins_animations_extras_and_bypasses_merge` (`.gltf`/`.fbx` chưa vá) | dưới đây |

---

## Fixed Bugs

### 2026-11-28 — #1 GLB chứa `EXT_meshopt_compression` bị `gltf` validator từ chối khi re-ingest
- **Symptom:** Mở lại file `.glb` đã nén `EXT_meshopt_compression` báo lỗi validation ngay bước ingest, trong khi LumiStage web vẫn giải mã được.
- **Root Cause:** `gltf` `1.4.1` không hỗ trợ extension `EXT_meshopt_compression` trong validator mặc định (`from_slice`) và cũng thiếu feature `EXT_texture_webp` ở mức crate.
- **Fix:** Dùng `Gltf::from_slice_without_validation` trong `crates/mesh-opt-core/src/ingest/glb_reader.rs::load_gltf_or_glb`, tự kiểm version glTF 2.0 + danh sách extension cấm (`KHR_draco_mesh_compression`, `KHR_texture_basisu`), và đọc `EXT_texture_webp` trực tiếp từ JSON `texture.extensions()`.
- **Do Not Repeat:** Không quay lại gọi `gltf::Gltf::from_slice` có validator mặc định; luôn kiểm bằng test `reingests_already_meshopt_compressed_glb`.
- **Related Files:** `crates/mesh-opt-core/src/ingest/glb_reader.rs`

### 2026-11-28 — #2 `meshopt` wrap index `65536 -> 0u16` và lỗi `calc_uv_offset_and_scale` ở biên `[0, 1]`
- **Symptom:** Mesh có đúng `65,536` đỉnh bị hạ xuống `u16` rồi wrap silent thành index `0` gây tam giác rách nát; UV nằm đúng `[0, 1]` tính offset/scale bị chia biên sai.
- **Root Cause:** Wrapper upstream cho phép `65536` tràn kiểu `u16` âm thầm và giả định vùng UV mở.
- **Fix:** Cô lập toàn bộ lời gọi `meshopt` sau facade kiểm biên (`convert_indices_checked`, `calc_uv_offset_and_scale_checked`, `simplify_with_attributes_checked`, `glb_switches_index_component_type_at_65535_vs_65536_and_decodes_cleanly`).
- **Do Not Repeat:** Mọi module ngoài `crates/mesh-opt-core/src/meshopt_facade.rs` cấm gọi thẳng `meshopt::*` thô; buộc đi qua các hàm `*_checked`.
- **Related Files:** `crates/mesh-opt-core/src/meshopt_facade.rs`, `crates/mesh-opt-core/src/glb_writer.rs`

### 2026-11-28 — #3 `ufbx` giữ mesh gốc chưa bake transform làm nhân đôi / lệch tam giác và panic khi sparse accessor cắt cụt
- **Symptom:** Một số file FBX có nhiều node chia sẻ mesh sau khi bake transform vẫn giữ lại mesh gốc mồ côi trong scene, hoặc file GLB hỏng sparse accessor gây crash ingest.
- **Root Cause:** Khi sinh mesh mới đã bake ma trận node, mảng `meshes` cũ chưa prune các ID mồ côi không còn node nào trỏ tới; sparse reader tin mù header count lớn hơn buffer thực.
- **Fix:** Thêm bước prune orphan unbaked meshes trong `crates/mesh-opt-core/src/ingest/ufbx_reader.rs` (kèm test `prunes_orphan_unbaked_meshes_after_geometry_transform_baking`) và kiểm biên buffer trước khi đọc sparse accessor (`rejects_truncated_sparse_accessor_without_panicking`).
- **Do Not Repeat:** Không tạo/nhân bản mesh theo node mà bỏ quên prune ID gốc; mọi độ dài accessor từ file ngoài phải kiểm với `view.len()`.
- **Related Files:** `crates/mesh-opt-core/src/ingest/ufbx_reader.rs`, `crates/mesh-opt-core/src/ingest/glb_reader.rs`

### 2026-11-28 — #4 Mismatched `@tauri-apps/api` `2.13+` với crate `tauri 2.12.x` gây gãy build / IPC
- **Symptom:** `npx tauri build` cảnh báo lệch version minor giữa JS `@tauri-apps/api` và Rust crate `tauri`.
- **Root Cause:** Cài `@tauri-apps/api` bản caret mới hơn dòng `tauri 2.12.x` trong `Cargo.toml`.
- **Fix:** Khóa `@tauri-apps/api` và `@tauri-apps/cli` về `~2.12.0` trong `package.json` đồng bộ với `tauri` `src-tauri/Cargo.toml`.
- **Do Not Repeat:** Khi nâng minor Tauri, nâng đồng bộ cả Rust `src-tauri/Cargo.toml` và JS `package.json`.
- **Related Files:** `package.json`, `src-tauri/Cargo.toml`

### 2026-11-28 — #5 Gọi script `.ps1` in-process trong PowerShell giữ nguyên `$LASTEXITCODE` cũ của lệnh trước
- **Symptom:** `upload-b2.ps1` đã in `=== Backblaze B2 Upload Complete! ===` nhưng `release.ps1` vẫn báo `[ERROR] Backblaze B2 upload failed!` và thoát mã `1`.
- **Root Cause:** Lời gọi `& $B2Script` chạy cùng process PowerShell không tự reset `$LASTEXITCODE` về `0` nếu không có `exit 0` ở cuối script con, nên caller đọc lại mã lỗi tồn dư từ lệnh native trước đó (như `git` / `gh`).
- **Fix:** Reset `$global:LASTEXITCODE = 0` trước khi gọi `& $BuildScript` và `& $B2Script` trong `release.ps1`, và đặt `exit 0` tường minh ở cuối `build.ps1`, `upload-b2.ps1` và `release.ps1`.
- **Do Not Repeat:** Mọi script `.ps1` được gọi bằng `& $SubScript` rồi kiểm `$LASTEXITCODE` đều phải có `exit 0` ở cuối và reset `$global:LASTEXITCODE = 0` trước khi gọi.
- **Related Files:** `.agents/skills/build-and-release/scripts/release.ps1`, `.agents/skills/build-and-release/scripts/build.ps1`, `.agents/skills/build-and-release/scripts/upload-b2.ps1`

### 2026-12-14 — #6 Khớp token `"led"` thô khóa nhầm phụ kiện kết cấu & pipeline 1 lượt không hội tụ ngân sách Web
- **Symptom:** File sân khấu có cụm phụ kiện mang tiền tố `LED_*` (tủ cabinet, PSU, tay nắm, bracket, thanh rail, cột truss sau) bị kẹt số mesh ở >1,600 và >360k tris dù chạy tối ưu nhiều lần, dẫn đến bị ALPHA LED Studio Web chặn cứng lặp lại.
- **Root Cause:** `is_led_named()` chỉ khớp token `"led"` không loại trừ phụ kiện cơ khí, khiến `merge_static_by_material` từ chối gộp hàng nghìn instance; đồng thời `pipeline.rs` chỉ chạy 1 lượt QEM vòng hở (`LockBorder = true`) và so ngưỡng sai lệch (`1.5M / 50 MB` thay vì `250k / 250 / 30 MB`).
- **Fix:** Tách `analyze.rs::is_led_display_surface` loại trừ token kết cấu trừ khi có dấu hiệu mặt hiển thị (emissive/texture + face/art), thêm vòng lặp hội tụ `fit_web_budget` (QEM → mở biên → `simplify_sloppy_checked` + hạ texture khi >30 MB) và đóng dấu `asset.extras.alphaMeshOptimizer` trong `glb_writer.rs`.
- **Do Not Repeat:** Không dùng `is_led_named()` thô để khóa merge/decimate; mọi kiểm tra ngưỡng Web trong phần mềm phải dùng chung hằng số `WEB_STAGE_*` khớp `IMPORT_HARD_LIMITS.stage` của `led-stage-studio`.
- **Related Files:** `crates/mesh-opt-core/src/{types,analyze,merge,meshopt_facade,glb_writer,pipeline}.rs`, `src/main.ts`

### 2026-12-14 — #7 `fit_web_budget` chạy QEM/sloppy sau `merge` làm xóa sổ vật thể & nhận nhầm `planar_panel` trên UV `[0,0]`
- **Symptom:** File sân khấu nhiều nghìn instance (7,325 node, 11.3M tris) qua `--fit-web` bị mất trắng 75–95% ghế/nệm/cầu thang/truss (AABB drift tới 52 m), bậc khán đài bị xé cạnh 15 m, trong khi chốt/bản lề chiếm 74.6% tam giác còn lại.
- **Root Cause:** (1) `merge_static_by_material` chạy trước Pass 2–4 tạo mesh 40–75 m khiến `target_error` tương đối của `meshopt_simplifyWithAttributes` phình thành 6–13.5 m; (2) chi tiết flat-shaded (`>= 3` wedge cùng đỉnh) bị `Kind_Locked` khi thiếu `SIMPLIFY_PERMISSIVE`; (3) `simplify_sloppy_checked(0.35)` lượng tử hóa sân vận động về lưới `2×2×2`; (4) `analyze.rs` nhận nhầm `planar_panel` trên mesh không có độ trải UV (`[0,0]`) sau khi hạ xuống `<= 64` tris.
- **Fix:** Đảo toàn bộ vòng hội tụ `fit_web_budget` (Pass 1–4) lên từng mesh mẫu ở local space trước `merge`, giới hạn sai số theo mét thực (`capped_relative_error` dùng `collect_mesh_world_scales`), bật `SIMPLIFY_PERMISSIVE` (kèm `build_uv_seam_protect_locks` chỉ cho vật liệu có texture) + chuẩn hóa vị trí wedge trong `weld_mesh`, chặn `simplify_sloppy_checked <= 0.10` chỉ cho prop `<= 10 m` và cấm hoàn toàn trên khung cấu trúc đa thanh (`count_structural_components` `>= 6` thanh, sàn `>= 8` tris/thanh), kiểm bảo toàn AABB + diện tích theo **mesh gốc** (`preserves_ref_bounds_and_area`, chặn trượt cộng dồn), tự loại phần cứng vi mô `< 2 cm` lặp `>= 100` lần khi quá trần Web (`WEB_STAGE_STAMPED_SAFE_TRIS`), và yêu cầu UV có độ trải thật (`> 1e-3`) mới xếp loại `planar_panel`.
- **Do Not Repeat:** Không chạy QEM sai số tương đối hoặc `simplifySloppy` lên mesh đã merge quy mô toàn cảnh hoặc khung đa thanh; luôn đối chiếu guard diện tích/AABB với mesh gốc thay vì pass trước; chỉ dùng `SIMPLIFY_ERROR_ABSOLUTE` hậu merge trên chunk không chứa khung đa thanh; kiểm hồi quy bằng `bug_7_*` và `structural_chair_frame_survives_web_budget_and_prunes_micro_hardware`.
- **Related Files:** `crates/mesh-opt-core/src/{weld,analyze,meshopt_facade,pipeline}.rs`

### 2026-12-17 — #8 `h264_mf` giả GPU HW (software MFT) bỏ qua `libx264` & phình dung lượng video/audio
- **Symptom:** Nén video 720p 12fps đã tối ưu sẵn (88.3 MB, 721 kbps, AAC 96k) trên máy Windows không có GPU NVENC/QSV/AMF lại phình thành 155.5 MB (+76%).
- **Root Cause:** (1) `verify_hw_encoder` probe ở kích thước `64×64` làm GPU thật như AMD `h264_amf` trượt init (`error 5`), trong khi `h264_mf` không truyền `-hw_encoding 1` nên Windows Media Foundation fallback sang CPU software MFT (Constrained Baseline, 0 B-frame) và pass probe → bỏ qua `libx264`; (2) `presets.rs` truyền `-rate_control quality -b:v ...` cho `h264_mf` nhưng thiếu `-quality`; (3) `openh264_target_kbps` không xét FPS/bitrate nguồn và audio policy luôn re-encode AAC 96k lên 128k.
- **Fix:** Dùng khung probe `256×144` và bắt buộc `-hw_encoding 1` ở cả `detect.rs::hw_verify_args` lẫn `presets.rs::append_hw_h264_flags` + map đúng `-quality`; giới hạn bitrate `openh264_target_kbps` theo FPS, độ phân giải (`1080p..360p`) và bitrate gốc; stream-copy AAC khi nguồn `<= audio_kbps` và không nâng bitrate audio cao hơn nguồn.
- **Do Not Repeat:** Không hạ khung probe HW dưới `256×144` và không probe/chạy `h264_mf` mà thiếu `-hw_encoding 1` và `-quality`; luôn bảo vệ bằng các test `bug_8_*`.
- **Related Files:** `crates/mesh-opt-core/src/video/{detect,probe,presets,mod}.rs`, `src/main.ts`

### 2026-12-17 — #9 `h264_amf` CQP 0 B-frame phình +42%, ngược chiều `-qvbr_quality_level` & rò passlog 2-pass
- **Symptom:** Nén lại video 720p 12fps 721 kbps (88.3 MB) ở 720p CRF 24 trên GPU AMD (`h264_amf`) phình lên 125.4 MB (+42%, 1,066 kbps, `has_b_frames=0`). Thử chuyển sang `-rc qvbr -qvbr_quality_level` phát hiện trên FFmpeg 8.1.2 / Adrenalin mới, `qvbr_quality_level` ngược chiều CRF (`18=343 kbps` < `38=929 kbps`), trong khi driver AMD cũ dùng chiều QP-like.
- **Root Cause:** (1) `h264_amf -rc cqp -qp_i 24 -qp_p 24` khóa cứng QP 24 cho mọi P-frame không B-frame; (2) probe 1 frame đen `256×144` không kiểm chứng được cờ nâng cao đa frame (`qvbr`, `-bf 3`, `-b_ref_mode middle`) hay chiều cực tính `qvbr_quality_level`; (3) thiếu `-bufsize` đi kèm `-maxrate` (`libx264` bỏ qua `-maxrate` nếu thiếu `-bufsize`), thiếu `-g` rõ ràng (VideoToolbox 12-frame bloat / `libx264` 250-frame lag); (4) 2-pass nếu không khóa trên `libx264`/`libvpx-vp9` sẽ hỏng trên LGPL `libopenh264` và rò `.log`/`.mbtree` khi hủy.
- **Fix:** Probe HW 2-tier bằng `testsrc2` `640×360` 8 frame + tự kiểm 2 điểm cực tính `qvbr` (`q=18` vs `q=38`, cache 1 lần, mơ hồ thì rớt về `-rc vbr_peak`); luôn ghép cặp `-maxrate` + `-bufsize` (`2x`) và `-g clamp(round(2*fps), 12, 120)`; tự chuyển clip `< 1.5 Mbps` (trần `<= 1080p30`) sang CPU `libx264` + retry CPU 1 lần nếu HW phình; khóa 2-pass (`-f null -`, `0.97` margin, audio `<= 18%`, `TempFileGuard` đa file) riêng cho `libx264`/`libvpx-vp9`; thêm stream-copy remux bypass nghiêm ngặt (`h264 + yuv420p + progressive + rot=0 + aac`).
- **Do Not Repeat:** Không hardcode chiều `-qvbr_quality_level` mà thiếu probe cực tính/fallback `vbr_peak`; không emit `-maxrate` thiếu `-bufsize`; không truyền `-lookahead_level` cho NVENC (RTX 5090 `ENOSYS`); không chạy `-pass 1/-pass 2` cho `libopenh264` hay HW encoder; giữ trọn bộ test `bug_9_*`.
- **Related Files:** `crates/mesh-opt-core/src/video/{detect,probe,presets,runner,mod}.rs`, `src/main.ts`

### 2026-12-26 — #10 Mặc định profile bị chép nhiều nơi giữa lõi Rust, Bridge, CLI, App desktop và Web
- **Symptom:** Cùng một file `.glb` đi qua app desktop, bridge, CLI `--fit-web` và web cho ra kết quả khác hẳn nhau (app tự áp `recommendedRatioPct`/`recommendedTargetError`, tắt `preserveInstances`, đường xuất đơn thiếu `useAutoLocks`), kể cả khi chỉ bật lại `preserveInstances` vẫn lệch (75.866 vs 91.429 tam giác riêng biệt).
- **Root Cause:** Mặc định tối ưu Web bị nhân bản ở 5 chỗ (`JobConfig::default`, `BridgeMeshOptions::default`, CLI flags, `src/main.ts`, `defaultMeshBridgeConfig33`) không có một nguồn sự thật hay phiên bản profile chung; đồng thời `OptimizeRequest` âm thầm mặc định `bool` thiếu thành `false`.
- **Fix:** Tạo `WEB_PROFILE_VERSION` + `JobConfig::web_profile()` + `MeshProfile`/`WebProfileInfo` trong `types.rs`; `BridgeMeshOptions::into_job_config`, CLI `--fit-web` và `OptimizeRequest::into_job_config` đều lấy `web_profile()` làm nền (chỉ ghi đè trường user truyền); thêm `get_web_profile` cho `src/main.ts` (không tự áp gợi ý phân tích, giữ đồng nhất `useAutoLocks` giữa xuất đơn/hàng loạt), trả `capabilities.meshProfileVersion` trên `/api/v1/health` để Web chỉ gửi `kind` + override (fallback an toàn cho app cũ), và ghi `effectiveConfig` + `profileVersion` + `configAdjustments` vào `OptimizationReport`.
- **Do Not Repeat:** Không sao chép literal mặc định profile ở UI/Bridge/CLI/Web; mọi field `Option<T>` trong DTO chỉ override khi `Some(...)`, không dùng `#[serde(default)]` thành `false`; khóa hồi quy bằng `bug_10_*` ở core/CLI/Tauri và test `meshProfileVersion` ở Repo B.
- **Related Files:** `crates/mesh-opt-core/src/{types,bridge,pipeline,ledstudio}.rs`, `crates/mesh-opt-cli/src/main.rs`, `src-tauri/src/lib.rs`, `src/main.ts`, `led-stage-studio/js/modules/v33-local-optimizer-bridge.js`

### 2026-12-26 — #11 Sàn chụp vô hạn (`2000 m`, 12 tris) làm sai suy luận đơn vị cm/mm
- **Symptom:** Một booth 14 m có kèm sàn chụp vô hạn `2000 × 2000 m` (12 tam giác) bị suy là file đơn vị `cm`, nhân `0.01` lên toàn bộ kích thước khi đo sai số -> đơn giản hóa phá nát hoa/chữ (`282k -> 4.6k` tris) trong khi bộ đo `quality.rs` vẫn báo `status = ok`.
- **Root Cause:** `analyze_scene` dùng raw AABB `max_extent_m > 500 m` để gắn `scale_anomaly = "too_large"` và `pipeline.rs::infer_meters_per_unit` suy ra `0.01`/`0.001` từ chính con số đó.
- **Fix:** Thêm `compute_bulk_world_extent_m` lấy phân vị đối xứng `1%–99%` mỗi trục trên mẫu tất định tam giác dựng hình; dùng `bulk_max_extent_m` cho `too_large` và `infer_meters_per_unit`, giữ `max_extent_m` đầy đủ cho `too_small` (tránh báo giả khi phụ kiện dày đặc trên sàn `30 m`). Đồng bộ quy tắc với Web (`02-mapping-spatial.js::computeBulkBoundsForWeight`).
- **Do Not Repeat:** Không dùng raw AABB để suy `too_large` / `meters_per_unit`; không dùng phân vị tam giác để suy `too_small`; kiểm bằng `phase4_bulk_extent_ignores_giant_floor_and_detects_real_cm_mm`.
- **Related Files:** `crates/mesh-opt-core/src/{analyze,pipeline,types}.rs`, `led-stage-studio/js/core/02-mapping-spatial.js`

### 2026-12-26 — #12 `glb_reader.rs` bỏ rơi `EXT_mesh_gpu_instancing` và nuốt `extensionsRequired` lạ
- **Symptom:** Nạp lại file GLB có `EXT_mesh_gpu_instancing` (dù đã khai trong `extensionsRequired`) chỉ còn 1 bản sao mỗi nhóm, làm mất sạch hàng chục nghìn cánh hoa không báo lỗi; các extension bắt buộc chưa hỗ trợ cũng không bị chặn.
- **Root Cause:** `load_gltf_or_glb` dùng `from_slice_without_validation`, chỉ kiểm danh sách cấm (`Draco`, `KTX2`), và không đọc `node.extensions.EXT_mesh_gpu_instancing`.
- **Fix:** Đọc `EXT_mesh_gpu_instancing` (hỗ trợ accessor `EXT_meshopt_compression` và `ROTATION` `I8/I16` normalized) vào `StageNode.gpu_instances`, nhân bản sang child primitive nodes, bảo toàn qua `analyze`/`merge`/`world_error`, xuất lại đầy đủ qua `glb_writer.rs` (khai cả `extensionsUsed` lẫn `extensionsRequired`), và trả lỗi rõ với mọi `extensionsRequired` ngoài allowlist hỗ trợ.
- **Do Not Repeat:** Không mở rộng dùng `from_slice_without_validation` mà thiếu allowlist `extensionsRequired`; chỉ chuẩn hóa normal cho dữ liệu lượng tử hóa (`data_type != F32`) để không phá tính bit-identical của `Legacy`; mọi extension vật liệu/đèn không xuất lại phải ghi `scene.warnings`; mọi trường mới trên `StageNode` có hình học phải được nhân bản/giữ qua `analyze`, `merge`, `world_error` và `glb_writer`.
- **Related Files:** `crates/mesh-opt-core/src/ingest/glb_reader.rs`, `crates/mesh-opt-core/src/{types,analyze,merge,world_error,glb_writer}.rs`

### 2026-12-26 — #13 Đo sai số p95 theo diện tích bỏ lọt viền gãy và pháp tuyến dải hẹp
- **Symptom:** Booth còn dư hơn 112k tam giác riêng nhưng viền các bậc bệ thành răng cưa và vòm xanh/vàng thành đa giác (`Song_Vong_Phai_Vien_Vang_Mesh`: `168 → 24` tris, `p95 = 0.0007 mm`, `max = 59.1 mm`).
- **Root Cause:** Mặt phẳng lớn chiếm `> 95%` mẫu diện tích nên che khuất sai số dọc đường viền và thành đứng hẹp; `is_imperceptible_quality` chỉ xét `p95 <= 0.5 mm` nên dừng nâng quá sớm, và `degraded` bỏ lọt.
- **Fix:** Thêm phép đo hai chiều theo chiều dài **cạnh đặc trưng** (cạnh hở, non-manifold, cạnh gập `> 30°`) kèm mẫu **pháp tuyến dải hẹp** lùi 25% vào trong từng tam giác kề cạnh (`edge_p95_mm`, `edge_normal_p95_deg`, gộp max cạnh vào `max_mm`, loại phần rời `< threshold_mm` ở chiều `orig`); cửa `degraded` dùng hằng `QUALITY_EDGE_P95_FACTOR = 2.0` (`edge_p95_mm > 2× threshold_mm`, đồng bộ chuỗi lý do và `src/main.ts`) để không hút tam giác khỏi hình khối chính; `is_imperceptible_quality` giữ mức chặt (`p95 <= 0.5`, `edge_p95 <= 0.5`, `max <= 2.0`, `normal <= 5°`, `edge_normal <= 5°`, `uv <= 1/1024`); thêm target-ratio gap probes khi `COARSE_EPS_MM` bỏ trống `> 30%` và chia `greedy_upgrade_in_headroom` thành 2 pha (surface `p95` trước, edge/max/normal/UV sau).
- **Do Not Repeat:** Không dừng nâng ngân sách dư hoặc đánh giá `degraded` chỉ bằng phân vị theo diện tích; giữ riêng `p95_mm` trong `find_smallest_common_e` và pha 1 của `greedy_upgrade_in_headroom` để mesh nặng không dồn hết tam giác vào cạnh mà bỏ đói hình khối chính.
- **Related Files:** `crates/mesh-opt-core/src/{quality,world_error,types,pipeline}.rs`, `src/main.ts`

### 2026-12-26 — #14 Quét tuyến tính `local_groups` trong `instancing.rs` chậm bậc hai `O(N^2)`
- **Symptom:** File có `N = 16,000` mảnh cùng `(scope, mat, V, T, attr)` nhưng méo khác nhau chạy mất `59.9 s` (gấp 6.7 lần `cli8`).
- **Root Cause:** So khớp từng mảnh với toàn bộ `local_groups` trước đó không có phân nhóm hình học con hay trần công việc.
- **Fix:** Dùng 2 bảng băm lưới lệch nửa bước trên `[eigvals[0..2], sorted_r_quantiles[0..6]]` (bước `0.005`), prefilter `r_tol`, trần `MAX_PROBES_PER_COMP = 16`, `MAX_PROTOS_PER_BIN = 16` và kiểm `cancel.check()?` mỗi 64 vòng lặp; tuyệt đối không duyệt key `HashMap`.
- **Do Not Repeat:** Không so khớp tuyến tính tất cả prototype trong bucket `(V, T)`; mọi phép băm bất biến phải giữ thứ tự chèn tất định và có trần công việc cứng.
- **Related Files:** `crates/mesh-opt-core/src/instancing.rs`

### 2026-12-31 — #15 Tối ưu GLB có rig/animation qua `StageScene` tĩnh làm mất sạch `skins`, `animations` và `extras`
- **Symptom:** `mesh-opt-cli.exe optimize cubi.glb` (46 joints, 3 clips `Idle`/`Walk`/`Wave`, `asset.extras.ai_source: "Tripo"`) exit `0` nhưng đầu ra mất `skins`, `animations`, `JOINTS_0`/`WEIGHTS_0`, `node.skin`, `node.extras`, và ghi đè `asset.extras` (QA `webgl2videokit` fail `skinPreserved: false, animPreserved: false`).
- **Root Cause:** `StageScene`/`StageMesh`/`StageNode` chỉ giữ cờ boolean `has_animations`/`has_skin_or_morph`/`is_animated`; `optimize_file` luôn tái xuất toàn bộ GLB qua `glb_writer.rs` nên bỏ rơi dữ liệu rig, track animation, morph targets, TRS và `extras`.
- **Fix:** Tách `ledstudio.rs::optimize_glb_preserve_rig` (hỗ trợ cả Universal JPEG/PNG và Meshopt+WebP, bỏ trần `16 MiB` cho GLB độc lập, giữ nguyên JSON/BIN rig/animation/TRS/`extras`) + `stamp_glb_asset_extras` (merge `alphaMeshOptimizer` vào `asset.extras` sẵn có) + `inspect_glb_meshopt_usage`; trong `pipeline.rs::optimize_file`, định tuyến mọi `.glb` có `scene.has_animations` sang `optimize_glb_preserving_rig` (bypass simplification, `mergeStaticByMaterial`, `preserveInstances`, `stripTextures`, và fallback giữ nguyên byte gốc nếu không giảm thêm — không bao giờ rơi lại về writer tĩnh).
- **Do Not Repeat:** Không đưa `.glb` có `skins`/`animations`/`morph targets` qua `optimize_loaded_scene` + `glb_writer.rs`; mọi stamp `asset.extras` trên đường giữ rig phải merge thay vì ghi đè object `extras`; luôn kiểm hồi quy bằng `rigged_animated_glb_roundtrip_preserves_skins_animations_extras_and_bypasses_merge`.
- **Related Files:** `crates/mesh-opt-core/src/{ledstudio,pipeline,ingest/glb_reader}.rs`

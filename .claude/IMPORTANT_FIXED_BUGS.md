# Important Fixed Bugs — ALPHA Mesh Optimizer

**Last Updated:** 2026-11-28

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

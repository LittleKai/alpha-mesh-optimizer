# Instructions for agents — ALPHA Mesh Optimizer

Ứng dụng desktop Windows (Tauri v2 + Rust + TypeScript/Vite) và CLI (`mesh-opt-cli.exe`) tối ưu mô hình sân khấu 3D cỡ lớn (`.glb`, `.gltf`, `.fbx`, `.obj`, `80 MB – 2+ GB`), bảo vệ bề mặt LED UV và xuất `.glb` nén `EXT_meshopt_compression` + `EXT_texture_webp` tương thích LumiStage WebGL2.

File này là **bộ định tuyến dùng chung cho Codex, Antigravity và Claude Code** — nó nói *đọc gì* và *luật nào không được bỏ qua*. Claude Code nạp file này qua `CLAUDE.md`, nên mỗi dòng ở đây trả phí ngữ cảnh ở mọi phiên: **thêm vào đây là lựa chọn cuối cùng.**

Text files are UTF-8 without BOM. In PowerShell read them with `Get-Content -Encoding UTF8`; plain `Get-Content` under `-NoProfile` garbles Vietnamese, and writing that text back corrupts the file.

---

## 🎯 ĐẦU RA LÀ GÌ

Ứng dụng Windows 64-bit standalone và headless batch CLI kèm gói phân phối portable:

- **Bàn giao bắt buộc:** `target/release/alpha-mesh-optimizer.exe` (GUI), `target/release/mesh-opt-cli.exe` (CLI) và gói release `build/release/alpha-mesh-optimizer-windows-v<version>.zip` cùng manifest `version.json` trên Backblaze B2 (prefix `mesh-optimizer-app`).
- **Phạm vi:** chỉ đụng `tools/alpha-mesh-optimizer/` trừ khi task yêu cầu nối hợp đồng với `tools/led-stage-studio` hoặc trang showcase `alpha-studio`. Không tự `git add`, `commit` hay `push` nếu user chưa yêu cầu.

---

## 📖 ĐỌC GÌ — theo việc đang làm

**Luôn luôn, trước mọi việc:** `.claude/PROJECT_SUMMARY.md` (trạng thái dự án — đọc nó, đừng đọc toàn bộ source).

| Task đụng tới | Đọc trước |
|---|---|
| `glb_reader`, `ufbx_reader`, `meshopt_facade`, `glb_writer`, phiên bản Tauri hoặc script PowerShell | `.claude/IMPORTANT_FIXED_BUGS.md` — **BẮT BUỘC**: đọc Bảng bẫy, rồi mục đánh số liên quan |
| Thuật toán hoặc ngưỡng giảm lưới, đo chất lượng, gộp bản sao, đơn vị đo, cấu hình mặc định (`quality`, `world_error`, `instancing`, `weld`, `merge`, `analyze`, `types.rs::JobConfig::web_profile`, `bridge`) | `.claude/DESIGN_DECISIONS.md` mục ADR liên quan + `.claude/IMPORTANT_FIXED_BUGS.md` Bảng bẫy; nghiệm thu theo mục 11–12 của `.claude/SMOKE_TEST_CHECKLIST.md` |
| Build release, cập nhật version, upload B2 CDN `mesh-optimizer-app/` | `.agents/skills/build-and-release/SKILL.md` |
| Nghiệm thu bản build Windows / trước khi phát hành | `.claude/SMOKE_TEST_CHECKLIST.md` |
| Vá nợ kỹ thuật / kiểm tra lỗ hổng đang mở (nếu file tồn tại) | thư mục `.claude/` tệp `OPEN_GAPS.md` |

**KHÔNG đọc:**

- ❌ toàn bộ `crates/` hoặc `src/` chỉ để "hiểu dự án"
- ❌ `crates/mesh-opt-core/vendor/ufbx/` (mã C upstream của ufbx)
- ❌ `target/`, `node_modules/`, `dist/`, `build/`, `.claude/archive/`, `.claude/SETUP_REPORT.md`

---

## 🧪 VERIFY — chưa nhìn thấy thì chưa xong

Bắt buộc trước khi kết thúc task có đụng code Rust, TypeScript/CSS, cấu hình Tauri hoặc script build:

1. **Test & Lint toàn workspace:** `cargo test --workspace` và `cargo clippy --workspace --all-targets -- -D warnings` phải exit `0` trên Windows toolchain (`win-exec`).
2. **Build frontend UI:** `npm run build` (`tsc --noEmit && vite build`) phải exit `0`.
3. **Roundtrip tương thích LumiStage** *(khi sửa pipeline/GLB/meshopt/ingest)*: chạy `node scripts/verify-led-studio-roundtrip.mjs` qua `win-exec` / Node Windows trên `mesh-opt-cli.exe` (cấm để file tạm ở `/tmp/` khi truyền vào `.exe` Windows).
4. **Nghiệm thu artifact khi sửa GUI/CLI/release:** chạy `mesh-opt-cli.exe --help` / `analyze` trên shell sạch, hoặc kiểm tra `.zip` và URL CDN (`version.json` + `.zip` HTTP 200) đối với bản release.
5. **Chỉ sửa docs trong `.claude/` hoặc `AGENTS.md`:** miễn build/test code; kiểm UTF-8 không BOM, link/path thật, không chứa secret và `git status` sạch phạm vi.

---

## ✍️ SAU MỖI TASK — viết lại vào đâu

`.claude/PROJECT_SUMMARY.md` — luật cập nhật nằm ngay đầu file đó.

| Loại tri thức bền | Ghi vào | Viết thế nào |
|---|---|---|
| Lỗi im lặng, dễ tái phát | `.claude/IMPORTANT_FIXED_BUGS.md` | Triệu chứng → nguyên nhân → Do Not Repeat + một dòng trong Bảng bẫy |
| Cơ chế + vì sao của thuật toán, ngưỡng, cấu hình mặc định | `.claude/DESIGN_DECISIONS.md` | Dưới ADR của tính năng đó; quyết định bị thay thì sửa tại chỗ, không để hai ADR nói ngược nhau |
| Bước kiểm tra mới trước khi phát hành | `.claude/SMOKE_TEST_CHECKLIST.md` | Một dòng checkbox |
| Lỗ hổng code/CLI chưa vá xong (khi phát sinh `≥1` mục) | thư mục `.claude/` tệp `OPEN_GAPS.md` | **Fix-Now vs Log-Gap:** rõ+cục bộ hỏng đầu ra/lặp pipeline hoặc sửa rẻ ≤1–2 file có test nhanh (kể cả task nội dung) ⇒ vá+test ngay, **CẤM** workaround tay+ghi gap; chỉ ghi `GAP-NNN` khi nêu **`Lý do chưa vá ngay`** (ngoài quyền/kiến trúc rộng/chưa rõ gốc); đóng bằng code+test mới chuyển archive |
| Hàm dùng chung giữa GUI & CLI | `crates/mesh-opt-core/src/lib.rs` (submodule core) | Không nhân bản logic xử lý giữa `src-tauri/` và `crates/mesh-opt-cli/` |

Khi đã có rào chắn code + test `bug_<N>` khoá hoàn toàn một bẫy, rút văn xuôi xuống `.claude/archive/FIXED_BUGS_guarded.md` và giữ 1 dòng `✅` trong Bảng bẫy.

---

## 🔒 BẢO MẬT

- **Không** ghi API key, B2 key, `GITHUB_TOKEN`, password hoặc connection string thật vào bất kỳ file nào (kể cả comment, test fixture, `.claude/*.md`). Chỉ dùng placeholder `<YOUR_API_KEY>`.
- **Xử lý offline:** `src-tauri/tauri.conf.json` giữ `connect-src 'none'`; GUI/CLI không gửi model 3D, texture hay đường dẫn cục bộ ra mạng. Ngoại lệ duy nhất: `src-tauri/src/updater.rs` GET `version.json` + `.zip` theo prefix B2 ghim sẵn, bắt buộc khớp `sha256` để kiểm toàn vẹn file tải (chưa phải chữ ký số độc lập).
- **Credential phát hành:** script upload B2 chỉ đọc biến môi trường tại runtime hoặc file `.env` ở backend ngoài repo này; cấm đóng gói `.env` vào `dist/`, `src-tauri/` hoặc in giá trị secret ra stdout/log.
- **An toàn file & I/O:** giữ kiểm tra path traversal trên URI glTF ngoài thư mục gốc, cấm ghi đè trực tiếp file đầu vào (`pipeline::pipeline_refuses_in_place_overwrite`) và escape HTML (`esc`) khi render tên mesh/đường dẫn ra DOM.

---

## 🧭 CÁCH LÀM

**1 · Đừng đoán.** Nêu giả định thành chữ. Yêu cầu nhiều cách hiểu thì liệt kê các phương án trước khi sửa.
**2 · Ít nhất mà vẫn đúng.** Không thêm abstraction dùng một lần, không sửa ngoài phạm vi được giao.
**3 · Chỉ đụng thứ cần đụng.** Giữ nguyên cấu trúc crate, entrypoint (`crates/mesh-opt-cli/src/main.rs`, `src-tauri/src/lib.rs`, `scripts/verify-led-studio-roundtrip.mjs`) và tài nguyên icon; file tạm thử nghiệm đặt trong scratchpad hoặc xóa trong khối `finally`. Ngoại lệ **Fix-Now**: bug code/CLI rõ+cục bộ làm hỏng đầu ra hiện tại hoặc sửa rẻ `≤ 1–2` file ⇒ vá+test ngay, cấm workaround tay+ghi `OPEN_GAPS.md`.
**4 · Tiêu chí kiểm chứng rõ ràng.** Dịch yêu cầu thành lệnh đo được (`cargo test`, `clippy`, roundtrip script, curl CDN) và lặp tới khi xanh.
**5 · Contract vận hành:**
- **Môi trường & toolchain:** Windows Rust/Cargo (`MSVC`), Node/npm Windows (`win-exec`) cho `@esbuild/win32-x64` / Tauri build, PowerShell 5.1 (`[System.IO.File]::WriteAllText` UTF-8 no BOM); mọi path truyền vào Windows binary phải là path ổ Windows thật (không dùng `/tmp/...` của WSL).
- **Giới hạn tài nguyên & rollback:** giữ giới hạn bộ nhớ `memory_limit_bytes` (`ufbx`), cap decoder GLB `64 MiB/bufferView` và `256 MiB/GLB`, cùng `CancelToken` + `ActiveJobGuard` giải phóng slot kể cả khi lỗi. Xuất file `.glb` mới thay vì sửa in-place.
- **Tách ranh giới bản build tĩnh và IPC:** bản `.zip` + `version.json` trên B2 là artifact phát hành; Tauri `invoke` / `Channel<ProgressEvent>` là kênh IPC nội bộ GUI–Rust.

---

## 🗂️ BỘ KHUNG

**Công cụ:** Rust (`edition = 2021`, `ufbx` C bridge, `meshopt`, `gltf`, `image`, `webp`, `rayon`), Tauri v2 (`src-tauri/`), Vite + TypeScript vanilla DOM (`src/`).

| Tầng | Ở đâu | Vai trò |
|---|---|---|
| Điều hướng | `AGENTS.md` + `CLAUDE.md` shim | Định tuyến tài liệu, VERIFY & quy tắc cốt lõi |
| Văn bản dùng chung | `.claude/*.md` | `PROJECT_SUMMARY.md`, `DESIGN_DECISIONS.md`, `IMPORTANT_FIXED_BUGS.md`, `SMOKE_TEST_CHECKLIST.md` |
| Lõi dùng chung | `crates/mesh-opt-core/` | Ingest (`ufbx`/`glb`), analyze, `world_error`, `quality`, `instancing`, QEM simplify, WebP texture, GLB writer |
| Ứng dụng & CLI | `src/`, `src-tauri/`, `crates/mesh-opt-cli/` | Giao diện Tauri Desktop và headless batch CLI |

---

## ⚠️ TRƯỜNG HỢP RIÊNG

- **"Review toàn bộ dự án"** → ngoại lệ được đọc toàn bộ `crates/` và `src/` để cập nhật `.claude/PROJECT_SUMMARY.md`.
- **`PROJECT_SUMMARY.md` lệch code** → sửa drift trong cùng task nếu xác nhận được từ code; chỉ hỏi user khi đổi phạm vi/thiết kế.

---

**📌 Tài liệu = nguồn sự thật duy nhất. `alpha-mesh-optimizer.exe` & `mesh-opt-cli.exe` chạy thật = bằng chứng duy nhất.**

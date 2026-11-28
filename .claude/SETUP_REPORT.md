# SETUP REPORT — ALPHA Mesh Optimizer

> Snapshot **một lần** tại thời điểm thiết lập Setup v2 (`2026-11-28`, chuẩn nội dung `2026-11-27`). Không cập nhật về sau, không dùng làm changelog.

## 1. File đã tạo / cập nhật
- `AGENTS.md` — router dùng chung cho Codex, Antigravity và Claude Code (UTF-8 không BOM, có cảnh báo PowerShell UTF-8, `VERIFY`, `SAU MỖI TASK`, `BẢO MẬT`, `KHÔNG đọc`, contract §0.7).
- `CLAUDE.md` — shim 1 dòng `@AGENTS.md`.
- `.claude/PROJECT_SUMMARY.md` — trạng thái hiện tại, giả định đang giữ, kiến trúc luồng dữ liệu & bảng invalidate.
- `.claude/IMPORTANT_FIXED_BUGS.md` — 5 bẫy im lặng mức `🔶` + cửa ra `CỬA RA` + bộ lọc `🚫 KHÔNG ĐƯỢC GHI VÀO ĐÂY`.
- `.claude/SMOKE_TEST_CHECKLIST.md` — checklist nghiệm thu Windows Portable ZIP, CLI và roundtrip LumiStage.
- `.claude/skills` — NTFS Junction trỏ tới `.agents/skills/` (gitignored trong `.gitignore`).

## 2. Loại dự án & Tech Stack
- **Loại:** Desktop App (`Tauri v2` + WebView2) kết hợp Native CLI (`clap`) trên Windows 64-bit.
- **Stack:** Rust workspace (`mesh-opt-core`, `mesh-opt-cli`, `src-tauri`), C bridge (`ufbx`), `meshopt`, `image` + `webp`, TypeScript + Vite (`src/`), PowerShell (`build-and-release`).

## 3. Kiến trúc tóm tắt
- `src/` (Vite/TS) → Tauri `invoke` + `Channel<ProgressEvent>` → `src-tauri/src/lib.rs` (lock `ActiveJobGuard` + `CancelToken`) → `mesh-opt-core::pipeline` (`ingest::{glb_reader,ufbx_reader}` → `analyze` → `weld` → `meshopt_facade` → `texture` → `glb_writer`).
- `crates/mesh-opt-cli/src/main.rs` gọi trực tiếp `mesh-opt-core::pipeline::{analyze_file, optimize_file}` cho batch automation.

## 4. Artifact & Bằng chứng "xong" đã chốt
- **Artifact:** `target/release/alpha-mesh-optimizer.exe`, `target/release/mesh-opt-cli.exe`, `build/release/alpha-mesh-optimizer-windows-v<version>.zip` và `mesh-optimizer-app/version.json` trên B2 CDN.
- **Bằng chứng:** `cargo test --workspace` + `cargo clippy --workspace --all-targets -- -D warnings` + `npm run build` pass, roundtrip `scripts/verify-led-studio-roundtrip.mjs` pass, chạy `mesh-opt-cli.exe` / GUI `.exe` thật và xác nhận HTTP 200 khi release.

## 5. Điểm mạnh & Điểm đáng cải thiện
- **Điểm mạnh:** Lõi Rust tách sạch (`mesh-opt-core`), có test đơn vị phòng thủ các ca biên `meshopt`/`ufbx`/`glb`, có skill `build-and-release` phát hành B2 một lệnh.
- **Cải thiện tiếp:** Khởi tạo git repo + remote GitHub riêng nếu muốn phát hành song song GitHub Releases cùng `build-and-release`, và bổ sung bộ cài NSIS/WiX khi cài `makensis`/`candle`.

## 6. Mục bỏ qua theo §0.5 & Contract §0.7
- **Bỏ qua có lý do (§0.5):**
  - `.claude/CONVENTIONS.md` — quy ước Rust/TS đã do `cargo clippy -- -D warnings` và `tsc --noEmit` cưỡng chế.
  - `.claude/DESIGN_DECISIONS.md` — `PROJECT_SUMMARY.md` còn rất gọn (< 6 KB, chưa cần tách).
  - `.claude/guard_check.py` & `.claude/archive/` — hiện chỉ có 5 bẫy `🔶` (chưa có bẫy `✅` nào chuyển archive, dưới ngưỡng ~8–10 bẫy).
  - `.claude/OPEN_GAPS.md` — chưa có lỗ hổng mở có bằng chứng cần theo dõi riêng.
  - `_kit/KIT.md` — sản phẩm đơn lẻ, logic chung nằm tại `crates/mesh-opt-core/`.
  - `items.json` / `ITEMS.md` / `.claude/settings.json` hooks — chưa có tín hiệu nhiều hạng mục tách rời hay quên cập nhật summary.
- **§0.7 đã đối chiếu:** Windows MSVC Rust + Node Windows (`win-exec`) + PowerShell UTF-8 no-BOM; tách artifact tĩnh (`version.json` / `.zip`) khỏi IPC nội bộ Tauri; giới hạn RAM `ufbx`, decoder `64 MiB`/`256 MiB`, không ghi đè input in-place và không chứa secret trong repo/bundle.
- **Lệnh dựng lại `.claude/skills` trên worktree mới:** `cmd /c mklink /J .claude\skills .agents\skills`.

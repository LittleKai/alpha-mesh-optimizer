# PROJECT SUMMARY — ALPHA Mesh Optimizer

**Last Updated:** 2026-12-14 · **Session:** 10 · **Setup baseline:** 2026-11-27 · **applied:** 2026-11-28 · **mode:** upgrade

> File này phản ánh **trạng thái hiện tại**. Không dùng làm changelog hay bug-fix log — lỗi im lặng ghi vào `.claude/IMPORTANT_FIXED_BUGS.md`; lỗi vặt không ghi đâu cả.

**Chỉ cập nhật file này khi trạng thái đổi:** dòng `Last Updated` + `Session`, bảng Trạng thái (`⏳/🚧/✅`), Giả định, Cấu trúc file, Phụ thuộc hoặc `Known Issues & TODOs` (mục xong hoàn toàn thì xóa khỏi TODO). **Giữ gọn:** ô `Ghi chú` viết ngắn theo *cái gì* + symbol chính; không ghi chi tiết UI hay lịch sử. Ngưỡng giữ gọn: **7,500 bytes** LF — vượt ngưỡng phải dọn trước khi thêm.

---

## 1. Tổng quan

- **Loại:** Desktop App (Tauri v2, Windows x64 + macOS Universal) + Native Headless CLI (`mesh-opt-cli`).
- **Artifact bàn giao:** Windows portable ZIP (`alpha-mesh-optimizer-windows-v<ver>.zip`), macOS Universal `.dmg` + CLI tarball (`alpha-mesh-optimizer-macos-v<ver>.dmg`, `alpha-mesh-optimizer-macos-cli-v<ver>.tar.gz`), và `mesh-optimizer-app/version.json` trên B2 CDN.
- **Bằng chứng "xong":** `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `npm run build` pass + roundtrip `scripts/verify-led-studio-roundtrip.mjs` + kiểm tra artifact `.exe`/`.zip` hoặc HTTP 200 CDN khi release.
- **Tech stack:** Rust (`mesh-opt-core`, `mesh-opt-cli`, Tauri v2), C bridge (`ufbx`), TypeScript + Vite (`src/`), PowerShell (`build-and-release`) · **Package manager:** `cargo` + `npm` · **Phân phối:** Backblaze B2 (`mesh-optimizer-app/`).

## 2. Trạng thái

| Hạng mục | Trạng thái | File liên quan | Ghi chú |
|---|---|---|---|
| Core Ingest (GLB/glTF/FBX/OBJ/.ledstudio) | ✅ | `crates/mesh-opt-core/src/{ingest/*,ledstudio.rs}` | `EXT_meshopt_compression`, `ufbx` streaming + `memory_limit_bytes`, `.ledstudio` (`plain`/`gzip`/`LUMIPAK1`/`LUMIENC1`), reject `.skp`/`.dae` |
| Analyze & LED Protection | ✅ | `crates/mesh-opt-core/src/{analyze,ledstudio}.rs` | `is_led_display_surface` tách mặt LED khỏi phụ kiện `LED_*`, khớp ngưỡng Web `250k/250/30MB/96MiB` |
| Weld, Simplify & Meshopt Encode | ✅ | `crates/mesh-opt-core/src/{weld,merge,meshopt_facade,pipeline,ledstudio}.rs` | Local-space `fit_web_budget` (`Permissive`/bounds guard) + selective merge `--preserve-instances` (`schema: 2`), encode v0/v1 |
| WebP/Universal Textures & GLB/.ledstudio Writer | ✅ | `crates/mesh-opt-core/src/{texture,glb_writer,pipeline,ledstudio}.rs` | `ExportCompatMode` (`auto`/`universal` Pure glTF 2.0 + JPEG/PNG · `meshopt` + WebP), dấu `alphaMeshOptimizer`, cap `64/256 MiB` |
| Offline Video Compression | ✅ | `crates/mesh-opt-core/src/video/*`, `ledstudio.rs`, `scripts/stage-ffmpeg-*` | Bundled LGPL FFmpeg+FFprobe (Win BtbN shared + macOS Universal 7.1.1+OpenH264), H.264/VP9 + `alphaVideoOptimizer/1`, rescale `screens[].crop` |
| CLI & Tauri Desktop UI | ✅ | `crates/mesh-opt-cli/src/main.rs`, `src-tauri/src/lib.rs`, `src/{main,theme}.ts` | VI/EN, theme, AES-256 `.ledstudio`, `--compat`, `--preserve-instances`, `--optimize-{characters,videos}`, `video-*`, `CancelToken` |
| Build & Release B2 + CI | ✅ | `.github/workflows/{ci,release}.yml`, `upload-b2.ps1` | CI Win+macOS; tag `v*.*.*` build Win ZIP + macOS Universal `.dmg`/CLI, GitHub Release & B2 (keep 3) |
| Update Checker & Self-update | ✅ | `src-tauri/src/{updater.rs,update.ps1,lib.rs}` | `check_update` (`powershell`/`curl`); `install_update` tự cập nhật `sha256` (Win) / mở trang tải (macOS) |

## 3. Giả định đang giữ

| Giả định | Giá trị | Suy ra từ đâu |
|---|---|---|
| Giới hạn RAM WebView & ufbx | `memLimitMb = 2048` mặc định | `src/main.ts` & `src-tauri/src/lib.rs` |
| Giới hạn Meshopt WebGL2 Importer | `64 MiB` / bufferView · `256 MiB` / GLB · cảnh báo `> 1.5M` tris | `glb_writer.rs` & LumiStage Web Importer |
| Nén Texture mặc định | `max_tex = 2048px`, `webp_quality = 0.80` | `crates/mesh-opt-cli/src/main.rs` & `src/main.ts` |
| SketchUp `.skp` | Từ chối trực tiếp, yêu cầu export `.glb`/`.fbx` | `analyze.rs::rejects_skp_with_guided_error` |
| Kênh phát hành mặc định | Backblaze B2 `alpha-studio/mesh-optimizer-app/` | `.agents/skills/build-and-release/SKILL.md` |
| Mạng của app | Chỉ updater (Rust) GET prefix B2 ghim sẵn, kiểm toàn vẹn `sha256` (chưa ký số); webview `connect-src 'none'` | `updater.rs::pick_update` |

## 4. Cấu trúc file

```text
Cargo.toml · package.json · vite.config.ts    Workspace Rust, Vite TS UI
crates/mesh-opt-core/src/                     Core Rust: ingest, ledstudio, analyze, weld, simplify, texture, glb_writer, pipeline, video/*
crates/mesh-opt-core/vendor/ufbx/             C ufbx + ufbx_bridge.{h,c}
crates/mesh-opt-cli/src/main.rs               Headless CLI (analyze, optimize)
src-tauri/                                    Tauri v2 shell, commands IPC, icons, capabilities
src/                                          Frontend Vite/TS song ngữ (main.ts, i18n.ts, styles.css)
scripts/verify-led-studio-roundtrip.mjs       Kiểm tra roundtrip CLI <-> LumiStage decoder
.agents/skills/build-and-release/             Skill & scripts PowerShell đóng gói / phát hành B2
.claude/{IMPORTANT_FIXED_BUGS,SMOKE_TEST_CHECKLIST}.md  Bẫy im lặng & checklist kiểm tay
```

## 5. Kiến trúc & luồng dữ liệu

```mermaid
flowchart LR
    UI["src/main.ts UI"] -->|Tauri invoke + Channel| TAURI["src-tauri/src/lib.rs"]
    CLI["mesh-opt-cli.exe"] --> PIPE["pipeline::optimize_file"]
    TAURI --> PIPE
    PIPE --> ING["ingest::{glb_reader,ufbx_reader}"]
    ING --> ANA["analyze + LED lock"]
    ANA --> OPT["weld + meshopt_facade + texture"]
    OPT --> WR["glb_writer -> .glb (EXT_meshopt_compression)"]
```

| Sau khi đổi / ghi ở | Phải invalidate | Cơ chế | Quên thì bị |
|---|---|---|---|
| `Cargo.toml` / `package.json` / `tauri.conf.json` | Phiên bản giữa 3 file & B2 `version.json` | Tự động qua `build.ps1` + `upload-b2.ps1` (`thủ công` nếu sửa tay) | Lệch version giữa GUI, CLI và link tải web |
| `crates/mesh-opt-core/` encoder hoặc GLB layout | Bản giải mã của LumiStage | **Thủ công** chạy `scripts/verify-led-studio-roundtrip.mjs` | LumiStage fail import dù `cargo test` xanh |
| `.agents/skills/` hoặc worktree mới trên Windows | `.claude/skills` junction (gitignored) | **Thủ công** chạy `cmd /c mklink /J .claude\skills .agents\skills` | Claude Code trên worktree mới thiếu skill cục bộ |

## 6. Phụ thuộc & tài nguyên ngoài

- **Crates chính:** `meshopt`, `gltf` (`names, extensions, extras`), `image`, `webp`, `fast_image_resize`, `rayon`, `clap`, `tauri` (`2.x`).
- **JS/Tauri:** `@tauri-apps/api` (`~2.12.0`), `@tauri-apps/plugin-dialog` (`~2.8.0`), `vite`, `typescript`.
- **Release secrets:** `upload-b2.ps1` đọc `B2_*` & `CDN_BASE_URL` từ env hoặc `.env` backend ngoài repo (không lưu giá trị).

## 7. Known Issues & TODOs

### 🔴 Cao
- Chưa có mục mở.

### 🟡 Trung bình
- Chưa có mục mở.

### 🟢 Thấp
- [ ] Bộ cài NSIS/MSI: mới phát hành Portable ZIP trên Windows (chưa cấu hình `makensis`/`candle`).
- [ ] Ký Apple Developer + notarization macOS `.dmg` (hiện ad-hoc `signingIdentity: "-"` + `xattr -cr`).

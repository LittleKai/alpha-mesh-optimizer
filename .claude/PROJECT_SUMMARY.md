# PROJECT SUMMARY — ALPHA Mesh Optimizer

**Last Updated:** 2026-12-16 · **Session:** 13 · **Setup baseline:** 2026-11-27 · **applied:** 2026-11-28 · **mode:** upgrade

> File này phản ánh **trạng thái hiện tại**. Không dùng làm changelog hay bug-fix log — lỗi im lặng ghi vào `.claude/IMPORTANT_FIXED_BUGS.md`; lỗi vặt không ghi đâu cả.

**Chỉ cập nhật file này khi trạng thái đổi:** dòng `Last Updated` + `Session`, bảng Trạng thái (`⏳/🚧/✅`), Giả định, Cấu trúc file, Phụ thuộc hoặc `Known Issues & TODOs` (mục xong hoàn toàn thì xóa khỏi TODO). **Giữ gọn:** ô `Ghi chú` viết ngắn theo *cái gì* + symbol chính; không ghi chi tiết UI hay lịch sử. Ngưỡng giữ gọn: **7,500 bytes** LF — vượt ngưỡng phải dọn trước khi thêm.

---

## 1. Tổng quan

- **Loại:** Desktop App (Tauri v2, Windows x64 + macOS Universal) + Native Headless CLI (`mesh-opt-cli`).
- **Artifact bàn giao:** Windows NSIS Installer (`alpha-mesh-optimizer-setup-v<ver>.exe`, chính) + Windows Portable ZIP (`alpha-mesh-optimizer-windows-v<ver>.zip`, phụ/self-updater), macOS Universal `.dmg` + CLI tarball, và `mesh-optimizer-app/version.json` trên B2 CDN.
- **Bằng chứng "xong":** `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `npm run build` pass + roundtrip `scripts/verify-led-studio-roundtrip.mjs` + kiểm tra artifact `.exe`/`.zip` hoặc HTTP 200 CDN khi release.
- **Tech stack:** Rust (`mesh-opt-core`, `mesh-opt-cli`, Tauri v2), C bridge (`ufbx`), TypeScript + Vite (`src/`), PowerShell (`build-and-release`) · **Package manager:** `cargo` + `npm` · **Phân phối:** Backblaze B2 (`mesh-optimizer-app/`).

## 2. Trạng thái

| Hạng mục | Trạng thái | File liên quan | Ghi chú |
|---|---|---|---|
| Core Ingest (GLB/glTF/FBX/OBJ/.ledstudio) | ✅ | `crates/mesh-opt-core/src/{ingest/*,ledstudio.rs}` | `EXT_meshopt_compression`, `ufbx` + `memory_limit_bytes`, `.ledstudio` (`gzip`/`LUMIPAK1`/`LUMIENC1`), reject `.skp`/`.dae` |
| Analyze & LED Protection | ✅ | `crates/mesh-opt-core/src/{analyze,ledstudio}.rs` | `is_led_display_surface` tách mặt LED khỏi phụ kiện `LED_*`, ngưỡng Web `250k/250/30MB/96MiB` |
| Weld, Simplify & Meshopt Encode | ✅ | `crates/mesh-opt-core/src/{weld,merge,meshopt_facade,pipeline}.rs` | `fit_web_budget` (bounds guard) + merge `--preserve-instances` (`schema: 2`), encode v0/v1 |
| WebP/Universal Textures & GLB/.ledstudio Writer | ✅ | `crates/mesh-opt-core/src/{texture,glb_writer,pipeline,ledstudio}.rs` | `ExportCompatMode` (`universal` glTF 2.0 + JPEG/PNG · `meshopt` + WebP), `alphaMeshOptimizer`, cap `64/256 MiB` |
| Offline Video Compression | ✅ | `crates/mesh-opt-core/src/video/*`, `scripts/stage-ffmpeg-*` | Bundled LGPL FFmpeg+FFprobe (Win + macOS Universal), H.264/VP9 + `alphaVideoOptimizer/1`, rescale `screens[].crop` |
| CLI & Tauri Desktop UI | ✅ | `crates/mesh-opt-cli/src/main.rs`, `src-tauri/src/lib.rs`, `src/{main,theme,tour}.ts` | VI/EN, theme, Web Bridge Default ON, 2-col Empty State + SVG/HW/Recent, Spotlight Tour 4 bước (`?`), `.m2ts`, AES-256 `.ledstudio`, `CancelToken` |
| Local Bridge, Tray & NSIS Installer | ✅ | `crates/mesh-opt-core/src/{bridge,protocol}.rs`, `src-tauri/{lib,updater}.rs`, `src-tauri/nsis/{hooks.nsh,bridge-setup.ps1}` | `127.0.0.1:47821`, System Tray + `--bridge-tray` (`HKCU\...\Run`), `bin/mesh-opt-cli.cmd` (`REG_EXPAND_SZ`), NSIS self-update |
| Build & Release B2 + CI | ✅ | `.github/workflows/{ci,release}.yml`, `upload-b2.ps1` | CI Win+macOS; tag `v*.*.*` ⇒ Win ZIP + macOS `.dmg`/CLI, GitHub Release & B2 (keep 3) |
| Update Checker & Self-update | ✅ | `src-tauri/src/{updater.rs,update.ps1}` | `check_update`; `install_update` tự cập nhật `sha256` (Win) / mở trang tải (macOS) |

## 3. Giả định đang giữ

| Giả định | Giá trị | Suy ra từ đâu |
|---|---|---|
| Giới hạn RAM WebView & ufbx | `memLimitMb = 2048` mặc định | `src/main.ts`, `src-tauri/src/lib.rs` |
| Giới hạn Meshopt WebGL2 Importer | `64 MiB` / bufferView · `256 MiB` / GLB · cảnh báo `> 1.5M` tris | `glb_writer.rs` & LumiStage Importer |
| Nén Texture mặc định | `max_tex = 2048px`, `webp_quality = 0.80` | `crates/mesh-opt-cli/src/main.rs` & `src/main.ts` |
| SketchUp `.skp` | Từ chối, yêu cầu export `.glb`/`.fbx` | `analyze.rs::rejects_skp_with_guided_error` |
| Kênh phát hành mặc định | Backblaze B2 `alpha-studio/mesh-optimizer-app/` | `.agents/skills/build-and-release/SKILL.md` |
| Mạng của app | Updater GET B2 ghim sẵn (`sha256`); Bridge chỉ `127.0.0.1` (`Host`+`Origin` allowlist, DTO cấm `ffmpegDir`); webview `connect-src 'none'` | `updater.rs`, `bridge.rs::handle_request` |

## 4. Cấu trúc file

```text
Cargo.toml · package.json · vite.config.ts    Workspace Rust, Vite TS UI
crates/mesh-opt-core/src/                     Core Rust: ingest, ledstudio, analyze, weld, simplify, texture, glb_writer, pipeline, video/*, bridge, protocol
crates/mesh-opt-core/vendor/ufbx/             C ufbx + ufbx_bridge.{h,c}
crates/mesh-opt-cli/src/main.rs               Headless CLI (analyze, optimize, video-*, serve)
src-tauri/                                    Tauri v2 shell, commands IPC, icons, capabilities
src/                                          Frontend Vite/TS song ngữ (main.ts, tour.ts, theme.ts, i18n.ts, styles.css)
scripts/verify-led-studio-roundtrip.mjs       Roundtrip CLI <-> LumiStage decoder
.agents/skills/build-and-release/             Skill & scripts đóng gói / phát hành B2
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
| `Cargo.toml` / `package.json` / `tauri.conf.json` | Phiên bản giữa 3 file & B2 `version.json` | Tự động qua `build.ps1` + `upload-b2.ps1` | Lệch version GUI/CLI/link tải |
| `crates/mesh-opt-core/` encoder hoặc GLB layout | Bản giải mã của LumiStage | **Thủ công** chạy `scripts/verify-led-studio-roundtrip.mjs` | LumiStage fail import dù `cargo test` xanh |
| `.agents/skills/` hoặc worktree mới trên Windows | `.claude/skills` junction (gitignored) | **Thủ công** `cmd /c mklink /J .claude\skills .agents\skills` | Worktree mới thiếu skill cục bộ |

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
- [ ] Ký Apple Developer + notarization macOS `.dmg` (hiện ad-hoc `signingIdentity: "-"` + `xattr -cr`).

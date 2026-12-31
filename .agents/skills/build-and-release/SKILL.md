---
name: build-and-release
description: Use when building, packaging, or releasing ALPHA Mesh Optimizer (Tauri v2 + Rust desktop & CLI) for Windows, updating version metadata, publishing release binaries to Backblaze B2 (`mesh-optimizer-app/`), and optionally creating a GitHub Release when an origin remote is configured.
---

# Build & Release Skill — ALPHA Mesh Optimizer

Build, verify, package, and publish **ALPHA Mesh Optimizer** (`tools/alpha-mesh-optimizer`) for Windows (`alpha-mesh-optimizer.exe` GUI + `mesh-opt-cli.exe` batch CLI) locally, or for **Windows x64 + macOS Universal** via GitHub Actions.

## Build Targets

| Target | Output Artifact | Channel |
|---|---|---|
| `windows,installer` *(default)* | `build/release/alpha-mesh-optimizer-setup-v<version>.exe` (per-user NSIS Installer: GUI + CLI + `bin/mesh-opt-cli.cmd` on User `PATH` (`REG_EXPAND_SZ`) + `alpha-mesh-opt://serve` + `HKCU\...\Run` `--bridge-tray` + LGPL `binaries/ffmpeg.exe` & `ffprobe.exe`) **AND** `build/release/alpha-mesh-optimizer-windows-v<version>.zip` (Portable fallback + self-update payload for existing portable installs) | Backblaze B2 (`mesh-optimizer-app/releases/`) + GitHub Release |
| `windows` | Portable ZIP only (`build/release/alpha-mesh-optimizer-windows-v<version>.zip`) | Local portable packaging |
| `macos` *(GitHub Actions `macos-latest`)* | `alpha-mesh-optimizer-macos-v<version>.dmg` + `alpha-mesh-optimizer-macos-cli-v<version>.tar.gz` (Universal `arm64` + `x86_64`, with bundled Universal LGPL `ffmpeg` & `ffprobe`) | Backblaze B2 (`mesh-optimizer-app/releases/`) + GitHub Release |
| `cli` | Release check + `target/release/mesh-opt-cli.exe` verification only | Local target verification |

## Credentials & Environment

- **Backblaze B2:** Loaded automatically by `scripts/upload-b2.ps1` from environment variables or fallback `..\..\alpha-studio-backend\.env` (`B2_ACCESS_KEY_ID`, `B2_SECRET_ACCESS_KEY`, `B2_BUCKET_NAME`, `CDN_BASE_URL`).
  - Default bucket: `alpha-studio`
  - Default CDN base: `https://download.giaiphapsangtao.com/file/alpha-studio`
- **Security rules:** NEVER commit `.env`, print/log B2 keys or `GITHUB_TOKEN`, or bundle credentials inside `src-tauri/` or frontend `dist/`.

## Release Notes (Single Source of Truth)

- Ghi nội dung cập nhật song ngữ **VI / EN** (góc nhìn người dùng, không nhắc tên file/hàm nội bộ) trong `CHANGELOG.md` theo header `## [X.Y.Z] - YYYY-MM-DD` với 2 mục `### 🇻🇳 Tiếng Việt` và `### 🇬🇧 English`.
- `/pre-commit-review` (`review_scope.py bump-version`) tự phát hiện `CHANGELOG.md` và nhắc bổ sung mục cho bản mới mỗi khi tăng version.
- Cả `release.ps1` (phát hành cục bộ), `.github/workflows/release.yml` (GitHub Release + B2 `version.json`), và hộp thoại cập nhật / sau cập nhật trong app (`src/main.ts`) đều tự động trích đúng mục `## [X.Y.Z]` từ `CHANGELOG.md` và lọc hiển thị theo ngôn ngữ `VI`/`EN` đang chọn.

## Pre-build Verification Gate

Before packaging (unless `-SkipChecks` is explicitly passed on `build.ps1`):
1. `cargo test --workspace` passes (`0` failures)
2. `cargo clippy --workspace --all-targets -- -D warnings` passes (`0` warnings)
3. `npm run build` (`tsc --noEmit && vite build`) succeeds

## Quick Start Commands

### 1. Build Release Binary + NSIS Installer + Portable ZIP

```powershell
powershell -NoProfile -ExecutionPolicy Bypass `
  -File ".\.agents\skills\build-and-release\scripts\build.ps1" `
  -Version "1.7.0"
```

Options:
- `-Targets "windows,installer"` (default: NSIS `.exe` + Portable `.zip`), `"windows"` (ZIP only), or `"cli"`
- `-SkipVersionUpdate` — keep current versions in `Cargo.toml`, `package.json`, `src-tauri/tauri.conf.json`
- `-SkipChecks` — skip `cargo test`, `cargo clippy`, and `npm run build` (not recommended for releases)

### 2. Full Release (Build -> Optional GitHub Release -> Upload Backblaze B2)

```powershell
powershell -NoProfile -ExecutionPolicy Bypass `
  -File ".\.agents\skills\build-and-release\scripts\release.ps1" `
  -Version "1.0.0" `
  -Notes "## ALPHA Mesh Optimizer v1.0.0`n- Native Rust + ufbx + meshoptimizer desktop engine"
```

Useful flags:
- `-SkipBuild` — publish existing `build/release/` artifacts without rebuilding
- `-SkipChecks` — forward `-SkipChecks` to `build.ps1`
- `-SkipGitHub` — skip GitHub Release step (auto-skipped cleanly if no GitHub `origin` remote is configured)
- `-SkipB2` — skip uploading to Backblaze B2
- `-Draft` / `-Prerelease` — mark GitHub Release accordingly (skips B2 overwrite of stable `version.json`)

### 3. Re-upload Only to Backblaze B2

```powershell
powershell -NoProfile -ExecutionPolicy Bypass `
  -File ".\.agents\skills\build-and-release\scripts\upload-b2.ps1" `
  -Version "1.0.0" `
  -ReleaseNotes "Hotfix release" `
  -KeepVersions 3
```

## Automated Multi-OS Release (GitHub Actions: Windows + macOS Universal)

- Workflows: `.github/workflows/ci.yml` (`push` / PR on `windows-latest` + `macos-latest`) and `.github/workflows/release.yml` (tag `v*.*.*` or `workflow_dispatch`).
- Required repository secrets on `LittleKai/alpha-mesh-optimizer`: `B2_ACCESS_KEY_ID`, `B2_SECRET_ACCESS_KEY`.
- **Flow:**
  1. Bump `Cargo.toml`, `Cargo.lock`, `package.json`, and `src-tauri/tauri.conf.json` to `X.Y.Z` (e.g. run `build.ps1 -Version "X.Y.Z" -Targets "cli"` or update manifests + `cargo check`), commit, and push `main`.
  2. Create and push tag `vX.Y.Z` (`git tag vX.Y.Z && git push origin vX.Y.Z`).
  3. `release.yml` verifies manifest version parity -> builds Windows x64 NSIS Installer `.exe` & Portable `.zip` + macOS Universal `.dmg` & CLI `.tar.gz` -> publishes GitHub Release -> runs `upload-b2.ps1` on `windows-latest` (skipped automatically for prerelease tags containing `-` or `skip_b2=true`).
- **macOS Gatekeeper note:** Builds without Apple Developer ID use ad-hoc signing (`signingIdentity: "-"`). macOS users run `xattr -cr "/Applications/ALPHA Mesh Optimizer.app"` once in Terminal if Gatekeeper warns.

## Storage & Retention on Backblaze B2

- Remote manifest key on B2: `mesh-optimizer-app/version.json` (`https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/version.json`, UTF-8 without BOM, `assets` array with `browser_download_url` + `size` + `sha256`). `browser_download_url` MUST start with `updater.rs::RELEASE_PREFIX` (`https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/releases/`) and include a valid `sha256`, or installed clients will reject the update; always publish via `upload-b2.ps1` without overriding `CDN_BASE_URL`.
- Binaries: `mesh-optimizer-app/releases/alpha-mesh-optimizer-setup-v<version>.exe` (primary NSIS Installer) + `mesh-optimizer-app/releases/alpha-mesh-optimizer-windows-v<version>.zip` (Portable & legacy self-updater) + macOS `.dmg` & CLI `.tar.gz`
- NSIS Hooks (`src-tauri/nsis/hooks.nsh` + `bridge-setup.ps1`): `PREINSTALL` stops only `$INSTDIR`-scoped processes; `POSTINSTALL` writes `bin/mesh-opt-cli.cmd`, preserves `REG_EXPAND_SZ` when appending `$INSTDIR\bin` to `HKCU\Environment\Path`, registers `HKCU\Software\Classes\alpha-mesh-opt`, and registers `HKCU\...\Run\AlphaMeshOptimizer --bridge-tray`; `POSTUNINSTALL` cleans owned entries safely only after uninstall succeeds.
- Retention: `upload-b2.ps1` keeps the **`KeepVersions` (default `3`)** newest semantic versions in `mesh-optimizer-app/releases/` and deletes older ones.
- Backend B2 orphan cleanup (`alpha-studio-backend/server/routes/admin.js` `APP_RELEASE_PREFIXES`) allowlists `mesh-optimizer-app/` so release files are protected.

## Post-Release Verification

```bash
curl -s "https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/version.json?t=$(date +%s)"
curl -sI "https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/releases/alpha-mesh-optimizer-setup-v1.7.0.exe"
curl -sI "https://download.giaiphapsangtao.com/file/alpha-studio/mesh-optimizer-app/releases/alpha-mesh-optimizer-windows-v1.7.0.zip"
```

Confirm all return `HTTP/2 200` and `version.json` reports the released version, matching `size`, and valid 64-hex `sha256`.

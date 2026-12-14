# Third-Party Notices — ALPHA Mesh Optimizer

This desktop application incorporates open-source components under permissive licenses.

1. **meshoptimizer** (`zeux/meshoptimizer`)
   - Commit / Version: `2111560a8f647c51d0707b5e677019753e6ea080` (via `meshopt` crate `0.7.0`)
   - License: MIT
   - Copyright (C) 2016-2026 Arseny Kapoulkine

2. **meshopt-rs** (`gwihlidal/meshopt-rs`)
   - Version: `0.7.0`
   - License: MIT OR Apache-2.0

3. **ufbx** (`ufbx/ufbx`)
   - Pinned Commit: `5955c5c0b042ac2dc6f32955ab206aaec0620cfc` (`2026-10-02`)
   - License: MIT OR Unlicense (`crates/mesh-opt-core/vendor/ufbx/LICENSE`)
   - SHA-256 (`ufbx.h`): `f787be529af577efc04f3e3e735844a08556718dbb613d1211c2b313d72895dc`
   - SHA-256 (`ufbx.c`): `4a956c26a708e40d82ecb0aeaee54da709d5ba7c144c9642174970059bda7e1d`
   - SHA-256 (`LICENSE`): `0dd48ebadf52273c736256325c8f078c03c8bb4facee22a4122de0ad3f615391`

4. **gltf / gltf-json** (`gltf-rs/gltf`)
   - Version: `1.4.1`
   - License: MIT OR Apache-2.0

5. **image** (`image-rs/image`)
   - Version: `0.25.x`
   - License: MIT OR Apache-2.0

6. **fast_image_resize** (`Cykooz/fast_image_resize`)
   - Version: `5.x` / `6.x`
   - License: MIT OR Apache-2.0

7. **webp** (`jaredforth/webp`) & **libwebp-sys**
   - Version: `webp 0.3.x`, `libwebp-sys 0.9.x`
   - License: `webp` MIT OR Apache-2.0; `libwebp` BSD-3-Clause

8. **rayon**, **serde**, **serde_json**, **thiserror**, **clap**, **cc**, **tauri**, **tauri-plugin-dialog**
   - License: MIT OR Apache-2.0

9. **Video Compression Architecture References** (clean-room internal Rust module in `crates/mesh-opt-core/src/video/`)
   - Inspired by `SamRonin/dropshrink` (`f750046cf70313ea6c5a1ae607185ef2ea25426d`, MIT) and `nathanbabcock/ffmpeg-sidecar` (`2fe66b3ce8da4ab75d00e241b10ee6f3fb3fee9f`, MIT).

10. **FFmpeg / FFprobe Sidecar (Bundled LGPL Build)**
    - Distributed inside `binaries/` (Windows portable ZIP, macOS CLI tarball) and `Contents/Resources/binaries/` (macOS `.app` bundle).
    - Built strictly under **LGPL v2.1+** (`--disable-gpl`, `--disable-nonfree`, without `libx264`/`libx265`) and invoked strictly as standalone external processes.
    - **Windows x64:** BtbN/FFmpeg-Builds `autobuild-2026-11-30-12-45` (`ffmpeg-n8.1.3-1018-g945159fc5b-win64-lgpl-shared-8.1.zip`, SHA-256 `ee25bbe9f737686b2184ff119cada3f3db3371e73d9a5839c63feaee84537d4e`).
    - **macOS Universal (`arm64` + `x86_64`):** Official FFmpeg `7.1.1` (`ffmpeg-7.1.1.tar.xz`, SHA-256 `733984395e0dbbe5c046abda2dc49a5544e7e0e1e2366bba849222ae9e3a03b1`, LGPL v2.1+) + Cisco OpenH264 `2.6.0` (`v2.6.0.tar.gz`, SHA-256 `558544ad358283a7ab2930d69a9ceddf913f4a51ee9bf1bfb9e377322af81a69`, BSD-2-Clause) + Apple VideoToolbox/AudioToolbox.
    - System-installed FFmpeg (if present on the user's `PATH`) is preferred automatically at runtime; otherwise the bundled LGPL sidecar works out of the box with zero manual installation.
    - FFmpeg is a trademark of Fabrice Bellard (<https://ffmpeg.org/>).

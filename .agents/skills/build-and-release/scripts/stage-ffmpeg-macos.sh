#!/usr/bin/env bash
# Builds and stages Universal macOS (arm64 + x86_64) LGPL FFmpeg + FFprobe
# with Apple VideoToolbox HW H.264 + Cisco OpenH264 CPU H.264 + native AAC,
# linked strictly against macOS system libraries (zero Homebrew dylibs).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
BIN_DIR="$PROJECT_ROOT/binaries"
WORK_DIR="$PROJECT_ROOT/build/ffmpeg-macos-build"

FFMPEG_VER="7.1.1"
FFMPEG_TARBALL="ffmpeg-${FFMPEG_VER}.tar.xz"
FFMPEG_URL="https://ffmpeg.org/releases/${FFMPEG_TARBALL}"
FFMPEG_SHA256="733984395e0dbbe5c046abda2dc49a5544e7e0e1e2366bba849222ae9e3a03b1"

OPENH264_VER="2.6.0"
OPENH264_TARBALL="openh264-v${OPENH264_VER}.tar.gz"
OPENH264_URL="https://github.com/cisco/openh264/archive/refs/tags/v${OPENH264_VER}.tar.gz"
OPENH264_SHA256="558544ad358283a7ab2930d69a9ceddf913f4a51ee9bf1bfb9e377322af81a69"

MARKER="$BIN_DIR/.ffmpeg-macos-staged"
EXPECTED_KEY="ffmpeg-${FFMPEG_VER}-${FFMPEG_SHA256:0:12}-openh264-${OPENH264_VER}-${OPENH264_SHA256:0:12}"

verify_staged() {
  local ff="$BIN_DIR/ffmpeg"
  local fp="$BIN_DIR/ffprobe"
  [ -x "$ff" ] && [ -x "$fp" ] || return 1
  lipo "$ff" -verify_arch arm64 x86_64
  lipo "$fp" -verify_arch arm64 x86_64

  # Ensure zero non-system dylibs on BOTH slices (no /opt/homebrew or /usr/local dependencies).
  for bin in "$ff" "$fp"; do
    for slice in arm64 x86_64; do
      local bad_deps
      bad_deps="$(otool -arch "$slice" -L "$bin" | tail -n +2 | awk '{print $1}' | grep -vE '^(/usr/lib/|/System/Library/Frameworks/)' || true)"
      if [ -n "$bad_deps" ]; then
        echo "[ERROR] Non-system dylib dependency in $bin ($slice):" >&2
        echo "$bad_deps" >&2
        return 1
      fi
    done
  done

  local conf
  conf="$("$ff" -hide_banner -buildconf 2>&1)"
  if echo "$conf" | grep -qiE -- '--enable-gpl\b|--enable-nonfree\b'; then
    echo "[ERROR] Refusing GPL/nonfree FFmpeg build" >&2
    return 1
  fi

  local encs
  encs="$("$ff" -hide_banner -encoders 2>&1)"
  echo "$encs" | grep -q "h264_videotoolbox" || { echo "[ERROR] Missing h264_videotoolbox" >&2; return 1; }
  echo "$encs" | grep -q "libopenh264" || { echo "[ERROR] Missing libopenh264" >&2; return 1; }
  echo "$encs" | grep -q " aac " || { echo "[ERROR] Missing native aac encoder" >&2; return 1; }

  "$fp" -hide_banner -version >/dev/null
  return 0
}

if [ -f "$MARKER" ] && [ "$(cat "$MARKER")" = "$EXPECTED_KEY" ] && verify_staged; then
  echo "[OK] Bundled macOS Universal LGPL FFmpeg already staged and verified ($EXPECTED_KEY)"
  exit 0
fi

export MACOSX_DEPLOYMENT_TARGET="11.0"
CPU_COUNT="$(sysctl -n hw.ncpu 2>/dev/null || echo 4)"

mkdir -p "$WORK_DIR/src" "$BIN_DIR"

fetch_and_verify() {
  local url="$1"
  local dest="$2"
  local expected="$3"
  if [ -f "$dest" ]; then
    local cur
    cur="$(shasum -a 256 "$dest" | awk '{print $1}')"
    if [ "$cur" = "$expected" ]; then
      return 0
    fi
    rm -f "$dest"
  fi
  echo "[INFO] Downloading $(basename "$dest")..."
  curl -fsSL --retry 3 --retry-delay 3 "$url" -o "$dest"
  local actual
  actual="$(shasum -a 256 "$dest" | awk '{print $1}')"
  if [ "$actual" != "$expected" ]; then
    rm -f "$dest"
    echo "[ERROR] SHA-256 mismatch for $(basename "$dest"): expected=$expected actual=$actual" >&2
    exit 1
  fi
}

fetch_and_verify "$FFMPEG_URL" "$WORK_DIR/src/$FFMPEG_TARBALL" "$FFMPEG_SHA256"
fetch_and_verify "$OPENH264_URL" "$WORK_DIR/src/$OPENH264_TARBALL" "$OPENH264_SHA256"

build_arch() {
  local arch="$1"
  local arch_root="$WORK_DIR/$arch"
  local prefix="$arch_root/prefix"
  rm -rf "$arch_root"
  mkdir -p "$arch_root" "$prefix"

  echo "[INFO] === Building OpenH264 ${OPENH264_VER} (${arch}) ==="
  tar -xzf "$WORK_DIR/src/$OPENH264_TARBALL" -C "$arch_root"
  (
    cd "$arch_root/openh264-${OPENH264_VER}"
    make -j"$CPU_COUNT" \
      OS=darwin \
      ARCH="$arch" \
      PREFIX="$prefix" \
      install-static
  )

  echo "[INFO] === Building FFmpeg ${FFMPEG_VER} LGPL (${arch}) ==="
  tar -xJf "$WORK_DIR/src/$FFMPEG_TARBALL" -C "$arch_root"
  local cross_flags=()
  if [ "$arch" != "$(uname -m)" ]; then
    cross_flags+=(--enable-cross-compile)
  fi
  (
    cd "$arch_root/ffmpeg-${FFMPEG_VER}"
    PKG_CONFIG_PATH="$prefix/lib/pkgconfig" \
    ./configure \
      --prefix="$prefix" \
      --arch="$arch" \
      --target-os=darwin \
      ${cross_flags[@]+"${cross_flags[@]}"} \
      --cc="clang -arch ${arch}" \
      --cxx="clang++ -arch ${arch}" \
      --extra-cflags="-arch ${arch} -mmacosx-version-min=11.0" \
      --extra-ldflags="-arch ${arch} -mmacosx-version-min=11.0 -lc++" \
      --pkg-config-flags="--static" \
      --disable-gpl \
      --disable-nonfree \
      --disable-doc \
      --disable-ffplay \
      --disable-debug \
      --disable-autodetect \
      --enable-static \
      --disable-shared \
      --enable-pic \
      --enable-videotoolbox \
      --enable-audiotoolbox \
      --enable-libopenh264 \
      --enable-zlib \
      --enable-bzlib \
      --enable-iconv
    make -j"$CPU_COUNT" ffmpeg ffprobe
  )
}

build_arch arm64
build_arch x86_64

echo "[INFO] Creating Universal Mach-O binaries with lipo..."
lipo -create \
  "$WORK_DIR/arm64/ffmpeg-${FFMPEG_VER}/ffmpeg" \
  "$WORK_DIR/x86_64/ffmpeg-${FFMPEG_VER}/ffmpeg" \
  -output "$BIN_DIR/ffmpeg"
lipo -create \
  "$WORK_DIR/arm64/ffmpeg-${FFMPEG_VER}/ffprobe" \
  "$WORK_DIR/x86_64/ffmpeg-${FFMPEG_VER}/ffprobe" \
  -output "$BIN_DIR/ffprobe"

chmod +x "$BIN_DIR/ffmpeg" "$BIN_DIR/ffprobe"
strip -x "$BIN_DIR/ffmpeg" "$BIN_DIR/ffprobe" || true

{
  echo "=== FFmpeg ${FFMPEG_VER} (LGPL v2.1+) ==="
  cat "$WORK_DIR/arm64/ffmpeg-${FFMPEG_VER}/COPYING.LGPLv2.1"
  echo ""
  echo "=== Cisco OpenH264 ${OPENH264_VER} (BSD-2-Clause) ==="
  cat "$WORK_DIR/arm64/openh264-${OPENH264_VER}/LICENSE"
} > "$BIN_DIR/LICENSE.txt"

verify_staged
printf "%s\n" "$EXPECTED_KEY" > "$MARKER"
rm -rf "$WORK_DIR"

ls -lh "$BIN_DIR/ffmpeg" "$BIN_DIR/ffprobe" "$BIN_DIR/LICENSE.txt"
echo "[OK] Staged macOS Universal LGPL FFmpeg + FFprobe -> $BIN_DIR"

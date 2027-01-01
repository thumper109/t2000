#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build a portable Linux AppImage for T2000.
#
# Usage:
#   ./scripts/build-appimage.sh [--skip-build]
#
# Environment variables:
#   APPIMAGETOOL   Path to an existing appimagetool binary/AppImage (optional)
#   T2000_BIN      Path to prebuilt t2000 release binary (default: target/release/t2000)

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

SKIP_BUILD=0
for arg in "$@"; do
  case "$arg" in
    --skip-build) SKIP_BUILD=1 ;;
    -h|--help)
      echo "Usage: $0 [--skip-build]"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 1
      ;;
  esac
done

ARCH="$(uname -m)"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
if [[ -z "$VERSION" ]]; then
  echo "Error: could not read version from Cargo.toml" >&2
  exit 1
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "==> Building t2000 v${VERSION} (release)..."
  cargo build --release
fi

BIN_PATH="${T2000_BIN:-target/release/t2000}"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Error: binary not found or not executable: $BIN_PATH" >&2
  exit 1
fi

APPDIR="$ROOT_DIR/target/AppDir"
DIST_DIR="$ROOT_DIR/dist"
TOOL_DIR="$ROOT_DIR/target/appimage-tools"
OUT_NAME="T2000-${VERSION}-${ARCH}.AppImage"
OUT_PATH="${DIST_DIR}/${OUT_NAME}"

rm -rf "$APPDIR"
mkdir -p \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/icons/hicolor/512x512/apps" \
  "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
  "$APPDIR/usr/share/metainfo" \
  "$DIST_DIR"

install -m 0755 "$BIN_PATH" "$APPDIR/usr/bin/t2000"
install -m 0644 assets/org.t2000.t2000.desktop "$APPDIR/org.t2000.t2000.desktop"
install -m 0644 assets/org.t2000.t2000.desktop "$APPDIR/usr/share/applications/org.t2000.t2000.desktop"
install -m 0644 assets/t2000-icon.png "$APPDIR/org.t2000.t2000.png"
install -m 0644 assets/t2000-icon.png "$APPDIR/usr/share/icons/hicolor/512x512/apps/org.t2000.t2000.png"
install -m 0644 assets/t2000-icon-256.png "$APPDIR/usr/share/icons/hicolor/256x256/apps/org.t2000.t2000.png"
install -m 0644 assets/org.t2000.t2000.appdata.xml "$APPDIR/usr/share/metainfo/org.t2000.t2000.appdata.xml"
ln -sf org.t2000.t2000.png "$APPDIR/.DirIcon"

cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(dirname "$(readlink -f "$0")")"
exec "${HERE}/usr/bin/t2000" "$@"
EOF
chmod 0755 "$APPDIR/AppRun"

APPIMAGETOOL_BIN="${APPIMAGETOOL:-}"
if [[ -z "$APPIMAGETOOL_BIN" ]]; then
  if command -v appimagetool >/dev/null 2>&1; then
    APPIMAGETOOL_BIN="$(command -v appimagetool)"
  else
    mkdir -p "$TOOL_DIR"
    APPIMAGETOOL_BIN="${TOOL_DIR}/appimagetool-${ARCH}.AppImage"
    if [[ ! -x "$APPIMAGETOOL_BIN" ]]; then
      echo "==> Downloading appimagetool (${ARCH})..."
      curl -fSL \
        "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${ARCH}.AppImage" \
        -o "$APPIMAGETOOL_BIN"
      chmod +x "$APPIMAGETOOL_BIN"
    fi
  fi
fi

RUNTIME_FILE="${APPIMAGE_RUNTIME:-${TOOL_DIR}/runtime-${ARCH}}"
if [[ ! -f "$RUNTIME_FILE" ]]; then
  mkdir -p "$TOOL_DIR"
  echo "==> Downloading AppImage Type 2 runtime (${ARCH})..."
  curl -fSL \
    "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-${ARCH}" \
    -o "$RUNTIME_FILE"
fi

echo "==> Packaging ${OUT_PATH}..."
rm -f "$OUT_PATH" "${OUT_PATH}.sha256"

# Use APPIMAGE_EXTRACT_AND_RUN=1 so packaging works without FUSE (e.g., in CI containers).
ARCH="$ARCH" APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGETOOL_BIN" \
  --no-appstream \
  --runtime-file "$RUNTIME_FILE" \
  "$APPDIR" "$OUT_PATH"
chmod +x "$OUT_PATH"

(
  cd "$DIST_DIR"
  sha256sum "$OUT_NAME" > "${OUT_NAME}.sha256"
)

echo "==> Done:"
ls -lh "$OUT_PATH" "${OUT_PATH}.sha256"

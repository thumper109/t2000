#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build a macOS T2000.app bundle and compressed .dmg disk image.
#
# Must be run on macOS (uses sips, iconutil, lipo, codesign, hdiutil).
#
# Usage:
#   ./scripts/build-macos-dmg.sh [--universal] [--skip-build]
#
# Options:
#   --universal   Build both aarch64-apple-darwin and x86_64-apple-darwin
#                 and combine into a Universal binary via lipo.
#   --skip-build  Reuse existing release binary (host arch only).

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "Error: build-macos-dmg.sh must be run on macOS (Darwin)." >&2
  exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

UNIVERSAL=0
SKIP_BUILD=0
for arg in "$@"; do
  case "$arg" in
    --universal) UNIVERSAL=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    -h|--help)
      echo "Usage: $0 [--universal] [--skip-build]"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 1
      ;;
  esac
done

VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -n 1)"
if [[ -z "$VERSION" ]]; then
  echo "Error: could not read version from Cargo.toml" >&2
  exit 1
fi

DIST_DIR="$ROOT_DIR/dist"
STAGE_DIR="$ROOT_DIR/target/macos-dmg-stage"
APP_BUNDLE="$STAGE_DIR/T2000.app"
ICONSET_DIR="$ROOT_DIR/target/T2000.iconset"
ICNS_PATH="$ROOT_DIR/target/T2000.icns"

mkdir -p "$DIST_DIR"
rm -rf "$STAGE_DIR" "$ICONSET_DIR" "$ICNS_PATH"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

if [[ "$UNIVERSAL" -eq 1 ]]; then
  ARCH_LABEL="macos-universal"
  echo "==> Building t2000 v${VERSION} (Universal: aarch64 + x86_64)..."
  cargo build --release --target aarch64-apple-darwin
  cargo build --release --target x86_64-apple-darwin
  lipo -create \
    target/aarch64-apple-darwin/release/t2000 \
    target/x86_64-apple-darwin/release/t2000 \
    -output "$APP_BUNDLE/Contents/MacOS/t2000"
  lipo -info "$APP_BUNDLE/Contents/MacOS/t2000"
else
  HOST_ARCH="$(uname -m)"
  ARCH_LABEL="macos-${HOST_ARCH}"
  if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "==> Building t2000 v${VERSION} (${HOST_ARCH})..."
    cargo build --release
  fi
  BIN_PATH="${T2000_BIN:-target/release/t2000}"
  if [[ ! -x "$BIN_PATH" ]]; then
    echo "Error: binary not found or not executable: $BIN_PATH" >&2
    exit 1
  fi
  cp "$BIN_PATH" "$APP_BUNDLE/Contents/MacOS/t2000"
fi
chmod 0755 "$APP_BUNDLE/Contents/MacOS/t2000"

echo "==> Generating T2000.icns from assets/t2000-icon.png..."
mkdir -p "$ICONSET_DIR"
for sz in 16 32 128 256; do
  double=$((sz * 2))
  sips -z "$sz" "$sz" assets/t2000-icon.png --out "$ICONSET_DIR/icon_${sz}x${sz}.png" >/dev/null
  sips -z "$double" "$double" assets/t2000-icon.png --out "$ICONSET_DIR/icon_${sz}x${sz}@2x.png" >/dev/null
done
sips -z 512 512 assets/t2000-icon.png --out "$ICONSET_DIR/icon_512x512.png" >/dev/null
sips -z 1024 1024 assets/t2000-icon.png --out "$ICONSET_DIR/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$ICONSET_DIR" -o "$ICNS_PATH"
cp "$ICNS_PATH" "$APP_BUNDLE/Contents/Resources/T2000.icns"

BUNDLE_VERSION="${VERSION%%-*}"
cat > "$APP_BUNDLE/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>T2000</string>
    <key>CFBundleExecutable</key>
    <string>t2000</string>
    <key>CFBundleIconFile</key>
    <string>T2000</string>
    <key>CFBundleIdentifier</key>
    <string>org.t2000.t2000</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>T2000</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUNDLE_VERSION}</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>GNU General Public License v3.0 or later</string>
</dict>
</plist>
EOF

echo "==> Ad-hoc signing T2000.app..."
codesign --force --deep --sign - "$APP_BUNDLE"

ln -s /Applications "$STAGE_DIR/Applications"

OUT_NAME="T2000-${VERSION}-${ARCH_LABEL}.dmg"
OUT_PATH="${DIST_DIR}/${OUT_NAME}"
rm -f "$OUT_PATH" "${OUT_PATH}.sha256"

echo "==> Creating ${OUT_PATH}..."
hdiutil create \
  -volname "T2000 ${VERSION}" \
  -srcfolder "$STAGE_DIR" \
  -ov \
  -format UDZO \
  "$OUT_PATH"

hdiutil verify "$OUT_PATH"

(
  cd "$DIST_DIR"
  shasum -a 256 "$OUT_NAME" > "${OUT_NAME}.sha256"
)

echo "==> Done:"
ls -lh "$OUT_PATH" "${OUT_PATH}.sha256"

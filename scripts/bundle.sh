#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="Hush.app"
APP_DIR="$ROOT_DIR/dist/$APP_NAME"
BIN_PATH="$ROOT_DIR/target/release/hush"

echo "Building Hush (release)..."
cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml"

echo "Packaging $APP_DIR..."
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/hush"
cp "$ROOT_DIR/Info.plist" "$APP_DIR/Contents/Info.plist"
cp "$ROOT_DIR/LICENSE" "$APP_DIR/Contents/Resources/LICENSE"
cp "$ROOT_DIR/assets/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
cp "$ROOT_DIR/assets/MenuBarIconTemplate.png" "$APP_DIR/Contents/Resources/MenuBarIconTemplate.png"
cp "$ROOT_DIR/assets/MenuBarIconTemplate@2x.png" "$APP_DIR/Contents/Resources/MenuBarIconTemplate@2x.png"
chmod +x "$APP_DIR/Contents/MacOS/hush"

# Prefer a local self-signed code-signing identity so macOS TCC permissions persist across rebuilds.
if [[ -n "${HUSH_SIGN_IDENTITY:-}" ]]; then
  SIGN_IDENTITY="$HUSH_SIGN_IDENTITY"
elif security find-identity -v -p codesigning 2>/dev/null | grep -Fq '"Hush Dev"'; then
  SIGN_IDENTITY="Hush Dev"
else
  SIGN_IDENTITY="-"
  echo "Note: falling back to ad-hoc signing ('-'); create a 'Hush Dev' cert or set HUSH_SIGN_IDENTITY to persist macOS permissions across rebuilds."
fi

codesign --force --deep --sign "$SIGN_IDENTITY" "$APP_DIR"

echo "Packaged: $APP_DIR"
ls -lh "$APP_DIR/Contents/MacOS/hush"
du -sh "$APP_DIR"

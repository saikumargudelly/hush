#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
APP_DIR="$DIST_DIR/Hush.app"
ZIP_NAME="Hush-macos-aarch64.zip"
DMG_NAME="Hush-macos-aarch64.dmg"
ZIP_PATH="$DIST_DIR/$ZIP_NAME"
DMG_PATH="$DIST_DIR/$DMG_NAME"

if [[ "${SKIP_BUNDLE:-0}" == "1" ]]; then
  if [[ ! -d "$APP_DIR" ]]; then
    echo "Error: $APP_DIR not found (SKIP_BUNDLE=1)." >&2
    exit 1
  fi
  echo "Skipping bundle.sh (SKIP_BUNDLE=1); packaging existing $APP_DIR..."
else
  HUSH_REQUIRE_SIGNED="${HUSH_REQUIRE_SIGNED:-1}" "$ROOT_DIR/scripts/bundle.sh"
fi

if [[ ! -d "$APP_DIR" ]]; then
  echo "Error: $APP_DIR does not exist." >&2
  exit 1
fi

echo "Packaging $ZIP_PATH..."
rm -f "$ZIP_PATH" "$DMG_PATH" "$ZIP_PATH.sha256" "$DMG_PATH.sha256"
/usr/bin/ditto -c -k --keepParent "$APP_DIR" "$ZIP_PATH"

echo "Packaging $DMG_PATH..."
DMG_STAGE="$(mktemp -d)"
cleanup() {
  rm -rf "$DMG_STAGE"
}
trap cleanup EXIT

cp -R "$APP_DIR" "$DMG_STAGE/Hush.app"
ln -s /Applications "$DMG_STAGE/Applications"
hdiutil create -volname "Hush" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_PATH"

echo "Writing SHA-256 checksums..."
(
  cd "$DIST_DIR"
  shasum -a 256 "$ZIP_NAME" > "$ZIP_NAME.sha256"
  shasum -a 256 "$DMG_NAME" > "$DMG_NAME.sha256"
)

echo "Packaged release artifacts:"
ls -lh "$ZIP_PATH" "$DMG_PATH" "$ZIP_PATH.sha256" "$DMG_PATH.sha256"

#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="Hush.app"
APP_DIR="$ROOT_DIR/dist/$APP_NAME"
BIN_PATH="$ROOT_DIR/target/release/hush"

if [[ "${HUSH_REQUIRE_SIGNED:-0}" == "1" ]]; then
  if [[ -z "${HUSH_SIGN_IDENTITY:-}" || "$HUSH_SIGN_IDENTITY" == "-" ]]; then
    echo "Error: HUSH_REQUIRE_SIGNED=1 requires HUSH_SIGN_IDENTITY to be set to a non-ad-hoc certificate identity." >&2
    exit 1
  fi
  SIGN_IDENTITY="$HUSH_SIGN_IDENTITY"
elif [[ -n "${HUSH_SIGN_IDENTITY:-}" ]]; then
  SIGN_IDENTITY="$HUSH_SIGN_IDENTITY"
else
  # Prefer a persistent code-signing identity so macOS TCC permissions persist across rebuilds.
  VALID_IDENTITIES="$(security find-identity -v -p codesigning 2>/dev/null || true)"
  APPLE_DEV_IDENTITY="$(printf '%s\n' "$VALID_IDENTITIES" | sed -n 's/.*"\(Apple Development: [^"]*\)".*/\1/p' | head -n 1)"
  if [[ -n "$APPLE_DEV_IDENTITY" ]]; then
    SIGN_IDENTITY="$APPLE_DEV_IDENTITY"
  elif printf '%s\n' "$VALID_IDENTITIES" | grep -Fq '"Hush Dev"'; then
    SIGN_IDENTITY="Hush Dev"
  else
    SIGN_IDENTITY="-"
    echo "Note: falling back to ad-hoc signing ('-'); create an 'Apple Development' or 'Hush Dev' cert or set HUSH_SIGN_IDENTITY to persist macOS permissions across rebuilds."
  fi
fi

if [[ "${SKIP_BUILD:-0}" == "1" ]]; then
  echo "Skipping cargo build (SKIP_BUILD=1); using $BIN_PATH..."
else
  echo "Building Hush (release)..."
  cargo build --release --locked --manifest-path "$ROOT_DIR/Cargo.toml"
fi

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

echo "Signing with: $SIGN_IDENTITY"
codesign --force --deep --sign "$SIGN_IDENTITY" "$APP_DIR"

echo "Verifying signature..."
codesign --verify --deep --strict --verbose=2 "$APP_DIR"
if [[ "$SIGN_IDENTITY" != "-" ]]; then
  SIGN_INFO="$(codesign -dvvv "$APP_DIR" 2>&1)"
  if printf '%s\n' "$SIGN_INFO" | grep -Fxq "Signature=adhoc"; then
    echo "Error: expected signed app ($SIGN_IDENTITY), got ad-hoc signature." >&2
    exit 1
  fi
  if ! printf '%s\n' "$SIGN_INFO" | grep -Fxq "Authority=$SIGN_IDENTITY"; then
    echo "Error: signed Authority does not match requested identity '$SIGN_IDENTITY'." >&2
    printf '%s\n' "$SIGN_INFO" | grep -E "^(Authority|Signature|TeamIdentifier)=" >&2 || true
    exit 1
  fi
fi

echo "Packaged: $APP_DIR"
ls -lh "$APP_DIR/Contents/MacOS/hush"
du -sh "$APP_DIR"

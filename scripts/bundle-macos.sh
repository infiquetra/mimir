#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: scripts/bundle-macos.sh [OPTIONS]

Build and package Vardis as a native macOS Vardis.app bundle.

Options:
  --profile <release|debug>  Cargo build profile to bundle (default: release)
  --skip-build               Reuse the existing binary in the Cargo target directory
  --out-dir <DIR>            Package Vardis.app and optional zip here (default: <target>/<profile>/bundle)
  --install                  Install Vardis.app into /Applications (or ~/Applications if not writable)
  --no-install               Explicit no-op: package only, do not install (default)
  --install-dir <DIR>        Install Vardis.app into a specific directory (implies --install)
  --open                     Launch Vardis.app after bundling/installing
  --demo                     With --open, launch Vardis.app with --args --demo
  --zip                      Create target/<profile>/bundle/Vardis-macos-<arch>.zip
  --sign <identity>          Codesign identity (default: $VARDIS_CODESIGN_IDENTITY, then $MIMIR_CODESIGN_IDENTITY, then '-')
  -h, --help                 Show this help message
EOF
}

PROFILE="release"
OUT_DIR=""
SKIP_BUILD=0
DO_INSTALL=0
INSTALL_DIR=""
DO_OPEN=0
DO_DEMO=0
DO_ZIP=0
SIGN_IDENTITY="${VARDIS_CODESIGN_IDENTITY:-${MIMIR_CODESIGN_IDENTITY:--}}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --profile)
            [[ $# -ge 2 ]] || { echo "error: --profile requires a value" >&2; exit 2; }
            PROFILE="$2"
            shift 2
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --out-dir)
            [[ $# -ge 2 && -n "$2" && "$2" != --* ]] || { echo "error: --out-dir requires a directory" >&2; exit 2; }
            OUT_DIR="$2"
            [[ "$OUT_DIR" == /* ]] || OUT_DIR="$PWD/$OUT_DIR"
            shift 2
            ;;
        --install)
            DO_INSTALL=1
            shift
            ;;
        --no-install)
            DO_INSTALL=0
            shift
            ;;
        --install-dir)
            [[ $# -ge 2 ]] || { echo "error: --install-dir requires a directory" >&2; exit 2; }
            DO_INSTALL=1
            INSTALL_DIR="$2"
            shift 2
            ;;
        --open)
            DO_OPEN=1
            shift
            ;;
        --demo)
            DO_DEMO=1
            shift
            ;;
        --zip)
            DO_ZIP=1
            shift
            ;;
        --sign)
            [[ $# -ge 2 ]] || { echo "error: --sign requires an identity" >&2; exit 2; }
            SIGN_IDENTITY="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option '$1'" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    release|debug) ;;
    *)
        echo "error: invalid --profile '$PROFILE' (expected 'release' or 'debug')" >&2
        exit 2
        ;;
esac

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "error: scripts/bundle-macos.sh must be run on macOS (Darwin)." >&2
    exit 1
fi

for tool in sips iconutil plutil codesign ditto; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: required macOS tool '$tool' not found in PATH" >&2
        exit 1
    fi
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

PLIST_TEMPLATE="macos/Info.plist.template"
ICON_SOURCE="assets/macos/AppIcon.png"
for req in Cargo.toml "$PLIST_TEMPLATE" "$ICON_SOURCE"; do
    if [[ ! -f "$req" ]]; then
        echo "error: required file missing: $req" >&2
        exit 1
    fi
done

VERSION="$(awk -F'"' '
    /^\[package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && $1 ~ /^version[[:space:]]*=/ { print $2; exit }
' Cargo.toml)"
if [[ -z "$VERSION" ]]; then
    echo "error: failed to read package version from Cargo.toml" >&2
    exit 1
fi

BUILD_NUMBER="$(git rev-list --count HEAD 2>/dev/null || echo 1)"
BUILD_NUMBER="$(echo "$BUILD_NUMBER" | tr -d '[:space:]')"
if [[ -z "$BUILD_NUMBER" ]]; then
    BUILD_NUMBER="1"
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "==> Building vardis ($PROFILE)..."
    if [[ "$PROFILE" == "release" ]]; then
        cargo build --locked --bin vardis --release
    else
        cargo build --locked --bin vardis
    fi
fi

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
BIN_PATH="$TARGET_DIR/$PROFILE/vardis"
if [[ ! -x "$BIN_PATH" ]]; then
    echo "error: binary not found or not executable at $BIN_PATH" >&2
    exit 1
fi

BUNDLE_ROOT="${OUT_DIR:-$TARGET_DIR/$PROFILE/bundle}"
APP_BUNDLE="$BUNDLE_ROOT/Vardis.app"
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

cp "$BIN_PATH" "$APP_BUNDLE/Contents/MacOS/vardis"
chmod +x "$APP_BUNDLE/Contents/MacOS/vardis"

esc_version="$(printf '%s' "$VERSION" | sed 's/[&/|\\]/\\&/g')"
esc_build="$(printf '%s' "$BUILD_NUMBER" | sed 's/[&/|\\]/\\&/g')"
sed -e "s|__VERSION__|$esc_version|g" -e "s|__BUILD_NUMBER__|$esc_build|g" \
    "$PLIST_TEMPLATE" > "$APP_BUNDLE/Contents/Info.plist"
plutil -lint "$APP_BUNDLE/Contents/Info.plist" >/dev/null

WORK_DIR="$(mktemp -d)"
INSTALL_STAGE=""
cleanup() {
    rm -rf "$WORK_DIR"
    if [[ -n "$INSTALL_STAGE" && -d "$INSTALL_STAGE" ]]; then
        if [[ -e "$INSTALL_STAGE/Previous.app" ]]; then
            echo "Previous bundle retained at $INSTALL_STAGE/Previous.app" >&2
        else
            rm -rf "$INSTALL_STAGE"
        fi
    fi
}
trap cleanup EXIT

ICONSET_DIR="$WORK_DIR/AppIcon.iconset"
mkdir -p "$ICONSET_DIR"
render_icon() {
    local px="$1"
    local name="$2"
    sips -s format png -z "$px" "$px" "$ICON_SOURCE" --out "$ICONSET_DIR/$name" >/dev/null
}

render_icon 16 icon_16x16.png
render_icon 32 icon_16x16@2x.png
render_icon 32 icon_32x32.png
render_icon 64 icon_32x32@2x.png
render_icon 128 icon_128x128.png
render_icon 256 icon_128x128@2x.png
render_icon 256 icon_256x256.png
render_icon 512 icon_256x256@2x.png
render_icon 512 icon_512x512.png
render_icon 1024 icon_512x512@2x.png

iconutil -c icns "$ICONSET_DIR" -o "$APP_BUNDLE/Contents/Resources/AppIcon.icns"

echo "==> Signing $APP_BUNDLE..."
codesign --force --sign "$SIGN_IDENTITY" "$APP_BUNDLE"
codesign --verify --deep --strict "$APP_BUNDLE"
echo "==> Packaged $APP_BUNDLE (v$VERSION build $BUILD_NUMBER)"

if [[ "$DO_ZIP" -eq 1 ]]; then
    ARCH="$(uname -m)"
    ZIP_PATH="$BUNDLE_ROOT/Vardis-macos-${ARCH}.zip"
    rm -f "$ZIP_PATH"
    ditto -c -k --sequesterRsrc --keepParent "$APP_BUNDLE" "$ZIP_PATH"
    echo "==> Created archive $ZIP_PATH"
fi

OPEN_TARGET="$APP_BUNDLE"
if [[ "$DO_INSTALL" -eq 1 ]]; then
    if [[ -z "$INSTALL_DIR" ]]; then
        if [[ -d "/Applications" && -w "/Applications" ]]; then
            INSTALL_DIR="/Applications"
        else
            INSTALL_DIR="$HOME/Applications"
        fi
    fi
    mkdir -p "$INSTALL_DIR"
    INSTALL_STAGE="$(mktemp -d "$INSTALL_DIR/.vardis.XXXXXX")"
    STAGED_APP="$INSTALL_STAGE/Vardis.app"
    ditto "$APP_BUNDLE" "$STAGED_APP"
    codesign --verify --deep --strict "$STAGED_APP"
    DEST_APP="$INSTALL_DIR/Vardis.app"
    if [[ -e "$DEST_APP" || -L "$DEST_APP" ]]; then
        [[ -d "$DEST_APP" && ! -L "$DEST_APP" ]] || exit 1
        [[ "$(plutil -extract CFBundleIdentifier raw "$DEST_APP/Contents/Info.plist")" = com.infiquetra.vardis ]] ||
            { echo "refusing to replace an unrelated bundle" >&2; exit 1; }
        mv "$DEST_APP" "$INSTALL_STAGE/Previous.app"
    fi
    if ! mv "$STAGED_APP" "$DEST_APP"; then
        if [[ -d "$INSTALL_STAGE/Previous.app" && ! -e "$DEST_APP" ]]; then
            mv "$INSTALL_STAGE/Previous.app" "$DEST_APP"
        fi
        exit 1
    fi
    codesign --verify --deep --strict "$DEST_APP"
    rm -rf "$INSTALL_STAGE/Previous.app"
    OPEN_TARGET="$DEST_APP"
    echo "==> Installed $DEST_APP"
fi

if [[ "$DO_OPEN" -eq 1 ]]; then
    echo "==> Launching $OPEN_TARGET..."
    if [[ "$DO_DEMO" -eq 1 ]]; then
        open -n "$OPEN_TARGET" --args --demo
    else
        open "$OPEN_TARGET"
    fi
fi

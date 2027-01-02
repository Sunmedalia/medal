#!/bin/sh
set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
DESKTOP_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${DESKTOP_DIR}/.." && pwd)"
MANIFEST_PATH="${DESKTOP_DIR}/Cargo.toml"

PROFILE="release"
OUTPUT_DIR=""
CREATE_DMG=0
SKIP_BUILD=0
TMP_DIR=""

usage() {
  cat <<'EOF'
Usage: desktop/scripts/bundle-macos.sh [options]

Build and bundle the Medal bare-GPUI desktop client into a macOS Medal.app
bundle (and optionally package a compressed .dmg image).

Options:
  --release             Build with the release profile (default)
  --debug               Build with the debug profile
  --output-dir <dir>    Destination directory (default: desktop/dist)
  --dmg                 Also package Medal.app into a compressed .dmg via hdiutil
  --skip-build          Skip cargo build and re-bundle the existing compiled binary
  -h, --help            Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --release)
      PROFILE="release"
      shift
      ;;
    --debug)
      PROFILE="debug"
      shift
      ;;
    --output-dir)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --output-dir=*)
      OUTPUT_DIR="${1#*=}"
      if [ -z "$OUTPUT_DIR" ]; then
        printf 'error: --output-dir requires a value\n' >&2
        exit 1
      fi
      shift
      ;;
    --dmg)
      CREATE_DMG=1
      shift
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'error: unknown argument: %s\n' "$1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [ -z "$OUTPUT_DIR" ]; then
  OUTPUT_DIR="${DESKTOP_DIR}/dist"
fi

cleanup() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    printf 'error: required command not found: %s\n' "$1" >&2
    exit 1
  fi
}

ensure_tmp_dir() {
  if [ -z "$TMP_DIR" ]; then
    need_cmd mktemp
    TMP_DIR="$(mktemp -d)"
  fi
}

read_workspace_version() {
  manifest_file="$1"
  if [ ! -f "$manifest_file" ]; then
    return 0
  fi
  awk '
    /^\[workspace\.package\]/ { in_section = 1; next }
    /^\[/ { in_section = 0 }
    in_section && /^version[ \t]*=[ \t]*"/ {
      sub(/^version[ \t]*=[ \t]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "$manifest_file"
}

render_plist() {
  tmpl_file="$1"
  dest_file="$2"
  ver_val="$3"
  bld_val="$4"
  RENDER_VERSION="$ver_val" RENDER_BUILD="$bld_val" awk '
    function replace_all(str, needle, repl,    pos, out, nlen) {
      out = ""
      nlen = length(needle)
      while ((pos = index(str, needle)) > 0) {
        out = out substr(str, 1, pos - 1) repl
        str = substr(str, pos + nlen)
      }
      return out str
    }
    function xml_escape(s) {
      s = replace_all(s, "&", "&amp;")
      s = replace_all(s, "<", "&lt;")
      s = replace_all(s, ">", "&gt;")
      return s
    }
    BEGIN {
      ver_esc = xml_escape(ENVIRON["RENDER_VERSION"])
      bld_esc = xml_escape(ENVIRON["RENDER_BUILD"])
    }
    {
      line = replace_all($0, "__VERSION__", ver_esc)
      line = replace_all(line, "__BUILD__", bld_esc)
      print line
    }
  ' "$tmpl_file" > "$dest_file"
}

resize_icon() {
  sips -s format png -z "$1" "$1" "$ICON_SRC" --out "${ICONSET_DIR}/$2" >/dev/null
}

generate_icns() {
  ICONSET_DIR="${TMP_DIR}/Medal.iconset"
  mkdir -p "$ICONSET_DIR" &&
    resize_icon 16 icon_16x16.png &&
    resize_icon 32 icon_16x16@2x.png &&
    resize_icon 32 icon_32x32.png &&
    resize_icon 64 icon_32x32@2x.png &&
    resize_icon 128 icon_128x128.png &&
    resize_icon 256 icon_128x128@2x.png &&
    resize_icon 256 icon_256x256.png &&
    resize_icon 512 icon_256x256@2x.png &&
    resize_icon 512 icon_512x512.png &&
    resize_icon 1024 icon_512x512@2x.png &&
    iconutil -c icns -o "${RESOURCES_DIR}/Medal.icns" "$ICONSET_DIR"
}

need_cmd awk

VERSION="$(read_workspace_version "$MANIFEST_PATH")"
if [ -z "$VERSION" ]; then
  VERSION="$(read_workspace_version "${REPO_ROOT}/Cargo.toml")"
fi
if [ -z "$VERSION" ]; then
  printf 'error: could not determine version from %s or %s\n' "$MANIFEST_PATH" "${REPO_ROOT}/Cargo.toml" >&2
  exit 1
fi

BUILD="${MEDAL_BUNDLE_BUILD:-$VERSION}"

TARGET_DIR="${CARGO_TARGET_DIR:-${DESKTOP_DIR}/target}"
BINARY_PATH="${TARGET_DIR}/${PROFILE}/medal-desktop"

if [ "$SKIP_BUILD" -eq 0 ]; then
  need_cmd cargo
  printf '==> Building medal-desktop (%s, v%s)\n' "$PROFILE" "$VERSION"
  if [ "$PROFILE" = "release" ]; then
    cargo build --manifest-path "$MANIFEST_PATH" --bin medal-desktop --locked --release
  else
    cargo build --manifest-path "$MANIFEST_PATH" --bin medal-desktop --locked
  fi
fi

if [ ! -f "$BINARY_PATH" ]; then
  printf 'error: medal-desktop binary not found at %s\n' "$BINARY_PATH" >&2
  if [ "$SKIP_BUILD" -eq 1 ]; then
    printf 'hint: run without --skip-build first, or select --debug/--release matching the built binary\n' >&2
  fi
  exit 1
fi

PLIST_TMPL="${DESKTOP_DIR}/assets/Info.plist.tmpl"
if [ ! -f "$PLIST_TMPL" ]; then
  printf 'error: Info.plist template not found at %s\n' "$PLIST_TMPL" >&2
  exit 1
fi

mkdir -p "$OUTPUT_DIR"
case "$OUTPUT_DIR" in
  /)
    APP_BUNDLE="/Medal.app"
    DMG_PREFIX="/"
    ;;
  *)
    OUTPUT_DIR="${OUTPUT_DIR%/}"
    APP_BUNDLE="${OUTPUT_DIR}/Medal.app"
    DMG_PREFIX="${OUTPUT_DIR}/"
    ;;
esac

CONTENTS_DIR="${APP_BUNDLE}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

rm -rf "$APP_BUNDLE"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

cp "$BINARY_PATH" "${MACOS_DIR}/medal-desktop"
chmod 755 "${MACOS_DIR}/medal-desktop"
printf 'APPL????' > "${CONTENTS_DIR}/PkgInfo"
render_plist "$PLIST_TMPL" "${CONTENTS_DIR}/Info.plist" "$VERSION" "$BUILD"

ICON_GENERATED=0
ICON_SRC="${REPO_ROOT}/docs/assets/icon.png"
if [ ! -f "$ICON_SRC" ]; then
  printf 'warning: icon source not found at %s; skipping Medal.icns generation\n' "$ICON_SRC" >&2
elif command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  ensure_tmp_dir
  if generate_icns; then
    ICON_GENERATED=1
  else
    printf 'warning: failed to generate Medal.icns via sips/iconutil; continuing without app icon\n' >&2
    rm -f "${RESOURCES_DIR}/Medal.icns"
  fi
else
  printf 'warning: sips or iconutil not available; skipping Medal.icns generation\n' >&2
fi

if [ "$ICON_GENERATED" -eq 0 ]; then
  awk '
    /<key>CFBundleIconFile<\/key>/ { skip_next = 1; next }
    skip_next { skip_next = 0; next }
    { print }
  ' "${CONTENTS_DIR}/Info.plist" > "${CONTENTS_DIR}/Info.plist.tmp"
  mv "${CONTENTS_DIR}/Info.plist.tmp" "${CONTENTS_DIR}/Info.plist"
fi

if command -v codesign >/dev/null 2>&1; then
  codesign --force --deep --sign - "$APP_BUNDLE" >/dev/null 2>&1 || \
    printf 'warning: ad-hoc codesign failed; continuing unsigned\n' >&2
fi

DMG_PATH=""
if [ "$CREATE_DMG" -eq 1 ]; then
  need_cmd hdiutil
  ensure_tmp_dir
  DMG_STAGE="${TMP_DIR}/dmg-stage"
  DMG_PATH="${DMG_PREFIX}Medal-${VERSION}.dmg"
  mkdir -p "$DMG_STAGE"
  cp -Rp "$APP_BUNDLE" "${DMG_STAGE}/Medal.app"
  ln -s /Applications "${DMG_STAGE}/Applications"
  rm -f "$DMG_PATH"
  printf '==> Creating DMG image %s\n' "$DMG_PATH"
  hdiutil create \
    -volname "Medal ${VERSION}" \
    -srcfolder "$DMG_STAGE" \
    -ov \
    -format UDZO \
    "$DMG_PATH" >/dev/null
fi

printf '==> App bundle: %s\n' "$APP_BUNDLE"
if [ -n "$DMG_PATH" ]; then
  printf '==> DMG image:  %s\n' "$DMG_PATH"
fi

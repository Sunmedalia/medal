#!/bin/sh
set -eu

BWRAP_VERSION="${BWRAP_VERSION:-0.11.0}"
BWRAP_SHA256="${BWRAP_SHA256:-988fd6b232dafa04b8b8198723efeaccdb3c6aa9c1c7936219d5791a8b7a8646}"
BWRAP_URL="${BWRAP_URL:-}"
BWRAP_ARCH="${BWRAP_ARCH:-}"
ALPINE_IMAGE="${ALPINE_IMAGE:-alpine:3.21}"
OUTPUT=""
SOURCE_OUT=""
IN_CONTAINER=0
TMP_DIR=""

usage() {
  cat <<'EOF'
Usage: scripts/build-bwrap.sh [options]

Build a fully static Linux musl binary (x86_64 or aarch64) of Bubblewrap (bwrap)
from pinned upstream source.

Options:
  --arch <arch>        Target Linux architecture: x86_64 or aarch64
                       (default: $BWRAP_ARCH or auto-detected host architecture)
  --output <path>      Destination path for static bwrap binary
                       (default: dist/medal-bwrap-<arch>-unknown-linux-musl)
  --source-out <path>  Optional destination path to copy the verified upstream source tarball
  --version <ver>      Upstream Bubblewrap version (default: 0.11.0)
  --sha256 <hex>       Expected SHA-256 checksum of upstream source tarball
  --print-version      Print the pinned default Bubblewrap version and exit
  --in-container       Run build directly in the current Alpine environment without Docker
  -h, --help           Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)
      if [ "$#" -lt 2 ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      BWRAP_ARCH="$2"
      shift 2
      ;;
    --output)
      if [ "$#" -lt 2 ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      OUTPUT="$2"
      shift 2
      ;;
    --source-out)
      if [ "$#" -lt 2 ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      SOURCE_OUT="$2"
      shift 2
      ;;
    --version)
      if [ "$#" -lt 2 ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      BWRAP_VERSION="$2"
      shift 2
      ;;
    --sha256)
      if [ "$#" -lt 2 ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      BWRAP_SHA256="$2"
      shift 2
      ;;
    --print-version)
      printf '%s\n' "$BWRAP_VERSION"
      exit 0
      ;;
    --in-container)
      IN_CONTAINER=1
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

if [ -z "$BWRAP_URL" ]; then
  BWRAP_URL="https://github.com/containers/bubblewrap/releases/download/v${BWRAP_VERSION}/bubblewrap-${BWRAP_VERSION}.tar.xz"
fi

normalize_arch() {
  case "$1" in
    x86_64|amd64)
      printf 'x86_64'
      ;;
    aarch64|arm64)
      printf 'aarch64'
      ;;
    *)
      printf 'error: unsupported target architecture: %s (expected x86_64 or aarch64)\n' "$1" >&2
      exit 1
      ;;
  esac
}

if [ -n "$BWRAP_ARCH" ]; then
  TARGET_ARCH="$(normalize_arch "$BWRAP_ARCH")"
else
  TARGET_ARCH="$(normalize_arch "$(uname -m)")"
fi

case "$TARGET_ARCH" in
  x86_64)
    TARGET_TRIPLE="x86_64-unknown-linux-musl"
    DOCKER_PLATFORM="linux/amd64"
    ELF_MACHINE_PATTERN="X86-64"
    ;;
  aarch64)
    TARGET_TRIPLE="aarch64-unknown-linux-musl"
    DOCKER_PLATFORM="linux/arm64"
    ELF_MACHINE_PATTERN="AArch64"
    ;;
esac

if [ -z "$OUTPUT" ]; then
  OUTPUT="dist/medal-bwrap-${TARGET_TRIPLE}"
fi

cleanup() {
  if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT INT TERM

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    printf 'error: required command not found: %s\n' "$1" >&2
    exit 1
  fi
}

abs_dir() {
  parent_dir="$(dirname "$1")"
  mkdir -p "$parent_dir"
  (cd "$parent_dir" && pwd)
}

if [ "$IN_CONTAINER" -eq 0 ] && [ ! -f /etc/alpine-release ]; then
  need_cmd docker

  SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
  SCRIPT_BASE="$(basename "$0")"

  OUT_DIR="$(abs_dir "$OUTPUT")"
  OUT_BASE="$(basename "$OUTPUT")"

  set -- docker run --rm \
    --platform "$DOCKER_PLATFORM" \
    -e "OUTPUT_UID=$(id -u)" \
    -e "OUTPUT_GID=$(id -g)" \
    -v "${SCRIPT_DIR}:/work-scripts:ro" \
    -v "${OUT_DIR}:/out"

  if [ -n "$SOURCE_OUT" ]; then
    SRC_DIR="$(abs_dir "$SOURCE_OUT")"
    SRC_BASE="$(basename "$SOURCE_OUT")"
    if [ "$SRC_DIR" = "$OUT_DIR" ]; then
      CONTAINER_SRC_OUT="/out/${SRC_BASE}"
    else
      set -- "$@" -v "${SRC_DIR}:/srcout"
      CONTAINER_SRC_OUT="/srcout/${SRC_BASE}"
    fi
  else
    CONTAINER_SRC_OUT=""
  fi

  set -- "$@" \
    -e "BWRAP_URL=${BWRAP_URL}" \
    "$ALPINE_IMAGE" \
    /bin/sh "/work-scripts/${SCRIPT_BASE}" \
    --in-container \
    --arch "$TARGET_ARCH" \
    --output "/out/${OUT_BASE}" \
    --version "$BWRAP_VERSION" \
    --sha256 "$BWRAP_SHA256"

  if [ -n "$CONTAINER_SRC_OUT" ]; then
    set -- "$@" --source-out "$CONTAINER_SRC_OUT"
  fi

  exec "$@"
fi

if [ ! -f /etc/alpine-release ]; then
  printf 'error: --in-container requires an Alpine Linux musl environment\n' >&2
  exit 1
fi

CONTAINER_ARCH="$(normalize_arch "$(uname -m)")"
if [ "$CONTAINER_ARCH" != "$TARGET_ARCH" ]; then
  printf 'error: container architecture (%s) does not match requested target (%s); use Docker --platform %s\n' \
    "$CONTAINER_ARCH" "$TARGET_ARCH" "$DOCKER_PLATFORM" >&2
  exit 1
fi

if command -v apk >/dev/null 2>&1; then
  apk add --no-cache \
    gcc \
    musl-dev \
    meson \
    samurai \
    pkgconf \
    libcap-dev \
    libcap-static \
    linux-headers \
    xz \
    tar \
    curl \
    binutils
fi

need_cmd curl
need_cmd sha256sum
need_cmd tar
need_cmd meson
need_cmd readelf

TMP_DIR="$(mktemp -d)"
TARBALL="${TMP_DIR}/bubblewrap-${BWRAP_VERSION}.tar.xz"
SRC_TREE="${TMP_DIR}/bubblewrap-${BWRAP_VERSION}"
BUILD_DIR="${TMP_DIR}/build"

printf '==> Downloading bubblewrap v%s from %s\n' "$BWRAP_VERSION" "$BWRAP_URL"
curl -fsSL "$BWRAP_URL" -o "$TARBALL"

ACTUAL_SHA256="$(sha256sum "$TARBALL" | awk '{ print $1 }')"
if [ "$ACTUAL_SHA256" != "$BWRAP_SHA256" ]; then
  printf 'error: SHA-256 mismatch for bubblewrap-%s.tar.xz\n  expected: %s\n  actual:   %s\n' \
    "$BWRAP_VERSION" "$BWRAP_SHA256" "$ACTUAL_SHA256" >&2
  exit 1
fi
printf '==> Verified source tarball SHA-256: %s\n' "$ACTUAL_SHA256"

tar -xJf "$TARBALL" -C "$TMP_DIR"
if [ ! -d "$SRC_TREE" ]; then
  printf 'error: expected extracted directory %s not found\n' "$SRC_TREE" >&2
  exit 1
fi

meson setup "$BUILD_DIR" "$SRC_TREE" \
  -Dbuildtype=release \
  -Dstrip=true \
  -Dprefer_static=true \
  -Db_pie=false \
  "-Dc_args=['-fno-pie']" \
  "-Dc_link_args=['-static', '-no-pie']" \
  -Dselinux=disabled \
  -Dman=disabled \
  -Dbash_completion=disabled \
  -Dzsh_completion=disabled \
  -Dtests=false

meson compile -C "$BUILD_DIR"

BUILT_BIN="${BUILD_DIR}/bwrap"
if [ ! -f "$BUILT_BIN" ]; then
  printf 'error: built bwrap binary not found at %s\n' "$BUILT_BIN" >&2
  exit 1
fi

if ! readelf -h "$BUILT_BIN" | grep -iq "Machine:.*${ELF_MACHINE_PATTERN}"; then
  printf 'error: built bwrap binary architecture does not match %s\n' "$TARGET_ARCH" >&2
  readelf -h "$BUILT_BIN" >&2
  exit 1
fi

if readelf -l "$BUILT_BIN" | grep -q 'INTERP'; then
  printf 'error: built bwrap binary is dynamically linked (PT_INTERP present)\n' >&2
  readelf -l "$BUILT_BIN" >&2
  exit 1
fi

if readelf -d "$BUILT_BIN" 2>/dev/null | grep -q '(NEEDED)'; then
  printf 'error: built bwrap binary has dynamic library dependencies (NEEDED)\n' >&2
  readelf -d "$BUILT_BIN" >&2
  exit 1
fi

VERSION_OUT="$("$BUILT_BIN" --version)"
case "$VERSION_OUT" in
  *bubblewrap*)
    printf '==> Verified static binary: %s\n' "$VERSION_OUT"
    ;;
  *)
    printf 'error: unexpected --version output: %s\n' "$VERSION_OUT" >&2
    exit 1
    ;;
esac

OUT_PARENT="$(dirname "$OUTPUT")"
mkdir -p "$OUT_PARENT"
TMP_OUT="${OUT_PARENT}/.bwrap.tmp.$$"
cp "$BUILT_BIN" "$TMP_OUT"
chmod 755 "$TMP_OUT"
if [ -n "${OUTPUT_UID:-}" ] && [ -n "${OUTPUT_GID:-}" ]; then
  chown "${OUTPUT_UID}:${OUTPUT_GID}" "$TMP_OUT"
fi
mv -f "$TMP_OUT" "$OUTPUT"
printf '==> Installed static bwrap to %s\n' "$OUTPUT"

if [ -n "$SOURCE_OUT" ]; then
  SRC_PARENT="$(dirname "$SOURCE_OUT")"
  mkdir -p "$SRC_PARENT"
  TMP_SRC="${SRC_PARENT}/.bwrap-src.tmp.$$"
  cp "$TARBALL" "$TMP_SRC"
  chmod 644 "$TMP_SRC"
  if [ -n "${OUTPUT_UID:-}" ] && [ -n "${OUTPUT_GID:-}" ]; then
    chown "${OUTPUT_UID}:${OUTPUT_GID}" "$TMP_SRC"
  fi
  mv -f "$TMP_SRC" "$SOURCE_OUT"
  printf '==> Copied verified source tarball to %s\n' "$SOURCE_OUT"
fi

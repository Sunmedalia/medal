#!/bin/sh
set -eu

REPO="${MEDAL_REPO:-Sunmedalia/medal}"
INSTALL_DIR="${MEDAL_INSTALL_DIR:-${HOME}/.local/bin}"
VERSION="${MEDAL_VERSION:-latest}"
TMP_DIR=""

usage() {
  cat <<'EOF'
Usage: install.sh [--version <tag>] [--dir <install_dir>]

Environment variables:
  MEDAL_VERSION      Release tag to install (default: latest, e.g. v0.0.1)
  MEDAL_INSTALL_DIR  Destination directory (default: ~/.local/bin)
  MEDAL_REPO         GitHub repository (default: Sunmedalia/medal)
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    -v|--version)
      if [ "$#" -lt 2 ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      VERSION="$2"
      shift 2
      ;;
    -d|--dir)
      if [ "$#" -lt 2 ]; then
        printf 'error: %s requires a value\n' "$1" >&2
        exit 1
      fi
      INSTALL_DIR="$2"
      shift 2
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

download_file() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$2" "$1"
  else
    printf 'error: neither curl nor wget is available\n' >&2
    exit 1
  fi
}

resolve_latest_tag() {
  latest_url="https://github.com/${REPO}/releases/latest"
  if command -v curl >/dev/null 2>&1; then
    effective_url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "$latest_url")"
  elif command -v wget >/dev/null 2>&1; then
    effective_url="$(wget --spider -S -O /dev/null "$latest_url" 2>&1 | awk '/^  Location: / { print $2 }' | tail -n 1 | tr -d '\r')"
    case "$effective_url" in
      /*) effective_url="https://github.com${effective_url}" ;;
    esac
  else
    printf 'error: neither curl nor wget is available\n' >&2
    exit 1
  fi

  tag="${effective_url##*/}"
  if [ -z "$tag" ] || [ "$tag" = "latest" ] || [ "$tag" = "releases" ]; then
    printf 'error: could not resolve latest release tag from %s\n' "$latest_url" >&2
    exit 1
  fi
  printf '%s' "$tag"
}

verify_sha256() {
  file_path="$1"
  checksum_file="$2"
  archive_name="$3"

  expected="$(awk -v name="$archive_name" '$2 == name || $2 == ("*" name) { print $1; exit }' "$checksum_file")"
  if [ -z "$expected" ]; then
    printf 'error: checksum entry not found for %s\n' "$archive_name" >&2
    exit 1
  fi

  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file_path" | awk '{ print $1 }')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file_path" | awk '{ print $1 }')"
  elif command -v openssl >/dev/null 2>&1; then
    actual="$(openssl dgst -sha256 "$file_path" | awk '{ print $NF }')"
  else
    printf 'error: no SHA-256 tool found (tried sha256sum, shasum, openssl)\n' >&2
    exit 1
  fi

  if [ "$actual" != "$expected" ]; then
    printf 'error: SHA-256 mismatch for %s\n  expected: %s\n  actual:   %s\n' "$archive_name" "$expected" "$actual" >&2
    exit 1
  fi
}

need_cmd uname
need_cmd tar
need_cmd mktemp
need_cmd awk

OS="$(uname -s)"
ARCH="$(uname -m)"
case "${OS}:${ARCH}" in
  Darwin:arm64|Darwin:aarch64)
    TARGET="aarch64-apple-darwin"
    ;;
  Darwin:x86_64)
    TARGET="x86_64-apple-darwin"
    ;;
  Linux:x86_64|Linux:amd64)
    TARGET="x86_64-unknown-linux-gnu"
    ;;
  Linux:aarch64|Linux:arm64)
    TARGET="aarch64-unknown-linux-gnu"
    ;;
  *)
    printf 'error: unsupported platform %s/%s\n' "$OS" "$ARCH" >&2
    printf 'You can build from source instead:\n  cargo install --git https://github.com/%s medal-cli\n' "$REPO" >&2
    exit 1
    ;;
esac

if [ "$VERSION" = "latest" ]; then
  TAG="$(resolve_latest_tag)"
else
  case "$VERSION" in
    v*) TAG="$VERSION" ;;
    *) TAG="v${VERSION}" ;;
  esac
fi

ARCHIVE="medal-${TAG}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
TMP_DIR="$(mktemp -d)"

printf '==> Installing medal %s (%s)\n' "$TAG" "$TARGET"
download_file "${BASE_URL}/${ARCHIVE}" "${TMP_DIR}/${ARCHIVE}"
download_file "${BASE_URL}/SHA256SUMS.txt" "${TMP_DIR}/SHA256SUMS.txt"
verify_sha256 "${TMP_DIR}/${ARCHIVE}" "${TMP_DIR}/SHA256SUMS.txt" "$ARCHIVE"

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"

if [ -f "${TMP_DIR}/medal" ]; then
  BIN_SRC="${TMP_DIR}/medal"
elif [ -f "${TMP_DIR}/medal-${TAG}-${TARGET}/medal" ]; then
  BIN_SRC="${TMP_DIR}/medal-${TAG}-${TARGET}/medal"
else
  printf 'error: extracted archive did not contain medal binary\n' >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
TMP_DST="${INSTALL_DIR}/.medal.tmp.$$"
cp "$BIN_SRC" "$TMP_DST"
chmod 755 "$TMP_DST"
mv -f "$TMP_DST" "${INSTALL_DIR}/medal"

printf '==> Installed to %s/medal\n' "$INSTALL_DIR"
if "${INSTALL_DIR}/medal" --version >/dev/null 2>&1; then
  printf '==> Version: %s\n' "$("${INSTALL_DIR}/medal" --version)"
fi

case ":${PATH:-}:" in
  *":${INSTALL_DIR}:"*)
    ;;
  *)
    printf '\nAdd medal to your PATH:\n  export PATH="%s"\n' "${INSTALL_DIR}:\$PATH"
    ;;
esac

if [ "$OS" = "Linux" ] && ! command -v bwrap >/dev/null 2>&1; then
  printf '\nnote: bubblewrap (bwrap) was not found in PATH; install it for the default Linux OS sandbox.\n'
fi

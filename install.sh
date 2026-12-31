#!/bin/sh
set -eu

REPO="${MEDAL_REPO:-Sunmedalia/medal}"
INSTALL_DIR="${MEDAL_INSTALL_DIR:-}"
VERSION="${MEDAL_VERSION:-latest}"
INSTALL_SANDBOX="${MEDAL_INSTALL_SANDBOX:-1}"
SANDBOX_ONLY="${MEDAL_SANDBOX_ONLY:-0}"
TMP_DIR=""

usage() {
  cat <<'EOF'
Usage: install.sh [--version <tag>] [--dir <install_dir>] [--no-sandbox | --sandbox-only]

Options:
  -v, --version <tag>   Release tag to install (default: latest, e.g. v0.0.7)
  -d, --dir <dir>       Destination directory (default: ~/.local/bin, or ~/.medal/bin with --sandbox-only)
      --no-sandbox      Skip installing the Linux medal-bwrap sandbox helper
      --sandbox-only    Install only the Linux medal-bwrap sandbox helper
  -h, --help            Show this help message

Environment variables:
  MEDAL_VERSION          Release tag to install (default: latest, e.g. v0.0.7)
  MEDAL_INSTALL_DIR      Destination directory (default: ~/.local/bin, or ~/.medal/bin with --sandbox-only)
  MEDAL_REPO             GitHub repository (default: Sunmedalia/medal)
  MEDAL_INSTALL_SANDBOX  Set to 0 to skip Linux medal-bwrap installation (default: 1)
  MEDAL_SANDBOX_ONLY     Set to 1 to install only Linux medal-bwrap (default: 0)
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
    --no-sandbox)
      INSTALL_SANDBOX=0
      shift
      ;;
    --sandbox-only)
      SANDBOX_ONLY=1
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

if [ "$INSTALL_SANDBOX" = "0" ] && [ "$SANDBOX_ONLY" = "1" ]; then
  printf 'error: --no-sandbox and --sandbox-only cannot be used together\n' >&2
  exit 1
fi

if [ -z "$INSTALL_DIR" ]; then
  if [ "$SANDBOX_ONLY" = "1" ]; then
    INSTALL_DIR="${HOME}/.medal/bin"
  else
    INSTALL_DIR="${HOME}/.local/bin"
  fi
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
    effective_url="$(wget --spider -S -O /dev/null "$latest_url" 2>&1 | awk 'tolower($1) == "location:" { print $2 }' | tail -n 1 | tr -d '\r')"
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

has_checksum_entry() {
  checksum_file="$1"
  asset_name="$2"
  [ -n "$(awk -v name="$asset_name" '$2 == name || $2 == ("*" name) { print $1; exit }' "$checksum_file")" ]
}

verify_sha256() {
  file_path="$1"
  checksum_file="$2"
  asset_name="$3"

  expected="$(awk -v name="$asset_name" '$2 == name || $2 == ("*" name) { print $1; exit }' "$checksum_file")"
  if [ -z "$expected" ]; then
    printf 'error: checksum entry not found for %s\n' "$asset_name" >&2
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
    printf 'error: SHA-256 mismatch for %s\n  expected: %s\n  actual:   %s\n' "$asset_name" "$expected" "$actual" >&2
    exit 1
  fi
}

install_binary() {
  src_path="$1"
  dst_path="$2"
  dst_dir="$(dirname "$dst_path")"
  dst_base="$(basename "$dst_path")"

  mkdir -p "$dst_dir"
  tmp_dst="${dst_dir}/.${dst_base}.tmp.$$"
  cp "$src_path" "$tmp_dst"
  chmod 755 "$tmp_dst"
  mv -f "$tmp_dst" "$dst_path"
}

need_cmd uname
need_cmd mktemp
need_cmd awk

OS="$(uname -s)"
ARCH="$(uname -m)"
BWRAP_TARGET=""
case "${OS}:${ARCH}" in
  Darwin:arm64|Darwin:aarch64)
    TARGET="aarch64-apple-darwin"
    ;;
  Linux:x86_64|Linux:amd64)
    TARGET="x86_64-unknown-linux-gnu"
    BWRAP_TARGET="x86_64-unknown-linux-musl"
    ;;
  Linux:aarch64|Linux:arm64)
    TARGET="aarch64-unknown-linux-gnu"
    BWRAP_TARGET="aarch64-unknown-linux-musl"
    ;;
  *)
    printf 'error: unsupported platform %s/%s (prebuilt binaries target Linux x86_64, Linux ARM64, and macOS ARM64)\n' "$OS" "$ARCH" >&2
    printf 'You can build from source instead:\n  cargo install --git https://github.com/%s medal-cli\n' "$REPO" >&2
    exit 1
    ;;
esac

if [ "$OS" = "Darwin" ] && [ "$SANDBOX_ONLY" = "1" ]; then
  if [ -f /usr/bin/sandbox-exec ]; then
    printf '==> macOS uses built-in Seatbelt (/usr/bin/sandbox-exec); no extra sandbox download is required.\n'
  else
    printf 'warning: /usr/bin/sandbox-exec was not found on this macOS host.\n' >&2
  fi
  exit 0
fi

if [ "$VERSION" = "latest" ]; then
  TAG="$(resolve_latest_tag)"
else
  case "$VERSION" in
    v*) TAG="$VERSION" ;;
    *) TAG="v${VERSION}" ;;
  esac
fi

ASSET="medal-${TAG}-${TARGET}"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
TMP_DIR="$(mktemp -d)"

download_file "${BASE_URL}/SHA256SUMS.txt" "${TMP_DIR}/SHA256SUMS.txt"

if [ "$SANDBOX_ONLY" != "1" ]; then
  printf '==> Installing medal %s (%s)\n' "$TAG" "$TARGET"
  download_file "${BASE_URL}/${ASSET}" "${TMP_DIR}/${ASSET}"
  verify_sha256 "${TMP_DIR}/${ASSET}" "${TMP_DIR}/SHA256SUMS.txt" "$ASSET"
  install_binary "${TMP_DIR}/${ASSET}" "${INSTALL_DIR}/medal"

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
fi

WANT_SANDBOX=0
if [ "$INSTALL_SANDBOX" != "0" ] || [ "$SANDBOX_ONLY" = "1" ]; then
  WANT_SANDBOX=1
fi

if [ "$OS" = "Darwin" ]; then
  if [ -f /usr/bin/sandbox-exec ]; then
    printf '==> OS sandbox: macOS built-in Seatbelt (/usr/bin/sandbox-exec) — no extra download required\n'
  else
    printf '\nwarning: /usr/bin/sandbox-exec was not found; pass --no-sandbox only for trusted workspaces.\n' >&2
  fi
elif [ "$OS" = "Linux" ] && [ "$WANT_SANDBOX" = "1" ]; then
  BWRAP_ASSET="medal-bwrap-${TAG}-${BWRAP_TARGET}"
  if has_checksum_entry "${TMP_DIR}/SHA256SUMS.txt" "$BWRAP_ASSET"; then
    printf '==> Installing Linux sandbox %s (%s)\n' "$TAG" "$BWRAP_ASSET"
    download_file "${BASE_URL}/${BWRAP_ASSET}" "${TMP_DIR}/${BWRAP_ASSET}"
    verify_sha256 "${TMP_DIR}/${BWRAP_ASSET}" "${TMP_DIR}/SHA256SUMS.txt" "$BWRAP_ASSET"
    install_binary "${TMP_DIR}/${BWRAP_ASSET}" "${INSTALL_DIR}/medal-bwrap"
    printf '==> Installed Linux sandbox to %s/medal-bwrap\n' "$INSTALL_DIR"

    if [ ! -f /usr/bin/bwrap ]; then
      if ! "${INSTALL_DIR}/medal-bwrap" --ro-bind / / --unshare-pid --proc /proc -- /bin/sh -c true >/dev/null 2>&1; then
        if [ -r /proc/sys/kernel/apparmor_restrict_unprivileged_userns ] && [ "$(cat /proc/sys/kernel/apparmor_restrict_unprivileged_userns 2>/dev/null || printf '0')" = "1" ]; then
          printf '\nnote: kernel apparmor_restrict_unprivileged_userns=1 blocked %s/medal-bwrap; on Ubuntu 24.04+ install distro bubblewrap (/usr/bin/bwrap) or add an AppArmor profile for medal-bwrap.\n' "$INSTALL_DIR"
        fi
      fi
    fi
  elif [ "$SANDBOX_ONLY" = "1" ]; then
    printf 'error: release %s does not include prebuilt %s\n' "$TAG" "$BWRAP_ASSET" >&2
    exit 1
  elif ! command -v bwrap >/dev/null 2>&1 && ! command -v medal-bwrap >/dev/null 2>&1; then
    printf '\nnote: bubblewrap (bwrap) was not found in PATH and release %s has no hosted medal-bwrap asset; run '\''medal sandbox install'\'' or install bubblewrap.\n' "$TAG"
  fi
fi

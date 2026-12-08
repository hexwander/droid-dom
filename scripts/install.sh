#!/usr/bin/env bash
set -euo pipefail

REPO="${DROIDDOM_REPO:-hexwander/droid-dom}"
VERSION="${DROIDDOM_VERSION:-latest}"
INSTALL_DIR="${HOME}/.droiddom/bin"
mkdir -p "${INSTALL_DIR}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}" in
  Darwin) PLATFORM="macos" ;;
  Linux)  PLATFORM="linux" ;;
  *) echo "Unsupported OS: ${OS} (use scripts/install.ps1 on Windows)" >&2; exit 1 ;;
esac

case "${ARCH}" in
  arm64|aarch64) ARCH_TAG="aarch64" ;;
  x86_64|amd64)  ARCH_TAG="x86_64" ;;
  *) echo "Unsupported architecture: ${ARCH}" >&2; exit 1 ;;
esac

if [ "${PLATFORM}" = "linux" ] && [ "${ARCH_TAG}" = "aarch64" ]; then
  echo "Error: Prebuilt Linux aarch64/arm64 release archives are not currently published." >&2
  echo "Published Unix release targets: macos-aarch64, macos-x86_64, linux-x86_64." >&2
  echo "" >&2
  echo "Build from source instead (requires Rust stable, JDK 17+, and Android SDK d8/android.jar):" >&2
  echo "  git clone https://github.com/${REPO}.git && cd droid-dom" >&2
  echo "  bash scripts/build-agent.sh && cargo build --release" >&2
  exit 1
fi

ASSET="droiddom-${PLATFORM}-${ARCH_TAG}.tar.gz"
if [ "${VERSION}" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi
URL="${BASE_URL}/${ASSET}"
SUMS_URL="${BASE_URL}/SHA256SUMS.txt"

TMP_DIR="$(mktemp -d)"
STAGE_TAG=".droiddom-stage.$$"
cleanup() {
  rm -rf "${TMP_DIR}"
  rm -f "${INSTALL_DIR}/"*"${STAGE_TAG}" 2>/dev/null || true
}
trap cleanup EXIT

TMP_TAR="${TMP_DIR}/${ASSET}"
TMP_SUMS="${TMP_DIR}/SHA256SUMS.txt"
EXTRACT_DIR="${TMP_DIR}/extract"
mkdir -p "${EXTRACT_DIR}"

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print tolower($1)}'
  else
    echo "Error: neither sha256sum nor shasum is available to verify archive integrity" >&2
    return 1
  fi
}

install_atomic() {
  local src="$1"
  local dst_name="$2"
  local mode="$3"
  local staged="${INSTALL_DIR}/${dst_name}${STAGE_TAG}"
  cp "${src}" "${staged}"
  chmod "${mode}" "${staged}"
  mv -f "${staged}" "${INSTALL_DIR}/${dst_name}"
}

echo "Downloading ${ASSET} from ${REPO} (${VERSION})..."
curl -fsSL --proto '=https' --tlsv1.2 --retry 3 --retry-delay 2 "${URL}" -o "${TMP_TAR}"

if [ "${DROIDDOM_SKIP_CHECKSUM:-0}" != "1" ]; then
  if curl -fsSL --proto '=https' --tlsv1.2 --retry 2 --retry-delay 1 "${SUMS_URL}" -o "${TMP_SUMS}"; then
    EXPECTED_SHA="$(awk -v target="${ASSET}" '{
      file=$2
      sub(/^\*/, "", file)
      sub(/^\.\//, "", file)
      if (file == target) { print tolower($1); exit }
    }' "${TMP_SUMS}")"
    if [ -z "${EXPECTED_SHA}" ]; then
      echo "Error: ${ASSET} not found in SHA256SUMS.txt; refusing unverified install." >&2
      exit 1
    fi
    ACTUAL_SHA="$(sha256_file "${TMP_TAR}")"
    if [ "${ACTUAL_SHA}" != "${EXPECTED_SHA}" ]; then
      echo "Error: SHA-256 mismatch for ${ASSET}!" >&2
      echo "  Expected: ${EXPECTED_SHA}" >&2
      echo "  Actual  : ${ACTUAL_SHA}" >&2
      exit 1
    fi
    echo "Verified SHA-256 (${ACTUAL_SHA})"
  else
    echo "Error: failed to fetch SHA256SUMS.txt from ${SUMS_URL} (set DROIDDOM_SKIP_CHECKSUM=1 only if intentionally bypassing verification)." >&2
    exit 1
  fi
fi

tar -xzf "${TMP_TAR}" -C "${EXTRACT_DIR}"

if [ ! -s "${EXTRACT_DIR}/droiddom" ]; then
  echo "Error: extracted archive is missing droiddom binary" >&2
  exit 1
fi

install_atomic "${EXTRACT_DIR}/droiddom" "droiddom" 755

BUNDLED_ADB_READY=0
if [ -s "${EXTRACT_DIR}/adb" ]; then
  install_atomic "${EXTRACT_DIR}/adb" "adb" 755
  BUNDLED_ADB_READY=1
fi

for extra in ADB-NOTICE.txt SKILL.md README.md LICENSE; do
  if [ -f "${EXTRACT_DIR}/${extra}" ]; then
    install_atomic "${EXTRACT_DIR}/${extra}" "${extra}" 644
  fi
done

echo "Installed -> ${INSTALL_DIR}/droiddom"
if [ "${BUNDLED_ADB_READY}" -eq 1 ]; then
  echo "Bundled ADB -> ${INSTALL_DIR}/adb (automatic fallback; system/SDK ADB takes priority if installed)"
else
  echo "ADB fallback -> run '\"${INSTALL_DIR}/droiddom\" setup-adb' if Android Platform-Tools is not installed"
fi
echo ""
echo "Verify right now (works before reloading PATH):"
echo "  \"${INSTALL_DIR}/droiddom\" doctor --host-only"
echo ""
echo "Add to PATH for future shells (add to ~/.zshrc or ~/.bashrc):"
echo "  export PATH=\"\${HOME}/.droiddom/bin:\${PATH}\""
echo ""
echo "Quickstart:"
echo "  droiddom doctor --host-only      # Verify resolved ADB without needing a phone attached"
echo "  droiddom doctor                  # Full ADB + device daemon readiness check"
echo "  droiddom setup-adb               # Download or refresh managed Platform-Tools if needed"
echo "  droiddom --visual connect all    # Writes SKILL.md + managed MCP configs (prints manual claude mcp add for Claude Code)"
echo "  droiddom live                    # Open transparent desktop overlay"

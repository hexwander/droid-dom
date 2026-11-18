#!/usr/bin/env bash
set -euo pipefail

REPO="${DROIDDOM_REPO:-hexwander/droid-dom}"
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

ASSET="droiddom-${PLATFORM}-${ARCH_TAG}.tar.gz"
URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
TMP_TAR="$(mktemp)"

echo "Downloading ${ASSET} from ${REPO}..."
curl -fsSL "${URL}" -o "${TMP_TAR}"
tar -xzf "${TMP_TAR}" -C "${INSTALL_DIR}"
rm -f "${TMP_TAR}"
chmod +x "${INSTALL_DIR}/droiddom"

echo "Installed -> ${INSTALL_DIR}/droiddom"
echo ""
echo "Add to PATH if needed:"
echo "  export PATH=\"\${HOME}/.droiddom/bin:\${PATH}\""
echo ""
echo "Quickstart:"
echo "  droiddom doctor                  # Check ADB and resident daemon latency"
echo "  droiddom --visual connect all    # Configure installed coding agents"
echo "  droiddom live                    # Open transparent desktop overlay"

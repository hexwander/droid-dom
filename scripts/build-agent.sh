#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SDK_ROOT="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"

if [[ -z "${SDK_ROOT}" ]]; then
  echo "[DroidDOM] Error: ANDROID_HOME or ANDROID_SDK_ROOT must be set to build droiddom-agent.jar from source." >&2
  exit 1
fi

# Auto-pick highest installed Android platform & build-tools version
ANDROID_JAR="$(ls -1d "${SDK_ROOT}"/platforms/android-*/android.jar 2>/dev/null | sort -V | tail -n 1)"
D8_BIN="$(ls -1 "${SDK_ROOT}"/build-tools/*/d8 2>/dev/null | sort -V | tail -n 1)"

if [[ ! -f "${ANDROID_JAR}" || ! -x "${D8_BIN}" ]]; then
  echo "[DroidDOM] Error: Could not locate android.jar or d8 inside ${SDK_ROOT}." >&2
  exit 1
fi

CLASSES_DIR="${ROOT_DIR}/agent/build/classes"
OUT_JAR="${ROOT_DIR}/agent/build/droiddom-agent.jar"

rm -rf "${CLASSES_DIR}"
mkdir -p "${CLASSES_DIR}"

JAVA_FILES=()
while IFS= read -r f; do
  JAVA_FILES+=("${f}")
done < <(find "${ROOT_DIR}/agent/src" -name "*.java" | sort)

if [[ ${#JAVA_FILES[@]} -eq 0 ]]; then
  echo "[DroidDOM] Error: No Java sources found under ${ROOT_DIR}/agent/src." >&2
  exit 1
fi

echo "[DroidDOM] Compiling ${#JAVA_FILES[@]} Java sources against $(basename "$(dirname "${ANDROID_JAR}")")..."
javac --release 11 -encoding UTF-8 -cp "${ANDROID_JAR}" -d "${CLASSES_DIR}" "${JAVA_FILES[@]}"

CLASS_FILES=()
while IFS= read -r f; do
  CLASS_FILES+=("${f}")
done < <(find "${CLASSES_DIR}" -name "*.class" | sort)

if [[ ${#CLASS_FILES[@]} -eq 0 ]]; then
  echo "[DroidDOM] Error: No .class files produced under ${CLASSES_DIR}." >&2
  exit 1
fi

echo "[DroidDOM] Packaging ${#CLASS_FILES[@]} class files with d8 -> droiddom-agent.jar..."
"${D8_BIN}" --min-api 26 --release --lib "${ANDROID_JAR}" --output "${OUT_JAR}" "${CLASS_FILES[@]}"

echo "[DroidDOM] Built ${OUT_JAR} ($(wc -c < "${OUT_JAR}") bytes)"

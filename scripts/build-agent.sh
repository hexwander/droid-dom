#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SDK_ROOT="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"

if [[ -z "${SDK_ROOT}" ]]; then
  echo "[DroidDOM] Error: ANDROID_HOME or ANDROID_SDK_ROOT must be set to build droiddom-agent.jar from source." >&2
  exit 1
fi

pick_highest_platform_jar() {
  local platforms_dir="$1"
  local best_jar=""
  local best_has_num=-1 best_major=-1 best_minor=-1 best_ext=-1 best_stable=-1 best_raw=""
  local dir name has_num major minor ext stable suffix
  shopt -s nullglob
  for dir in "${platforms_dir}"/android-*; do
    [[ -d "${dir}" && -f "${dir}/android.jar" ]] || continue
    name="$(basename "${dir}")"
    has_num=0; major=0; minor=0; ext=0; stable=0
    if [[ "${name}" =~ ^android-([0-9]+)(\.([0-9]+))?(-ext([0-9]+))?(.*)$ ]]; then
      has_num=1
      major=$((10#${BASH_REMATCH[1]}))
      if [[ -n "${BASH_REMATCH[3]}" ]]; then minor=$((10#${BASH_REMATCH[3]})); fi
      if [[ -n "${BASH_REMATCH[5]}" ]]; then ext=$((10#${BASH_REMATCH[5]})); fi
      suffix="${BASH_REMATCH[6]}"
      if [[ -z "${suffix}" ]]; then stable=1; fi
    fi
    if (( has_num > best_has_num )) \
      || (( has_num == best_has_num && major > best_major )) \
      || (( has_num == best_has_num && major == best_major && minor > best_minor )) \
      || (( has_num == best_has_num && major == best_major && minor == best_minor && ext > best_ext )) \
      || (( has_num == best_has_num && major == best_major && minor == best_minor && ext == best_ext && stable > best_stable )) \
      || { (( has_num == best_has_num && major == best_major && minor == best_minor && ext == best_ext && stable == best_stable )) && [[ "${name}" > "${best_raw}" ]]; }; then
      best_has_num=${has_num}; best_major=${major}; best_minor=${minor}; best_ext=${ext}; best_stable=${stable}; best_raw="${name}"
      best_jar="${dir}/android.jar"
    fi
  done
  shopt -u nullglob
  printf '%s' "${best_jar}"
}

pick_highest_d8_bin() {
  local bt_dir="$1"
  local best_bin=""
  local best_has_num=-1 best_major=-1 best_minor=-1 best_patch=-1 best_stable=-1 best_raw=""
  local dir name has_num major minor patch stable suffix
  shopt -s nullglob
  for dir in "${bt_dir}"/*; do
    [[ -d "${dir}" && -x "${dir}/d8" ]] || continue
    name="$(basename "${dir}")"
    has_num=0; major=0; minor=0; patch=0; stable=0
    if [[ "${name}" =~ ^([0-9]+)(\.([0-9]+))?(\.([0-9]+))?(.*)$ ]]; then
      has_num=1
      major=$((10#${BASH_REMATCH[1]}))
      if [[ -n "${BASH_REMATCH[3]}" ]]; then minor=$((10#${BASH_REMATCH[3]})); fi
      if [[ -n "${BASH_REMATCH[5]}" ]]; then patch=$((10#${BASH_REMATCH[5]})); fi
      suffix="${BASH_REMATCH[6]}"
      if [[ -z "${suffix}" ]]; then stable=1; fi
    fi
    if (( has_num > best_has_num )) \
      || (( has_num == best_has_num && major > best_major )) \
      || (( has_num == best_has_num && major == best_major && minor > best_minor )) \
      || (( has_num == best_has_num && major == best_major && minor == best_minor && patch > best_patch )) \
      || (( has_num == best_has_num && major == best_major && minor == best_minor && patch == best_patch && stable > best_stable )) \
      || { (( has_num == best_has_num && major == best_major && minor == best_minor && patch == best_patch && stable == best_stable )) && [[ "${name}" > "${best_raw}" ]]; }; then
      best_has_num=${has_num}; best_major=${major}; best_minor=${minor}; best_patch=${patch}; best_stable=${stable}; best_raw="${name}"
      best_bin="${dir}/d8"
    fi
  done
  shopt -u nullglob
  printf '%s' "${best_bin}"
}

# Auto-pick highest installed Android platform & build-tools version by parsed numeric version tuple
ANDROID_JAR="$(pick_highest_platform_jar "${SDK_ROOT}/platforms")"
D8_BIN="$(pick_highest_d8_bin "${SDK_ROOT}/build-tools")"

if [[ ! -f "${ANDROID_JAR}" || ! -x "${D8_BIN}" ]]; then
  echo "[DroidDOM] Error: Could not locate android.jar or d8 inside ${SDK_ROOT}." >&2
  exit 1
fi

BUILD_DIR="${ROOT_DIR}/agent/build"
OUT_JAR="${BUILD_DIR}/droiddom-agent.jar"
mkdir -p "${BUILD_DIR}"

WORK_DIR="$(mktemp -d "${BUILD_DIR}/.tmp-build-XXXXXX")"
cleanup() {
  rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

CLASSES_DIR="${WORK_DIR}/classes"
TMP_JAR="${WORK_DIR}/droiddom-agent.jar"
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
"${D8_BIN}" --min-api 26 --release --lib "${ANDROID_JAR}" --output "${TMP_JAR}" "${CLASS_FILES[@]}"
if [[ ! -s "${TMP_JAR}" ]]; then
  echo "[DroidDOM] Error: d8 did not produce a non-empty jar at ${TMP_JAR}." >&2
  exit 1
fi
mv -f "${TMP_JAR}" "${OUT_JAR}"

echo "[DroidDOM] Built ${OUT_JAR} ($(wc -c < "${OUT_JAR}") bytes)"

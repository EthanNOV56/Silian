#!/usr/bin/env bash
set -euo pipefail

# Silian single-plugin release builder & atomic hot-update helper.
# Usage:
#   ./scripts/build-plugin.sh <crate-name> [target-bin-dir] [--bin <bin-name>] [--target <rust-target>] [--restart <plugin_id>]
#
# Environment variables (required only when --restart <plugin_id> is passed):
#   SILIAN_ADMIN_URL     Admin HTTP base URL (e.g. http://127.0.0.1:8174)
#   SILIAN_ADMIN_TOKEN   Admin Bearer token (never echoed)
# Optional:
#   SILIAN_PLUGINS_BIN_DIR  Default install directory if [target-bin-dir] is omitted

usage() {
  cat <<'EOF'
Usage:
  ./scripts/build-plugin.sh <crate-name> [target-bin-dir] [--bin <bin-name>] [--target <rust-target>] [--restart <plugin_id>]

Options:
  --bin <bin-name>        Cargo binary target name (defaults to <crate-name>)
  --target <rust-target>  Optional Rust compilation target triple (e.g. x86_64-unknown-linux-musl)
  --restart <plugin_id>   Trigger Admin API hot restart after atomic install
                          (requires SILIAN_ADMIN_URL and SILIAN_ADMIN_TOKEN)
  -h, --help              Show this help message
EOF
}

CRATE=""
TARGET_DIR=""
BIN_NAME=""
RUST_TARGET=""
RESTART_PLUGIN_ID=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --bin)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "[build-plugin] ERROR: --bin requires a non-empty binary name" >&2
        exit 2
      fi
      BIN_NAME="$2"
      shift 2
      ;;
    --target)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "[build-plugin] ERROR: --target requires a non-empty Rust target triple" >&2
        exit 2
      fi
      RUST_TARGET="$2"
      shift 2
      ;;
    --restart)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "[build-plugin] ERROR: --restart requires a non-empty plugin_id" >&2
        exit 2
      fi
      RESTART_PLUGIN_ID="$2"
      shift 2
      ;;
    --*)
      echo "[build-plugin] ERROR: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [[ -z "${CRATE}" ]]; then
        CRATE="$1"
      elif [[ -z "${TARGET_DIR}" ]]; then
        TARGET_DIR="$1"
      else
        echo "[build-plugin] ERROR: unexpected positional argument: $1" >&2
        usage >&2
        exit 2
      fi
      shift
      ;;
  esac
done

if [[ -z "${CRATE}" ]]; then
  echo "[build-plugin] ERROR: missing required <crate-name>" >&2
  usage >&2
  exit 2
fi

if [[ -z "${BIN_NAME}" ]]; then
  BIN_NAME="${CRATE}"
fi

if [[ -z "${TARGET_DIR}" && -n "${SILIAN_PLUGINS_BIN_DIR:-}" ]]; then
  TARGET_DIR="${SILIAN_PLUGINS_BIN_DIR}"
fi

if [[ ! "${CRATE}" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]]; then
  echo "[build-plugin] ERROR: invalid crate name: ${CRATE}" >&2
  exit 2
fi

if [[ ! "${BIN_NAME}" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]]; then
  echo "[build-plugin] ERROR: invalid binary name: ${BIN_NAME}" >&2
  exit 2
fi

if [[ -n "${RESTART_PLUGIN_ID}" && ! "${RESTART_PLUGIN_ID}" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]]; then
  echo "[build-plugin] ERROR: invalid plugin_id for --restart: ${RESTART_PLUGIN_ID}" >&2
  exit 2
fi

if [[ -n "${RESTART_PLUGIN_ID}" ]]; then
  if [[ -z "${SILIAN_ADMIN_URL:-}" || -z "${SILIAN_ADMIN_TOKEN:-}" ]]; then
    echo "[build-plugin] ERROR: --restart requires SILIAN_ADMIN_URL and SILIAN_ADMIN_TOKEN" >&2
    exit 1
  fi
  if ! command -v curl >/dev/null 2>&1; then
    echo "[build-plugin] ERROR: curl is required when --restart is specified" >&2
    exit 1
  fi
fi

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "${REPO_ROOT}"

CARGO_ARGS=(build --release --locked -p "${CRATE}" --bin "${BIN_NAME}")
TARGET_ROOT="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
if [[ -n "${RUST_TARGET}" ]]; then
  CARGO_ARGS+=(--target "${RUST_TARGET}")
  BUILT_BIN="${TARGET_ROOT}/${RUST_TARGET}/release/${BIN_NAME}"
else
  BUILT_BIN="${TARGET_ROOT}/release/${BIN_NAME}"
fi

echo "[build-plugin] Building crate='${CRATE}' bin='${BIN_NAME}'${RUST_TARGET:+ target='${RUST_TARGET}'}..."
cargo "${CARGO_ARGS[@]}"

if [[ ! -f "${BUILT_BIN}" ]]; then
  echo "[build-plugin] ERROR: expected binary not found after build: ${BUILT_BIN}" >&2
  exit 1
fi

if command -v ldd >/dev/null 2>&1; then
  LDD_OUT="$(ldd "${BUILT_BIN}" 2>&1 || true)"
  if echo "${LDD_OUT}" | grep -qiE 'not a dynamic executable|statically linked'; then
    echo "[build-plugin] OK: ${BIN_NAME} is statically linked (zero dynamic libssl/libcrypto)"
  else
    if echo "${LDD_OUT}" | grep -qiE 'libssl|libcrypto'; then
      echo "[build-plugin] FAIL: ${BUILT_BIN} dynamically links forbidden OpenSSL libraries (libssl/libcrypto)" >&2
      echo "${LDD_OUT}" >&2
      exit 1
    fi
    echo "[build-plugin] OK: ${BIN_NAME} verified zero libssl/libcrypto dynamic linkage"
  fi
else
  echo "[build-plugin] WARN: ldd not available; skipped dynamic linkage verification"
fi

if [[ -n "${TARGET_DIR}" ]]; then
  mkdir -p "${TARGET_DIR}"
  TMP_FILE="${TARGET_DIR}/.${BIN_NAME}.tmp.$$"
  DEST_FILE="${TARGET_DIR}/${BIN_NAME}"
  trap 'rm -f "${TMP_FILE}"' EXIT
  cp -f "${BUILT_BIN}" "${TMP_FILE}"
  chmod 0755 "${TMP_FILE}"
  mv -f "${TMP_FILE}" "${DEST_FILE}"
  trap - EXIT
  echo "[build-plugin] Atomically installed: ${DEST_FILE}"
else
  echo "[build-plugin] Build complete (no target-bin-dir given): ${BUILT_BIN}"
fi

if [[ -n "${RESTART_PLUGIN_ID}" ]]; then
  RESTART_URL="${SILIAN_ADMIN_URL%/}/api/admin/plugins/${RESTART_PLUGIN_ID}/restart"
  echo "[build-plugin] Requesting hot restart for plugin '${RESTART_PLUGIN_ID}' via ${RESTART_URL}"
  curl -fsS -X POST \
    -H "Authorization: Bearer ${SILIAN_ADMIN_TOKEN}" \
    "${RESTART_URL}"
  printf '\n'
  echo "[build-plugin] Hot restart succeeded for plugin '${RESTART_PLUGIN_ID}'"
fi

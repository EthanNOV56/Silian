#!/usr/bin/env bash
set -euo pipefail

# Silian One-Command Human & AI-Agent Quickstart
#
# Usage:
#   ./scripts/quickstart.sh                  # Build if needed + start Admin WebUI (:8174) & WebChat (:8173)
#   ./scripts/quickstart.sh --check          # Non-interactive preflight environment check
#   ./scripts/quickstart.sh --build-only     # Non-interactive build (Admin WebUI + release binary)
#   ./scripts/quickstart.sh --debug          # Use faster debug binary (works with default or --build-only)
#   ./scripts/quickstart.sh --admin-bind <addr> --webchat-bind <addr>
#   ./scripts/quickstart.sh --help

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "${REPO_ROOT}"

MODE="run"
PROFILE="release"
ADMIN_BIND="${SILIAN_ADMIN_BIND:-127.0.0.1:8174}"
WEBCHAT_BIND="${SILIAN_WEBCHAT_BIND:-127.0.0.1:8173}"
STATE_DIR="${REPO_ROOT}/.silian-quickstart"
ENV_FILE="${STATE_DIR}/.env"
WEBUI_DIR="${REPO_ROOT}/crates/admin/web"
WEBUI_DIST_INDEX="${WEBUI_DIR}/dist/index.html"

usage() {
  cat <<'EOF'
Silian Quickstart — Zero-friction local launch (Admin WebUI + WebChat on one runtime)

Usage:
  ./scripts/quickstart.sh [OPTIONS]

Options:
  --check                  Run non-interactive preflight checks (rustc, cargo, node, pnpm, docker, dist)
  --build-only             Build Admin WebUI + Rust binary without starting the server
  --debug                  Use debug profile (`cargo build --locked`) instead of `--release`
  --admin-bind <addr>      Admin WebUI bind address (default: 127.0.0.1:8174)
  --webchat-bind <addr>    WebChat bind address (default: 127.0.0.1:8173)
  -h, --help               Show this help message

State & Credentials:
  Runtime data:  .silian-quickstart/data/      (gitignored)
  Admin token:   .silian-quickstart/.env       (chmod 0600, gitignored; auto-generated if unset)
  Persona/World: personas/example + worlds/example (neutral example persona "林微")
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check)
      MODE="check"
      shift
      ;;
    --build-only)
      MODE="build"
      shift
      ;;
    --debug)
      PROFILE="debug"
      shift
      ;;
    --admin-bind)
      if [[ $# -lt 2 ]]; then
        echo "[quickstart] ERROR: --admin-bind requires a value" >&2
        exit 2
      fi
      ADMIN_BIND="$2"
      shift 2
      ;;
    --webchat-bind)
      if [[ $# -lt 2 ]]; then
        echo "[quickstart] ERROR: --webchat-bind requires a value" >&2
        exit 2
      fi
      WEBCHAT_BIND="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "[quickstart] ERROR: unknown option: $1 (try --help)" >&2
      exit 2
      ;;
  esac
done

run_check() {
  local pass=0
  local warn=0
  local fail=0
  local dist_ready=false

  echo "Silian Quickstart Preflight Check (${REPO_ROOT})"
  echo "------------------------------------------------------------"

  if [[ -f "${WEBUI_DIST_INDEX}" ]]; then
    dist_ready=true
    printf '  [PASS] webui-dist : %s exists\n' "crates/admin/web/dist/index.html"
    pass=$((pass + 1))
  else
    printf '  [WARN] webui-dist : crates/admin/web/dist/index.html not built yet (will build with pnpm)\n'
    warn=$((warn + 1))
  fi

  if command -v rustc >/dev/null 2>&1; then
    local rustc_ver
    rustc_ver="$(rustc --version)"
    printf '  [PASS] rustc      : %s\n' "${rustc_ver}"
    pass=$((pass + 1))
  else
    printf '  [FAIL] rustc      : not found (install Rust >= 1.85 via https://rustup.rs)\n'
    fail=$((fail + 1))
  fi

  if command -v cargo >/dev/null 2>&1; then
    local cargo_ver
    cargo_ver="$(cargo --version)"
    printf '  [PASS] cargo      : %s\n' "${cargo_ver}"
    pass=$((pass + 1))
  else
    printf '  [FAIL] cargo      : not found (install Rust >= 1.85 via https://rustup.rs)\n'
    fail=$((fail + 1))
  fi

  if command -v node >/dev/null 2>&1; then
    local node_ver
    node_ver="$(node --version)"
    printf '  [PASS] node       : %s\n' "${node_ver}"
    pass=$((pass + 1))
  elif [[ "${dist_ready}" == "true" ]]; then
    printf '  [WARN] node       : not found (optional because crates/admin/web/dist/index.html already exists)\n'
    warn=$((warn + 1))
  else
    printf '  [FAIL] node       : not found (required to build crates/admin/web; Node 22+ recommended)\n'
    fail=$((fail + 1))
  fi

  if command -v pnpm >/dev/null 2>&1; then
    local pnpm_ver
    pnpm_ver="$(pnpm --version)"
    printf '  [PASS] pnpm       : %s\n' "${pnpm_ver}"
    pass=$((pass + 1))
  elif [[ "${dist_ready}" == "true" ]]; then
    printf '  [WARN] pnpm       : not found (optional because crates/admin/web/dist/index.html already exists)\n'
    warn=$((warn + 1))
  else
    printf '  [FAIL] pnpm       : not found (required to build crates/admin/web; run `corepack enable` or `npm i -g pnpm`)\n'
    fail=$((fail + 1))
  fi

  if command -v openssl >/dev/null 2>&1; then
    local ssl_ver
    ssl_ver="$(openssl version)"
    printf '  [PASS] csprng     : %s\n' "${ssl_ver}"
    pass=$((pass + 1))
  elif command -v python3 >/dev/null 2>&1; then
    local py_ver
    py_ver="$(python3 --version)"
    printf '  [PASS] csprng     : %s (secrets fallback)\n' "${py_ver}"
    pass=$((pass + 1))
  else
    printf '  [FAIL] csprng     : neither openssl nor python3 found for token generation\n'
    fail=$((fail + 1))
  fi

  if command -v docker >/dev/null 2>&1; then
    local docker_ver
    docker_ver="$(docker --version)"
    printf '  [PASS] docker     : %s (optional; required only for deploy/docker)\n' "${docker_ver}"
    pass=$((pass + 1))
  else
    printf '  [WARN] docker     : not found (optional; native quickstart does not need Docker)\n'
    warn=$((warn + 1))
  fi

  if [[ -f "${REPO_ROOT}/personas/example/persona_origin.toml" && -f "${REPO_ROOT}/worlds/example/world_map.toml" ]]; then
    printf '  [PASS] examples   : personas/example + worlds/example present\n'
    pass=$((pass + 1))
  else
    printf '  [FAIL] examples   : personas/example/persona_origin.toml or worlds/example/world_map.toml missing\n'
    fail=$((fail + 1))
  fi

  echo "------------------------------------------------------------"
  printf 'Summary: PASS=%d  WARN=%d  FAIL=%d\n' "${pass}" "${warn}" "${fail}"
  if [[ "${fail}" -gt 0 ]]; then
    echo "[quickstart] Preflight FAILED — resolve the [FAIL] items above before building." >&2
    return 1
  fi
  echo "[quickstart] Preflight OK — ready to run ./scripts/quickstart.sh"
  return 0
}

ensure_webui_dist() {
  local force_build="${1:-false}"
  if [[ "${force_build}" == "false" && -f "${WEBUI_DIST_INDEX}" ]]; then
    return 0
  fi
  if ! command -v pnpm >/dev/null 2>&1; then
    if [[ -f "${WEBUI_DIST_INDEX}" ]]; then
      echo "[quickstart] pnpm not found; reusing existing crates/admin/web/dist/index.html"
      return 0
    fi
    echo "[quickstart] ERROR: crates/admin/web/dist/index.html is missing and pnpm is not installed." >&2
    echo "[quickstart] Install Node 22 + pnpm, or run ./scripts/quickstart.sh --check for details." >&2
    exit 1
  fi
  echo "[quickstart] Building embedded Admin WebUI (crates/admin/web) ..."
  (
    cd "${WEBUI_DIR}"
    pnpm install --frozen-lockfile
    pnpm run build
  )
}

build_binary() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "[quickstart] ERROR: cargo not found. Install Rust >= 1.85 via https://rustup.rs" >&2
    exit 1
  fi
  if [[ "${PROFILE}" == "debug" ]]; then
    echo "[quickstart] Building silian (debug profile) ..."
    cargo build --locked
    BIN_PATH="${REPO_ROOT}/target/debug/silian"
  else
    echo "[quickstart] Building silian (release profile) ..."
    cargo build --release --locked
    BIN_PATH="${REPO_ROOT}/target/release/silian"
  fi
}

generate_token() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 24
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import secrets; print(secrets.token_hex(24))'
  else
    echo "[quickstart] ERROR: neither openssl nor python3 is available to generate SILIAN_ADMIN_TOKEN" >&2
    exit 1
  fi
}

ensure_quickstart_env() {
  mkdir -p "${STATE_DIR}/data"
  chmod 0700 "${STATE_DIR}" "${STATE_DIR}/data"

  if [[ -n "${SILIAN_ADMIN_TOKEN:-}" ]]; then
    if [[ ${#SILIAN_ADMIN_TOKEN} -lt 16 ]]; then
      echo "[quickstart] ERROR: SILIAN_ADMIN_TOKEN in environment is shorter than 16 bytes." >&2
      exit 1
    fi
    TOKEN_SOURCE="environment variable SILIAN_ADMIN_TOKEN"
    return 0
  fi

  if [[ -f "${ENV_FILE}" ]]; then
    chmod 0600 "${ENV_FILE}"
    # shellcheck disable=SC1090
    source "${ENV_FILE}"
    if [[ -n "${SILIAN_ADMIN_TOKEN:-}" && ${#SILIAN_ADMIN_TOKEN} -ge 16 ]]; then
      TOKEN_SOURCE="${ENV_FILE}"
      return 0
    fi
  fi

  local fresh_token
  fresh_token="$(generate_token)"
  (
    umask 077
    printf 'SILIAN_ADMIN_TOKEN=%s\n' "${fresh_token}" > "${ENV_FILE}"
  )
  chmod 0600 "${ENV_FILE}"
  export SILIAN_ADMIN_TOKEN="${fresh_token}"
  TOKEN_SOURCE="${ENV_FILE} (newly generated, mode 0600)"
}

case "${MODE}" in
  check)
    run_check
    exit $?
    ;;
  build)
    ensure_webui_dist true
    build_binary
    echo "[quickstart] Build complete: ${BIN_PATH}"
    exit 0
    ;;
  run)
    ensure_webui_dist false
    build_binary
    ensure_quickstart_env

    export SILIAN_DATA_DIR="${STATE_DIR}/data"
    export SILIAN_ADMIN_BIND="${ADMIN_BIND}"
    export SILIAN_PERSONA_DIR="${REPO_ROOT}/personas/example"
    export SILIAN_WORLD_DIR="${REPO_ROOT}/worlds/example"

    echo ""
    echo "============================================================"
    echo "  Silian Quickstart"
    echo "============================================================"
    echo "  Admin WebUI : http://${ADMIN_BIND}"
    echo "  WebChat     : http://${WEBCHAT_BIND}"
    echo "  Data Dir    : ${SILIAN_DATA_DIR}"
    echo "  Persona     : personas/example (林微)"
    echo "  World       : worlds/example (示例日常街区)"
    echo "  Admin Token : ${TOKEN_SOURCE}"
    if [[ -f "${ENV_FILE}" && "${TOKEN_SOURCE}" == "${ENV_FILE}"* ]]; then
      echo "                (view with: cat .silian-quickstart/.env)"
    fi
    echo "============================================================"
    echo ""

    exec "${BIN_PATH}" serve --webchat "${WEBCHAT_BIND}"
    ;;
esac

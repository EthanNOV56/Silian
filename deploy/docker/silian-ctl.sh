#!/usr/bin/env bash
set -euo pipefail

# Silian 全 Docker 多实例统一运维与备份脚本（Protocol-Only）
# 依赖：docker + docker compose + 容器内 Rust `silian backup snapshot/verify` + 可选 `age` / `rclone`

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/../.." && pwd -P)"
COMPOSE_FILE="${SCRIPT_DIR}/compose.yaml"
RUNTIME_ROOT="${SILIAN_RUNTIME_ROOT:-${HOME}/silian-data}"
INSTANCES_ROOT="${RUNTIME_ROOT}/instances"
BACKUPS_ROOT="${RUNTIME_ROOT}/backups"
SHARED_BACKUP_ENV="${RUNTIME_ROOT}/shared/backup.env"

usage() {
  cat <<'EOF'
用法:
  silian-ctl.sh build-image [tag]                  在容器内执行多阶段构建，打包不可变镜像 silian:<tag>
  silian-ctl.sh init <instance>                    在 ${SILIAN_RUNTIME_ROOT:-~/silian-data}/instances/<instance> 初始化目录骨架
  silian-ctl.sh up <instance>                      启动或更新 Silian 实例容器
  silian-ctl.sh down <instance>                    优雅停止并移除实例容器
  silian-ctl.sh restart <instance>                 重启实例容器
  silian-ctl.sh deploy <instance> <tag>            备份前置快照 -> 切换 SILIAN_IMAGE_TAG -> 等待 /healthz 健康
  silian-ctl.sh rollback <instance> <tag>          将实例回滚到指定镜像 tag 并验证 /healthz
  silian-ctl.sh status [instance]                  查看实例容器状态、/healthz 与最近备份
  silian-ctl.sh logs <instance>                    查看 Silian 容器日志
  silian-ctl.sh doctor                             静态检查全部实例端口与文件权限冲突
  silian-ctl.sh backup <instance>                  调用 Rust `silian backup snapshot/verify` + 可选 age/rclone + 7d/4w/3m 清理
  silian-ctl.sh restore-verify <snapshot-dir>      调用 Rust `silian backup verify` 离线校验快照目录
EOF
}

die() {
  echo "[silian-ctl] ERROR: $*" >&2
  exit 1
}

inst_dir() {
  printf '%s/%s' "${INSTANCES_ROOT}" "$1"
}

stack_env() {
  printf '%s/stack.env' "$(inst_dir "$1")"
}

load_stack_env() {
  local inst="$1"
  local env_file
  env_file="$(stack_env "${inst}")"
  [[ -f "${env_file}" ]] || die "找不到实例编排文件: ${env_file}（如运行目录非默认路径，请设置 SILIAN_RUNTIME_ROOT）"
  set -a
  # shellcheck disable=SC1090
  source "${env_file}"
  if [[ -f "${SHARED_BACKUP_ENV}" ]]; then
    # shellcheck disable=SC1090
    source "${SHARED_BACKUP_ENV}"
  fi
  set +a
}

compose_cmd() {
  local inst="$1"
  shift
  local env_file override_file
  env_file="$(stack_env "${inst}")"
  [[ -f "${env_file}" ]] || die "找不到实例编排文件: ${env_file}（如运行目录非默认路径，请设置 SILIAN_RUNTIME_ROOT）"
  override_file="$(inst_dir "${inst}")/compose.override.yaml"
  if [[ -f "${override_file}" ]]; then
    docker compose --env-file "${env_file}" -f "${COMPOSE_FILE}" -f "${override_file}" "$@"
  else
    docker compose --env-file "${env_file}" -f "${COMPOSE_FILE}" "$@"
  fi
}

wait_healthz() {
  local port="$1"
  local tries="${2:-30}"
  local i
  for ((i = 1; i <= tries; i++)); do
    if curl -fsS "http://127.0.0.1:${port}/healthz" >/dev/null 2>&1; then
      echo "[silian-ctl] /healthz OK on 127.0.0.1:${port}: $(curl -fsS "http://127.0.0.1:${port}/healthz")"
      return 0
    fi
    sleep 1
  done
  die "/healthz 未在 ${tries}s 内就绪 (127.0.0.1:${port})"
}

cmd_build_image() {
  local tag="${1:-$(git -C "${REPO_ROOT}" rev-parse --short HEAD 2>/dev/null || echo latest)}"
  echo "[silian-ctl] Building self-contained multi-stage image silian:${tag} ..."
  docker build \
    --build-arg "SILIAN_UID=$(id -u)" \
    --build-arg "SILIAN_GID=$(id -g)" \
    -f "${SCRIPT_DIR}/Dockerfile" \
    -t "silian:${tag}" \
    -t "silian:latest" \
    "${REPO_ROOT}"
  echo "[silian-ctl] Built silian:${tag} (and updated silian:latest)"
}

cmd_init() {
  local inst="${1:-}"
  [[ -n "${inst}" ]] || die "请指定实例名，如: silian-ctl.sh init example"
  local dir
  dir="$(inst_dir "${inst}")"
  mkdir -p "${RUNTIME_ROOT}/shared" "${BACKUPS_ROOT}/${inst}" \
    "${dir}/silian-db" "${dir}/logs" "${dir}/config/persona" "${dir}/assets" \
    "${dir}/plugins-bin" "${dir}/knowledge"
  chmod 0700 "${dir}" "${dir}/silian-db" "${dir}/logs" "${dir}/config" "${dir}/config/persona" "${BACKUPS_ROOT}/${inst}"
  if [[ -d "${REPO_ROOT}/personas/${inst}" ]]; then
    cp -n "${REPO_ROOT}/personas/${inst}"/*.toml "${dir}/config/persona/" 2>/dev/null || true
    echo "[silian-ctl] Seeded persona templates into ${dir}/config/persona/"
  elif [[ -d "${REPO_ROOT}/personas/example" ]]; then
    cp -n "${REPO_ROOT}/personas/example"/*.toml "${dir}/config/persona/" 2>/dev/null || true
    echo "[silian-ctl] Seeded neutral example persona templates into ${dir}/config/persona/"
  fi
  if [[ ! -f "${dir}/stack.env" ]]; then
    sed \
      -e "s|^SILIAN_INSTANCE=.*|SILIAN_INSTANCE=${inst}|" \
      -e "s|^INSTANCE_DIR=.*|INSTANCE_DIR=${dir}|" \
      "${SCRIPT_DIR}/env.example" > "${dir}/stack.env"
    chmod 0600 "${dir}/stack.env"
    echo "[silian-ctl] Created ${dir}/stack.env (请按需调整端口与内存限额)"
  fi
  if [[ ! -f "${dir}/.env" ]]; then
    cat > "${dir}/.env" <<'EOF'
# 实例隔离凭据 (0600)
# 仅凭 SILIAN_ADMIN_TOKEN 即可进入待初始化就绪态，登录后在 Admin WebUI 完成模型与网络配置。
SILIAN_ADMIN_TOKEN=replace-with-at-least-16-byte-admin-token
# 可选：启用标准 OneBot v11 反向 WebSocket (ws://<host>:6199/ws) 时取消注释并填写
# SILIAN_ONEBOT_LISTEN=0.0.0.0:6199
# SILIAN_ONEBOT_TOKEN=replace-with-random-onebot-token
# SILIAN_ONEBOT_SELF_ID=100000001
EOF
    chmod 0600 "${dir}/.env"
    echo "[silian-ctl] Created ${dir}/.env"
  fi
  echo "[silian-ctl] Initialized instance skeleton at ${dir}"
}

cmd_up() {
  local inst="${1:-}"
  [[ -n "${inst}" ]] || die "缺少实例名"
  load_stack_env "${inst}"
  compose_cmd "${inst}" up -d
  wait_healthz "${SILIAN_ADMIN_PORT:-8174}" 30
}

cmd_down() {
  local inst="${1:-}"
  [[ -n "${inst}" ]] || die "缺少实例名"
  compose_cmd "${inst}" down
}

cmd_restart() {
  local inst="${1:-}"
  [[ -n "${inst}" ]] || die "缺少实例名"
  load_stack_env "${inst}"
  compose_cmd "${inst}" restart
  wait_healthz "${SILIAN_ADMIN_PORT:-8174}" 30
}

set_image_tag() {
  local env_file="$1"
  local new_tag="$2"
  if grep -q '^SILIAN_IMAGE_TAG=' "${env_file}"; then
    sed -i "s|^SILIAN_IMAGE_TAG=.*|SILIAN_IMAGE_TAG=${new_tag}|" "${env_file}"
  else
    printf '\nSILIAN_IMAGE_TAG=%s\n' "${new_tag}" >> "${env_file}"
  fi
}

cmd_deploy() {
  local inst="${1:-}"
  local tag="${2:-}"
  [[ -n "${inst}" && -n "${tag}" ]] || die "用法: silian-ctl.sh deploy <instance> <tag>"
  docker image inspect "silian:${tag}" >/dev/null 2>&1 || die "镜像 silian:${tag} 不存在，请先运行 build-image ${tag}"
  load_stack_env "${inst}"
  if [[ -f "${INSTANCE_DIR}/silian-db/silian.db" ]]; then
    echo "[silian-ctl] Running pre-deploy WAL-safe backup for ${inst} ..."
    cmd_backup "${inst}" "pre-deploy-${tag}"
  fi
  set_image_tag "$(stack_env "${inst}")" "${tag}"
  export SILIAN_IMAGE_TAG="${tag}"
  compose_cmd "${inst}" up -d --no-deps silian
  wait_healthz "${SILIAN_ADMIN_PORT:-8174}" 30
  echo "[silian-ctl] Deployed silian:${tag} to ${inst}"
}

cmd_rollback() {
  local inst="${1:-}"
  local tag="${2:-}"
  [[ -n "${inst}" && -n "${tag}" ]] || die "用法: silian-ctl.sh rollback <instance> <tag>"
  docker image inspect "silian:${tag}" >/dev/null 2>&1 || die "回滚镜像 silian:${tag} 不存在"
  load_stack_env "${inst}"
  set_image_tag "$(stack_env "${inst}")" "${tag}"
  export SILIAN_IMAGE_TAG="${tag}"
  compose_cmd "${inst}" up -d --no-deps silian
  wait_healthz "${SILIAN_ADMIN_PORT:-8174}" 30
  echo "[silian-ctl] Rolled back ${inst} to silian:${tag}"
}

cmd_status() {
  local target="${1:-}"
  local insts=()
  if [[ -n "${target}" ]]; then
    insts=("${target}")
  elif [[ -d "${INSTANCES_ROOT}" ]]; then
    for d in "${INSTANCES_ROOT}"/*; do
      [[ -d "${d}" && -f "${d}/stack.env" ]] && insts+=("$(basename "${d}")")
    done
  fi
  if [[ ${#insts[@]} -eq 0 ]]; then
    echo "[silian-ctl] 暂无已初始化的实例 (${INSTANCES_ROOT})"
    return 0
  fi
  for inst in "${insts[@]}"; do
    echo "=== Instance: ${inst} ==="
    load_stack_env "${inst}"
    compose_cmd "${inst}" ps || true
    local port="${SILIAN_ADMIN_PORT:-8174}"
    if health="$(curl -fsS "http://127.0.0.1:${port}/healthz" 2>/dev/null)"; then
      echo "healthz (127.0.0.1:${port}): ${health}"
    else
      echo "healthz (127.0.0.1:${port}): UNREACHABLE"
    fi
    if [[ -d "${BACKUPS_ROOT}/${inst}" ]]; then
      local latest
      latest="$(ls -1t "${BACKUPS_ROOT}/${inst}" 2>/dev/null | head -n 1 || true)"
      echo "latest backup: ${latest:-NONE}"
    fi
  done
}

cmd_logs() {
  local inst="${1:-}"
  [[ -n "${inst}" ]] || die "缺少实例名"
  compose_cmd "${inst}" logs --tail 100 -f silian
}

cmd_doctor() {
  python3 - "${INSTANCES_ROOT}" <<'PY'
import stat, sys
from pathlib import Path

root = Path(sys.argv[1])
if not root.is_dir():
    print(f"[doctor] 实例目录不存在: {root}")
    sys.exit(0)

seen_ports = {}
errors = []
checked = 0

for inst_dir in sorted(p for p in root.iterdir() if p.is_dir()):
    env_p = inst_dir / "stack.env"
    if not env_p.is_file():
        continue
    checked += 1
    inst = inst_dir.name
    mode = stat.S_IMODE(env_p.stat().st_mode)
    if mode & 0o077:
        errors.append(f"{env_p}: 权限过宽 ({oct(mode)}), 建议 chmod 0600")
    vals = {}
    for line in env_p.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        vals[k.strip()] = v.strip().strip('"').strip("'")

    for key in ("SILIAN_ADMIN_PORT", "SILIAN_ONEBOT_PORT"):
        val = vals.get(key, "")
        if not val:
            if key == "SILIAN_ADMIN_PORT":
                errors.append(f"[{inst}] 缺少 {key}")
            continue
        if not val.isdigit() or not (1 <= int(val) <= 65535):
            errors.append(f"[{inst}] 非法端口 {key}={val}")
            continue
        if val in seen_ports:
            errors.append(f"端口冲突 {val}: {seen_ports[val]} 与 {inst} ({key})")
        else:
            seen_ports[val] = f"{inst} ({key})"

    sec_env = inst_dir / ".env"
    if sec_env.is_file():
        smode = stat.S_IMODE(sec_env.stat().st_mode)
        if smode & 0o077:
            errors.append(f"{sec_env}: 权限过宽 ({oct(smode)}), 建议 chmod 0600")

if errors:
    print("[doctor] FAIL:")
    for e in errors:
        print(f"  - {e}")
    sys.exit(1)
print(f"[doctor] OK: 已校验 {checked} 个实例，零端口与权限冲突。")
PY
}

prune_backups() {
  local dir="$1"
  python3 - "${dir}" <<'PY'
import re, sys
from datetime import datetime, timezone
from pathlib import Path

root = Path(sys.argv[1])
if not root.is_dir():
    sys.exit(0)

# Retain 7 daily + 4 weekly + 3 monthly archives.
pat = re.compile(r"silian-backup-.*-(\d{8}T\d{6}Z)\.tar\.gz(\.age)?$")
items = []
for p in root.iterdir():
    if not p.is_file():
        continue
    m = pat.search(p.name)
    if not m:
        continue
    dt = datetime.strptime(m.group(1), "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
    items.append((dt, p))

items.sort(key=lambda x: x[0], reverse=True)
keep = set()
daily_keys, weekly_keys, monthly_keys = set(), set(), set()

for dt, p in items:
    d_key = dt.strftime("%Y-%m-%d")
    w_key = dt.strftime("%G-W%V")
    m_key = dt.strftime("%Y-%m")
    if len(daily_keys) < 7 and d_key not in daily_keys:
        daily_keys.add(d_key)
        keep.add(p)
    elif len(weekly_keys) < 4 and w_key not in weekly_keys:
        weekly_keys.add(w_key)
        keep.add(p)
    elif len(monthly_keys) < 3 and m_key not in monthly_keys:
        monthly_keys.add(m_key)
        keep.add(p)

removed = 0
for _, p in items:
    if p not in keep:
        p.unlink()
        removed += 1
if removed:
    print(f"[silian-ctl] Pruned {removed} expired backup archive(s) in {root}")
PY
}

cmd_backup() {
  local inst="${1:-}"
  local label="${2:-scheduled}"
  [[ -n "${inst}" ]] || die "缺少实例名"
  load_stack_env "${inst}"

  local ts
  ts="$(date -u +%Y%m%dT%H%M%SZ)"
  local out_root="${BACKUPS_ROOT}/${inst}"
  mkdir -p "${out_root}"
  chmod 0700 "${out_root}"

  local stage
  stage="$(mktemp -d "${out_root}/.stage-${ts}-XXXXXX")"
  chmod 0700 "${stage}"
  # shellcheck disable=SC2064
  trap "rm -rf '${stage}'" RETURN

  local snap_dir="${stage}/snapshot"
  local extra_flags=()
  if [[ "${SILIAN_BACKUP_INCLUDE_SECRETS:-0}" == "1" ]]; then
    extra_flags+=("--include-secrets")
  fi
  local img="silian:${SILIAN_IMAGE_TAG:-latest}"

  # 1. 调用容器内 Rust 原生 `silian backup snapshot` 执行 WAL 安全在线备份与 PRAGMA integrity_check
  if docker ps --format '{{.Names}}' | grep -qx "${inst}-silian"; then
    docker exec "${inst}-silian" /usr/local/bin/silian backup snapshot \
      --data-dir /data/silian-db \
      --config-dir /data/config \
      --out "/data/logs/.tmp-backup-${ts}" \
      "${extra_flags[@]}" >/dev/null
    mv "${INSTANCE_DIR}/logs/.tmp-backup-${ts}" "${snap_dir}"
  else
    docker run --rm --user "$(id -u):$(id -g)" \
      -v "${INSTANCE_DIR}/silian-db:/data/silian-db:ro" \
      -v "${INSTANCE_DIR}/config:/data/config:ro" \
      -v "${stage}:/out" \
      "${img}" backup snapshot \
      --data-dir /data/silian-db \
      --config-dir /data/config \
      --out /out/snapshot \
      "${extra_flags[@]}" >/dev/null
  fi

  # 2. 立即用 Rust 原生 `silian backup verify` 校验全部 SHA-256 与 SQLite 完整性
  if docker ps --format '{{.Names}}' | grep -qx "${inst}-silian"; then
    mv "${snap_dir}" "${INSTANCE_DIR}/logs/.tmp-verify-${ts}"
    docker exec "${inst}-silian" /usr/local/bin/silian backup verify \
      --snapshot "/data/logs/.tmp-verify-${ts}"
    mv "${INSTANCE_DIR}/logs/.tmp-verify-${ts}" "${snap_dir}"
  else
    docker run --rm --user "$(id -u):$(id -g)" \
      -v "${snap_dir}:/snap:ro" \
      "${img}" backup verify --snapshot /snap
  fi

  # 3. 打包最终归档（配置了 SILIAN_BACKUP_AGE_PUBKEY 时自动用 age 公钥加密）
  local base_name="silian-backup-${inst}-${label}-${ts}.tar.gz"
  local final_path="${out_root}/${base_name}"
  if [[ -n "${SILIAN_BACKUP_AGE_PUBKEY:-}" ]]; then
    command -v age >/dev/null 2>&1 || die "已配置 SILIAN_BACKUP_AGE_PUBKEY 但未安装 age"
    final_path="${out_root}/${base_name}.age"
    tar -C "${stage}" -cz . | age -r "${SILIAN_BACKUP_AGE_PUBKEY}" -o "${final_path}"
  else
    tar -C "${stage}" -czf "${final_path}" .
  fi
  chmod 0600 "${final_path}"
  echo "[silian-ctl] Backup created: ${final_path} ($(du -h "${final_path}" | awk '{print $1}'))"

  # 4. 按 7d / 4w / 3m 清理过期归档
  prune_backups "${out_root}"

  # 5. 可选 rclone 异地同步钩子
  if [[ -n "${SILIAN_BACKUP_RCLONE_REMOTE:-}" ]]; then
    command -v rclone >/dev/null 2>&1 || die "已配置 SILIAN_BACKUP_RCLONE_REMOTE 但未安装 rclone"
    echo "[silian-ctl] Syncing ${final_path} -> ${SILIAN_BACKUP_RCLONE_REMOTE}/${inst}/ ..."
    rclone copy "${final_path}" "${SILIAN_BACKUP_RCLONE_REMOTE}/${inst}/"
  fi
}

cmd_restore_verify() {
  local snap="${1:-}"
  [[ -n "${snap}" ]] || die "用法: silian-ctl.sh restore-verify <snapshot-dir>"
  local abs_snap
  abs_snap="$(cd -- "${snap}" && pwd -P)"
  local img="silian:${SILIAN_IMAGE_TAG:-latest}"
  docker run --rm --user "$(id -u):$(id -g)" \
    -v "${abs_snap}:/snap:ro" \
    "${img}" backup verify --snapshot /snap
}

main() {
  local sub="${1:-}"
  shift || true
  case "${sub}" in
    build-image) cmd_build_image "$@" ;;
    init) cmd_init "$@" ;;
    up) cmd_up "$@" ;;
    down) cmd_down "$@" ;;
    restart) cmd_restart "$@" ;;
    deploy) cmd_deploy "$@" ;;
    rollback) cmd_rollback "$@" ;;
    status) cmd_status "$@" ;;
    logs) cmd_logs "$@" ;;
    doctor) cmd_doctor "$@" ;;
    backup) cmd_backup "$@" ;;
    restore-verify) cmd_restore_verify "$@" ;;
    -h|--help|"") usage ;;
    *) die "未知子命令: ${sub}" ;;
  esac
}

main "$@"

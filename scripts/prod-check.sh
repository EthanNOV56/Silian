#!/usr/bin/env bash
set -euo pipefail

# Silian 一键生产就绪门禁脚本
# 用法:
#   ./scripts/prod-check.sh                  # 日常全检（fmt + clippy + dep check + test + TS + Python + neutrality）
#   ./scripts/prod-check.sh --release        # 追加 release 编译与零 libssl/libcrypto 动态依赖核验
#   ./scripts/prod-check.sh --require-deny   # 强制要求本机已安装 cargo-deny 并通过 cargo deny check

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "${REPO_ROOT}"

CHECK_RELEASE=false
REQUIRE_DENY=false

for arg in "$@"; do
  case "${arg}" in
    --release) CHECK_RELEASE=true ;;
    --require-deny) REQUIRE_DENY=true ;;
    -h|--help)
      sed -n '3,9p' "$0"
      exit 0
      ;;
    *)
      echo "[prod-check] 未知参数: ${arg}" >&2
      exit 2
      ;;
  esac
done

step() {
  printf '\n==> %s\n' "$1"
}

step "1/10 Admin WebUI v2 前端类型检查、零非空断言校验、单测、打包与依赖审计 (crates/admin/web)"
python3 - <<'PY'
import glob, re, sys
hits = []
for p in sorted(glob.glob("crates/admin/web/src/**/*.ts", recursive=True) + glob.glob("crates/admin/web/src/**/*.vue", recursive=True)):
    with open(p, encoding="utf-8") as f:
        text = f.read()
    blocks = []
    if p.endswith(".vue"):
        for m in re.finditer(r"<script[^>]*>(.*?)</script>", text, re.S):
            start_line = text[:m.start(1)].count("\n") + 1
            blocks.append((start_line, m.group(1)))
    else:
        blocks.append((1, text))
    for base_line, block in blocks:
        for offset, line in enumerate(block.splitlines()):
            code = re.sub(r"//.*$", "", line)
            if re.search(r"[\w\)\]]!(?!=)", code):
                hits.append(f"{p}:{base_line + offset}: {line.rstrip()}")
if hits:
    print("[FAIL] crates/admin/web/src 生产源码禁止使用非空断言 (!):", file=sys.stderr)
    print("\n".join(hits), file=sys.stderr)
    sys.exit(1)
print("[OK] crates/admin/web/src 零非空断言 (!)")
PY
(
  cd crates/admin/web
  pnpm run typecheck
  pnpm run test:unit
  pnpm run build
  pnpm audit --prod
)

step "2/10 Rust 格式检查 (cargo fmt)"
cargo fmt --all -- --check

step "3/10 Rust 生产路径最高强度 Clippy 门禁 (--lib --bins -D warnings)"
cargo clippy --workspace --lib --bins --locked -- -D warnings

step "4/10 Rust 全目标 Clippy 门禁 (--all-targets -D warnings)"
cargo clippy --workspace --all-targets --locked -- -D warnings

step "5/10 Rust 依赖树纯 Rust TLS 校验 & 供应链审计"
for forbidden in openssl openssl-sys native-tls foreign-types; do
  if cargo tree --locked -i "${forbidden}" --edges normal >/dev/null 2>&1; then
    echo "[FAIL] 依赖树中发现了被禁止的包: ${forbidden}" >&2
    exit 1
  fi
done
echo "[OK] 依赖树零 openssl / openssl-sys / native-tls / foreign-types"

if command -v cargo-deny >/dev/null 2>&1; then
  cargo deny check
else
  if [[ "${REQUIRE_DENY}" == "true" ]]; then
    echo "[FAIL] 未找到 cargo-deny，请先执行: cargo install --locked cargo-deny" >&2
    exit 1
  else
    echo "[WARN] 本机未安装 cargo-deny，已跳过 cargo deny check（建议安装: cargo install --locked cargo-deny）"
  fi
fi

step "6/10 Rust 全仓单元测试与集成测试"
cargo test --workspace --locked

step "7/10 TypeScript IM Bridge 类型检查、零非空断言校验、打包、单测与生产依赖审计 (bridges/im-bridge)"
python3 - <<'PY'
import glob, re, sys
hits = []
for p in sorted(glob.glob("bridges/im-bridge/src/**/*.ts", recursive=True)):
    with open(p, encoding="utf-8") as f:
        for idx, line in enumerate(f, 1):
            code = re.sub(r"//.*$", "", line)
            if re.search(r"[\w\)\]]!(?!=)", code):
                hits.append(f"{p}:{idx}: {line.rstrip()}")
if hits:
    print("[FAIL] bridges/im-bridge/src 生产源码禁止使用非空断言 (!):", file=sys.stderr)
    print("\n".join(hits), file=sys.stderr)
    sys.exit(1)
print("[OK] bridges/im-bridge/src 零非空断言 (!)")
PY
(
  cd bridges/im-bridge
  pnpm run typecheck
  pnpm run build
  pnpm run test:unit
  pnpm audit --prod
)

step "8/10 Python SDK 与示例 Sidecar 优化模式编译、零生产 assert 与单测 (sdk/python, plugins/examples)"
python3 -O -m py_compile sdk/python/silian_mcp/*.py plugins/examples/hello-sidecar/server.py
if grep -rnE '^[[:space:]]*assert[[:space:]]' sdk/python/silian_mcp/*.py plugins/examples/hello-sidecar/server.py; then
  echo "[FAIL] Python SDK / 示例 Sidecar 生产代码禁止使用 assert" >&2
  exit 1
fi
if [[ -f plugins/tests/test_sidecars.py ]]; then
  PYTHONPATH="sdk/python:${PYTHONPATH:-}" python3 -m unittest plugins/tests/test_sidecars.py
fi
echo "[OK] Python SDK 与示例 Sidecar -O 编译通过、零生产 assert 且单测通过"

step "9/10 主仓 100% 中性化与容器多阶段构建门禁 (scripts/check-neutrality.sh)"
./scripts/check-neutrality.sh

if [[ "${CHECK_RELEASE}" == "true" ]]; then
  step "10/10 Release 构建与零 OpenSSL 动态链接校验"
  cargo build --release --locked
  if command -v ldd >/dev/null 2>&1; then
    LDD_OUT="$(ldd target/release/silian)"
    echo "${LDD_OUT}"
    if echo "${LDD_OUT}" | grep -qiE 'libssl|libcrypto'; then
      echo "[FAIL] target/release/silian 意外动态链接了 OpenSSL (libssl/libcrypto)" >&2
      exit 1
    fi
    echo "[OK] target/release/silian 零 libssl / libcrypto 动态依赖"
  fi
else
  step "10/10 跳过 Release 构建（传入 --release 开启）"
fi

printf '\n[PASS] Silian production-readiness 全部门禁通过。\n'

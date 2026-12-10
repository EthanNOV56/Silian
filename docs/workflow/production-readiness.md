# production-readiness · 生产就绪与依赖治理红线

本手册固化 Silian 全栈（Rust workspace、`crates/admin/web` 管理前端、`bridges/im-bridge` TypeScript 桥接框架、`sdk/python/` 与 `plugins/` Python MCP 生态）进入生产前的强制红线，适用于所有新增能力、缺陷修复、依赖变更和发版前验收。

## 1. 零 Panic 红线（禁止线上“Cloudflare 式”崩溃）

### Rust 生产路径（编译期强制拦截）

根 [Cargo.toml](../../Cargo.toml) 的 `[workspace.lints]` 与 [clippy.toml](../../clippy.toml) 已对所有生产目标启用编译期拦截：

- `unsafe_code = "deny"`：生产路径严禁 `unsafe`（系统信号、并发与 I/O 统一使用 `tokio` / 标准库安全封装）；仅允许在 `#[cfg(test)]` 或集成测试中因 Rust 2024 `std::env::set_var` 需要局部标注 `#[allow(unsafe_code)]`。
- `unwrap_used = "deny"`、`expect_used = "deny"`、`panic = "deny"`、`todo = "deny"`、`unimplemented = "deny"`、`unreachable = "deny"`：生产代码不得用任何显式 panic 代替错误处理，必须返回 `Result`、`Option` 或安全降级。
- `string_slice = "deny"` 与 `indexing_slicing = "deny"`：
  - 处理任何外部输入、LLM 输出或中文 UTF-8 文本时，严禁使用裸 `&s[a..b]` 或 `slice[i]`；统一使用 `.get(..)`、`split_at_checked`、`strip_prefix` / `strip_suffix`、`first()`、`windows()`、`as_chunks()` 或迭代器。
  - 严禁在 `bool::then_some(...)` 中传入带切片、索引或副作用的表达式（`then_some` 急求值，必改用惰性 `.then(|| ...)` 或显式 `if`）。
  - 访问 `serde_json::Value` 统一使用 `.get("key")`，严禁 `v["key"]`。
- `await_holding_lock = "deny"`、`dbg_macro = "deny"`、`exit = "deny"`：严禁跨 `.await` 持标准库锁，严禁在生产路径残留 `dbg!` 或直接 `process::exit`。

### TypeScript 前端与 Bridge（`crates/admin/web`、`bridges/im-bridge`）

- 生产源码严禁使用非空断言 `!`（如 `this.session!`、`arr[i]!`、`map.get(k)!`），必须通过局部空值守卫返回结构化错误或安全跳过。
- 独立入口进程必须注册 `process.on('unhandledRejection', ...)` 与 `process.on('uncaughtException', ...)`，输出脱敏结构化日志并优雅停机。
- 维持 `strict: true` 与 `noUncheckedIndexedAccess: true`，升级 TypeScript 主版本时同步验证 `tsc --noEmit` / `vue-tsc --noEmit`、`build` 与全部单测。

### Python SDK 与 Sidecar 插件（`sdk/python/`、`plugins/examples/`）

- 生产代码严禁依赖 `assert` 做运行期状态校验（`python3 -O` 下会被剔除，非 `-O` 下会抛裸 `AssertionError`）；必须使用显式 `if ... is None: raise RuntimeError(...)`。
- 交付前必须通过 `python3 -O -m py_compile` 校验。

## 2. 依赖准入与维护度红线

1. **禁止引入失修包或野鸡 `0.1.0`**：新增任何外部依赖前必须核查：
   - 近 12 个月有活跃维护记录或属核心社区稳定基石（如 `serde` / `tokio` / `tracing`）；
   - 无未修复的 RustSec / npm 安全通告，非 `yanked` / archived / 无人接管状态；
   - 优先使用语言标准库或已有依赖（例如 SHA-256 十六进制统一复用 `silian_memory::sha256_hex`，常量时间比较统一复用 `silian_protocol::constant_time_eq`）。
2. **Rust 依赖集中收口**：
   - 所有外部依赖必须在根 [Cargo.toml](../../Cargo.toml) 的 `[workspace.dependencies]` 统一声明版本与公共 feature，各子 crate 仅通过 `{ workspace = true }` 引用，杜绝跨 crate 版本/feature 漂移。
   - 尽量启用 `default-features = false` 并显式列出必需 feature。
   - 网络 TLS 坚持纯 Rust **`rustls`**（`reqwest` 禁用 `native-tls`），由 [deny.toml](../../deny.toml) 禁止重新引入 `openssl`、`openssl-sys`、`native-tls` 与 `foreign-types`。
3. **Python SDK 与示例 Sidecar 零第三方依赖**：`sdk/python/` 与 `plugins/examples/` 默认仅使用 Python 标准库，不引入 `pip` 第三方运行时包。
4. **周期与发版前供应链审计**：依赖变动或重大发版前必须核查 `cargo deny check`、`cargo tree --locked --duplicates --edges normal` 与 `pnpm audit --prod`。

## 3. 生产运行期必查清单

| 维度 | 强制标准 |
| --- | --- |
| **HTTP / 外部调用** | 所有对外 HTTP 客户端必须同时配置 `connect_timeout`（如 5–10s）与总 `timeout`；禁止无上限 `response.bytes()` / `resp.json()`，必须通过 `std::io::Read::take(MAX_BYTES + 1)` 限制响应体大小防 OOM；Node `fetch` 必须设置 `AbortSignal.timeout(...)`。 |
| **SQLite 并发与落盘** | 所有生产 SQLite 连接必须显式设置 `PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;`（插件库 `busy_timeout >= 3000`）。 |
| **鉴权与暴露面** | 所有 Token / 密钥比较统一使用 `silian_protocol::constant_time_eq`；Admin WebUI 强制 loopback 绑定、`>= 16` 字节 Token、同源 CSRF 校验、显式 `DefaultBodyLimit` 与带 TTL 和容量上限的 Session 表。 |
| **可观测性与崩溃留痕** | 生产日志强制脱敏（`api_key` / `token` / `authorization` / `cookie` / `secret` / `password` / `Bearer` / `sk-`），日志文件权限 `0600`；`init_logging` 必须安装脱敏全局 `std::panic::set_hook` 将异常落盘到轮转 JSONL。 |
| **优雅停机与编译配置** | 服务入口必须处理 `SIGINT` / `SIGTERM` 按序停服；根 `Cargo.toml` `[profile.release]` 保持 `lto = "thin"`、`codegen-units = 1`、`panic = "unwind"`（保护 `spawn_blocking` 故障隔离）、`debug = "line-tables-only"`（保留线上行号栈）。 |
| **发布产物核验** | 发布版 `target/release/silian` 经 `ldd` 检查不得动态链接 `libssl` / `libcrypto`。 |

## 4. 一键门禁命令

在仓根执行 [scripts/prod-check.sh](../../scripts/prod-check.sh)：

```bash
# 日常提交与 PR 门禁（格式化、严苛 Clippy、依赖树/deny、全仓测试、TS Bridge、Python -O）
./scripts/prod-check.sh

# 发版 / 迁移前全量门禁（追加 release 构建与零 libssl 动态依赖校验）
./scripts/prod-check.sh --release

# 宿主机强制要求已安装 cargo-deny（若未安装先运行 `cargo install --locked cargo-deny`）
./scripts/prod-check.sh --release --require-deny
```

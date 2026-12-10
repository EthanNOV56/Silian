# Silian 独立 Docker 多实例部署与自动备份运维指南

## 架构概览

每个 Silian 实例（如 `example`）在 `${SILIAN_RUNTIME_ROOT:-~/silian-data}/instances/<instance>/` 下独立运行一个纯引擎 Docker Compose 容器（`silian`），彻底与开发仓库及第三方 IM 客户端解耦：

- **独立容器多阶段构建**：`deploy/docker/Dockerfile` 在 `webui-builder` 与 `builder` 阶段内完成 Vue 3 管理台构建、`cargo build --release --locked` 与零 OpenSSL 动态链接校验，无需宿主机预编译二进制；`runtime` 阶段仅包含中立引擎 `/usr/local/bin/silian`、Python SDK (`sdk/python/`)、示例 Sidecar (`plugins/examples/`) 与共享 `worlds/`。
- **零配置启动与热切模型池**：容器默认执行 `silian serve`；仅需在实例 `.env`（权限 `0600`）中提供 `>= 16` 字节的 `SILIAN_ADMIN_TOKEN` 即可健康启动（`/healthz` 返回 `200`）进入待初始化就绪态，登录后在 Admin WebUI「模型与网络」面板配置 Provider Source、Model、Routing 与全局/源级代理，保存后不重启热切生效。可按需在实例 `.env` 中设置 `SILIAN_PERSONA_DIR=/data/config/persona` 与 `SILIAN_WORLD_DIR=/app/worlds/example` 自动加载人格与世界地图包。
- **彻底人格中立的引擎镜像**：`silian:<tag>` 镜像**绝不内置 `personas/`**；每个实例仅以只读方式挂载自己的 `<runtime-root>/instances/<inst>/config/persona/`（容器内 `/data/config/persona/`）或在 WebUI Persona 面板管理，保证容器间零人设文件可见。
- **默认回环隔离与标准协议边界**：Admin WebUI（默认 `127.0.0.1:8174`）与可选标准 **OneBot v11 反向 WebSocket** 入口（`ws://127.0.0.1:6199/ws`）均默认严格绑定宿主机回环地址；`silian` 通过 `silian-egress` 出网并遵循 WebUI 中配置的显式代理策略。
- **Rust 原生 WAL 安全备份**：核心快照与离线校验下沉至 `silian backup snapshot` / `silian backup verify`（`rusqlite::backup::Backup` + `PRAGMA integrity_check` + SHA-256 `manifest.json` + journal seal；默认排除 `master.key`，仅 `--include-secrets` 纳入），由 `silian-ctl.sh backup <inst>` 统一串联 `age` 公钥加密、`7d/4w/3m` 清理与可选 `rclone` 上传。

> **协议合规提示（Protocol-Only Notice）**：本部署模板仅编排 Silian 核心引擎并暴露开放标准的 HTTP / OneBot v11 反向 WebSocket 协议（`ws://<host>:6199/ws`），**不捆绑、不内置亦不背书任何第三方非官方 IM 客户端容器**。生产环境建议优先使用内置 WebChat 或各平台官方合规 Bot API；若运维方自行接入第三方开源 OneBot v11 实现（例如通过自备 `compose.override.yaml` 或本地回环连接），相关外部组件由其各自社区独立维护，风险与平台条款合规责任由运维方自行承担。

## 常用命令

```bash
# 1. 容器内多阶段构建不可变镜像（无需宿主机预编译）
./deploy/docker/silian-ctl.sh build-image "$(git rev-parse --short HEAD)"

# 2. 初始化新实例并静态检查端口与权限冲突
./deploy/docker/silian-ctl.sh init example
./deploy/docker/silian-ctl.sh doctor

# 3. 启动 / 灰度发版 / 秒级回滚 / 状态查看
./deploy/docker/silian-ctl.sh up example
./deploy/docker/silian-ctl.sh deploy example <tag>
./deploy/docker/silian-ctl.sh rollback example <old-tag>
./deploy/docker/silian-ctl.sh status

# 4. 手动触发备份 & 安装每日定时备份 timer
./deploy/docker/silian-ctl.sh backup example
cp deploy/docker/systemd/silian-backup@.{service,timer} ~/.config/systemd/user/
# 编辑 ~/.config/systemd/user/silian-backup@.service 中的 SILIAN_REPO_ROOT 与 SILIAN_RUNTIME_ROOT 为本机绝对路径
systemctl --user daemon-reload
systemctl --user enable --now silian-backup@example.timer
```

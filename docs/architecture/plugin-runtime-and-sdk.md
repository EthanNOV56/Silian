# 混合插件运行时与 SDK

Silian 采用 **Hybrid Native + Extended MCP Sidecar** 双形态插件架构：高频、低延迟的基础陪伴原语以纯 Rust 原生插件形式编译内嵌；重计算、多语言或外部生态能力以独立进程 **Extended MCP Sidecar** 运行，通过全双工 JSON-RPC 2.0 协议与宿主双向协作，兼顾极致性能、故障隔离与跨语言扩展性。

---

## 1. 混合双形态架构与传输模式

| 形态 | 标识 (`PluginKind`) | 传输模式 (`PluginTransport`) | 典型适用场景 |
| --- | --- | --- | --- |
| 编译期原生插件 | `native` | `in_process` | 内置低延迟原语：`plugin-draw`、`plugin-meme`、`plugin-media-life` |
| 托管子进程 Sidecar | `sidecar` | `managed_stdio` / `managed_uds` | Rust / Python 独立插件进程，生命周期由 `silian serve` 托管与自动重启 |
| 外部独立 Sidecar | `sidecar` | `external_uds` / `external_http`（仅限回环） | 本地开发调试、独立容器或异构运行环境（如 JVM 游戏桥接前置） |

```mermaid
flowchart LR
  subgraph Host["Silian Runtime (PluginManager)"]
    TR["ToolRegistry / CommandRouter / L4 Hook"]
    SUP["Sidecar Supervisor<br/>env_clear / 指数退避 / 熔断器"]
    GATE["PluginHost 能力门控<br/>allowed_host_caps + allowed_kb_namespaces"]
  end

  subgraph Builtin["内置原生插件 (In-Process)"]
    N1["plugin-draw / plugin-meme / plugin-media-life"]
  end

  subgraph Sidecars["外部扩展 MCP Sidecars (JSON-RPC 2.0)"]
    S1["Rust Sidecar<br/>silian-plugin-api::mcp_server"]
    S2["Python Sidecar<br/>sdk/python/silian_mcp"]
  end

  TR --> N1
  N1 --> GATE
  TR <--> SUP
  SUP <-->|Host -> Plugin: tools / commands / context / tick| S1
  SUP <-->|Host -> Plugin: tools / commands / context / tick| S2
  S1 -->|Plugin -> Host: host/* 回调| GATE
  S2 -->|Plugin -> Host: host/* 回调| GATE
```

---

## 2. 零信任沙箱、启动锁定与崩溃熔断

为了防止第三方插件泄露密钥、SSRF 越权或拖垮主进程，`PluginManager` 实施四层硬隔离：

1. **进程环境清零与白名单（`env_clear()` + `env_allowlist`）**：
   - 启动任何托管 Sidecar 前强制清空全部宿主环境变量，**严禁将宿主 LLM API Key、`SILIAN_ADMIN_TOKEN`、`SILIAN_ONEBOT_TOKEN` 或 `SILIAN_MASTER_KEY` 暴露给子进程**。
   - 仅透传显式声明在 `env_allowlist` 中的合法大写环境变量；静态配置 `static_env` 键名若含 `KEY`/`SECRET`/`TOKEN`/`PASSWORD`/`COOKIE`/`AUTH` 将在启动校验阶段被拒绝。
   - 若启用代理转发，受控透传 `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`；多模态与文本补全优先走宿主 `host/*` RPC，实现密钥零出宿主进程。
2. **启动期锁定字段 vs. Admin 热编辑字段**：
   - 可执行命令 `command`、`args`、`working_dir`、`endpoint`、`env_allowlist`、`static_env`、`allowed_host_caps` 与 `allowed_kb_namespaces` 全部在启动期锁定，**Admin WebUI 与 HTTP API 不可篡改**，从源头切断 RCE / 权限提升面。
   - 仅安全运行参数（`enabled`、`requires_feature`、`timeout_ms`、`context_hook_enabled`、`tick_interval_ms` 与插件自定义 `settings` JSON）支持热更新并持久化至 SQLite。
3. **崩溃指数退避与熔断器（Circuit Breaker）**：
   - 子进程异常退出时按 `restart_backoff_base_ms .. restart_backoff_max_ms` 指数退避重启；
   - 若在 `crash_window_ms` 窗口内崩溃次数达到 `max_crashes_in_window`，自动进入 `circuit_open` 熔断态停止拉起，避免崩溃风暴影响主对话链路；管理员修复后可在 WebUI 一键手动重启。
4. **有界帧与超时保护**：
   - 单行 JSON-RPC 帧严格限制大小上限（4 MiB），每次 RPC 与 L4 上下文钩子均绑定独立超时；单个插件挂起或异常不会阻塞其他插件或核心会话。

---

## 3. 双向扩展 MCP JSON-RPC 2.0 协议

在兼容标准 MCP 工具声明（`initialize`、`tools/list`、`tools/call`、`notifications/tools/list_changed`）的基础上，Silian 扩展了陪伴平台专用的双向原语：

### 3.1 Host → Plugin（宿主调度插件）

- `silian/commands/list` & `silian/commands/execute`：注册与执行 `/` 前缀显式命令（支持 `owner_only` / `private_only` / `group_only` / `requires_feature` 声明式门禁）。
- `silian/context/collect`：在回合开始前安全采集插件只读 L4 上下文片段（受单插件条数与全局字符预算双限制，绝不破坏 L1–L3 前缀）及激活的知识库命名空间。
- `silian/tick`：按 `tick_interval_ms` 驱动插件低频后台任务。
- `silian/health` & `silian/shutdown`：健康探测与优雅停机信号。

### 3.2 Plugin → Host（`allowed_host_caps` 最小权限回调）

插件只有在其启动锁定的 `allowed_host_caps` 中显式获得授权，方可调用对应的 `host/*` 反向 RPC：

| 能力标识 (`PluginHostCapability`) | 对应 RPC Method | 能力说明与安全约束 |
| --- | --- | --- |
| `presence_read` | `host/presence` | 读取当前在场状态、所在地点、活动与外部锁摘要 |
| `external_lock` | `host/external_lock/*` | 申请/释放世界外部活动锁（如联机游玩期间标记忙碌） |
| `feature_gate_read` | `host/feature_enabled` | 查询指定会话的功能开关状态 |
| `outbound_media` | `host/outbound/send` | 向已授权会话投递富媒体出站段（受路径白名单、体积与魔数校验约束） |
| `llm_complete` | `host/llm/complete` | 复用宿主 `ProviderHub` 热路由槽位完成文本补全，密钥永不出宿主 |
| `inbound_chat` | `host/chat/inbound` | 将外部交互面（如游戏内对话）消息受控投递至核心认知管线 |
| `knowledge_read` / `knowledge_write` | `host/kb/*` | 在启动锁定的 `allowed_kb_namespaces` 白名单内读写领域知识库（禁止 `*` 通配符） |

此外，宿主提供 `host/media/complete` 多模态转发接口，使插件可直接借由宿主 `ProviderHub` 调用音频、视频或 Omni 模型，同时自动继承统一代理与私域数据隔离。

---

## 4. Rust / Python SDK 与热更新工具链

- **Rust 插件 SDK（`crates/plugin-api`）**：
  - 定义统一的 `NativePlugin` 与 `PluginHost` Trait；
  - 提供通用全双工扩展 MCP 壳 `serve_native_plugin_mcp(Arc<dyn NativePlugin>)`：同一份 Rust 插件代码既可零成本内嵌运行，也可编译为独立二进制 Sidecar 通过 `ManagedStdio` / `ManagedUds` 热插拔。
  - 配合仓根 [`scripts/build-plugin.sh`](../../scripts/build-plugin.sh) 可完成单插件 release 构建、零 OpenSSL 链接核验、原子替换安装与 Admin API 一键热重启。
- **零依赖 Python SDK（`sdk/python/silian_mcp/`）**：
  - 100% 仅使用 Python 标准库（零 `pip` 运行时依赖、零生产 `assert`、通过 `python3 -O -m py_compile`）；
  - 仓库提供极简参考示例 [`plugins/examples/hello-sidecar/server.py`](../../plugins/examples/hello-sidecar/server.py)，演示工具注册、命令处理、L4 钩子与双向 `host/*` 回调。

---

## 5. 官方插件生态

| 插件 | 位置 / 仓库 | 形态 | 核心能力 |
| --- | --- | --- | --- |
| `plugin-draw` | `plugins/builtin/plugin-draw` | Rust 内置原生 | 场景扩写 + 多后端图像生成/参考图编辑，复用 `ProviderHub` `plugin.image_gen` 槽位 |
| `plugin-meme` | `plugins/builtin/plugin-meme` | Rust 内置原生 | 轻量表情包检索、制作与安全富媒体出站 |
| `plugin-media-life` | `plugins/builtin/plugin-media-life` | Rust 内置原生 | 音频/视频多模态理解与生活记录辅助，支持宿主多模态槽位路由 |
| `silian-plugin-minecraft` | [EthanNOV56/silian-plugin-minecraft](https://github.com/EthanNOV56/silian-plugin-minecraft) | Rust L1 Sidecar + Java 21 NeoForge L2 Mod | 具身 Minecraft 陪伴智能体：游戏内聊天经 `host/chat/inbound` 接入统一生命史，支持世界外部锁与领域知识库 |
| `silian-plugin-divination` | [EthanNOV56/silian-plugin-divination](https://github.com/EthanNOV56/silian-plugin-divination) | 纯标准库 Python Sidecar | 确定性六爻与八字排盘计算引擎 + 人格感知的 `divination.interpret` 槽位解读 |
| `hello-sidecar` | `plugins/examples/hello-sidecar` | 纯标准库 Python Sidecar | 官方最小 Sidecar 脚手架与开发参考 |

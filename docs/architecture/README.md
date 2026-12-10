# Silian 架构指南索引

本目录沉淀 Silian 全栈 AI-Native 陪伴平台的系统架构与核心机制，与[内核顶层设计](../design/Silian-内核顶层设计-v0.1.md)、[内核详细设计](../design/Silian-内核详细设计-v0.2.md)以及[工程协作与生产红线](../workflow/production-readiness.md)相互呼应。

## 模块拓扑总览

```mermaid
flowchart TB
  subgraph Channels["渠道层 (silian-channel-api)"]
    WC["WebChat 浏览器多人群聊<br/>crates/channels/webchat"]
    OB["OneBot v11 WS/HTTP<br/>crates/channels/onebot"]
    BR["@silian/im-bridge<br/>bridges/im-bridge"]
    BR <-->|OneBot v11 Reverse WS| OB
  end

  subgraph Core["核心内核与运行时 (Pure Rust 2024)"]
    RT["silian-runtime<br/>装配 / 调度 / 监督"]
    KN["silian-kernel<br/>5 角色认知 / 审裁 / 工具环"]
    WD["silian-world<br/>共享世界 / 生理节律 / 主动引擎"]
    MM["silian-memory<br/>分词 / 原子衰减 / 双路重排"]
    PL["silian-policy<br/>作用域 / 授权 / 防泄密门控"]
    MD["silian-model<br/>ProviderHub / ChaCha20 / L1-L6 提示词"]
    ST["silian-store-sqlite<br/>单写者事件流 / WAL / FTS5+Vector"]
    PR["silian-protocol<br/>领域 DTO / 端口 Trait"]
  end

  subgraph Admin["管理与观测面"]
    AD["silian-admin + Vue 3 SPA<br/>crates/admin/web (单二进制内嵌)"]
  end

  subgraph Plugins["混合插件生态 (silian-plugin-api)"]
    BI["内置原生插件<br/>plugin-draw / plugin-meme / plugin-media-life"]
    SC["扩展 MCP Sidecars<br/>Rust & Python SDK / 官方独立仓库"]
  end

  WC --> RT
  OB --> RT
  AD --> RT
  RT --> KN
  RT --> ST
  RT --> MD
  RT --> BI
  RT <-->|JSON-RPC 2.0 双向| SC
  KN --> WD
  KN --> MM
  KN --> PL
  KN --> MD
  ST --> PR
  WD --> PR
  MM --> PL
  PL --> PR
```

## Workspace Crate 与组件分工

| 层级 | 路径 | 包名 / 标识 | 核心职责 |
| --- | --- | --- | --- |
| 协议契约 | `crates/protocol` | `silian-protocol` | 跨层领域类型、配置结构、常量时间比较、端口 Trait 与错误语义 |
| 隐私与策略 | `crates/policy` | `silian-policy` | `Scope`/`Purpose`/`Reader`、成员证明、披露分级与工具出站隐私门控 |
| 世界与生活 | `crates/world` | `silian-world` | 共享世界地图、闭式生理作息与睡眠模型、在场延迟、主动引擎、群聊门控 |
| 记忆算法 | `crates/memory` | `silian-memory` | 纯 Rust FTS5 分词、二进制向量编解码、记忆原子衰减、双路融合与 MMR |
| 认知内核 | `crates/kernel` | `silian-kernel` | 5 角色正交认知管线、`unsafe_llm` 边界、确定性防泄密守卫、多步工具环 |
| 模型与网络 | `crates/model` | `silian-model` | 两层 `ProviderHub`、ChaCha20-Poly1305 密钥托管、统一代理、L1–L6 提示词 |
| 持久化存储 | `crates/store-sqlite` | `silian-store-sqlite` | 单写者 SQLite WAL、事件流、纯增量 Schema 演化、FTS5/向量索引与热备份 |
| 渠道抽象 | `crates/channel-api` | `silian-channel-api` | 渠道无关的 `ChannelAdapter`、`ChannelControl` 与 `SocialFeed` 抽象 |
| 渠道实现 | `crates/channels/webchat` | `silian-channel-webchat` | 内置浏览器多用户/群聊界面（`silian chat`），与 OneBot 共用同一运行时路径 |
| 渠道实现 | `crates/channels/onebot` | `silian-channel-onebot` | 标准 OneBot v11 反向 WS/HTTP 适配器（`silian serve`） |
| 桥接框架 | `bridges/im-bridge` | `@silian/im-bridge` | 可插拔 TypeScript UDS IPC ↔ OneBot v11 WS 桥接框架与 Mock Driver |
| 插件契约 | `crates/plugin-api` | `silian-plugin-api` | `NativePlugin`、`PluginHost` 与通用 Rust 扩展 MCP Sidecar 壳 |
| 运行时总装 | `crates/runtime` | `silian-runtime` | 单写者决策线程、定时调度器、插件监督器、热切 `ProviderHub` 与日志脱敏 |
| 管理平台 | `crates/admin` | `silian-admin` | 鉴权会话管理、`/api/admin/*` REST API 与单二进制内嵌 Vue 3 管理台 |
| 内置插件 | `plugins/builtin/*` | `plugin-draw` 等 | 编译期内置的绘画、表情包与多媒体生活原语插件 |
| Python SDK | `sdk/python/silian_mcp` | `silian_mcp` | 零第三方依赖的 Python 扩展 MCP Sidecar SDK 及示例 `plugins/examples/hello-sidecar` |

## 架构指南目录

1. [认知管线与提示词分层](cognitive-and-prompt.md) — 5 角色正交认知、L1–L6 分层与 KV-Cache 稳定、接地守卫、聊天合批与自动分段回复。
2. [记忆系统与隐私隔离](memory-and-privacy.md) — 单写者事件溯源、多视角记忆、工作记忆与长期记忆整合、混合检索及严格作用域隔离。
3. [共享世界与自主生活节律](world-and-life-rhythm.md) — 中性世界地图包、双过程睡眠与生理节律、有限注意力与打断代价、克制主动陪伴引擎。
4. [渠道抽象与桥接框架](channel-and-bridge.md) — `silian-channel-api`、WebChat、OneBot v11、社交动态/渠道管理接口及 `@silian/im-bridge`。
5. [混合插件运行时与 SDK](plugin-runtime-and-sdk.md) — Native + 扩展 MCP Sidecar、零信任沙箱与熔断、`allowed_host_caps` 双向回调、Rust/Python SDK 与官方生态。
6. [模型枢纽与 Admin WebUI v2](provider-hub-and-webui.md) — 两层模型池与全槽位热路由、ChaCha20-Poly1305 加密托管、统一代理、零配置启动与 Vue 3 管理台。
7. [视觉媒体、受控工具与知识库](vision-media-and-tools.md) — 识图三级去重缓存、多模态宿主转发、受隐私门控的工具与自主搜索、双轨命名空间知识库。

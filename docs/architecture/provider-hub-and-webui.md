# 模型枢纽与 Admin WebUI v2

Silian 的基础设施围绕“**零明文配置文件启动、全槽位不重启热切、密钥加密托管、纯 Rust 静态内嵌单二进制**”设计，使个人开发者与运维者既能在两分钟内跑通本地体验，也能安全稳定地长期托管多实例服务。

---

## 1. 两层模型池与全槽位热路由（`ProviderHub`）

模型配置摒弃了僵硬的扁平 TOML，演进为 SQLite 权威持久化的两层抽象（`provider_sources → model_instances`）与四组路由矩阵（`model_routing_slots`）：

```mermaid
flowchart LR
  subgraph Layer1["Layer 1: Provider Sources"]
    S1["Source A (openai_compatible)<br/>URL / AEAD 密文 Key / Proxy"]
    S2["Source B (gemini_compatible)<br/>URL / Env Ref / Proxy"]
    S3["Source C (rerank_http / image)"]
  end

  subgraph Layer2["Layer 2: Model Instances"]
    M1["Model: chat-strong (chat)"]
    M2["Model: chat-fast (chat)"]
    M3["Model: omni-vision (omni)"]
    M4["Model: bge-reranker (rerank)"]
  end

  subgraph Layer3["Layer 3: Slot Routing Matrix (Arc Snapshot 热切)"]
    G1["A. 5 核心认知角色<br/>role.deliberate / express / review / reflect / summarize"]
    G2["B. 4 核心辅助能力<br/>aux.vision / embedding / rerank / web_search"]
    G3["C. 多模态插件槽位<br/>plugin.image_gen / media.omni / audio / video"]
    G4["D. 生活与插件文本子任务<br/>life.* / draw.scene_expand / 插件自定义槽位"]
  end

  S1 --> M1
  S1 --> M2
  S2 --> M3
  S3 --> M4
  M1 --> G1
  M2 --> G1
  M3 --> G2
  M3 --> G3
  M4 --> G2
  M2 --> G4
```

### 1.1 槽位三态绑定与热生效

- **A. 5 核心认知角色**：`role.deliberate`、`role.express`、`role.review`、`role.reflect`、`role.summarize`（支持独立覆盖 `temperature`、`top_p`、`max_output_tokens`、`reasoning_effort`、`timeout_ms`、`tool_mode` 等参数）。
- **B. 4 核心辅助能力**：`aux.vision`、`aux.embedding`、`aux.rerank`、`aux.web_search`（可 `explicit` 或 `disabled`）。
- **C. 插件多模态槽位**：`plugin.image_gen`、`media.omni`、`media.audio`、`media.video`（音视频默认 `inherit -> media.omni`）。
- **D. 生活与插件文本子任务**：`life.diary`、`life.intentions`、`life.meal_taste`、`life.meal_parse`、`draw.scene_expand`、`divination.interpret`、`media.annotate` 等，支持 `explicit` / `inherit`（默认继承 `role.summarize`）/ `disabled`（显式关闭并走确定性降级）。
- **零重启原子热切**：`Runtime` 持有 `Arc<ProviderHub>` 快照，Admin WebUI 保存修改后立即原子替换快照，下一回合对话、插件调用与后台任务无需重启进程即刻生效；外键采用 `ON DELETE RESTRICT` 防止误删正在被引用的上游源或模型。
- **全局调用限额与自动归零**：支持配置 `turn_timeout_ms`、`max_calls_per_turn` 与 `max_calls_per_run`（按实例本地午夜自动清零并解除限流，后台摘要循环遇限流自动指数退避）。

---

## 2. ChaCha20-Poly1305 密钥加密托管与备份隔离

API Key 在数据库中支持 `none`、`env_ref`（仅引用环境变量名）与 `encrypted` 三种模式：

- **AEAD 加密信封**：`encrypted` 模式采用纯 Rust `chacha20poly1305`（256-bit Master Key + 96-bit CSPRNG Nonce + AAD 绑定 `silian:v19:provider_source:{source_id}`），数据库仅存密文与脱敏掩码 `api_key_hint`（如 `sk-...9a2f`），永不存明文、API 永不回显明文。
- **Master Key 解析优先级**：
  1. 环境变量 `SILIAN_MASTER_KEY`（32 字节 hex 或 base64）；
  2. `<SILIAN_DATA_DIR>/master.key` 文件（`0600` 权限）；
  3. 首次启动自动通过 `getrandom` 生成并原子写入 `<SILIAN_DATA_DIR>/master.key`（`0600`）。
- **无 Panic 降级恢复**：若更换机器或遗漏 `SILIAN_MASTER_KEY` 导致 AEAD 校验失败，服务**绝不崩溃循环**，而是将受影响 Source 标记为 `secret_status = "key_unavailable"` 并正常启动 Admin WebUI，在顶部告警引导管理员重新录入密钥或恢复 Master Key。
- **备份密钥隔离**：`silian backup snapshot` 默认排除 `master.key` 与 `.env`，即使备份包外流也无法解密数据库内的密文 Key；仅显式传入 `--include-secrets` 时纳入密钥文件。

---

## 3. 统一显式网络代理与 SSRF / 隐私隔离

所有生产 HTTP 客户端（主认知、视觉、嵌入、重排、搜索、绘图、动态流等）统一经 `crates/model/src/http_client.rs` 构建：

- **纯 Rust TLS（零 OpenSSL）**：`reqwest` 禁用 `native-tls`，全链路使用 `rustls` 并由 `deny.toml` 与 `./scripts/prod-check.sh --release` 的 `ldd` 检查确保产物零 `libssl`/`libcrypto` 依赖。
- **全局默认 + Source 级代理覆盖**：支持 `direct`（直连）、`env`（系统环境）与 `explicit`（`http://`/`https://`/`socks5://`/`socks5h://`），同时遵守 `no_proxy` 规则；强制关闭自动重定向（`Policy::none()`）并设置连接超时、总超时与 `Read::take(MAX_BYTES + 1)` 响应体上限防 OOM。
- **`allow_private_data` 与 `allow_private_endpoint` 语义拆分**：
  - `allow_private_data`：控制是否允许将私聊隐私上下文发送给该上游 Provider；
  - `allow_private_endpoint`：控制是否允许连接内网/容器地址（如 `http://127.0.0.1`、`http://host.docker.internal` 或 RFC1918 私有网段，默认 `false`）；
  - **永久硬拒绝黑名单**：无论上述开关真假，一律拒绝云元数据与链路本地地址（`169.254.0.0/16`、`fe80::/10`、`0.0.0.0/8`、IPv4-mapped IPv6）以及含内嵌 `userinfo` 或敏感 query 参数的 URL。

---

## 4. 零配置引导与 Admin WebUI v2

### 4.1 零配置启动就绪态

`silian serve` 无需预先准备 TOML 配置文件即可启动：只需设置 `SILIAN_ADMIN_TOKEN`（>= 16 字节），服务即在 `127.0.0.1:8174` 健康启动（`/healthz` 返回 `200`，标注 `ready_for_chat: false`），进入 Setup 就绪态；登录管理台配置完模型源与路由后立即热生效，全程无需重启容器。

### 4.2 Admin WebUI v2 工程与安全设计（`crates/admin/web/`）

- **单二进制静态内嵌（零外部 CDN）**：采用 **Vue 3 + TypeScript（strict / 零 `!`）+ Vite + Tailwind CSS v4 + Lucide 图标**构建；`crates/admin/build.rs` 通过 `include_bytes!` 将编译产物静态嵌入单一 Rust 二进制，完全离线可用。
- **持久化滚动登录会话（`admin_sessions`）**：
  - 登录凭证经 `silian_protocol::constant_time_eq` 校验后签发 `HttpOnly; SameSite=Strict` Cookie，默认 30 天 TTL、24 小时活跃滚动续期，最多保留 128 个会话；
  - 数据库仅存 `sha256(sid)` 与 `sha256(admin_token)`，不落明文且不进入领域事件回放流；轮换 `SILIAN_ADMIN_TOKEN` 后所有旧会话自动失效；所有 Cookie 写操作强制同源 `Origin`/`Referer` CSRF 校验。
- **4 域 13 页信息架构**（默认精致深色主题 + 一键浅色切换，支持 Hash 路由与侧滑抽屉编辑）：
  1. **概览与基础**：总览与实时分级日志（`#/overview`）、模型与网络热池（`#/providers`）、权限与会话风控（`#/access`）
  2. **灵魂与认知**：人格设定与动态语气预览（`#/persona`）、记忆管理与索引重建（`#/memory`）、全局社交关系与披露审查（`#/social`）、世界与生活节律（`#/worldlife`）、主动消息与 Shadow 观测（`#/proactive`）
  3. **能力与通道**：受控工具与搜索审计（`#/tools`）、视觉媒体与参考图资产（`#/vision`）、渠道管理与动态流（`#/channel-admin`）、插件与 Sidecar 监督（`#/plugins`）
  4. **系统配置**：内存、渠道、自动分段回复预览、日志与富媒体运行参数（`#/settings`），以及领域知识库规则与笔记修订回滚视图。

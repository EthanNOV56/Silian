# 视觉媒体、受控工具与知识库

Silian 的外部感知（视觉/音视频）、外部行动（受控工具/自主搜索）与结构化知识（双轨知识库）共享同一套安全哲学：**最小权限、前置隐私门控、严格预算封顶与零明文审计**。

---

## 1. 多模态视觉与媒体理解管线

### 1.1 入站图片拉取与三级去重缓存

当消息包含图片或表情包段（`Segment::Image(ImageRefData)`）时，视觉管线在事务外运行，兼顾响应速度、成本控制与隐私安全：

```mermaid
flowchart LR
  IMG["入站图片段<br/>md5 / url / media_ref"] --> C1["1. 同域精确哈希命中<br/>MD5 / SHA-256"]
  C1 -->|Miss| FETCH["安全拉取字节<br/>allowed_local_roots / get_image / 可选 HTTPS"]
  FETCH --> DH["2. 纯 Rust 64-bit dHash<br/>汉明距离 <= dhash_max_distance"]
  DH -->|Miss| VLM["3. 调用 aux.vision<br/>校验 allow_private_data + 限额"]
  VLM --> SAVE["落库 media_assets + message_media<br/>可选绑定同域 memory_sources(kind='media')"]
  C1 -->|Hit| SAVE
  DH -->|Hit| SAVE
```

- **作用域隔离缓存（`cache_scope`）**：公共群图片与私聊图片严格分域缓存（`public` vs `private:<conv>`），防止私聊发送的敏感图片摘要在群聊中被哈希/dHash 碰撞复用。
- **防 LFI / SSRF 边界**：允许读取本地暂存文件的根目录 `allowed_local_roots` 以及是否允许远端 URL 拉取 `allow_remote_url_fetch` 均在启动期锁定，Admin API 不可修改；图片字节严格校验体积上限（默认 5 MiB）与魔数格式。
- **配额与审计**：内置单回合（默认 4 张）、单人每小时（默认 30 次）与进程全局每小时（默认 120 次）调用配额，缓存命中不消耗配额；所有识别与命中情况记入 `vision_audits`（零图片字节、零本地路径、零密钥）。
- **音视频与全模态转发**：对于音频与视频理解，内置/外部插件可通过 `PluginHost` 的 `host/media/complete` 接口调用宿主 `ProviderHub` 的 `media.audio` / `media.video` / `media.omni` 槽位，统一复用密钥、代理与私域隔离策略。

---

## 2. 有界工具运行时与自主网页搜索

`crates/kernel/src/tools.rs` 与 `crates/policy` 共同构建了与 OpenAI Tools API 及 MCP `tools/list` 同构的受控工具运行时：

### 2.1 副作用分级与双模线协议

- **`SideEffectClass`**：
  - `ReadOnlyLocal`：纯本地只读（如可用性检查、只读记忆与知识库检索），不离开本机边界；
  - `ReadOnlyExternal`：外部只读网络请求（如 `web_search`），强制经过完整隐私出网门控、功能开关与滑动配额；
  - `ExternalWrite`：外部状态变更（如插件写操作、知识库写入），需显式授权与审计。
- **`ToolWireMode`**：支持 `Json`（纯结构化提案兼容模式）、`Native`（原生 `tools`/`tool_calls`）与 `Auto`（根据可用工具与模型能力自动选择），并在单回合内受 `max_tool_steps_per_turn`（默认 3 步）与 `max_tool_calls_per_step`（默认 4 次）双上限约束。

### 2.2 出站隐私门控与无明文审计

任何工具在 `Tool::execute` 之前都必须经过 `silian_policy::check_tool_privacy_gate`：

1. 检查会话 `feature_gates` 是否启用了该工具所需功能（未启用返回 `DeniedFeature`）；
2. 对默认不接收私域入参的外部工具，逐一检查参数文本：
   - `is_sensitive_external_query`：拦截凭据、密钥、私钥、手机号、证件号、银行卡、非示例邮箱、具体住址及显式保密声明（返回 `DeniedSensitive`）；
   - `query_matches_private_memory`：拦截复述当前说话人私域记忆的查询（返回 `DeniedMemoryLeak`）。
3. **零明文工具审计（`tool_audits`）**：仅记录工具名、状态、耗时、重试次数、入参长度、入参 SHA-256 指纹与最多 5 个去重结果域名（`result_hosts`），**绝不落盘原始查询正文、完整 URL 或任何密钥**。

### 2.3 自主网页搜索（`web_search`）

- 同时支持 `Deliberate` 自主调用与显式 `/搜索` 命令；
- 绑定 `ProviderHub` 的 `aux.web_search` 槽位（未配置时自动 fail-closed 零出网），配置端点与环境变量名在启动期锁定防 SSRF；
- 受单回合次数、单人冷却、单人每小时与全局每小时四层配额约束，输出经清洗与字符预算截断后注入回合公开事实集 `offered_facts`，交由 `Express` 组织表达并通过 `Review` 复核。

---

## 3. 双轨命名空间知识库（Schema `v24`）

为支撑垂直领域协作（例如游戏游玩规则、专业工具约定或个人长期项目规范），Silian 提供人格中性、按命名空间（`^[a-z][a-z0-9_-]{1,31}$`）隔离的通用双轨知识库：

| 轨道 | 存储载体 | 写权限 | 适用内容 |
| --- | --- | --- | --- |
| **只读基础规则轨** | `<data_dir>/knowledge/<namespace>/rules.md` | 仅人 / 管理员（Silian 与插件只读） | 领域硬规则、操作准则与静态说明；按 `mtime + size` 热加载，`## Digest` 精简块可按需注入 L4 |
| **自主经验笔记轨** | SQLite `kb_notes` + `kb_note_revisions` + `kb_notes_fts` | Owner 私聊 / Admin / 经 `KnowledgeWrite` 授权且命中命名空间白名单的插件 | Silian 在实践中沉淀的可验证经验（`tentative` / `verified` / `deprecated`），保留完整版本历史并支持一键回滚 |

### 3.1 内置工具与安全护栏

- **4 个内置 L0 工具**：`kb_search`（合并检索 `rules.md` 章节与 `kb_notes_fts`）、`kb_read`（读取完整规则或笔记正文）、`kb_upsert`（新增/修订笔记并记录修订历史）与 `kb_delete`（软删除并同步清理 FTS）。
- **写门禁与清洗钩子（`KbSanitizer`）**：`kb_upsert` / `kb_delete` 在群聊或非 Owner 场景一律 fail-closed 拒绝；内置通用清洗器拦截疑似密钥与 PII，同时支持按命名空间注册专项校验规则（例如过滤低层原始坐标或内部枚举，保持笔记高语义密度）。
- **KV-Cache 零破坏**：领域规则摘要与轻召回笔记（默认最多 3 条、总计 <= 800 字符）仅在 **L4 动态情境尾部**渲染，严格保持 L1–L3 静态前缀逐字节稳定。

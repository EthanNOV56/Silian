<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-horizontal-dark.svg"/>
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-horizontal-light.svg"/>
    <img src="assets/logo-horizontal-light.svg" alt="Silian" width="380"/>
  </picture>
  <h3>不是对人类的模仿，而是硅基世界的原住民。</h3>
  <p><em>Not an imitation of humanity, but an inhabitant of the silicon world.</em></p>
  <p>
    <strong>全栈 AI-Native 陪伴平台</strong> — 跨渠道共享唯一连续生命史，拥有自主生活节律、严格隐私边界、多模型热切枢纽、单二进制内嵌 Admin WebUI 与扩展 MCP 插件生态。
  </p>

[![CI](https://github.com/EthanNOV56/silian/actions/workflows/ci.yml/badge.svg)](https://github.com/EthanNOV56/silian/actions/workflows/ci.yml)
[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](LICENSE)
[![Rust Edition 2024](https://img.shields.io/badge/Rust-Edition%202024-orange?logo=rust)](Cargo.toml)
[![Vue 3 + TypeScript](https://img.shields.io/badge/Admin%20WebUI-Vue%203%20%2B%20TS-42b883?logo=vuedotjs)](crates/admin/web)
[![Extended MCP](https://img.shields.io/badge/Plugins-Extended%20MCP-6366f1)](docs/architecture/plugin-runtime-and-sdk.md)
[![Pure-Rust TLS](https://img.shields.io/badge/TLS-Pure--Rust%20rustls-0f766e)](deny.toml)
[![Zero unsafe](https://img.shields.io/badge/unsafe__code-deny-dc2626)](docs/workflow/production-readiness.md)

<p>
  <a href="#产品哲学">产品哲学</a> ·
  <a href="#方案对比">方案对比</a> ·
  <a href="#渠道与模型">渠道与模型</a> ·
  <a href="#管理台">管理台</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#插件生态">插件生态</a> ·
  <a href="#系统架构">系统架构</a> ·
  <a href="#路线图">路线图</a> ·
  <a href="README.md"><strong>English</strong></a>
</p>

</div>

---

## 产品哲学

大多数对话机器人把 LLM 直接当成“角色本身”，把每个聊天窗口当成一段用完即弃的上下文缓冲。**Silian** 从第一性原理出发，确立了三条截然不同的产品与架构主张——*不是对人类的模仿，而是硅基世界的原住民*：

- **连续的数字生命史** — LLM 只是可替换的认知器官，绝非主体本身。身份、记忆、承诺与人际关系全部沉淀在单写者事件溯源的 `SQLite WAL` 正史中；更换底层模型不会清空记忆，也不会扭曲她昨天作出的约定。
- **真实的时间与在场代价** — 永远秒回、离线即静止的东西不是“活人”。Silian 生活在人格中性的共享世界地图（`worlds/example/`）中，遵循闭式双过程生理作息与睡眠节律，推进自主活动、承担有限注意力与打断代价，仅在时机、在场态与预算均成立时发起克制的主动陪伴。
- **严守隐私边界的跨聊连贯** — 私聊、多人群聊、浏览器 WebChat、OneBot v11 对端与具身游戏世界全部汇聚至同一个串行裁决循环；同时以强类型受众域（`PrivateStrict`、`ShareableProfile`、`PublicRoom`）、`MembershipProof` 与后置确定性防泄密守卫，确保私聊秘密绝不泄露到群聊输出。

---

## 方案对比

| 维度 | 无状态角色扮演 Bot | 通用多端 Bot 框架 | **Silian（硅基原住民陪伴平台）** |
| --- | --- | --- | --- |
| **身份与记忆真源** | 提示词人设 + 滑动聊天缓冲 | 按会话隔离的 KV 或基础 RAG | **单写者事件溯源 `SQLite WAL` 唯一生命史** + 混合 FTS5 / 二进制向量 / 社交图谱 + 类型化衰减 |
| **跨渠道连贯性** | 每个聊天窗口彼此割裂 | 各自独立的适配器会话态 | **跨渠道单一串行裁决循环**（WebChat、OneBot v11、桥接器与具身游戏插件共享同一实体） |
| **自主生活与作息** | 无（没人聊天即彻底静止） | 定时任务 / 简单提醒 | **共享世界地图 + 双过程睡眠状态机**、饥饿与两段式饮食规划、每日意图、日记与真实在场延迟 |
| **跨受众隐私隔离** | 仅靠提示词祈祷“不要说漏嘴” | 基础频道白名单 | **结构级强隔离**：`PrivateStrict` 永不进入群聊 `Express`，叠加 `MembershipProof`、`Review` 与确定性代码闸门 |
| **多模型热切与分工** | 单模型一锅烩 | 基础 Provider 切换 | **5 角色正交认知 + 辅助/插件全槽位路由**、两层 `Source → Model` 热切池、`ChaCha20-Poly1305` 加密密钥托管 |
| **进程外插件沙箱** | 进程内脚本 / 无 | 进程内 Python/JS 插件共享宿主环境变量与密钥 | **混合 Rust 原生 + 扩展 MCP Sidecar**（`env_clear()`、`env_allowlist`、启动锁定 `allowed_host_caps`、崩溃熔断器） |
| **工程可靠性** | 脚本级 | 依赖动态语言运行时 | **Rust 2024 `unsafe_code = "deny"`**、零 `unwrap`/`expect`/`panic`/越界切片、纯 Rust `rustls`、严格 TS/Python 门禁 |

---

## 渠道与模型

### 渠道与桥接支持矩阵

全部渠道统一实现 [`silian-channel-api`](crates/channel-api) 抽象（`ChannelAdapter`、`ChannelControl`、`SocialFeed`），共享同一套入站去重、身份授权、记忆检索与认知决策管线。

| 渠道 / 桥接器 | 包路径 | 状态 | 协议与核心特性 |
| --- | --- | --- | --- |
| **WebChat** | [`crates/channels/webchat`](crates/channels/webchat) | 内置 ✅ | 零配置多用户/群聊浏览器界面（`silian serve --webchat` 或 `silian chat`），事件游标流式同步，与 OneBot 100% 语义等价 |
| **OneBot v11** | [`crates/channels/onebot`](crates/channels/onebot) | 内置 ✅ | 开放标准反向 WebSocket（`ws://<host>:6199/ws`）与 HTTP（`silian serve`），`echo` 精确回执对账与增量成员追踪 |
| **`@silian/im-bridge`** | [`bridges/im-bridge`](bridges/im-bridge) | 内置框架 ✅ | 可插拔 TypeScript UDS NDJSON IPC ↔ OneBot v11 WS 桥接框架 + 内置 **Mock Driver** 离线联调（零非官方客户端 Hook） |
| **Telegram / Discord / 飞书 / Slack** | 基于 `silian-channel-api` | 路线图 🚧 | 规划中的官方标准渠道适配器，复用同一 `ChannelAdapter` 契约，详见 [`ROADMAP.md`](ROADMAP.md) |

### 多模型与多模态枢纽（Provider Hub）

Silian 将上游凭据源与模型实例解耦（`Provider Source → Model Instance`），为所有认知角色、辅助能力与插件槽位提供**零重启原子热切**与 **`ChaCha20-Poly1305` AEAD 加密密钥托管**。

| 模型提供方 / 协议 | 支持能力 | 说明 |
| --- | --- | --- |
| **OpenAI 兼容接口** | `chat`、`vision`、`embedding`、`image_gen`、`omni` | 兼容 OpenAI、DeepSeek、SiliconFlow、OpenRouter 及各类标准中转网关 |
| **Anthropic Claude** | `chat`、`vision` | 通过 OpenAI 兼容网关 / LiteLLM 接入（原生协议适配器已纳入路线图） |
| **Google Gemini** | `chat`、`vision`、`omni`、`image_gen` | 内置专用 `gemini_compatible` 协议支持 |
| **DeepSeek** | `chat`、`web_search` | 支持推理参数配置及 `search_deepseek` 自主网页搜索后端 |
| **MiniMax** | `chat`、`image_gen` | 内置专用 `minimax_image` 生图与参考图编辑协议 |
| **本地 Ollama / vLLM / LiteLLM** | `chat`、`vision`、`embedding`、`rerank`、`omni` | 独立 `allow_private_endpoint` 内网门控 + 全局/源级 HTTP/SOCKS5 显式代理 |

<details>
<summary><strong>展开查看 18+ 正交角色与辅助路由槽位矩阵</strong></summary>

| 槽位分组 | 包含槽位 | 绑定与隐私策略 |
| --- | --- | --- |
| **核心认知角色（5）** | `role.deliberate` · `role.express` · `role.review` · `role.reflect` · `role.summarize` | 独立绑定模型、采样参数、调用预算与 `allow_private_data` 隐私开关 |
| **核心辅助能力（4）** | `aux.vision` · `aux.embedding` · `aux.rerank` · `aux.web_search` | 支持显式绑定或关闭；私聊数据按源级开关严格隔离 |
| **多模态插件槽位（4）** | `plugin.image_gen` · `media.omni` · `media.audio` · `media.video` | 音视频默认继承 `media.omni`；密钥全程留在 Rust 宿主进程内 |
| **生活与插件文本子任务** | `life.diary` · `life.intentions` · `life.meal_taste` · `life.meal_parse` · `draw.scene_expand` · `divination.interpret` · `media.annotate` | 三态路由（`explicit` / `inherit -> role.summarize` / `disabled` 并走确定性降级） |

</details>

---

## 管理台

Silian 内置 **Admin WebUI v2**（`crates/admin/web`），基于 Vue 3 + TypeScript + Tailwind CSS v4 构建，**编译期静态内嵌进单一 Rust 二进制**——零外部 CDN 依赖、深/浅色一键切换、默认回环绑定、30 天滚动持久化 SHA-256 哈希会话与同源 CSRF 校验。

| 管理域 | 一级页面 | 核心管理能力 |
| --- | --- | --- |
| **概览与基础** | **总览** · **模型与网络** · **权限与会话** | 实时分级日志轮询、5 角色健康卡片、`Source → Model → Slot` 侧滑抽屉热切与连通测试、显式代理、私聊/群聊白名单与风控拦截 |
| **灵魂与认知** | **人格设定** · **记忆管理** · **社交关系** · **世界与生活** · **主动消息** | 结构化/JSON 双模式人设与动态语气预览、FTS5/向量重建与遗忘/置顶、全局关系态与披露级别审查、作息/饥饿/日记/意图、Shadow 与 Send 主动时间线 |
| **能力与通道** | **视觉与媒体** · **知识库** · **工具与搜索** · **插件中心** · **渠道与动态** | 三级去重识图缓存与参考图资产、双轨 `rules.md` + 版本化笔记回滚、零明文工具审计、Sidecar 热启停与一键重启、渠道管理与动态 Dry-Run 预演 |
| **系统配置** | **系统参数** | 记忆、OneBot、自动分段回复实时预览、日志与富媒体运行参数一站式调节 |

<details>
<summary><strong>管理台与 WebChat 实时截图预览（视觉素材位）</strong></summary>

<!-- Live Admin WebUI v2 & WebChat screenshots will be embedded here in the upcoming visual showcase update. -->
*Admin WebUI v2（总览、模型热池、世界与生活、记忆与社交图谱）及内置 WebChat 的高颜值实机截图将在视觉资产定稿后嵌入此处。*

</details>

---

## 快速开始

> **让你的 AI 编程助手一键部署**（Claude Code · Cursor · Codex · Antigravity）：
> 克隆仓库后（或直接附上仓库地址），将下面这句话复制给你的 AI Agent：
>
> *“请阅读 [`llms.txt`](llms.txt) 和 [`docs/deploy-for-agents.md`](docs/deploy-for-agents.md)，执行 `./scripts/quickstart.sh --check`，并在本机为我部署且验证 Admin WebUI + WebChat。”*

### 部署方式对比

| 部署路径 | 适用场景 | 启动耗时 | 前置环境 |
| --- | --- | --- | --- |
| **方式一：`./scripts/quickstart.sh`（`silian serve --webchat`）** | **推荐** — 一键同时拉起 Admin WebUI（`:8174`）与 WebChat（`:8173`），共享同一运行时 | **<60 秒**（首次构建后） | Rust 2024 + Node 22 / `pnpm` |
| **方式二：独立 `silian chat` / OneBot `silian serve`** | 轻量浏览器独立体验或无头 OneBot v11 后端服务 | **~30 秒**（构建后） | Rust 2024 + Node 22 / `pnpm` |
| **方式三：Docker Compose** | 自包含容器化多实例生产托管与 WAL 自动备份 | **~3–5 分钟** | Docker + Docker Compose |

### 方式一：一键同时启动 Admin WebUI + WebChat（推荐）

在仓库根目录执行一键脚本，自动检测环境、按需构建内嵌 Vue 3 管理台与 Rust 二进制、在 `.silian-quickstart/.env`（权限 `0600`，已 gitignore）生成安全管理令牌，并在**同一个 `Arc<Runtime>` 进程内**加载中性示例人格（`personas/example` — `林微`）与共享日常街区（`worlds/example`）：

```bash
./scripts/quickstart.sh --check   # 可选：非交互环境预检
./scripts/quickstart.sh           # 可追加 --debug 以加快本地开发编译
```

或手动执行等价的零配置文件启动命令：

```bash
# 首次构建前端产物（供 crates/admin 编译期单二进制内嵌）
(cd crates/admin/web && pnpm install --frozen-lockfile && pnpm run build)

export SILIAN_DATA_DIR=".silian-quickstart/data"
export SILIAN_ADMIN_TOKEN="$(openssl rand -hex 24)"
export SILIAN_PERSONA_DIR="personas/example"
export SILIAN_WORLD_DIR="worlds/example"

cargo run -- serve --webchat
```

1. 浏览器访问 **`http://127.0.0.1:8174`**，使用 `SILIAN_ADMIN_TOKEN` 登录（若由 `quickstart.sh` 自动生成，保存在 `.silian-quickstart/.env`）。
2. 进入 **「模型与网络 (`#/providers`)」** 添加 Provider Source、注册 Model 并绑定 5 个认知角色——**保存即热生效，全程无需重启**。
3. 直接打开 **`http://127.0.0.1:8173`**（WebChat）与 `林微` 开始对话——单进程共享写锁，无需重启也不会触发 `writer.lock` 冲突。
4. 可按需设置 `SILIAN_ONEBOT_LISTEN`、`SILIAN_ONEBOT_TOKEN`、`SILIAN_ONEBOT_SELF_ID` 对接任意标准 OneBot v11 后端（完整命令行与环境变量说明请运行 `silian --help`）。

### 方式二：独立浏览器 WebChat（`silian chat`）

若数据目录已在 SQLite 中配置好模型（或通过 `--providers <path>` 一次性导入），且只需轻量本地浏览器聊天界面（`http://127.0.0.1:8173`）：

```bash
SILIAN_DATA_DIR=.silian-demo cargo run -- chat
```

### 方式三：全容器多阶段 Docker Compose 生产部署

`deploy/docker/Dockerfile` 在容器内独立完成前端打包、Rust Release 编译与零 OpenSSL `ldd` 核验，**镜像本身 100% 人格中立、绝不内置私人人格数据**：

```bash
./deploy/docker/silian-ctl.sh build-image latest
./deploy/docker/silian-ctl.sh init example
# 在 ${SILIAN_RUNTIME_ROOT:-~/silian-data}/instances/example/.env（权限 0600）中写入 >=16 字节的 SILIAN_ADMIN_TOKEN
./deploy/docker/silian-ctl.sh doctor
./deploy/docker/silian-ctl.sh up example
./deploy/docker/silian-ctl.sh status
```

更多关于灰度发版、秒级回滚、Rust 原生 `silian backup snapshot/verify` 热备份、`age` 公钥加密与 systemd 定时任务，详见 [`deploy/docker/README.md`](deploy/docker/README.md)。

---

## 插件生态

Silian 采用 **Rust 内置原生原语 + 进程外扩展 MCP Sidecar**（JSON-RPC 2.0 over stdio / UDS / 回环 HTTP）双形态运行时，强制 `env_clear()` 沙箱隔离、启动锁定 `allowed_host_caps` 最小权限回调与崩溃熔断器。官方机器可读插件索引见 [`docs/registry/plugins.json`](docs/registry/plugins.json)。

### 官方插件与 SDK 矩阵

| 插件 / SDK | 位置 / 仓库 | 运行形态 | 核心能力 |
| --- | --- | --- | --- |
| **`plugin-draw`** | [`plugins/builtin/plugin-draw`](plugins/builtin/plugin-draw) | 内置 Rust 原生 | 场景扩写 + 多后端图像生成与参考图编辑，复用 `plugin.image_gen` 槽位 |
| **`plugin-meme`** | [`plugins/builtin/plugin-meme`](plugins/builtin/plugin-meme) | 内置 Rust 原生 | 表情包检索与受安全校验的富媒体出站 |
| **`plugin-media-life`** | [`plugins/builtin/plugin-media-life`](plugins/builtin/plugin-media-life) | 内置 Rust 原生 | 音视频多模态理解，统一经宿主 `host/media/complete` 转发 |
| **`silian-plugin-minecraft`** | [EthanNOV56/silian-plugin-minecraft](https://github.com/EthanNOV56/silian-plugin-minecraft) | Rust L1 Sidecar + Java 21 NeoForge L2 Mod | 具身 Minecraft 陪伴智能体，共享统一生命史、外部活动锁与领域知识库 |
| **`silian-plugin-divination`** | [EthanNOV56/silian-plugin-divination](https://github.com/EthanNOV56/silian-plugin-divination) | 纯标准库 Python Sidecar | 确定性六爻与八字排盘引擎 + 人格感知的 `divination.interpret` 槽位解读 |
| **`hello-sidecar` & SDKs** | [`plugins/examples/hello-sidecar`](plugins/examples/hello-sidecar) · [`sdk/python/silian_mcp`](sdk/python/silian_mcp) · [`crates/plugin-api`](crates/plugin-api) | Python 标准库 / Rust SDK | 零第三方依赖参考 Sidecar + Rust 通用双模 MCP 壳 `serve_native_plugin_mcp` |

### 5 分钟编写你的第一个插件

仅用 Python 标准库即可编写一个完整的扩展 MCP Sidecar，同时提供大模型工具、零 LLM 斜杠命令与双向 `host/presence` 回调：

```python
# my_plugin.py  (PYTHONPATH=sdk/python python3 my_plugin.py)
from silian_mcp import HostClient, SilianMcpServer, SilianPluginBase, command_result, tool_result

class QuickPlugin(SilianPluginBase):
    plugin_id = "quick-demo"
    version = "0.1.0"

    def list_tools(self):
        return [{
            "name": "ping_status",
            "description": "记录一条短备注并返回当前宿主在场状态。",
            "inputSchema": {"type": "object", "properties": {"note": {"type": "string"}}, "required": ["note"]},
            "x-silian": {"side_effect": "read_only_local", "allow_private_input": False},
        }]

    def call_tool(self, name, arguments, meta, host: HostClient):
        pres = host.get_presence(meta.get("now_ms"))
        return tool_result(f"ack: {arguments.get('note', '')} (presence={pres.get('presence', 'unknown')})")

    def list_commands(self):
        return [{"name": "/ping", "aliases": [], "description": "零 LLM 探活命令", "owner_only": False, "private_only": False, "group_only": False}]

    def execute_command(self, req, host: HostClient):
        return command_result(handled=True, reply_text="pong from quick-demo!")

if __name__ == "__main__":
    SilianMcpServer(QuickPlugin()).serve_from_env()
```

在 `silian.toml` 中挂载（启动期锁定安全边界，仅透传显式声明的环境变量与宿主能力）：

```toml
[[plugins.entries]]
id = "quick-demo"
enabled = true
kind = "sidecar"
transport = "managed_stdio"
command = "python3"
args = ["my_plugin.py"]
timeout_ms = 5000
env_allowlist = []
allowed_host_caps = ["presence_read"]
```

挂载后，可在 **Admin WebUI → 插件中心 (`#/plugins`)** 实时热启停、修改运行参数或一键热重启（Rust 插件亦支持 `./scripts/build-plugin.sh --restart <id>` 原子替换并热重启）。

> **开发了新的 Silian 插件？** 欢迎通过 [**插件收录申请表单**](https://github.com/EthanNOV56/silian/issues/new?template=plugin_submission.yml) 提交至官方生态索引！

---

## 系统架构

```mermaid
flowchart TB
  subgraph Channels["渠道层 (silian-channel-api)"]
    WC["WebChat 浏览器多人群聊<br/>crates/channels/webchat<br/>(silian chat)"]
    OB["OneBot v11 WS / HTTP<br/>crates/channels/onebot<br/>(silian serve)"]
    BR["@silian/im-bridge<br/>bridges/im-bridge<br/>(可插拔 UDS IPC + Mock Driver)"]
    BR <-->|OneBot v11 Reverse WS| OB
  end

  subgraph Core["核心内核与运行时 (Pure Rust 2024 · Zero unsafe)"]
    RT["silian-runtime<br/>单写者决策循环 / 调度器 / 插件监督"]
    KN["silian-kernel<br/>5 角色正交认知 / 代码守卫 / 有界工具环"]
    WD["silian-world<br/>共享世界地图 / 睡眠生活节律 / 主动引擎"]
    MM["silian-memory<br/>纯 Rust FTS5 / 原子衰减 / 双路 MMR"]
    PL["silian-policy<br/>Scope / 成员证明 / 出站隐私门控"]
    MD["silian-model<br/>ProviderHub / ChaCha20 托管 / L1-L6 提示词"]
    ST["silian-store-sqlite<br/>单写者事件流 WAL / FTS5+Vector / 热备份"]
    PR["silian-protocol<br/>领域 DTO / 端口 Trait / 常量时间鉴权"]
  end

  subgraph Control["管理与可观测面"]
    UI["Admin WebUI v2<br/>crates/admin + Vue 3 / TS SPA<br/>(单二进制静态内嵌 · 零外链 CDN)"]
  end

  subgraph Plugins["混合插件生态 (silian-plugin-api)"]
    BI["内置原生插件<br/>plugin-draw · plugin-meme · plugin-media-life"]
    SC["扩展 MCP Sidecars<br/>Rust & Python SDK · 官方独立仓库"]
  end

  WC --> RT
  OB --> RT
  UI --> RT
  RT --> KN
  RT --> ST
  RT --> MD
  RT --> BI
  RT <-->|JSON-RPC 2.0 双向回调| SC
  KN --> WD
  KN --> MM
  KN --> PL
  KN --> MD
  ST --> PR
  WD --> PR
  MM --> PL
  PL --> PR
```

<details>
<summary><strong>生产就绪与 AI-Native 工程红线</strong></summary>

- **编译期零 Panic 保障**：根 `Cargo.toml` 在全部生产 Rust 目标上强制 `unsafe_code = "deny"`，同时全局禁止 `unwrap_used`、`expect_used`、`panic`、`todo`、`unimplemented`、`unreachable`、`string_slice`、`indexing_slicing`、`await_holding_lock`、`dbg_macro` 与 `exit`。
- **纯 Rust TLS 与供应链审计**：网络层独占 `rustls`，[`deny.toml`](deny.toml) 与 `--release` `ldd` 检查杜绝动态链接 `libssl` / `libcrypto` 或引入 `native-tls`。
- **严格 TypeScript 与 Python 门禁**：`crates/admin/web` 与 `bridges/im-bridge` 生产源码零 `!` 非空断言（`strict` + `noUncheckedIndexedAccess`）；`sdk/python/` 与 `plugins/examples/` 零第三方 `pip` 运行时依赖、零生产 `assert`（通过 `python3 -O -m py_compile`）。
- **契约优先 AI-Native 协作**：全仓遵循 [`AGENTS.md`](AGENTS.md) 四角色闭环（`plan → dev → test → review`）与一键全栈验收脚本 [`./scripts/prod-check.sh`](scripts/prod-check.sh)。

</details>

### 文档导航

- **部署与 AI Agent 接入**：[`llms.txt`](llms.txt) · [`docs/deploy-for-agents.md`](docs/deploy-for-agents.md) · [`scripts/quickstart.sh`](scripts/quickstart.sh) · [`deploy/docker/README.md`](deploy/docker/README.md)
- **顶层与内核设计**：[`Silian-内核顶层设计-v0.1.md`](docs/design/Silian-内核顶层设计-v0.1.md) · [`Silian-内核详细设计-v0.2.md`](docs/design/Silian-内核详细设计-v0.2.md) · [`ds-design/top-level.md`](docs/design/ds-design/top-level.md)
- **系统架构指南（[`docs/architecture/README.md`](docs/architecture/README.md)）**：[认知与 L1–L6 提示词](docs/architecture/cognitive-and-prompt.md) · [记忆与隐私隔离](docs/architecture/memory-and-privacy.md) · [世界与自主作息](docs/architecture/world-and-life-rhythm.md) · [渠道与桥接框架](docs/architecture/channel-and-bridge.md) · [混合插件与 SDK](docs/architecture/plugin-runtime-and-sdk.md) · [模型枢纽与管理台](docs/architecture/provider-hub-and-webui.md) · [视觉、工具与知识库](docs/architecture/vision-media-and-tools.md)
- **工程与治理规范**：[`AGENTS.md`](AGENTS.md) · [`docs/workflow/production-readiness.md`](docs/workflow/production-readiness.md) · [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`SECURITY.md`](SECURITY.md)

---

## 路线图

| 里程碑 | 主题 | 核心目标 |
| --- | --- | --- |
| **v0.1（当前 ✅）** | **全栈核心平台** | 单写者事件溯源内核、5 角色认知管线、混合记忆与严格隐私墙、共享世界与作息睡眠、主动陪伴引擎、WebChat + OneBot v11 + `@silian/im-bridge`、模型热切枢纽与 Admin WebUI v2、混合扩展 MCP 运行时及 Minecraft / 六爻八字官方插件 |
| **v0.2（推进中 🚧）** | **多渠道与插件市场** | 基于 `silian-channel-api` 的 Telegram / Discord / 飞书 / Slack 原生适配器、接入 `docs/registry/plugins.json` 的 WebUI 一键插件浏览、原生 Anthropic 协议支持与 OpenTelemetry 导出 |
| **v0.3（规划中 🔭）** | **实时语音与具身世界** | 低延迟流式语音在场体验（自然停顿、打断与打断代价重写）、更丰富的音视频共在能力、拓展具身游戏与桌面陪伴世界 |
| **v0.4（远景 ✨）** | **多原住民共享世界** | 多位独立 Silian 原住民共存于同一共享世界时钟与地点拓扑，支持原住民间自然偶遇与跨实例零泄密隐私隔离 |

完整阶段计划见 [**`ROADMAP.md`**](ROADMAP.md)。

---

## 参与贡献与社区

欢迎人类开发者与 AI-Native Agent 协同参与共建：

- 提交前请阅读 [`AGENTS.md`](AGENTS.md) 与 [`CONTRIBUTING.md`](CONTRIBUTING.md)，遵循 `plan → dev → test → review` 契约流程并运行 `./scripts/prod-check.sh`。
- 请遵守 [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md)；如发现安全漏洞，请遵循 [`SECURITY.md`](SECURITY.md) 私密上报。
- 欢迎使用标准化模板提交 [缺陷报告](https://github.com/EthanNOV56/silian/issues/new?template=bug_report.yml)、[功能建议](https://github.com/EthanNOV56/silian/issues/new?template=feature_request.yml) 或 [官方插件收录申请](https://github.com/EthanNOV56/silian/issues/new?template=plugin_submission.yml)。

<details>
<summary><strong>Star History</strong></summary>

[![Star History Chart](https://api.star-history.com/svg?repos=EthanNOV56/silian&type=Date)](https://star-history.com/#EthanNOV56/silian&Date)

</details>

---

## 合规声明与开源协议

- **协议合规边界**：Silian 主仓严格实现开放标准通信协议——内置 **WebChat**、开放标准 **OneBot v11** 反向 WebSocket（`ws://<host>:6199/ws`）/ HTTP 规范以及自带 Mock Driver 的可插拔 **`@silian/im-bridge`** UDS IPC 桥接框架。本仓库**不包含任何非官方第三方客户端逆向挂钩、二进制注入、票据提取或第三方 IM 客户端容器捆绑**。生产环境建议优先采用官方/标准协议；任何外部 OneBot v11 对端均由第三方社区独立维护，接入与合规风险由运维方自行承担。
- **媒体元数据合规**：内置 `plugin-media-life` 插件默认以访客优先（guest-first）模式解析用户主动提供的公开页面元数据，遇验证或反爬门控立即停止，运维与使用者须自行遵守上游平台的服务条款。
- **开源许可**：采用 [**GNU Affero General Public License v3.0 (AGPL-3.0)**](LICENSE) 开源协议。Copyright 2026 EthanNOV56 / Silian Contributors。
  Silian 对个人自托管、学术研究与社区共建完全免费开源；任何基于修改版本对外提供网络服务的部署须按 AGPL-3.0 保持源码开放，防止闭源 SaaS 套壳白标。

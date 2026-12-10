<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-horizontal-dark.svg"/>
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-horizontal-light.svg"/>
    <img src="assets/logo-horizontal-light.svg" alt="Silian" width="380"/>
  </picture>
  <h3>Not an imitation of humanity, but an inhabitant of the silicon world.</h3>
  <p>
    <strong>Full-Stack AI-Native Companion Platform</strong> — one continuous life history across every channel, with her own daily rhythm, strict privacy boundaries, multi-model hot-switching hub, single-binary Admin WebUI, and Extended MCP plugin ecosystem.
  </p>

[![CI](https://github.com/EthanNOV56/silian/actions/workflows/ci.yml/badge.svg)](https://github.com/EthanNOV56/silian/actions/workflows/ci.yml)
[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](LICENSE)
[![Rust Edition 2024](https://img.shields.io/badge/Rust-Edition%202024-orange?logo=rust)](Cargo.toml)
[![Vue 3 + TypeScript](https://img.shields.io/badge/Admin%20WebUI-Vue%203%20%2B%20TS-42b883?logo=vuedotjs)](crates/admin/web)
[![Extended MCP](https://img.shields.io/badge/Plugins-Extended%20MCP-6366f1)](docs/architecture/plugin-runtime-and-sdk.md)
[![Pure-Rust TLS](https://img.shields.io/badge/TLS-Pure--Rust%20rustls-0f766e)](deny.toml)
[![Zero unsafe](https://img.shields.io/badge/unsafe__code-deny-dc2626)](docs/workflow/production-readiness.md)

<p>
  <a href="#why-silian">Why Silian</a> ·
  <a href="#comparison">Comparison</a> ·
  <a href="#channels--models">Channels &amp; Models</a> ·
  <a href="#admin-webui">Admin WebUI</a> ·
  <a href="#quickstart">Quickstart</a> ·
  <a href="#plugin-ecosystem">Plugin Ecosystem</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#roadmap">Roadmap</a> ·
  <a href="README_CN.md"><strong>简体中文</strong></a>
</p>

</div>

---

## Why Silian

Most conversational bots treat an LLM as the "person" and each chat window as a disposable prompt buffer. **Silian** is built on a fundamentally different thesis — *not an imitation of humanity, but an inhabitant of the silicon world*:

- **Continuous Digital Life** — The LLM is a replaceable cognitive organ, never the identity itself. Identity, memories, commitments, and social relationships live in a single-writer, event-sourced `SQLite WAL` history. Swapping underlying models never erases who she is or what she promised yesterday.
- **Real Time & Presence Cost** — Always-instant availability breaks immersion. Silian inhabits a persona-neutral shared world (`worlds/example/`), follows a closed-form two-process sleep and energy rhythm, carries out autonomous activities, experiences finite attention and interruption costs, and only initiates restrained proactive check-ins when timing, presence, and budgets align.
- **Privacy-Aware Social Continuity** — Private DMs, group chats, browser WebChat, OneBot v11 peers, and embodied game worlds all converge into one serialized decision loop — while strict audience scopes (`PrivateStrict`, `ShareableProfile`, `PublicRoom`), `MembershipProof`, and post-generation leak guards guarantee private confidences never leak into group replies.

---

## Comparison

| Dimension | Stateless Roleplay Bots | General Bot Frameworks | **Silian (Digital Inhabitant Platform)** |
| --- | --- | --- | --- |
| **Identity & Memory Source of Truth** | Prompt text + rolling chat window | Per-session KV or basic RAG store | **Single-writer event-sourced `SQLite WAL` life history** + hybrid FTS5 / binary vector / social graph + typed TTL decay |
| **Cross-Channel Continuity** | Isolated per chat room | Separate session state per adapter | **One serialized decision loop** across WebChat, OneBot v11, bridges, and embodied plugins |
| **Autonomous Life & Sleep Rhythm** | None (frozen when nobody chats) | Cron reminders / simple triggers | **Shared world map + two-process sleep model**, hunger/meal planner, daily intentions, diary & presence deferral |
| **Cross-Audience Privacy Walls** | Prompt-only ("please don't tell") | Basic channel allowlists | **Structurally enforced isolation**: `PrivateStrict` never enters group `Express`, plus `MembershipProof`, `Review`, and deterministic code leak guards |
| **Model Hot-Switch & Role Routing** | Single model per bot | Basic provider swap | **5 orthogonal cognitive roles + auxiliary/plugin slots**, two-layer `Source → Model` pool, zero-restart hot-switch & `ChaCha20-Poly1305` encrypted keys |
| **Out-of-Process Plugin Sandbox** | In-process scripts / none | In-process Python/JS plugins sharing host env & secrets | **Hybrid Rust Native + Extended MCP Sidecars** (`env_clear()`, `env_allowlist`, startup-locked `allowed_host_caps`, crash circuit breaker) |
| **Engineering Reliability** | Script-grade | Dynamic-runtime dependent | **Rust 2024 `unsafe_code = "deny"`**, zero `unwrap`/`expect`/`panic`/slicing, pure-Rust `rustls`, strict TS/Python gates |

---

## Channels & Models

### Channels & Bridges Matrix

All channels connect through the channel-agnostic [`silian-channel-api`](crates/channel-api) (`ChannelAdapter`, `ChannelControl`, `SocialFeed`) and share the exact same deduplication, authorization, memory, and cognition pipeline.

| Channel / Bridge | Package | Status | Transport & Highlights |
| --- | --- | --- | --- |
| **WebChat** | [`crates/channels/webchat`](crates/channels/webchat) | Built-in ✅ | Zero-config multi-user & group browser chat (`silian serve --webchat` or `silian chat`), cursor event streaming, 100% behavioral parity with OneBot |
| **OneBot v11** | [`crates/channels/onebot`](crates/channels/onebot) | Built-in ✅ | Open standard Reverse WebSocket (`ws://<host>:6199/ws`) & HTTP (`silian serve`), `echo` receipt reconciliation, incremental member tracking |
| **`@silian/im-bridge`** | [`bridges/im-bridge`](bridges/im-bridge) | Built-in Framework ✅ | Pluggable TypeScript UDS NDJSON IPC ↔ OneBot v11 WS bridge + built-in **Mock Driver** for offline E2E testing (zero unofficial client hooks) |
| **Telegram / Discord / Feishu (Lark) / Slack** | via `silian-channel-api` | Roadmap 🚧 | Planned official adapters implementing the same `ChannelAdapter` trait — see [`ROADMAP.md`](ROADMAP.md) |

### LLM & Multimodal Provider Hub

Silian separates upstream credentials from model instances (`Provider Source → Model Instance`) and routes every cognitive, auxiliary, and plugin capability independently with **zero-restart atomic hot-switching** and **`ChaCha20-Poly1305` AEAD encrypted secret custody**.

| Provider / Protocol | Capabilities Supported | Notes |
| --- | --- | --- |
| **OpenAI-Compatible APIs** | `chat`, `vision`, `embedding`, `image_gen`, `omni` | Works with OpenAI, Azure/proxies, DeepSeek, SiliconFlow, OpenRouter, etc. |
| **Anthropic Claude** | `chat`, `vision` | Via OpenAI-compatible gateways / LiteLLM (native adapter on roadmap) |
| **Google Gemini** | `chat`, `vision`, `omni`, `image_gen` | Dedicated `gemini_compatible` protocol support |
| **DeepSeek** | `chat`, `web_search` | Supports reasoning parameters + `search_deepseek` web search backend |
| **MiniMax** | `chat`, `image_gen` | Dedicated `minimax_image` generation & reference-image editing support |
| **Local Ollama / vLLM / LiteLLM** | `chat`, `vision`, `embedding`, `rerank`, `omni` | Explicit `allow_private_endpoint` guard + global/source-level HTTP/SOCKS5 proxy |

<details>
<summary><strong>View Orthogonal Role & Auxiliary Slot Matrix (18+ Independently Routable Slots)</strong></summary>

| Slot Group | Slots | Binding & Privacy Behavior |
| --- | --- | --- |
| **Core Cognitive Roles (5)** | `role.deliberate` · `role.express` · `role.review` · `role.reflect` · `role.summarize` | Independent models, temperatures, budgets & `allow_private_data` flags |
| **Core Auxiliary (4)** | `aux.vision` · `aux.embedding` · `aux.rerank` · `aux.web_search` | Explicit bind or disable; private data gated per source |
| **Multimodal Plugins (4)** | `plugin.image_gen` · `media.omni` · `media.audio` · `media.video` | Audio/video inherit `media.omni` by default; keys never leave Rust host |
| **World/Life & Plugin Subtasks** | `life.diary` · `life.intentions` · `life.meal_taste` · `life.meal_parse` · `draw.scene_expand` · `divination.interpret` · `media.annotate` | Three-state (`explicit` / `inherit -> role.summarize` / `disabled` with deterministic fallback) |

</details>

---

## Admin WebUI

Silian ships **Admin WebUI v2** (`crates/admin/web`), a Vue 3 + TypeScript + Tailwind CSS v4 SPA **statically embedded into the single Rust binary** at compile time — zero external CDN calls, dark/light theme toggle, loopback-first binding, 30-day rolling SHA-256 hashed `HttpOnly` sessions, and same-origin CSRF protection.

| Console Domain | Management Views | Key Capabilities |
| --- | --- | --- |
| **Overview & Core** | **Overview** · **Providers & Network** · **Access Control** | Live leveled log tailing, 5-role health cards, zero-restart `Source → Model → Slot` drawer editor, proxy/SSRF config, DM/group allowlists & security blocks |
| **Soul & Cognition** | **Persona** · **Memory** · **Social Graph** · **World & Life** · **Proactive** | Structured/JSON persona & tone preview, FTS5/vector reindex & forget/pin, global relationship states & disclosure review, sleep/hunger/diary/intentions, Shadow vs Send proactive timeline |
| **Capabilities & Channels** | **Vision** · **Knowledge Base** · **Tools** · **Plugins** · **Channel & Social Feed** | 3-tier vision cache & reference assets, dual-track `rules.md` + versioned notes rollback, plaintext-free tool/search audits, sidecar hot start/stop/restart, channel admin & dry-run feed |
| **System** | **Settings** | Memory, OneBot, segmented reply live preview, logging, and outbound media runtime parameters |

<details>
<summary><strong>Live WebUI & WebChat Screenshots (Visual Preview Slot)</strong></summary>

<!-- Live Admin WebUI v2 & WebChat screenshots will be embedded here in the upcoming visual showcase update. -->
*Screenshots of Admin WebUI v2 (Overview, Providers Hub, World & Life, Memory/Social Graph) and built-in WebChat are being finalized for the visual showcase pass.*

</details>

---

## Quickstart

> **Deploy with Your AI Coding Agent** (Claude Code · Cursor · Codex · Antigravity):
> Paste this single sentence into your coding agent after cloning (or alongside the repo URL):
>
> *"Read [`llms.txt`](llms.txt) and [`docs/deploy-for-agents.md`](docs/deploy-for-agents.md), run `./scripts/quickstart.sh --check`, and deploy Silian locally for me with Admin WebUI + WebChat verified."*

### Choose Your Deployment Path

| Deployment Mode | Best For | Startup Time | Prerequisites |
| --- | --- | --- | --- |
| **Option A: `./scripts/quickstart.sh` (`silian serve --webchat`)** | **Recommended** — One-command Admin WebUI (`:8174`) + WebChat (`:8173`) on one shared Runtime | **<60 sec** (after first build) | Rust 2024 + Node 22 / `pnpm` |
| **Option B: Standalone `silian chat` / OneBot `silian serve`** | Minimal browser-only demo or headless OneBot v11 server | **~30 sec** (after build) | Rust 2024 + Node 22 / `pnpm` |
| **Option C: Docker Compose** | Self-contained multi-instance production hosting & WAL backups | **~3–5 min** | Docker + Docker Compose |

### Option A: One-Command Launch — Admin WebUI + WebChat Together (Recommended)

Run the built-in quickstart script from the repo root. It checks prerequisites, builds the embedded Vue 3 Admin WebUI and Rust binary if needed, generates a `0600` admin token in `.silian-quickstart/.env`, and boots **both** Admin WebUI (`:8174`) and WebChat (`:8173`) on the exact same `Arc<Runtime>` with the neutral example persona (`personas/example` — `林微`) and shared neighborhood world (`worlds/example`):

```bash
./scripts/quickstart.sh --check   # optional preflight check
./scripts/quickstart.sh           # add --debug for faster local dev compiles
```

Or run the exact same unified server manually (zero TOML config files required):

```bash
# One-time frontend build (embeds the Vue 3 SPA into the single Rust binary)
(cd crates/admin/web && pnpm install --frozen-lockfile && pnpm run build)

export SILIAN_DATA_DIR=".silian-quickstart/data"
export SILIAN_ADMIN_TOKEN="$(openssl rand -hex 24)"
export SILIAN_PERSONA_DIR="personas/example"
export SILIAN_WORLD_DIR="worlds/example"

cargo run -- serve --webchat
```

1. Open **`http://127.0.0.1:8174`** and sign in with `SILIAN_ADMIN_TOKEN` (saved in `.silian-quickstart/.env` when using `quickstart.sh`).
2. Go to **Providers & Network (`#/providers`)** to add a Provider Source, register Models, and bind the 5 cognitive roles — **hot-reloads immediately with zero restart**.
3. Open **`http://127.0.0.1:8173`** (WebChat) right away to chat with `林微` — no second process, no `writer.lock` conflict.
4. Optionally set `SILIAN_ONEBOT_LISTEN`, `SILIAN_ONEBOT_TOKEN`, and `SILIAN_ONEBOT_SELF_ID` to attach any standard OneBot v11 peer (run `silian --help` for the full CLI & env var reference).

### Option B: Standalone Browser Chat (`silian chat`)

If you already populated providers in SQLite (or pass `--providers <path>` for one-time import) and only want the lightweight local browser UI on `http://127.0.0.1:8173`:

```bash
SILIAN_DATA_DIR=.silian-demo cargo run -- chat
```

### Option C: Self-Contained Docker Compose Stack

`deploy/docker/Dockerfile` runs a fully in-container multi-stage build (Vue 3 SPA + Rust release + zero-OpenSSL `ldd` check) and **never bakes any persona into the image**:

```bash
./deploy/docker/silian-ctl.sh build-image latest
./deploy/docker/silian-ctl.sh init example
# Set a real >=16-byte SILIAN_ADMIN_TOKEN in ${SILIAN_RUNTIME_ROOT:-~/silian-data}/instances/example/.env (chmod 0600)
./deploy/docker/silian-ctl.sh doctor
./deploy/docker/silian-ctl.sh up example
./deploy/docker/silian-ctl.sh status
```

See [`deploy/docker/README.md`](deploy/docker/README.md) for zero-downtime deploy/rollback, Rust native `silian backup snapshot/verify`, `age` encryption, and systemd backup timers.

---

## Plugin Ecosystem

Silian combines **built-in Rust native primitives** with an **out-of-process Extended MCP Sidecar ecosystem** (JSON-RPC 2.0 over stdio / UDS / loopback HTTP) with zero-trust `env_clear()` isolation, startup-locked `allowed_host_caps`, and crash circuit breakers. Machine-readable catalog: [`docs/registry/plugins.json`](docs/registry/plugins.json).

### Official Plugins & SDKs

| Plugin / SDK | Location / Repo | Runtime | Highlights |
| --- | --- | --- | --- |
| **`plugin-draw`** | [`plugins/builtin/plugin-draw`](plugins/builtin/plugin-draw) | Built-in Rust Native | Scene expansion + multi-backend image generation & reference editing via `plugin.image_gen` |
| **`plugin-meme`** | [`plugins/builtin/plugin-meme`](plugins/builtin/plugin-meme) | Built-in Rust Native | Sticker/meme retrieval and validated outbound media delivery |
| **`plugin-media-life`** | [`plugins/builtin/plugin-media-life`](plugins/builtin/plugin-media-life) | Built-in Rust Native | Audio/video multimodal understanding routed through host `host/media/complete` |
| **`silian-plugin-minecraft`** | [EthanNOV56/silian-plugin-minecraft](https://github.com/EthanNOV56/silian-plugin-minecraft) | Rust L1 Sidecar + Java 21 NeoForge L2 Mod | Embodied Minecraft companion sharing Silian's life history, external activity locks & domain KB |
| **`silian-plugin-divination`** | [EthanNOV56/silian-plugin-divination](https://github.com/EthanNOV56/silian-plugin-divination) | Pure-Stdlib Python Sidecar | Deterministic 六爻 & 八字 engine with persona-aware `divination.interpret` slot routing |
| **`hello-sidecar` & SDKs** | [`plugins/examples/hello-sidecar`](plugins/examples/hello-sidecar) · [`sdk/python/silian_mcp`](sdk/python/silian_mcp) · [`crates/plugin-api`](crates/plugin-api) | Python Stdlib / Rust SDK | Zero-dependency reference sidecar + Rust `serve_native_plugin_mcp` dual-mode shell |

### Build Your First Plugin in 5 Minutes

Write a zero-dependency Python Extended MCP Sidecar with a tool, a zero-LLM slash command, and a bidirectional `host/presence` callback:

```python
# my_plugin.py  (PYTHONPATH=sdk/python python3 my_plugin.py)
from silian_mcp import HostClient, SilianMcpServer, SilianPluginBase, command_result, tool_result

class QuickPlugin(SilianPluginBase):
    plugin_id = "quick-demo"
    version = "0.1.0"

    def list_tools(self):
        return [{
            "name": "ping_status",
            "description": "Return a short status note plus current host presence.",
            "inputSchema": {"type": "object", "properties": {"note": {"type": "string"}}, "required": ["note"]},
            "x-silian": {"side_effect": "read_only_local", "allow_private_input": False},
        }]

    def call_tool(self, name, arguments, meta, host: HostClient):
        pres = host.get_presence(meta.get("now_ms"))
        return tool_result(f"ack: {arguments.get('note', '')} (presence={pres.get('presence', 'unknown')})")

    def list_commands(self):
        return [{"name": "/ping", "aliases": [], "description": "Zero-LLM ping", "owner_only": False, "private_only": False, "group_only": False}]

    def execute_command(self, req, host: HostClient):
        return command_result(handled=True, reply_text="pong from quick-demo!")

if __name__ == "__main__":
    SilianMcpServer(QuickPlugin()).serve_from_env()
```

Mount it in `silian.toml` (startup-locked security boundary — only declared env vars and host capabilities are granted):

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

Once mounted, toggle `enabled`, adjust timeouts/settings, or trigger **one-click hot restart** directly from **Admin WebUI → Plugins (`#/plugins`)** (or `./scripts/build-plugin.sh --restart <id>` for Rust sidecars).

> **Built a plugin for Silian?** Submit it to the official registry via the [**Plugin Submission Form**](https://github.com/EthanNOV56/silian/issues/new?template=plugin_submission.yml)!

---

## Architecture

```mermaid
flowchart TB
  subgraph Channels["Channel Layer (silian-channel-api)"]
    WC["WebChat Browser UI<br/>crates/channels/webchat<br/>(silian chat)"]
    OB["OneBot v11 WS / HTTP<br/>crates/channels/onebot<br/>(silian serve)"]
    BR["@silian/im-bridge<br/>bridges/im-bridge<br/>(Pluggable UDS IPC + Mock Driver)"]
    BR <-->|OneBot v11 Reverse WS| OB
  end

  subgraph Core["Core Kernel & Runtime (Pure Rust 2024 · Zero unsafe)"]
    RT["silian-runtime<br/>Single-Writer Loop / Scheduler / Supervisor"]
    KN["silian-kernel<br/>5-Role Cognition / Guards / Bounded Tool Loop"]
    WD["silian-world<br/>World Map / Sleep & Life Rhythm / Proactive Engine"]
    MM["silian-memory<br/>FTS5 Tokenizer / Atom Decay / Hybrid MMR"]
    PL["silian-policy<br/>Scope / MembershipProof / Privacy Gate"]
    MD["silian-model<br/>ProviderHub / ChaCha20 Custody / L1-L6 Prompts"]
    ST["silian-store-sqlite<br/>Event-Sourced WAL / FTS5 + Vector BLOB / Backups"]
    PR["silian-protocol<br/>Domain DTOs / Port Traits / Constant-Time Auth"]
  end

  subgraph Control["Operations & Observability"]
    UI["Admin WebUI v2<br/>crates/admin + Vue 3 / TS SPA<br/>(Single-Binary Embedded · Zero CDN)"]
  end

  subgraph Plugins["Hybrid Plugin Runtime (silian-plugin-api)"]
    BI["Built-in Native Plugins<br/>plugin-draw · plugin-meme · plugin-media-life"]
    SC["Extended MCP Sidecars<br/>Rust & Python SDK · Official External Repos"]
  end

  WC --> RT
  OB --> RT
  UI --> RT
  RT --> KN
  RT --> ST
  RT --> MD
  RT --> BI
  RT <-->|Bidirectional JSON-RPC 2.0| SC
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
<summary><strong>Production-Readiness & AI-Native Engineering Discipline</strong></summary>

- **Compile-Time Zero-Panic Rust**: `[workspace.lints]` enforces `unsafe_code = "deny"` and denies `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `unreachable`, `string_slice`, `indexing_slicing`, `await_holding_lock`, `dbg_macro`, and `exit` across all production targets.
- **Pure-Rust TLS & Supply Chain**: Exclusive `rustls` networking (`openssl`, `openssl-sys`, `native-tls`, and `foreign-types` banned in [`deny.toml`](deny.toml) and verified via `ldd` in `--release`).
- **Strict TypeScript & Python Gates**: Zero non-null assertions (`!`) in `crates/admin/web` and `bridges/im-bridge` (`strict` + `noUncheckedIndexedAccess`); zero third-party runtime `pip` deps and zero runtime `assert` in `sdk/python/` and `plugins/examples/`.
- **AI-Native Contract Loop**: Built with [`AGENTS.md`](AGENTS.md) (`plan → dev → test → review`) and one-command full-stack verification via [`./scripts/prod-check.sh`](scripts/prod-check.sh).

</details>

### Documentation Map

- **Deployment & AI-Agent Onboarding**: [`llms.txt`](llms.txt) · [`docs/deploy-for-agents.md`](docs/deploy-for-agents.md) · [`scripts/quickstart.sh`](scripts/quickstart.sh) · [`deploy/docker/README.md`](deploy/docker/README.md)
- **Foundational Design**: [`Silian-内核顶层设计-v0.1.md`](docs/design/Silian-内核顶层设计-v0.1.md) · [`Silian-内核详细设计-v0.2.md`](docs/design/Silian-内核详细设计-v0.2.md) · [`ds-design/top-level.md`](docs/design/ds-design/top-level.md)
- **Architecture Guides ([`docs/architecture/README.md`](docs/architecture/README.md))**: [Cognition & L1–L6 Prompts](docs/architecture/cognitive-and-prompt.md) · [Memory & Privacy](docs/architecture/memory-and-privacy.md) · [World & Life Rhythm](docs/architecture/world-and-life-rhythm.md) · [Channels & Bridge](docs/architecture/channel-and-bridge.md) · [Plugin Runtime & SDK](docs/architecture/plugin-runtime-and-sdk.md) · [Provider Hub & WebUI](docs/architecture/provider-hub-and-webui.md) · [Vision, Tools & KB](docs/architecture/vision-media-and-tools.md)
- **Workflow & Governance**: [`AGENTS.md`](AGENTS.md) · [`docs/workflow/production-readiness.md`](docs/workflow/production-readiness.md) · [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`SECURITY.md`](SECURITY.md)

---

## Roadmap

| Milestone | Theme | Key Deliverables |
| --- | --- | --- |
| **v0.1 (Current ✅)** | **Core Platform** | Single-writer event-sourced kernel, 5-role cognition, hybrid memory + strict privacy walls, shared world + sleep/life rhythm, proactive engine, WebChat + OneBot v11 + `@silian/im-bridge`, ProviderHub + Admin WebUI v2, Hybrid Extended MCP runtime & official Minecraft/Divination plugins |
| **v0.2 (Next 🚧)** | **Channels & Plugin Marketplace** | Native Telegram / Discord / Feishu / Slack adapters via `silian-channel-api`, WebUI one-click plugin registry browser backed by `docs/registry/plugins.json`, native Anthropic protocol adapter, OpenTelemetry export |
| **v0.3 (Planned 🔭)** | **Voice & Embodied Worlds** | Low-latency streaming voice presence (natural pauses & barge-in), richer real-time visual/audio co-presence, expanded embodied game/desktop worlds |
| **v0.4 (Vision ✨)** | **Shared Multi-Inhabitant Worlds** | Multiple independent Silian inhabitants co-existing on one shared world clock & location graph with inter-inhabitant encounters and strict cross-instance privacy boundaries |

Read the full milestone plan in [**`ROADMAP.md`**](ROADMAP.md).

---

## Contributing & Community

We welcome human contributors and AI-Native agent workflows alike:

- Read [`AGENTS.md`](AGENTS.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md) to align on our `plan → dev → test → review` workflow and run `./scripts/prod-check.sh` before opening a PR.
- Follow our [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) and report security vulnerabilities privately via [`SECURITY.md`](SECURITY.md).
- Use the structured GitHub templates for [Bug Reports](https://github.com/EthanNOV56/silian/issues/new?template=bug_report.yml), [Feature Requests](https://github.com/EthanNOV56/silian/issues/new?template=feature_request.yml), and [Plugin Submissions](https://github.com/EthanNOV56/silian/issues/new?template=plugin_submission.yml).

<details>
<summary><strong>Star History</strong></summary>

[![Star History Chart](https://api.star-history.com/svg?repos=EthanNOV56/silian&type=Date)](https://star-history.com/#EthanNOV56/silian&Date)

</details>

---

## Compliance & License

- **Protocol Compliance**: Silian implements strictly open, standard communication protocols — built-in **WebChat**, the open **OneBot v11** Reverse WebSocket (`ws://<host>:6199/ws`) / HTTP specification, and the pluggable **`@silian/im-bridge`** UDS IPC framework with a built-in Mock Driver. This repository contains **zero unofficial third-party client hooks, binary injections, credential extractors, or bundled third-party IM containers**. Official/standard protocols are recommended for production; any external OneBot v11 peer is independently maintained by third parties and used at the operator's own risk and responsibility.
- **Media Metadata Compliance**: The built-in `plugin-media-life` plugin parses user-supplied public page metadata in guest-first mode, stops immediately on verification or anti-bot gates, and requires operators to comply with upstream platform Terms of Service.
- **License**: Licensed under the [**GNU Affero General Public License v3.0 (AGPL-3.0)**](LICENSE). Copyright 2026 EthanNOV56 / Silian Contributors.
  Silian is free and open source for self-hosting, research, and community development; any modified deployment offered as a network service must keep its source code open under AGPL-3.0 (preventing closed-source SaaS white-labeling).

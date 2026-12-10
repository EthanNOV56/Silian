# Silian Roadmap · 演进路线图

> *Not an imitation of humanity, but an inhabitant of the silicon world.*
> *不是对人类的模仿，而是硅基世界的原住民。*

This roadmap outlines Silian's phased evolution from a rock-solid single-inhabitant full-stack platform (`v0.1`) toward broad channel coverage, a curated plugin marketplace, real-time multimodal presence, and shared multi-inhabitant worlds. Priorities may evolve with community feedback.

---

## v0.1 — Core Digital Inhabitant Platform (`Shipped ✅`)

**Goal**: Deliver a production-grade, persona-neutral, single-binary Rust + Vue 3 platform proving that identity, life rhythm, and privacy isolation belong in deterministic kernel state rather than stateless prompts.

- [x] **Event-Sourced Single-Writer Kernel (`SQLite WAL`, Schema `v1..=v24`)** — Monotonic write terms, additive migrations, WAL-safe `silian backup snapshot/verify`, and deterministic replay.
- [x] **5-Role Orthogonal Cognition & KV-Cache-Stable L1–L6 Prompts** — `Deliberate`, `Express`, `Review`, `Reflect`, and `Summarize` behind an auditable `unsafe_llm` boundary with graded self-heal retries.
- [x] **Hybrid Memory & Strict Cross-Audience Privacy Walls** — Pure-Rust FTS5 + binary `f32` vector BLOB + normalized social graph + MMR reranking; `PrivateStrict` / `ShareableProfile` / `PublicRoom`, `MembershipProof`, `OutputLeakGuard`, and `check_group_private_leak`.
- [x] **Shared World Map, Two-Process Sleep & Restrained Proactive Engine** — `worlds/example/`, finite time & interruption costs, hunger & two-stage meal planning, daily loose intentions, yesterday's diary, chat debounce batching, deterministic segmented bubbles, and 4-source proactive companion with `Shadow` observability mode.
- [x] **Unified Channel Abstraction (`silian-channel-api`)** — Built-in multi-user `WebChat` (`silian chat`), standard `OneBot v11` Reverse WS/HTTP (`silian serve`), and pluggable `@silian/im-bridge` TypeScript UDS IPC framework with Mock Driver.
- [x] **Multi-Provider Hot-Switching Hub & Admin WebUI v2** — Two-layer `Source → Model → Slot` routing, `ChaCha20-Poly1305` encrypted key custody, unified explicit HTTP/SOCKS5 proxy, zero-config bootstrap, and single-binary embedded Vue 3 SPA.
- [x] **Hybrid Native + Extended MCP Plugin Runtime** — Zero-trust `env_clear()` sandboxing, startup-locked `allowed_host_caps`, crash circuit breakers, Rust & zero-dependency Python SDKs, built-in primitives (`plugin-draw`, `plugin-meme`, `plugin-media-life`), and official external plugins (`silian-plugin-minecraft`, `silian-plugin-divination`).
- [x] **Production-Readiness Engineering Gate** — `unsafe_code = "deny"`, zero `unwrap`/`expect`/`panic`/slicing, pure-Rust `rustls`, strict TS/Python checks, and `AGENTS.md` + `./scripts/prod-check.sh`.

---

## v0.2 — Channel Expansion & Plugin Marketplace (`Next 🚧`)

**Goal**: Expand native channel reach on top of `silian-channel-api` and make installing, updating, and verifying community plugins effortless from Admin WebUI.

### Channels & Bridges / 多渠道扩展
- [ ] **Telegram Channel Adapter** (`crates/channels/telegram`) — Long-polling & webhook Bot API adapter mapping DMs, groups, replies, stickers, and media onto `silian-channel-api`.
- [ ] **Discord Channel Adapter** (`crates/channels/discord`) — Gateway WebSocket adapter with per-guild member proof sync, thread isolation, and attachments.
- [ ] **Feishu / Lark & Slack Adapters** — Workspace/enterprise-ready adapters sharing the same strict private-vs-group disclosure boundaries.
- [ ] **Native Anthropic Messages Protocol** — Direct Anthropic protocol support in `ProviderHub` alongside `openai_compatible` and `gemini_compatible` (with prompt-caching breakpoints aligned to L1–L3).

### Plugin Registry & Marketplace DX / 插件市场与开发体验
- [ ] **Admin WebUI Plugin Registry Browser** — Discover, inspect capability declarations (`allowed_host_caps`, `env_allowlist`), and configure community sidecars backed by [`docs/registry/plugins.json`](docs/registry/plugins.json).
- [ ] **Signed Plugin Manifests & Compatibility Checks** — Declare minimum `silian-plugin-api` / Extended MCP protocol versions and validate startup-locked capabilities cleanly.
- [ ] **TypeScript Extended MCP SDK (`sdk/typescript`)** — First-class Node.js/TypeScript sidecar SDK alongside Rust and Python.

### Observability & Operations / 可观测性与运维
- [ ] **OpenTelemetry Tracing & Metrics Export** — Optional OTLP spans for 5-role latencies, KV-cache prefix hit rates, retrieval recalls, and delivery reconciliation.
- [ ] **Live WebChat Upgrades** — Rich inline image/audio uploads, session export, and side-by-side privacy audit inspector.

---

## v0.3 — Multimodal Voice & Embodied Worlds (`Planned 🔭`)

**Goal**: Extend Silian's presence beyond asynchronous text into natural real-time audio/video co-presence and richer embodied environments.

- [ ] **Streaming Voice Presence** — Real-time ASR/TTS & native audio-to-audio turn taking where silence, hesitation, and barge-in carry genuine presence semantics (rewriting the `unsafe_llm` output contract for streaming audio without compromising privacy checks).
- [ ] **Proactive Visual & Audio Sharing** — Co-listening, screen/canvas co-viewing, and multimodal daily-life artifacts seamlessly integrated with `plugin-media-life` and `plugin-draw`.
- [ ] **Embodied World SDK** — Generalize the L1 Rust Extended MCP Sidecar + L2 World Bridge pattern pioneered in `silian-plugin-minecraft` to support additional sandbox games and desktop/web companion surfaces.
- [ ] **Long-Horizon Evaluation Harness** — Automated multi-day blind evaluation probes for register differentiation, memory fuzziness/accuracy, world consistency, and zero cross-audience leaks.

---

## v0.4 — Shared Multi-Inhabitant Worlds (`Vision ✨`)

**Goal**: Allow multiple independent Silian instances to inhabit the same world map, share a common clock and environment, and form genuine inter-inhabitant histories while keeping each inhabitant's private human relationships hermetically sealed.

- [ ] **Shared World Bus (`world_id` Federation)** — Lightweight event broker synchronizing shared location occupancy, weather, and public world events across multiple Silian instances mounted on the same `WorldMapPack`.
- [ ] **Inter-Inhabitant Encounters & Commitments** — Two inhabitants meeting at the same neighborhood cafe, forming shared memories and commitments, without ever cross-leaking their private human conversations.
- [ ] **Cross-Instance Privacy Verification** — Formalized multi-inhabitant isolation tests proving zero private-memory bleed across sibling instances.

---

## How to Influence the Roadmap

- Propose new capabilities via our [**Feature Request Form**](https://github.com/EthanNOV56/silian/issues/new?template=feature_request.yml).
- Submit community plugins via our [**Plugin Submission Form**](https://github.com/EthanNOV56/silian/issues/new?template=plugin_submission.yml).
- Want to help build a milestone item? Review [`AGENTS.md`](AGENTS.md) and [`CONTRIBUTING.md`](CONTRIBUTING.md) before opening a PR!

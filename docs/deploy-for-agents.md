# Silian Deployment Runbook for AI Coding Agents

> **Audience**: Autonomous AI coding agents (Claude Code, Cursor, Codex, Antigravity, etc.) asked by a user to *"deploy Silian"* or *"get this repo running locally"*.
> **Properties**: Deterministic, non-interactive, idempotent, loopback-first, zero-secret-leakage.

---

## 1. Preflight Probe (Run First, Non-Interactive)

Run the built-in preflight script from the repository root:

```bash
./scripts/quickstart.sh --check
```

Minimum versions for each deployment path:

| Dependency | Local Native Path | Docker Compose Path | Probe Command |
| --- | --- | --- | --- |
| **Rust (`rustc` + `cargo`)** | Required (`>= 1.85`, Rust Edition 2024) | Not required on host | `rustc --version && cargo --version` |
| **Node.js + `pnpm`** | Required unless `crates/admin/web/dist/index.html` already exists (`Node >= 22`, `pnpm >= 10`) | Not required on host | `node --version && pnpm --version` |
| **CSPRNG (`openssl` or `python3`)** | Required (to generate `SILIAN_ADMIN_TOKEN`) | Required | `openssl version \|\| python3 --version` |
| **Docker + Compose v2** | Optional | Required (`Docker >= 24`, Compose v2) | `docker --version && docker compose version` |

---

## 2. Deployment Mode Decision Table

Choose the simplest path that satisfies the user's request and available host tools:

| User Goal / Host Environment | Recommended Path | Commands | Exposed Local Ports |
| --- | --- | --- | --- |
| **Fastest local run** (Rust + Node/`pnpm` available; user wants Admin WebUI + browser chat immediately) | **Path A: One-Command Native Quickstart** (`silian serve --webchat`) | `./scripts/quickstart.sh --build-only` then `./scripts/quickstart.sh` (or `--debug` for faster dev compile) | `127.0.0.1:8174` (Admin WebUI), `127.0.0.1:8173` (WebChat) |
| **Custom local daemon / systemd / custom ports or data dir** | **Path B: Direct Binary `silian serve --webchat`** | Build WebUI + binary, generate `0600` `.env`, start `target/release/silian serve --webchat` | Configurable via `SILIAN_ADMIN_BIND` & `SILIAN_WEBCHAT_BIND` |
| **No Rust/Node on host, OR multi-instance production server with WAL backups** | **Path C: Self-Contained Docker Compose** (`deploy/docker/silian-ctl.sh`) | `./deploy/docker/silian-ctl.sh build-image latest && ./deploy/docker/silian-ctl.sh init example` (replace placeholder token!), `doctor`, `up example` | `127.0.0.1:8174` (Admin WebUI), `127.0.0.1:6199` (optional OneBot WS) |

> **Important**: `silian serve --webchat` runs **Admin WebUI (`:8174`) and WebChat (`:8173`) on the exact same `Arc<Runtime>` process**. Do **not** launch `silian serve` and `silian chat` concurrently against the same `SILIAN_DATA_DIR` — SQLite enforces a single-writer lock (`writer.lock`).

---

## 3. Verified Environment Variable Contract

Every variable below is verified directly against `src/main.rs` and `crates/channels/onebot/src/config.rs`:

| Variable | Required? | Default | Notes |
| --- | --- | --- | --- |
| `SILIAN_DATA_DIR` | No | `.silian` | SQLite WAL DB (`silian.db`), `master.key`, `writer.lock`, media/knowledge storage |
| `SILIAN_ADMIN_TOKEN` | **Yes** (without `--config`) | — | Admin WebUI login secret; **must be `>= 16` non-whitespace bytes** |
| `SILIAN_ADMIN_TOKEN_ENV` | Alternative | — | Name of another env var holding the admin token (`>= 16` bytes) |
| `SILIAN_ADMIN_BIND` | No | `127.0.0.1:8174` | Loopback-only unless `SILIAN_ADMIN_ALLOW_NON_LOOPBACK=true` |
| `SILIAN_ADMIN_ALLOW_NON_LOOPBACK` | No | `false` | Opt-in for container `0.0.0.0` bind (only when host port stays `127.0.0.1`) |
| `SILIAN_WEBCHAT_BIND` | No | Disabled | Enables embedded WebChat on `silian serve` (e.g. `127.0.0.1:8173`). CLI `--webchat [addr]` overrides this and defaults to `127.0.0.1:8173`. Loopback-only unless `SILIAN_ADMIN_ALLOW_NON_LOOPBACK=true` |
| `SILIAN_PERSONA_DIR` | Recommended | — | Directory containing `persona_origin.toml` (required), optional `worldbook.toml`, and optional `life_profile.toml` (e.g. `personas/example`) |
| `SILIAN_PERSONA_ORIGIN` | No | — | Explicit `persona_origin.toml` path (overrides `SILIAN_PERSONA_DIR`) |
| `SILIAN_PERSONA_WORLDBOOK` | No | — | Explicit `worldbook.toml` path (overrides `SILIAN_PERSONA_DIR`) |
| `SILIAN_WORLD_DIR` | Recommended | — | Directory containing `world_map.toml` (e.g. `worlds/example`). Combined with `life_profile.toml` activates autonomous world & sleep rhythm |
| `SILIAN_WORLD_MAP` | No | — | Explicit `world_map.toml` path (overrides `SILIAN_WORLD_DIR`) |
| `SILIAN_LIFE_PROFILE` | No | — | Explicit `life_profile.toml` path (overrides `<SILIAN_PERSONA_DIR>/life_profile.toml`; requires `SILIAN_WORLD_DIR` or `SILIAN_WORLD_MAP`) |
| `SILIAN_ONEBOT_LISTEN` | Optional | `127.0.0.1:6199` | Reverse WS listen addr (only active if any OneBot var is set) |
| `SILIAN_ONEBOT_SELF_ID` | If OneBot enabled | — | Positive integer bot ID (required whenever OneBot env vars are set) |
| `SILIAN_ONEBOT_TOKEN` / `SILIAN_ONEBOT_TOKEN_ENV` | If OneBot enabled | — | Non-empty bearer token (required whenever OneBot env vars are set) |
| `SILIAN_ONEBOT_INSTANCE` | Optional | `qq-default` | Non-empty identifier without whitespace or `:` |
| `SILIAN_ONEBOT_PATH` | Optional | `/ws` | Reverse WS path starting with `/` |
| `SILIAN_ONEBOT_OWNER_IDS` | Optional | — | Comma-separated positive integer owner IDs |
| `SILIAN_LOG_DIR` | Optional | — | Directory for rotating JSON logs (stdout/stderr still work when unset) |
| `SILIAN_LOG_LEVEL` | Optional | `info` | One of `trace`, `debug`, `info`, `warn`, `error` |

---

## 4. Deterministic Step-by-Step Execution

### Path A / B: Local Native Deployment (`silian serve --webchat`)

1. **Build embedded Admin WebUI + Rust binary** (idempotent, non-interactive):
   ```bash
   ./scripts/quickstart.sh --build-only
   # Or faster local dev build:
   # ./scripts/quickstart.sh --build-only --debug
   ```
   Verify the CLI responds cleanly:
   ```bash
   ./target/release/silian --version
   ./target/release/silian --help
   ```

2. **Generate a secure admin token non-interactively (`0600`, gitignored)**:
   ```bash
   mkdir -p .silian-quickstart/data
   chmod 0700 .silian-quickstart .silian-quickstart/data
   if [ ! -f .silian-quickstart/.env ]; then
     (umask 077; printf 'SILIAN_ADMIN_TOKEN=%s\n' "$(openssl rand -hex 24)" > .silian-quickstart/.env)
     chmod 0600 .silian-quickstart/.env
   fi
   ```
   > If you run `./scripts/quickstart.sh` directly, it performs steps 1 and 2 automatically and launches `silian serve --webchat` with `personas/example` and `worlds/example`.

3. **Start the unified server** (Admin WebUI + WebChat on one shared `Arc<Runtime>`):
   ```bash
   set -a && source .silian-quickstart/.env && set +a
   export SILIAN_DATA_DIR="$(pwd)/.silian-quickstart/data"
   export SILIAN_ADMIN_BIND="127.0.0.1:8174"
   export SILIAN_WEBCHAT_BIND="127.0.0.1:8173"
   export SILIAN_PERSONA_DIR="$(pwd)/personas/example"
   export SILIAN_WORLD_DIR="$(pwd)/worlds/example"
   ./target/release/silian serve --webchat
   ```
   Wait for stdout to report `Silian v0.1.0 ready` (or poll `/healthz`).

### Path C: Self-Contained Docker Compose Deployment

1. **Build the persona-neutral multi-stage image**:
   ```bash
   ./deploy/docker/silian-ctl.sh build-image latest
   ```
2. **Initialize an instance skeleton**:
   ```bash
   ./deploy/docker/silian-ctl.sh init example
   ```
3. **Replace the placeholder `SILIAN_ADMIN_TOKEN` in `${SILIAN_RUNTIME_ROOT:-~/silian-data}/instances/example/.env`** (keep mode `0600`!) and optionally set `SILIAN_PERSONA_DIR=/data/config/persona` and `SILIAN_WORLD_DIR=/app/worlds/example`:
   ```bash
   INST_ENV="${SILIAN_RUNTIME_ROOT:-$HOME/silian-data}/instances/example/.env"
   TOKEN="$(openssl rand -hex 24)"
   (
     umask 077
     cat > "${INST_ENV}" <<EOF
   SILIAN_ADMIN_TOKEN=${TOKEN}
   SILIAN_PERSONA_DIR=/data/config/persona
   SILIAN_WORLD_DIR=/app/worlds/example
   EOF
   )
   chmod 0600 "${INST_ENV}"
   ```
4. **Validate & start**:
   ```bash
   ./deploy/docker/silian-ctl.sh doctor
   ./deploy/docker/silian-ctl.sh up example
   ./deploy/docker/silian-ctl.sh status example
   ```

---

## 5. Exact Health & Functional Verification Probes

Run these non-interactive probes against the running server (adjust ports if overridden):

```bash
# 1. Unauthenticated Admin health probe -> HTTP 200 JSON (expect "ok":true)
curl -fsS http://127.0.0.1:8174/healthz

# 2. Embedded Vue 3 Admin WebUI HTML -> HTTP 200
curl -fsS -I http://127.0.0.1:8174/

# 3. Admin login endpoint -> HTTP 200 {"authenticated":true} + Set-Cookie
curl -fsS -X POST http://127.0.0.1:8174/api/admin/auth/login \
  -H 'Content-Type: application/json' \
  -d "{\"token\":\"${SILIAN_ADMIN_TOKEN}\"}"

# 4. Authenticated Admin overview -> HTTP 200 JSON (verify persona display_name "林微" & timezone "Asia/Shanghai")
curl -fsS -H "Authorization: Bearer ${SILIAN_ADMIN_TOKEN}" \
  http://127.0.0.1:8174/api/admin/overview

# 5. Authenticated World & Life overview -> HTTP 200 JSON (verify world_id "example" when SILIAN_WORLD_DIR is set)
curl -fsS -H "Authorization: Bearer ${SILIAN_ADMIN_TOKEN}" \
  http://127.0.0.1:8174/api/admin/world-life

# 6. Embedded WebChat UI (when --webchat / SILIAN_WEBCHAT_BIND is enabled) -> HTTP 200 HTML
curl -fsS -I http://127.0.0.1:8173/

# 7. WebChat session issuance (built-in local demo actors are "a" and "b") -> HTTP 201 JSON with token
curl -fsS -X POST http://127.0.0.1:8173/api/dev/sessions \
  -H 'Content-Type: application/json' \
  -d '{"identity":"a"}'
```

> **Next Step to Report to the User**:
> Once `/healthz` returns `200`, note that `ready_for_chat` starts as `false` until an LLM provider is configured. Tell the user:
> 1. Open **`http://127.0.0.1:8174`** and sign in using the token stored in `.silian-quickstart/.env` (or their instance `.env`).
> 2. Open **Providers & Network (`#/providers`)** to add a Provider Source, register a Model, and bind the 5 cognitive roles (`role.deliberate`, `role.express`, `role.review`, `role.reflect`, `role.summarize`) — changes hot-reload with zero restart.
> 3. Open **`http://127.0.0.1:8173`** (WebChat) to chat immediately.

---

## 6. Hard Security Guardrails (Deploying Agent MUST Obey)

1. **Loopback-Only by Default**: Keep `SILIAN_ADMIN_BIND`, `SILIAN_WEBCHAT_BIND`, and `SILIAN_ONEBOT_LISTEN` bound to `127.0.0.1`. **NEVER** set `SILIAN_ADMIN_ALLOW_NON_LOOPBACK=true` or bind `0.0.0.0` on a host network unless the user explicitly requests it and places TLS + authentication in front (in Docker Compose, container `0.0.0.0` is safe *only* because host ports remain `127.0.0.1:...`).
2. **Strict Secret File Permissions (`0600`)**: Every `.env` / `stack.env` file MUST be `chmod 0600` and directories holding `silian.db` / `master.key` MUST be `chmod 0700`.
3. **Zero Secrets in Git, Logs, or Chat Output**: Never write `SILIAN_ADMIN_TOKEN`, `SILIAN_MASTER_KEY`, or LLM API keys to tracked files, commit messages, or public logs. Tell the user the local file path (`.silian-quickstart/.env`) rather than echoing raw secrets into shared logs when unnecessary.
4. **Never Destroy Existing Data**: Before modifying an existing `SILIAN_DATA_DIR` containing `silian.db` or `master.key`, take a WAL-safe backup via `silian backup snapshot --data-dir <dir> --out <backup-dir>`.
5. **Graceful Shutdown**: Always stop `silian serve` with `SIGTERM` or `SIGINT` (never `SIGKILL` unless hung) so SQLite WAL checkpoints and `writer.lock` release cleanly.

---

## 7. Troubleshooting Table

| Symptom / Error | Root Cause | Deterministic Fix |
| --- | --- | --- |
| `crates/admin` build fails: missing `crates/admin/web/dist` | Vue 3 SPA was not built before `cargo build` | Run `(cd crates/admin/web && pnpm install --frozen-lockfile && pnpm run build)` or `./scripts/quickstart.sh --build-only` |
| `missing SILIAN_ADMIN_TOKEN` or `< 16 non-whitespace bytes` | Token unset or too short | Generate with `export SILIAN_ADMIN_TOKEN="$(openssl rand -hex 24)"` (48 hex chars) |
| `Address already in use` (`:8174` or `:8173`) | Another process or Silian instance owns the port | Override `SILIAN_ADMIN_BIND=127.0.0.1:18174` and/or `--webchat 127.0.0.1:18173` (or stop the existing process) |
| `writer.lock` / SQLite lock error | Two `silian` processes opened the same `SILIAN_DATA_DIR` (e.g. `silian serve` + `silian chat`) | Use unified `silian serve --webchat` instead of two processes, or point each instance at a distinct `SILIAN_DATA_DIR` |
| `SILIAN_PERSONA_DIR ... is missing required persona_origin.toml` | Wrong path or incomplete persona folder | Point `SILIAN_PERSONA_DIR` to `personas/example` or a directory containing `persona_origin.toml` |
| `SILIAN_WORLD_DIR ... is missing required world_map.toml` | Wrong path or incomplete world folder | Point `SILIAN_WORLD_DIR` to `worlds/example` or a directory containing `world_map.toml` |
| `POST /api/dev/sessions` returns HTTP `400` | Unknown local WebChat actor identity | Use one of the pre-seeded local demo actors: `{"identity":"a"}` or `{"identity":"b"}` |
| `POST /api/admin/auth/login` returns HTTP `401` | Wrong `SILIAN_ADMIN_TOKEN` or trailing whitespace | Source the exact token from `.silian-quickstart/.env` and verify JSON payload `{"token":"..."}` |
| `docker compose` fails: cannot connect to Docker daemon | Docker daemon is stopped or user lacks socket permission | Start Docker (`sudo systemctl start docker`) or switch to **Path A** native quickstart |

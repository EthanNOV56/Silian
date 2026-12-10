# `hello-sidecar` — Reference Extended MCP Sidecar Plugin

A minimal, zero-dependency Python Sidecar demonstrating Silian's Extended MCP JSON-RPC 2.0 plugin contract (`sdk/python/silian_mcp`).

## Capabilities Demonstrated

| Feature | Method / Entrypoint | Details |
| --- | --- | --- |
| Standard MCP tool | `tools/list`, `tools/call` (`echo_note`) | Persists short notes in private `data_dir` (`0600`) and optionally calls `host/presence`. |
| Zero-LLM slash command | `silian/commands/list`, `silian/commands/execute` (`/hello`, `/hi`) | Handles `/hello` and `/hello presence` directly without invoking an LLM. |
| `env_allowlist` fail-closed guard | `/secret_check` | Fails closed when `HELLO_API_KEY` is absent; reports length only (never echoes value) when allowlisted. |
| Read-only L4 situational snippet | `silian/context/collect` | Injects optional `settings.context_banner` strictly into dynamic L4 prompt context (preserves L1–L3 KV-Cache prefix). |
| Per-conversation `requires_feature` gate | `feature_gates(scope, "hello")` | Tools and commands stay gated until enabled via `/开启 hello` or Admin WebUI. |

## Sample `silian.toml` Configuration

```toml
[[plugins.entries]]
id = "hello-sidecar"
enabled = true
kind = "mcp_sidecar"
transport = "managed_stdio"
command = "python3"
args = ["plugins/examples/hello-sidecar/server.py"]
timeout_ms = 5000
requires_feature = "hello"
env_allowlist = ["HELLO_API_KEY"]
host_capabilities = ["read_presence"]

[plugins.entries.settings]
greeting = "Hi there"
context_banner = "Reference sidecar active"
```

## Local Verification

```bash
python3 -m unittest plugins/tests/test_sidecars.py
```

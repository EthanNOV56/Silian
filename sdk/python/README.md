# `silian-mcp` — Silian Python Plugin SDK

Zero-dependency Python 3.10+ SDK for building out-of-process **Extended MCP JSON-RPC 2.0 Sidecar** plugins for [Silian](https://github.com/EthanNOV56/silian).

## Features

- **Pure Python standard library** — zero external runtime dependencies.
- **All Silian Sidecar transports**:
  - `managed_stdio`: NDJSON over `stdin`/`stdout` with bidirectional `host/*` callbacks.
  - `managed_uds` / `external_uds`: NDJSON over Unix Domain Socket (`SILIAN_PLUGIN_SOCKET`).
  - `external_http`: Loopback-only HTTP POST JSON-RPC 2.0 (`127.0.0.1` / `::1`).
- **Full Extended MCP lifecycle**:
  - `initialize`, `tools/list`, `tools/call`
  - `silian/commands/list`, `silian/commands/execute` (zero-LLM slash command dispatch)
  - `silian/context/collect` (read-only L4 situational context injection)
  - `silian/tick`, `silian/health`
- **Bidirectional host callbacks** via `HostClient`:
  - `host/presence`, `host/feature_enabled`, `host/external_lock/*`, `host/outbound/send`, `host/llm/complete`, `host/media/complete`, `host/proactive/enqueue`, `host/evolution/evidence` (each gated by startup-locked `host_capabilities` in `silian.toml`).
- **Built-in safety helpers**:
  - `ensure_private_dir` (`0700`), `secure_sqlite_files` (`0600`), `read_bounded`, `is_private_or_loopback_endpoint` (SSRF guard), and deterministic timezone/clock helpers (`now_dt_utc`, `now_dt_local`).

## Installation

Editable install from the repository:

```bash
pip install -e sdk/python
```

Or import directly by adding `sdk/python` to `PYTHONPATH` (or `sys.path`).

## Quickstart

```python
#!/usr/bin/env python3
from pathlib import Path
from typing import Any

from silian_mcp import (
    HostClient,
    SilianMcpServer,
    SilianPluginBase,
    command_result,
    tool_result,
)


class MyPlugin(SilianPluginBase):
    plugin_id = "my-plugin"
    version = "0.1.0"

    def on_initialize(
        self,
        plugin_id: str,
        settings: dict[str, Any],
        data_dir: Path,
        host: HostClient,
    ) -> None:
        super().on_initialize(plugin_id, settings, data_dir, host)

    def list_tools(self) -> list[dict[str, Any]]:
        return [
            {
                "name": "ping_tool",
                "description": "Return a simple status string.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"note": {"type": "string"}},
                    "additionalProperties": False,
                },
                "x-silian": {
                    "side_effect": "read_only_local",
                    "allow_private_input": False,
                    "requires_feature": "my_feature",
                },
            }
        ]

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any],
        meta: dict[str, Any],
        host: HostClient,
    ) -> dict[str, Any]:
        if name == "ping_tool":
            note = str(arguments.get("note") or "pong")
            return tool_result(f"ok: {note}")
        return tool_result(f"unknown tool: {name}", is_error=True)

    def list_commands(self) -> list[dict[str, Any]]:
        return [
            {
                "name": "/ping",
                "description": "Zero-LLM slash command example",
                "requires_feature": "my_feature",
            }
        ]

    def execute_command(
        self, req: dict[str, Any], host: HostClient
    ) -> dict[str, Any]:
        if req.get("command") == "/ping":
            return command_result(reply_text="pong!", audit_reason="my-plugin:ping")
        return command_result(handled=False)


if __name__ == "__main__":
    SilianMcpServer(MyPlugin()).serve_from_env()
```

See [plugins/examples/hello-sidecar](../../plugins/examples/hello-sidecar) for a complete runnable reference plugin with `env_allowlist`, `requires_feature`, L4 context injection, and `host/presence` callback handling.

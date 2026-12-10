#!/usr/bin/env python3
"""Reference Extended MCP Sidecar plugin (`hello-sidecar`) for Silian.

Demonstrates:
- Standard MCP `initialize`, `tools/list`, `tools/call` (`echo_note` tool)
- Zero-LLM slash commands via `silian/commands/list` and `silian/commands/execute`:
  - `/hello [args|presence]` (optionally invokes `host/presence` callback)
  - `/secret_check` (demonstrates `env_allowlist` fail-closed guard without leaking values)
- Read-only L4 situational snippet injection via `silian/context/collect`
- Per-conversation `requires_feature` gate integration

Zero external runtime dependencies (Python 3.10+ stdlib + `silian_mcp`).
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import sys
from typing import Any

# Allow running directly from the repository checkout without installing the wheel.
_REPO_ROOT = Path(__file__).resolve().parents[3]
_SDK_PYTHON = _REPO_ROOT / "sdk" / "python"
if _SDK_PYTHON.is_dir() and str(_SDK_PYTHON) not in sys.path:
    sys.path.insert(0, str(_SDK_PYTHON))

from silian_mcp import (  # noqa: E402
    HostCallbackError,
    HostClient,
    SilianMcpServer,
    SilianPluginBase,
    command_result,
    now_dt_local,
    tool_result,
)

DEFAULT_ENV_KEY = "HELLO_API_KEY"
MAX_NOTE_CHARS = 240
MAX_SAVED_NOTES = 20


class HelloSidecarPlugin(SilianPluginBase):
    """Minimal, auditable reference sidecar built on `silian_mcp`."""

    plugin_id = "hello-sidecar"
    version = "0.1.0"

    def __init__(self) -> None:
        self.settings: dict[str, Any] = {}
        self.data_dir: Path = Path("/tmp/silian-plugin-hello-sidecar")
        self.host: HostClient | None = None
        self._greeting: str = "Hello"
        self._requires_feature: str | None = "hello"
        self._env_key: str = DEFAULT_ENV_KEY
        self._context_banner: str = ""
        self._notes_path: Path | None = None

    def on_initialize(
        self,
        plugin_id: str,
        settings: dict[str, Any],
        data_dir: Path,
        host: HostClient,
    ) -> None:
        super().on_initialize(plugin_id, settings, data_dir, host)
        greeting = str(settings.get("greeting") or "Hello").strip()
        self._greeting = greeting[:64] if greeting else "Hello"

        raw_feat = settings.get("requires_feature", "hello")
        if raw_feat is None or str(raw_feat).strip() == "":
            self._requires_feature = None
        else:
            self._requires_feature = str(raw_feat).strip()

        raw_env = str(settings.get("env_key") or DEFAULT_ENV_KEY).strip()
        self._env_key = raw_env if raw_env else DEFAULT_ENV_KEY

        banner = str(settings.get("context_banner") or "").strip()
        self._context_banner = banner[:160]

        self._notes_path = self.data_dir / "notes.json"

    def _load_notes(self) -> list[str]:
        path = self._notes_path
        if path is None or not path.is_file():
            return []
        try:
            raw = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return []
        if not isinstance(raw, list):
            return []
        return [str(x) for x in raw if isinstance(x, str)][:MAX_SAVED_NOTES]

    def _save_note(self, text: str) -> int:
        path = self._notes_path
        if path is None:
            return 0
        notes = self._load_notes()
        notes.append(text[:MAX_NOTE_CHARS])
        notes = notes[-MAX_SAVED_NOTES:]
        try:
            path.write_text(
                json.dumps(notes, ensure_ascii=False, indent=2),
                encoding="utf-8",
            )
            os.chmod(path, 0o600)
        except OSError:
            pass
        return len(notes)

    def _feature_meta(self) -> dict[str, Any]:
        meta: dict[str, Any] = {
            "side_effect": "read_only_local",
            "allow_private_input": False,
        }
        if self._requires_feature:
            meta["requires_feature"] = self._requires_feature
        return meta

    def list_tools(self) -> list[dict[str, Any]]:
        return [
            {
                "name": "echo_note",
                "description": (
                    "Echo a short note and optionally query the host's current presence snapshot."
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "text": {
                            "type": "string",
                            "description": "Short note text to echo and store in plugin state",
                        },
                        "include_presence": {
                            "type": "boolean",
                            "description": "When true, query host/presence via bidirectional callback",
                        },
                    },
                    "required": ["text"],
                    "additionalProperties": False,
                },
                "x-silian": self._feature_meta(),
            }
        ]

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any],
        meta: dict[str, Any],
        host: HostClient,
    ) -> dict[str, Any]:
        if name != "echo_note":
            return tool_result(f"unknown tool: {name}", is_error=True)

        raw_text = str(arguments.get("text") or "").strip()
        if not raw_text:
            return tool_result("echo_note requires non-empty `text`", is_error=True)

        cleaned = raw_text[:MAX_NOTE_CHARS]
        total = self._save_note(cleaned)

        now_ms = meta.get("now_ms")
        tz_offset_ms = self.resolve_tz_offset_ms(meta)
        local_label = now_dt_local(now_ms, tz_offset_ms).strftime("%Y-%m-%d %H:%M")

        parts = [f"{self._greeting}: {cleaned} (saved #{total} at {local_label})"]
        facts: list[dict[str, Any]] = [
            {"id": "hello_note", "text": f"Sidecar note echoed: {cleaned}", "label": "hello-sidecar"}
        ]

        if bool(arguments.get("include_presence")):
            try:
                pres = host.get_presence(int(now_ms) if now_ms is not None else None)
                phase = str(pres.get("phase") or pres.get("presence") or "unknown")
                location = str(pres.get("location") or pres.get("location_id") or "").strip()
                loc_part = f" @ {location}" if location else ""
                parts.append(f"presence={phase}{loc_part}")
                facts.append(
                    {
                        "id": "hello_presence",
                        "text": f"Host presence: {phase}{loc_part}",
                        "label": "hello-sidecar",
                    }
                )
            except HostCallbackError as exc:
                return tool_result(
                    f"host/presence denied or unavailable ({exc.code}): {exc.message}",
                    is_error=True,
                )

        return tool_result(" | ".join(parts), disclosable_facts=facts)

    def list_commands(self) -> list[dict[str, Any]]:
        feat = self._requires_feature
        hello_cmd: dict[str, Any] = {
            "name": "/hello",
            "aliases": ["/hi"],
            "description": "Reference zero-LLM slash command (try `/hello` or `/hello presence`).",
            "owner_only": False,
            "private_only": False,
            "group_only": False,
        }
        secret_cmd: dict[str, Any] = {
            "name": "/secret_check",
            "aliases": [],
            "description": "Check whether the allowlisted API key env var is present (fail-closed, never echoes value).",
            "owner_only": False,
            "private_only": False,
            "group_only": False,
        }
        if feat:
            hello_cmd["requires_feature"] = feat
            secret_cmd["requires_feature"] = feat
        return [hello_cmd, secret_cmd]

    def execute_command(
        self, req: dict[str, Any], host: HostClient
    ) -> dict[str, Any]:
        cmd = str(req.get("command") or "").strip().lower()
        args = str(req.get("args") or "").strip()
        now_ms = req.get("now_ms")

        if cmd in ("/hello", "/hi"):
            if args.lower() == "presence":
                try:
                    pres = host.get_presence(int(now_ms) if now_ms is not None else None)
                except HostCallbackError as exc:
                    return command_result(
                        handled=True,
                        reply_text=f"host/presence unavailable ({exc.code}): {exc.message}",
                        audit_reason="hello:presence_denied",
                    )
                phase = str(pres.get("phase") or pres.get("presence") or "unknown")
                location = str(pres.get("location") or pres.get("location_id") or "unknown")
                return command_result(
                    handled=True,
                    reply_text=f"{self._greeting}! Host presence: phase={phase}, location={location}.",
                    audit_reason="hello:presence_ok",
                )

            suffix = f" {args}" if args else ""
            return command_result(
                handled=True,
                reply_text=f"{self._greeting}{suffix}! (from {self.plugin_id} v{self.version})",
                audit_reason="hello:greet",
            )

        if cmd == "/secret_check":
            secret_val = os.environ.get(self._env_key, "").strip()
            if not secret_val:
                return command_result(
                    handled=True,
                    reply_text=(
                        f"Fail-closed guard: required env var `{self._env_key}` is not configured "
                        "or not forwarded via `env_allowlist`."
                    ),
                    audit_reason="hello:secret_missing",
                )
            # NEVER echo or log the secret value itself.
            return command_result(
                handled=True,
                reply_text=(
                    f"Env guard OK: `{self._env_key}` is configured "
                    f"(length={len(secret_val)}, value redacted)."
                ),
                audit_reason="hello:secret_ok",
            )

        return command_result(handled=False)

    def collect_l4_context(
        self, req: dict[str, Any], host: HostClient
    ) -> list[str]:
        snippets: list[str] = []
        if self._context_banner:
            now_ms = req.get("now_ms")
            tz_offset_ms = self.resolve_tz_offset_ms(req)
            day_str = now_dt_local(now_ms, tz_offset_ms).strftime("%Y-%m-%d")
            snippets.append(f"[{self.plugin_id} {day_str}] {self._context_banner}")
        return snippets

    def health(self) -> dict[str, Any]:
        return {
            "ok": True,
            "plugin_id": self.plugin_id,
            "version": self.version,
            "env_configured": bool(os.environ.get(self._env_key, "").strip()),
        }


def main() -> None:
    SilianMcpServer(HelloSidecarPlugin()).serve_from_env()


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Pure-stdlib unit & managed_stdio integration tests for `sdk/python/silian_mcp`
and the reference Extended MCP Sidecar `plugins/examples/hello-sidecar/server.py`.

Run with:
    python3 -m unittest plugins/tests/test_sidecars.py -v
"""

from __future__ import annotations

import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
SDK_PYTHON_DIR = REPO_ROOT / "sdk" / "python"
if str(SDK_PYTHON_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_PYTHON_DIR))

import silian_mcp  # noqa: E402
from silian_mcp import (  # noqa: E402
    HostCallbackError,
    HostClient,
    JSONRPC_FORBIDDEN,
    MCP_PROTOCOL_VERSION,
    command_result,
    ensure_private_dir,
    is_private_or_loopback_endpoint,
    now_dt_local,
    now_dt_utc,
    read_bounded,
    secure_sqlite_files,
    tool_result,
    tz_from_offset_ms,
)

HELLO_SERVER_PY = REPO_ROOT / "plugins" / "examples" / "hello-sidecar" / "server.py"


def _load_module(name: str, path: Path) -> Any:
    spec = importlib.util.spec_from_file_location(name, str(path))
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {path}")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


class _FakeHost(HostClient):
    def __init__(self, *, presence: str = "idle", allow_presence: bool = True) -> None:
        super().__init__(lambda _line: None, lambda: None)
        self.presence = presence
        self.allow_presence = allow_presence
        self.presence_calls: list[dict[str, Any]] = []

    def call(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        p = params or {}
        if method == "host/presence":
            self.presence_calls.append(dict(p))
            if not self.allow_presence:
                raise HostCallbackError(JSONRPC_FORBIDDEN, "read_presence capability not granted")
            return {"presence": self.presence, "phase": self.presence, "location": "study_room"}
        raise HostCallbackError(-32601, f"unsupported {method}")


class TestSilianMcpSdk(unittest.TestCase):
    def test_public_exports_and_helpers(self) -> None:
        self.assertEqual(silian_mcp.MCP_PROTOCOL_VERSION, MCP_PROTOCOL_VERSION)
        self.assertTrue(is_private_or_loopback_endpoint("http://127.0.0.1:8080/rpc"))
        self.assertTrue(is_private_or_loopback_endpoint("http://localhost:8765"))
        self.assertTrue(is_private_or_loopback_endpoint("http://192.168.1.5:9000"))
        self.assertFalse(is_private_or_loopback_endpoint("https://8.8.8.8/api"))
        self.assertFalse(is_private_or_loopback_endpoint("https://example.com/api"))
        self.assertFalse(is_private_or_loopback_endpoint("file:///etc/passwd"))

        # Bounded stream read
        self.assertEqual(read_bounded(io.BytesIO(b"hello"), 5), b"hello")
        with self.assertRaises(ValueError):
            read_bounded(io.BytesIO(b"hello!"), 5)

        # Timezone & business clock conversions (UTC-05:00 vs UTC+09:00)
        ts_ms = 1_764_600_000_000  # 2025-12-01 14:40:00 UTC
        self.assertEqual(now_dt_utc(ts_ms).strftime("%Y-%m-%d %H:%M"), "2025-12-01 14:40")
        self.assertEqual(
            now_dt_local(ts_ms, -5 * 3600 * 1000).strftime("%Y-%m-%d %H:%M"),
            "2025-12-01 09:40",
        )
        self.assertEqual(
            now_dt_local(ts_ms, 9 * 3600 * 1000).strftime("%Y-%m-%d %H:%M"),
            "2025-12-01 23:40",
        )
        # Offset clamping never raises
        _ = tz_from_offset_ms(999_999_999_999)

        # Schema helper envelopes
        tr = tool_result("ok", disclosable_facts=[{"id": "f1", "text": "fact"}])
        self.assertFalse(tr["isError"])
        self.assertEqual(tr["content"][0]["text"], "ok")
        self.assertEqual(len(tr["_silian"]["disclosable_facts"]), 1)

        cr = command_result(reply_text="hi", audit_reason="sdk:test")
        self.assertTrue(cr["handled"])
        self.assertEqual(cr["reply_text"], "hi")
        self.assertEqual(cr["audit_reason"], "sdk:test")

    def test_private_dir_and_sqlite_permissions(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sub = ensure_private_dir(Path(td) / "vault")
            self.assertEqual(stat.S_IMODE(sub.stat().st_mode), 0o700)
            db = sub / "state.db"
            db.write_bytes(b"sqlite")
            secure_sqlite_files(db)
            self.assertEqual(stat.S_IMODE(db.stat().st_mode), 0o600)

    def test_host_client_buffers_unrelated_frames_during_callback(self) -> None:
        sent: list[str] = []
        incoming = iter(
            [
                json.dumps({"jsonrpc": "2.0", "id": 99, "method": "silian/health"}),
                json.dumps({"jsonrpc": "2.0", "id": "cb-1", "result": {"presence": "awake"}}),
            ]
        )
        client = HostClient(lambda line: sent.append(line), lambda: next(incoming, None))
        res = client.get_presence(1_764_600_000_000)
        self.assertEqual(res["presence"], "awake")
        self.assertEqual(len(sent), 1)
        self.assertEqual(len(client.deferred_lines), 1)


class TestHelloSidecar(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.mod = _load_module("test_hello_sidecar", HELLO_SERVER_PY)

    def test_in_process_tools_commands_env_guard_and_l4_context(self) -> None:
        old_val = os.environ.get("HELLO_API_KEY")
        os.environ.pop("HELLO_API_KEY", None)
        try:
            with tempfile.TemporaryDirectory() as td:
                plug = self.mod.HelloSidecarPlugin()
                host = _FakeHost(presence="reading", allow_presence=True)
                plug.on_initialize(
                    "hello-sidecar",
                    {
                        "greeting": "Welcome",
                        "requires_feature": "hello",
                        "context_banner": "Sidecar ready",
                    },
                    Path(td),
                    host,
                )

                # Tools & commands advertise requires_feature = "hello"
                tools = plug.list_tools()
                self.assertEqual([t["name"] for t in tools], ["echo_note"])
                self.assertEqual(tools[0]["x-silian"]["requires_feature"], "hello")

                cmds = plug.list_commands()
                self.assertEqual([c["name"] for c in cmds], ["/hello", "/secret_check"])
                self.assertEqual(cmds[0]["requires_feature"], "hello")

                # /hello greets directly (zero-LLM path)
                r_hi = plug.execute_command({"command": "/hello", "args": "Silian"}, host)
                self.assertTrue(r_hi["handled"])
                self.assertIn("Welcome Silian!", r_hi["reply_text"])
                self.assertEqual(r_hi["audit_reason"], "hello:greet")

                # /hello presence invokes host/presence
                r_pres = plug.execute_command(
                    {"command": "/hello", "args": "presence", "now_ms": 1_764_600_000_000},
                    host,
                )
                self.assertEqual(r_pres["audit_reason"], "hello:presence_ok")
                self.assertIn("phase=reading", r_pres["reply_text"])
                self.assertEqual(len(host.presence_calls), 1)

                # /hello presence handles host capability denial cleanly
                denied_host = _FakeHost(allow_presence=False)
                r_denied = plug.execute_command(
                    {"command": "/hello", "args": "presence", "now_ms": 1_764_600_000_000},
                    denied_host,
                )
                self.assertEqual(r_denied["audit_reason"], "hello:presence_denied")
                self.assertIn("-32003", r_denied["reply_text"])

                # /secret_check fails closed when HELLO_API_KEY is missing
                r_sec_miss = plug.execute_command({"command": "/secret_check", "args": ""}, host)
                self.assertEqual(r_sec_miss["audit_reason"], "hello:secret_missing")
                self.assertIn("HELLO_API_KEY", r_sec_miss["reply_text"])

                # /secret_check succeeds without EVER echoing the secret value
                sentinel = "sk-hello-super-secret-998877"
                os.environ["HELLO_API_KEY"] = sentinel
                r_sec_ok = plug.execute_command({"command": "/secret_check", "args": ""}, host)
                self.assertEqual(r_sec_ok["audit_reason"], "hello:secret_ok")
                self.assertNotIn(sentinel, r_sec_ok["reply_text"])
                self.assertIn(f"length={len(sentinel)}", r_sec_ok["reply_text"])

                # tools/call echo_note saves note with 0600 mode and invokes host/presence
                t_res = plug.call_tool(
                    "echo_note",
                    {"text": "Remember tea", "include_presence": True},
                    {"now_ms": 1_764_600_000_000, "tz_offset_ms": 0},
                    host,
                )
                self.assertFalse(t_res["isError"])
                self.assertIn("Remember tea", t_res["content"][0]["text"])
                self.assertIn("presence=reading @ study_room", t_res["content"][0]["text"])
                notes_file = Path(td) / "notes.json"
                self.assertTrue(notes_file.is_file())
                self.assertEqual(stat.S_IMODE(notes_file.stat().st_mode), 0o600)

                # silian/context/collect emits read-only L4 snippet with requested timezone
                snippets = plug.collect_l4_context(
                    {"now_ms": 1_764_600_000_000, "tz_offset_ms": 0},
                    host,
                )
                self.assertEqual(snippets, ["[hello-sidecar 2025-12-01] Sidecar ready"])
        finally:
            if old_val is None:
                os.environ.pop("HELLO_API_KEY", None)
            else:
                os.environ["HELLO_API_KEY"] = old_val

    def test_managed_stdio_ndjson_roundtrip_and_host_callback(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env = {
                "PATH": os.environ.get("PATH", ""),
                "SILIAN_PLUGIN_TRANSPORT": "managed_stdio",
                "SILIAN_PLUGIN_ID": "hello-sidecar",
                "SILIAN_PLUGIN_DATA_DIR": td,
            }
            proc = subprocess.Popen(
                [sys.executable, str(HELLO_SERVER_PY)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=env,
            )
            try:
                stdin = proc.stdin
                stdout = proc.stdout
                self.assertIsNotNone(stdin)
                self.assertIsNotNone(stdout)

                def rpc(req_id: int, method: str, params: dict[str, Any]) -> dict[str, Any]:
                    frame = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
                    stdin.write(json.dumps(frame) + "\n")
                    stdin.flush()
                    while True:
                        line = stdout.readline()
                        self.assertTrue(line, "unexpected EOF from hello-sidecar")
                        msg = json.loads(line)
                        if "method" in msg and msg.get("method") == "host/presence":
                            # Reply to bidirectional host callback!
                            reply = {
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": {"phase": "awake", "location": "garden"},
                            }
                            stdin.write(json.dumps(reply) + "\n")
                            stdin.flush()
                            continue
                        return msg

                init_resp = rpc(
                    1,
                    "initialize",
                    {
                        "silian": {
                            "plugin_id": "hello-sidecar",
                            "data_dir": td,
                            "settings": {"greeting": "StdioHello", "context_banner": "LiveBanner"},
                        }
                    },
                )
                self.assertEqual(init_resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION)

                cmd_resp = rpc(
                    2,
                    "silian/commands/execute",
                    {"command": "/hello", "args": "presence", "now_ms": 1_764_600_000_000},
                )
                self.assertIn("phase=awake, location=garden", cmd_resp["result"]["reply_text"])

                sec_resp = rpc(
                    3,
                    "silian/commands/execute",
                    {"command": "/secret_check", "args": ""},
                )
                self.assertEqual(sec_resp["result"]["audit_reason"], "hello:secret_missing")

                ctx_resp = rpc(
                    4,
                    "silian/context/collect",
                    {"now_ms": 1_764_600_000_000, "tz_offset_ms": 0},
                )
                self.assertEqual(ctx_resp["result"]["snippets"], ["[hello-sidecar 2025-12-01] LiveBanner"])
            finally:
                if proc.stdin:
                    proc.stdin.close()
                proc.wait(timeout=5)
                if proc.stdout:
                    proc.stdout.close()
                if proc.stderr:
                    proc.stderr.close()
                self.assertEqual(proc.returncode, 0)


if __name__ == "__main__":
    unittest.main()

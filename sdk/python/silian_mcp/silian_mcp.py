"""Shared zero-dependency extended MCP JSON-RPC 2.0 Sidecar SDK for Silian plugins.

Supports all Silian Sidecar transports using Python 3 stdlib only:
- `managed_stdio`: NDJSON over stdin/stdout (supports bidirectional `host/*` callbacks)
- `managed_uds` / `external_uds`: NDJSON over Unix Domain Socket (`SILIAN_PLUGIN_SOCKET`)
- `external_http`: Loopback-only HTTP POST JSON-RPC 2.0

Hard invariant: 100% persona-neutral, zero secrets in logs or responses.
"""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
import ipaddress
import json
import os
from pathlib import Path
import signal
import socket
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from typing import Any, Callable
from urllib.parse import urlsplit


MCP_PROTOCOL_VERSION = "2025-03-26"
JSONRPC_METHOD_NOT_FOUND = -32601
JSONRPC_INVALID_PARAMS = -32602
JSONRPC_INTERNAL_ERROR = -32603
JSONRPC_FORBIDDEN = -32003
DEFAULT_TZ_OFFSET_MS = 28_800_000  # UTC+08:00 (Asia/Shanghai)


def tz_from_offset_ms(tz_offset_ms: int | None) -> timezone:
    """Convert a host-provided fixed timezone offset in milliseconds to a Python `timezone`."""
    if tz_offset_ms is None:
        offset_ms = DEFAULT_TZ_OFFSET_MS
    else:
        try:
            offset_ms = int(tz_offset_ms)
        except (TypeError, ValueError):
            offset_ms = DEFAULT_TZ_OFFSET_MS
    max_ms = 23 * 3600 * 1000 + 59 * 60 * 1000
    if offset_ms < -max_ms:
        offset_ms = -max_ms
    elif offset_ms > max_ms:
        offset_ms = max_ms
    return timezone(timedelta(milliseconds=offset_ms))


def now_dt_utc(now_ms: int | None) -> datetime:
    """Return UTC `datetime` from business `now_ms` when `now_ms > 0`, falling back to wall clock."""
    if now_ms is not None:
        try:
            ms = int(now_ms)
            if ms > 0:
                return datetime.fromtimestamp(ms / 1000.0, tz=timezone.utc)
        except (TypeError, ValueError, OSError, OverflowError):
            pass
    return datetime.now(timezone.utc)


def now_dt_local(
    now_ms: int | None, tz_offset_ms: int | None = None
) -> datetime:
    """Return local `datetime` derived from business `now_ms` and fixed `tz_offset_ms`."""
    return now_dt_utc(now_ms).astimezone(tz_from_offset_ms(tz_offset_ms))


class HostCallbackError(RuntimeError):
    def __init__(self, code: int, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


class HostClient:
    """Synchronous bidirectional JSON-RPC 2.0 `host/*` callback client."""

    def __init__(
        self,
        send_line: Callable[[str], None] | None,
        read_line: Callable[[], str | None] | None,
    ) -> None:
        self._send_line = send_line
        self._read_line = read_line
        self._seq = 0
        self.deferred_lines: list[str] = []

    @property
    def bidirectional(self) -> bool:
        return self._send_line is not None and self._read_line is not None

    def call(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        send_line = self._send_line
        read_line = self._read_line
        if send_line is None or read_line is None:
            raise HostCallbackError(
                JSONRPC_METHOD_NOT_FOUND,
                "bidirectional host callbacks unavailable on this transport",
            )
        self._seq += 1
        req_id = f"cb-{self._seq}"
        frame = {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params or {},
        }
        send_line(json.dumps(frame, ensure_ascii=False))
        while True:
            raw = read_line()
            if raw is None:
                raise HostCallbackError(JSONRPC_INTERNAL_ERROR, "host stream closed")
            line = raw.strip()
            if not line:
                continue
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if isinstance(msg, dict) and msg.get("id") == req_id and "method" not in msg:
                err = msg.get("error")
                if isinstance(err, dict):
                    raise HostCallbackError(
                        int(err.get("code", JSONRPC_INTERNAL_ERROR)),
                        str(err.get("message", "host error")),
                    )
                res = msg.get("result")
                return res if isinstance(res, dict) else {"value": res}
            # Buffer unrelated frames so the outer dispatch loop processes them next.
            self.deferred_lines.append(line)

    def get_presence(self, now_ms: int | None = None) -> dict[str, Any]:
        params = {"now_ms": now_ms} if now_ms is not None else {}
        return self.call("host/presence", params)

    def acquire_external_lock(
        self,
        *,
        lock_id: str,
        title: str,
        ttl_ms: int,
        source: str = "",
        interruptibility: str = "soft_busy",
        share_summary: str = "",
        location_id: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "lock_id": lock_id,
            "source": source,
            "title": title,
            "interruptibility": interruptibility,
            "ttl_ms": int(ttl_ms),
            "share_summary": share_summary or title,
        }
        if location_id:
            payload["location_id"] = location_id
        return self.call("host/external_lock/acquire", payload)

    def release_external_lock(self, lock_id: str) -> dict[str, Any]:
        return self.call("host/external_lock/release", {"lock_id": lock_id})

    def is_feature_enabled(self, scope: str, feature: str) -> bool:
        res = self.call("host/feature_enabled", {"scope": scope, "feature": feature})
        return bool(res.get("enabled", False))

    def enqueue_rich_outbound(
        self, conversation: str, segments: list[dict[str, Any]]
    ) -> dict[str, Any]:
        return self.call(
            "host/outbound/send",
            {"conversation": conversation, "segments": segments},
        )

    def llm_complete(
        self,
        *,
        system_prompt: str,
        user_prompt: str,
        slot: str | None = None,
        max_tokens: int | None = None,
        contains_private_data: bool = False,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "system_prompt": system_prompt,
            "user_prompt": user_prompt,
            "contains_private_data": bool(contains_private_data),
        }
        if slot and str(slot).strip():
            payload["slot"] = str(slot).strip()
        if max_tokens is not None:
            payload["max_tokens"] = int(max_tokens)
        return self.call("host/llm/complete", payload)

    def media_complete(
        self,
        *,
        slot: str,
        system_prompt: str = "",
        user_prompt: str,
        media_items: list[dict[str, Any]],
        max_tokens: int | None = None,
        temperature: float | None = None,
        contains_private_data: bool = False,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "slot": str(slot).strip(),
            "system_prompt": str(system_prompt or ""),
            "user_prompt": str(user_prompt or ""),
            "media_items": list(media_items or []),
            "contains_private_data": bool(contains_private_data),
        }
        if max_tokens is not None:
            payload["max_tokens"] = int(max_tokens)
        if temperature is not None:
            payload["temperature"] = float(temperature)
        return self.call("host/media/complete", payload)

    def recent_conversation_media(
        self, conversation: str, limit: int = 5
    ) -> list[dict[str, Any]]:
        res = self.call(
            "host/media/recent",
            {"conversation": conversation, "limit": int(limit)},
        )
        items = res.get("items")
        return items if isinstance(items, list) else []

    def proactive_enqueue(
        self,
        *,
        peer_id: str,
        trigger_kind: str = "life_spillover",
        topic: str,
        context_fact: str,
        due_at_ms: int,
        expires_at_ms: int,
        source_ref: str | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "peer_id": str(peer_id),
            "trigger_kind": str(trigger_kind),
            "topic": str(topic),
            "context_fact": str(context_fact),
            "due_at_ms": int(due_at_ms),
            "expires_at_ms": int(expires_at_ms),
        }
        if source_ref:
            payload["source_ref"] = str(source_ref)
        return self.call("host/proactive/enqueue", payload)

    def record_evolution_evidence(
        self,
        *,
        source_kind: str = "media_life",
        source_ref: str = "",
        content: str,
        now_ms: int | None = None,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {
            "source_kind": str(source_kind or "media_life"),
            "source_ref": str(source_ref or ""),
            "content": str(content or ""),
        }
        if now_ms is not None:
            payload["now_ms"] = int(now_ms)
        return self.call("host/evolution/evidence", payload)


def ensure_private_dir(path: str | Path) -> Path:
    p = Path(path)
    p.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(p, 0o700)
    except OSError:
        pass
    return p


def secure_sqlite_files(db_path: str | Path) -> None:
    p = Path(db_path)
    for cand in (p, Path(f"{p}-wal"), Path(f"{p}-shm")):
        try:
            if cand.exists():
                os.chmod(cand, 0o600)
        except OSError:
            pass


def read_bounded(stream: Any, max_bytes: int) -> bytes:
    """Read at most `max_bytes` from a binary HTTP/file stream, raising on overflow."""
    cap = max(1, int(max_bytes))
    data = stream.read(cap + 1)
    if len(data) > cap:
        raise ValueError(f"response exceeds limit of {cap} bytes")
    return bytes(data)


def is_private_or_loopback_endpoint(url: str) -> bool:
    """Allow only loopback or RFC1918/private HTTP(S) endpoints (SSRF guard)."""
    raw = str(url or "").strip()
    if not raw:
        return False
    try:
        parts = urlsplit(raw)
    except ValueError:
        return False
    if parts.scheme not in ("http", "https"):
        return False
    host = (parts.hostname or "").strip().lower()
    if not host:
        return False
    if host in ("localhost", "127.0.0.1", "::1"):
        return True
    if host == "host.docker.internal":
        try:
            infos = socket.getaddrinfo(host, None, type=socket.SOCK_STREAM)
        except OSError:
            return False
        if not infos:
            return False
        for info in infos:
            addr_raw = str(info[4][0]).split("%", 1)[0]
            try:
                resolved_ip = ipaddress.ip_address(addr_raw)
            except ValueError:
                return False
            if not (resolved_ip.is_loopback or resolved_ip.is_private):
                return False
        return True
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        return False
    return bool(ip.is_loopback or ip.is_private)


def tool_result(
    text: str,
    *,
    is_error: bool = False,
    disclosable_facts: list[dict[str, Any]] | None = None,
    outbound_segments: list[dict[str, Any]] | None = None,
    result_hosts: list[str] | None = None,
) -> dict[str, Any]:
    return {
        "isError": bool(is_error),
        "content": [{"type": "text", "text": str(text)}],
        "_silian": {
            "disclosable_facts": disclosable_facts or [],
            "outbound_segments": outbound_segments or [],
            "result_hosts": result_hosts or [],
        },
    }


def command_result(
    *,
    handled: bool = True,
    reply_text: str | None = None,
    outbound_segments: list[dict[str, Any]] | None = None,
    audit_reason: str | None = None,
) -> dict[str, Any]:
    out: dict[str, Any] = {
        "handled": bool(handled),
        "outbound_segments": outbound_segments or [],
    }
    if reply_text is not None:
        out["reply_text"] = str(reply_text)
    if audit_reason is not None:
        out["audit_reason"] = str(audit_reason)
    return out


class SilianPluginBase:
    """Override hook methods to implement a thin Silian extended MCP Sidecar."""

    plugin_id: str = "unnamed-plugin"
    version: str = "0.1.0"
    tz_offset_ms: int = DEFAULT_TZ_OFFSET_MS

    def resolve_tz_offset_ms(self, source: dict[str, Any] | None = None) -> int:
        if isinstance(source, dict) and source.get("tz_offset_ms") is not None:
            try:
                return int(source["tz_offset_ms"])
            except (TypeError, ValueError):
                pass
        return int(getattr(self, "tz_offset_ms", DEFAULT_TZ_OFFSET_MS))

    def on_initialize(
        self,
        plugin_id: str,
        settings: dict[str, Any],
        data_dir: Path,
        host: HostClient,
    ) -> None:
        self.plugin_id = plugin_id
        self.settings = settings
        self.data_dir = ensure_private_dir(data_dir)
        self.host = host

    def list_tools(self) -> list[dict[str, Any]]:
        return []

    def call_tool(
        self,
        name: str,
        arguments: dict[str, Any],
        meta: dict[str, Any],
        host: HostClient,
    ) -> dict[str, Any]:
        return tool_result(f"unknown tool: {name}", is_error=True)

    def list_commands(self) -> list[dict[str, Any]]:
        return []

    def execute_command(
        self, req: dict[str, Any], host: HostClient
    ) -> dict[str, Any]:
        return command_result(handled=False)

    def collect_l4_context(
        self, req: dict[str, Any], host: HostClient
    ) -> list[str]:
        return []

    def on_tick(self, now_ms: int, host: HostClient) -> None:
        return None

    def health(self) -> dict[str, Any]:
        return {"ok": True}

    def on_shutdown(self) -> None:
        return None


class SilianMcpServer:
    def __init__(self, plugin: SilianPluginBase) -> None:
        self.plugin = plugin
        self._stop = False

    def _dispatch(self, msg: dict[str, Any], host: HostClient) -> dict[str, Any] | None:
        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params") if isinstance(msg.get("params"), dict) else {}

        # Notifications have no id and expect no reply.
        if req_id is None:
            return None

        try:
            if method == "initialize":
                silian_meta = params.get("silian") if isinstance(params.get("silian"), dict) else {}
                pid = str(
                    silian_meta.get("plugin_id")
                    or os.environ.get("SILIAN_PLUGIN_ID")
                    or self.plugin.plugin_id
                )
                settings = (
                    silian_meta.get("settings")
                    if isinstance(silian_meta.get("settings"), dict)
                    else {}
                )
                raw_dir = str(
                    silian_meta.get("data_dir")
                    or os.environ.get("SILIAN_PLUGIN_DATA_DIR")
                    or f"/tmp/silian-plugin-{pid}"
                )
                if silian_meta.get("tz_offset_ms") is not None:
                    try:
                        self.plugin.tz_offset_ms = int(silian_meta["tz_offset_ms"])
                    except (TypeError, ValueError):
                        pass
                self.plugin.on_initialize(pid, settings, Path(raw_dir), host)
                result: Any = {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "serverInfo": {"name": pid, "version": self.plugin.version},
                    "capabilities": {"tools": {}},
                }
            elif method == "tools/list":
                result = {"tools": self.plugin.list_tools()}
            elif method == "tools/call":
                name = str(params.get("name") or "").strip()
                arguments = (
                    params.get("arguments")
                    if isinstance(params.get("arguments"), dict)
                    else {}
                )
                meta = (
                    dict(params.get("_meta"))
                    if isinstance(params.get("_meta"), dict)
                    else {}
                )
                if meta.get("tz_offset_ms") is None:
                    meta["tz_offset_ms"] = self.plugin.resolve_tz_offset_ms()
                else:
                    try:
                        self.plugin.tz_offset_ms = int(meta["tz_offset_ms"])
                    except (TypeError, ValueError):
                        pass
                result = self.plugin.call_tool(name, arguments, meta, host)
            elif method == "silian/health":
                result = self.plugin.health()
            elif method == "silian/commands/list":
                result = {"commands": self.plugin.list_commands()}
            elif method == "silian/commands/execute":
                if params.get("tz_offset_ms") is not None:
                    try:
                        self.plugin.tz_offset_ms = int(params["tz_offset_ms"])
                    except (TypeError, ValueError):
                        pass
                result = self.plugin.execute_command(params, host)
            elif method == "silian/context/collect":
                if params.get("tz_offset_ms") is not None:
                    try:
                        self.plugin.tz_offset_ms = int(params["tz_offset_ms"])
                    except (TypeError, ValueError):
                        pass
                snippets = self.plugin.collect_l4_context(params, host)
                result = {"snippets": snippets}
            elif method == "silian/tick":
                now_ms = int(params.get("now_ms") or 0)
                if params.get("tz_offset_ms") is not None:
                    try:
                        self.plugin.tz_offset_ms = int(params["tz_offset_ms"])
                    except (TypeError, ValueError):
                        pass
                self.plugin.on_tick(now_ms, host)
                result = {"ok": True}
            else:
                return {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": JSONRPC_METHOD_NOT_FOUND,
                        "message": f"method not found: {method}",
                    },
                }
            return {"jsonrpc": "2.0", "id": req_id, "result": result}
        except HostCallbackError as exc:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": exc.code, "message": exc.message},
            }
        except ValueError as exc:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": JSONRPC_INVALID_PARAMS, "message": str(exc)},
            }
        except PermissionError as exc:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": JSONRPC_FORBIDDEN, "message": str(exc)},
            }
        except Exception as exc:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": JSONRPC_INTERNAL_ERROR, "message": f"{type(exc).__name__}: {exc}"},
            }

    def _serve_ndjson_stream(
        self,
        read_line: Callable[[], str | None],
        send_line: Callable[[str], None],
    ) -> None:
        host = HostClient(send_line, read_line)
        while not self._stop:
            if host.deferred_lines:
                raw = host.deferred_lines.pop(0)
            else:
                raw = read_line()
                if raw is None:
                    break
            line = raw.strip()
            if not line:
                continue
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if not isinstance(msg, dict):
                continue
            reply = self._dispatch(msg, host)
            if reply is not None:
                send_line(json.dumps(reply, ensure_ascii=False))

    def run_stdio(self) -> None:
        def read_line() -> str | None:
            line = sys.stdin.readline()
            return None if line == "" else line

        def send_line(line: str) -> None:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()

        self._serve_ndjson_stream(read_line, send_line)

    def run_uds(self, sock_path: str) -> None:
        p = Path(sock_path)
        ensure_private_dir(p.parent)
        try:
            if p.exists():
                p.unlink()
        except OSError:
            pass
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(p))
        try:
            os.chmod(p, 0o600)
        except OSError:
            pass
        srv.listen(4)
        srv.settimeout(0.5)
        try:
            while not self._stop:
                try:
                    conn, _ = srv.accept()
                except TimeoutError:
                    continue
                except OSError:
                    break
                with conn:
                    rfile = conn.makefile("r", encoding="utf-8")
                    wfile = conn.makefile("w", encoding="utf-8")

                    def read_line() -> str | None:
                        try:
                            line = rfile.readline()
                            return None if line == "" else line
                        except OSError:
                            return None

                    def send_line(line: str) -> None:
                        wfile.write(line + "\n")
                        wfile.flush()

                    self._serve_ndjson_stream(read_line, send_line)
        finally:
            srv.close()
            try:
                if p.exists():
                    p.unlink()
            except OSError:
                pass

    def run_http(self, host_addr: str = "127.0.0.1", port: int = 8765) -> None:
        if host_addr not in ("127.0.0.1", "::1", "localhost"):
            raise ValueError("external_http server only binds loopback addresses")
        server_ref = self
        host_client = HostClient(None, None)

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length") or 0)
                raw = self.rfile.read(min(length, 2 * 1024 * 1024))
                try:
                    msg = json.loads(raw.decode("utf-8"))
                except ValueError:
                    self.send_response(400)
                    self.end_headers()
                    return
                reply = server_ref._dispatch(msg, host_client)
                body = json.dumps(reply or {"ok": True}, ensure_ascii=False).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, fmt: str, *args: Any) -> None:  # noqa: D401
                return

        httpd = HTTPServer((host_addr, port), Handler)
        try:
            httpd.serve_forever()
        finally:
            httpd.server_close()

    def serve_from_env(self) -> None:
        def _handle_sig(_sig: int, _frame: Any) -> None:
            self._stop = True

        try:
            signal.signal(signal.SIGTERM, _handle_sig)
            signal.signal(signal.SIGINT, _handle_sig)
        except Exception:
            pass

        transport = os.environ.get("SILIAN_PLUGIN_TRANSPORT", "managed_stdio").strip().lower()
        try:
            if transport in ("managed_uds", "external_uds"):
                sock_path = os.environ.get("SILIAN_PLUGIN_SOCKET", "").strip()
                if not sock_path:
                    raise RuntimeError("missing SILIAN_PLUGIN_SOCKET for UDS transport")
                self.run_uds(sock_path)
            elif transport == "external_http":
                port = int(os.environ.get("SILIAN_PLUGIN_HTTP_PORT", "8765"))
                self.run_http("127.0.0.1", port)
            else:
                self.run_stdio()
        finally:
            self.plugin.on_shutdown()

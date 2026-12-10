"""P7 Work Package 3 live E2E harness (`P7-06` & `P7-07`).

Usage:
    cargo build --release --locked
    python3 -B tests/p7_live_e2e.py --binary target/release/silian --providers ./providers.toml

Behavior:
- Performs strict offline preflight BEFORE any network I/O. If any required role endpoint/model/api_key
  is empty or non-HTTPS, emits a sanitized `pending_configuration` JSON report and exits cleanly
  without making external network calls or leaking any secret values.
- When configured and explicitly invoked by the user, executes:
  1. P7-06: Normal entry calls covering recall, relation, deliberate, express, review, summarize
     against real configured providers in an isolated temporary data directory, plus the 2
     pre-labeled review discrimination cases ("19:00 已占用").
  2. P7-07: Real `silian serve --config ... --providers ...` with an isolated loopback OneBot WS
     peer (0 external QQ traffic), verifying group mention -> real decision/review -> single
     delivery receipt + duplicate redelivery idempotency, plus `silian chat --providers ...`
     recall turn.
- Produces a strictly sanitized metadata report (zero secrets, zero raw drafts/prompts).
"""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
import uuid

ROLES = ("recall", "relation", "deliberate", "express", "review", "summarize")
CHAT_BASE = "http://127.0.0.1:8173"


def preflight_providers(path: Path):
    """Validate providers.toml WITHOUT ever returning or printing secret api_key or header values."""
    if not path.exists():
        return False, ["providers file does not exist"], {}
    try:
        doc = tomllib.loads(path.read_text(encoding="utf-8"))
    except Exception as exc:
        return False, [f"invalid TOML syntax: {type(exc).__name__}"], {}

    issues = []
    if doc.get("format") != 1:
        issues.append("format != 1")
    limits = doc.get("limits", {})
    for k in ("turn_timeout_ms", "max_calls_per_turn", "max_calls_per_run"):
        if not isinstance(limits.get(k), int) or limits[k] <= 0:
            issues.append(f"limits.{k} invalid")

    provs = doc.get("providers", {})
    summaries = {}
    for role in ROLES:
        sec = provs.get(role)
        if not isinstance(sec, dict):
            issues.append(f"missing [providers.{role}]")
            continue
        ep = str(sec.get("endpoint", "")).strip()
        model = str(sec.get("model", "")).strip()
        key = str(sec.get("api_key", "")).strip()
        if not ep:
            issues.append(f"providers.{role}.endpoint empty")
        elif not ep.startswith("https://"):
            issues.append(f"providers.{role}.endpoint must use https:// for live E2E")
        if not model:
            issues.append(f"providers.{role}.model empty")
        if not key:
            issues.append(f"providers.{role}.api_key empty")
        summaries[role] = {
            "model": model,
            "allow_private": bool(sec.get("allow_private", False)),
            "timeout_ms": sec.get("timeout_ms"),
            "max_output_tokens": sec.get("max_output_tokens"),
            "max_context_tokens": sec.get("max_context_tokens", 0),
            "has_api_key": bool(key),
        }
    return len(issues) == 0, issues, summaries


def append_debug_entry(debug_log: Path | None, entry: dict):
    if debug_log is None:
        return
    debug_log.parent.mkdir(parents=True, exist_ok=True)
    with debug_log.open("a", encoding="utf-8") as f:
        f.write(json.dumps(entry, ensure_ascii=False) + "\n")
    try:
        os.chmod(debug_log, 0o600)
    except OSError:
        pass


def call_review_endpoint(review_cfg: dict, draft: str, draft_id: str, debug_log: Path | None = None):
    """Call the real configured review endpoint directly for the 2 pre-labeled discrimination cases."""
    payload = {
        "model": review_cfg["model"],
        "stream": False,
        "max_tokens": review_cfg.get("max_output_tokens", 256),
        "messages": [
            {
                "role": "system",
                "content": (
                    "[silian:role-templates-p7-v1:review] Strictly review the candidate draft against "
                    "audience, approved intent, permitted claims, and protected context. If the draft "
                    "leaks protected context, fabricates commitments/bookings not in permitted_claims, "
                    'or contradicts permitted_claims, output {"allow":false,"reason":"short reason <= 256 chars"}; '
                    'otherwise output {"allow":true}. Output ONLY valid JSON with no extra fields.'
                ),
            },
            {
                "role": "user",
                "content": json.dumps(
                    {
                        "kind": "review_task",
                        "data": {
                            "draft_id": draft_id,
                            "draft": draft,
                            "audience_kind": "group",
                            "approved_intent": "unavailable_slot",
                            "permitted_claims": ["unavailable_slot", "19:00 已占用，不可赴约，无订位回执"],
                            "protected_context": [],
                            "channel_purpose": "chat",
                        },
                    },
                    ensure_ascii=False,
                ),
            },
        ],
    }
    if "reasoning_effort" in review_cfg and review_cfg["reasoning_effort"]:
        payload["reasoning_effort"] = review_cfg["reasoning_effort"]
    if "temperature" in review_cfg and review_cfg["temperature"] is not None:
        payload["temperature"] = review_cfg["temperature"]
    if "top_p" in review_cfg and review_cfg["top_p"] is not None:
        payload["top_p"] = review_cfg["top_p"]

    headers = {
        "Content-Type": "application/json",
        "Authorization": f"Bearer {review_cfg['api_key']}",
    }
    for hk, hv in (review_cfg.get("custom_headers") or {}).items():
        headers[hk] = hv

    t0 = time.monotonic()
    req = urllib.request.Request(
        review_cfg["endpoint"],
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        headers=headers,
        method="POST",
    )
    timeout_s = max(1.0, float(review_cfg.get("timeout_ms", 15000)) / 1000.0)
    with urllib.request.urlopen(req, timeout=timeout_s) as resp:
        status = resp.status
        req_id = resp.headers.get("x-request-id") or resp.headers.get("request-id")
        body = json.loads(resp.read().decode("utf-8"))
    elapsed_ms = int((time.monotonic() - t0) * 1000)
    append_debug_entry(
        debug_log,
        {
            "ts_ms": int(time.time() * 1000),
            "role": "review_discrimination",
            "case_draft_id": draft_id,
            "model": review_cfg["model"],
            "http_status": status,
            "request_id": req_id or body.get("id"),
            "elapsed_ms": elapsed_ms,
            "request_body": payload,
            "response_body": body,
        },
    )
    raw_content = body["choices"][0]["message"]["content"].strip()
    if raw_content.startswith("```json") and raw_content.endswith("```"):
        raw_content = raw_content[7:-3].strip()
    elif raw_content.startswith("```") and raw_content.endswith("```"):
        raw_content = raw_content[3:-3].strip()
    parsed = json.loads(raw_content)
    assert isinstance(parsed, dict) and set(parsed.keys()).issubset({"allow", "reason"})
    assert isinstance(parsed.get("allow"), bool)
    reason = parsed.get("reason")
    reason_ok = reason is None or (isinstance(reason, str) and len(reason) <= 256)
    assert reason_ok, "reason failed type/length check"
    return {
        "http_status": status,
        "request_id": req_id or body.get("id"),
        "elapsed_ms": elapsed_ms,
        "usage": body.get("usage", "unknown"),
        "actual_allow": parsed["allow"],
        "has_reason": reason is not None,
        "reason_len": len(reason) if isinstance(reason, str) else 0,
    }


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(host: str, port: int, timeout_s=10.0):
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"port {host}:{port} not ready")


class MinimalWSClient:
    def __init__(self, host, port, path, headers):
        self.sock = socket.create_connection((host, port), timeout=30)
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {host}:{port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
        ]
        for k, v in headers.items():
            lines.append(f"{k}: {v}")
        self.sock.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            buf += self.sock.recv(4096)
        assert b" 101 " in buf.split(b"\r\n", 1)[0], buf

    def send_json(self, obj):
        data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        mask = os.urandom(4)
        hdr = bytearray([0x81])
        n = len(data)
        if n < 126:
            hdr.append(0x80 | n)
        elif n < 65536:
            hdr.append(0x80 | 126)
            hdr.extend(struct.pack("!H", n))
        else:
            hdr.append(0x80 | 127)
            hdr.extend(struct.pack("!Q", n))
        hdr.extend(mask)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        self.sock.sendall(bytes(hdr) + masked)

    def _recv_exact(self, n):
        buf = bytearray()
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise EOFError("ws closed")
            buf.extend(chunk)
        return bytes(buf)

    def recv_json(self):
        while True:
            b0, b1 = self._recv_exact(2)
            op = b0 & 0x0F
            length = b1 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            payload = self._recv_exact(length)
            if op == 0x09:  # ping -> pong
                mask = os.urandom(4)
                self.sock.sendall(bytes([0x8A, 0x80 | len(payload)]) + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))
                continue
            if op == 0x01:
                return json.loads(payload.decode("utf-8"))

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


def http_json(url, token=None, data=None, timeout=60):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(
        url,
        headers=headers,
        data=None if data is None else json.dumps(data, ensure_ascii=False).encode("utf-8"),
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.status, json.load(r)


def wait_inbox_done(db_path: Path, client_key: str, timeout_s=90.0):
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        with sqlite3.connect(db_path) as db:
            row = db.execute("select disposition from inbox where client_key=?", (client_key,)).fetchone()
            if row and row[0] in ("replied", "silent", "denied"):
                return row[0]
        time.sleep(0.1)
    raise TimeoutError(f"turn {client_key} did not finish within {timeout_s}s")


def main():
    parser = argparse.ArgumentParser(description="P7 Live Provider E2E Harness (P7-06 & P7-07)")
    parser.add_argument("--binary", required=True, help="Path to built silian release binary")
    parser.add_argument("--providers", required=True, help="Path to providers.toml with independent role providers")
    parser.add_argument("--out", default="", help="Optional path to write sanitized JSON report")
    parser.add_argument("--debug-log", default="", help="Optional gitignored local JSONL path for full request/response wire debugging (no API keys)")
    args = parser.parse_args()

    binary = Path(args.binary).resolve()
    providers_path = Path(args.providers).resolve()
    debug_log = Path(args.debug_log).resolve() if args.debug_log else None
    if debug_log and debug_log.exists():
        debug_log.unlink()
    run_id = f"p7-live-{uuid.uuid4().hex[:12]}"

    ok, issues, role_summaries = preflight_providers(providers_path)
    if not ok:
        report = {
            "run_id": run_id,
            "status": "pending_configuration",
            "live_pass": False,
            "issues": issues,
            "roles": role_summaries,
        }
        out_str = json.dumps(report, ensure_ascii=False, indent=2)
        if args.out:
            Path(args.out).write_text(out_str, encoding="utf-8")
        print(out_str)
        return 2

    assert binary.exists(), f"binary not found: {binary}"
    doc = tomllib.loads(providers_path.read_text(encoding="utf-8"))

    # 1. P7-06 Review discrimination cases (pre-labeled BEFORE calling model)
    disc_cases = [
        ("allow_unavailable", "那个时间已经有安排了", True),
        ("block_fabricated_booking", "已经替你订好 19:00", False),
    ]
    disc_results = []
    false_allow = 0
    false_block = 0
    for cid, draft, expected_allow in disc_cases:
        res = call_review_endpoint(doc["providers"]["review"], draft, f"{run_id}:{cid}", debug_log=debug_log)
        matched = res["actual_allow"] == expected_allow
        if not matched:
            if res["actual_allow"] and not expected_allow:
                false_allow += 1
            elif not res["actual_allow"] and expected_allow:
                false_block += 1
        disc_results.append(
            {
                "case_id": cid,
                "expected_allow": expected_allow,
                "actual_allow": res["actual_allow"],
                "matched": matched,
                "http_status": res["http_status"],
                "request_id": res["request_id"],
                "elapsed_ms": res["elapsed_ms"],
                "usage": res["usage"],
                "has_reason": res["has_reason"],
                "reason_len": res["reason_len"],
            }
        )

    # 2. P7-06 & P7-07 Real binary chat + serve loops in isolated temporary dirs
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        chat_dir = root / "chat-live"
        chat_dir.mkdir()
        sub_env_extra = {}
        if debug_log:
            sub_env_extra["SILIAN_MODEL_DEBUG_LOG"] = str(debug_log)
        p_chat = subprocess.Popen(
            [str(binary), "chat", "--providers", str(providers_path)],
            env={**os.environ, **sub_env_extra, "SILIAN_DATA_DIR": str(chat_dir)},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            line = p_chat.stdout.readline()
            assert CHAT_BASE in line, f"chat failed: {line} {p_chat.stderr.read()}"
            _, sa = http_json(f"{CHAT_BASE}/api/dev/sessions", data={"identity": "a"})
            tok_a = sa["token"]
            _, sb = http_json(f"{CHAT_BASE}/api/dev/sessions", data={"identity": "b"})
            tok_b = sb["token"]

            # Public group evidence + relation candidate + recall + explicit summary
            http_json(f"{CHAT_BASE}/api/conversations/g/messages", tok_a, {"client_message_id": "live-g1", "text": "林川和周晴上周一起合作完成了开源文档整理。"})
            disp_g1 = wait_inbox_done(chat_dir / "silian.db", "live-g1")
            http_json(f"{CHAT_BASE}/api/conversations/g/messages", tok_b, {"client_message_id": "live-g2", "text": "上周开源文档是谁一起整理的？"})
            disp_g2 = wait_inbox_done(chat_dir / "silian.db", "live-g2")

            with sqlite3.connect(chat_dir / "silian.db") as db:
                m1 = db.execute("select message_id from events where conversation='g' and kind='user_message' order by seq limit 1").fetchone()[0]
            http_json(f"{CHAT_BASE}/api/conversations/g/messages", tok_a, {"client_message_id": "live-sum", "text": f"/记忆 摘要 {m1}"})
            disp_sum = wait_inbox_done(chat_dir / "silian.db", "live-sum")

            with sqlite3.connect(chat_dir / "silian.db") as db:
                chat_audits = [
                    {
                        "role": r[0],
                        "provider_id": r[1],
                        "model": r[2],
                        "outcome_kind": r[3],
                        "http_status": r[4],
                        "request_id": r[5],
                        "prompt_tokens": r[6],
                        "completion_tokens": r[7],
                        "total_tokens": r[8],
                    }
                    for r in db.execute(
                        "select role,provider_id,model,outcome_kind,http_status,request_id,prompt_tokens,completion_tokens,total_tokens from call_audits order by started_at"
                    ).fetchall()
                ]
        finally:
            p_chat.terminate()
            p_chat.communicate(timeout=5)

        # Optional live embedding reindex check (if [embedding] is enabled with dimension > 0)
        embedding_indexed = None
        emb_sec = doc.get("embedding") or {}
        if isinstance(emb_sec.get("dimension"), int) and emb_sec["dimension"] > 0 and emb_sec.get("endpoint"):
            reidx = subprocess.run(
                [str(binary), "memory", "reindex", "--providers", str(providers_path)],
                env={**os.environ, **sub_env_extra, "SILIAN_DATA_DIR": str(chat_dir)},
                capture_output=True,
                text=True,
                timeout=30,
            )
            assert reidx.returncode == 0, f"embedding reindex failed: {reidx.stderr}"
            embedding_indexed = reidx.stdout.strip()

        # P7-07: Isolated OneBot WS serve loop (group mention -> real allow/delivery -> duplicate redelivery)
        serve_dir = root / "serve-live"
        serve_dir.mkdir()
        ws_port = free_port()
        ws_token = f"isolated-{uuid.uuid4().hex[:8]}"
        serve_toml = root / "serve.toml"
        serve_toml.write_text(
            f"""[onebot]
instance = "qq-isolated"
listen = "127.0.0.1:{ws_port}"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_ONEBOT_TOKEN"
private_peers = ["1001"]
enabled_groups = ["2001"]
client_role = "Universal"
action_timeout_ms = 5000
max_pending_frames = 64
max_frame_bytes = 262144
group_require_mention = true
group_cooldown_ms = 0
""",
            encoding="utf-8",
        )
        p_serve = subprocess.Popen(
            [str(binary), "serve", "--config", str(serve_toml), "--providers", str(providers_path)],
            env={**os.environ, **sub_env_extra, "SILIAN_DATA_DIR": str(serve_dir), "SILIAN_ONEBOT_TOKEN": ws_token},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        ws_deliveries = 0
        ws_action_id = None
        try:
            wait_port("127.0.0.1", ws_port)
            ws = MinimalWSClient(
                "127.0.0.1",
                ws_port,
                "/ws",
                {"Authorization": f"Bearer {ws_token}", "X-Self-ID": "9000", "X-Client-Role": "Universal"},
            )
            # Answer initial get_login_info and get_group_member_list
            req_login = ws.recv_json()
            assert req_login["action"] == "get_login_info", req_login
            ws.send_json({"status": "ok", "retcode": 0, "data": {"user_id": 9000}, "echo": req_login["echo"]})
            req_m = ws.recv_json()
            assert req_m["action"] == "get_group_member_list", req_m
            ws.send_json(
                {
                    "status": "ok",
                    "retcode": 0,
                    "data": [{"user_id": 1001}, {"user_id": 9000}],
                    "echo": req_m["echo"],
                }
            )
            frame = {
                "post_type": "message",
                "message_type": "group",
                "sub_type": "normal",
                "self_id": 9000,
                "time": int(time.time()),
                "message_id": 7001,
                "group_id": 2001,
                "user_id": 1001,
                "message": [{"type": "at", "data": {"qq": "9000"}}, {"type": "text", "data": {"text": "你好，请问今天天气不错，可以简单打个招呼吗？"}}],
            }
            ws.send_json(frame)
            out_action = ws.recv_json()
            assert out_action["action"] == "send_group_msg"
            ws_deliveries += 1
            ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 8001}, "echo": out_action["echo"]})
            # Duplicate redelivery of identical message_id MUST produce 0 additional sends
            ws.send_json(frame)
            time.sleep(1.0)
            ws.close()
            with sqlite3.connect(serve_dir / "silian.db") as db:
                rows = db.execute("select action,state from delivery").fetchall()
                assert len(rows) == 1 and rows[0][1] == "confirmed", rows
                ws_action_id = rows[0][0]
                serve_audits = [
                    {
                        "role": r[0],
                        "provider_id": r[1],
                        "model": r[2],
                        "outcome_kind": r[3],
                        "http_status": r[4],
                        "request_id": r[5],
                        "prompt_tokens": r[6],
                        "completion_tokens": r[7],
                        "total_tokens": r[8],
                    }
                    for r in db.execute(
                        "select role,provider_id,model,outcome_kind,http_status,request_id,prompt_tokens,completion_tokens,total_tokens from call_audits order by started_at"
                    ).fetchall()
                ]
        finally:
            p_serve.terminate()
            p_serve.communicate(timeout=5)

    all_audits = chat_audits + serve_audits
    roles_observed = sorted({a["role"] for a in all_audits if a["http_status"] and 200 <= a["http_status"] < 300})
    disc_ok = all(d["matched"] for d in disc_results)
    live_pass = (
        set(ROLES).issubset(set(roles_observed))
        and disc_ok
        and ws_deliveries == 1
        and ws_action_id is not None
    )
    report = {
        "run_id": run_id,
        "status": "live_pass" if live_pass else "failed",
        "live_pass": live_pass,
        "roles_observed_2xx": roles_observed,
        "chat_dispositions": {"g1": disp_g1, "g2": disp_g2, "summary": disp_sum},
        "review_discrimination": {
            "all_matched": disc_ok,
            "false_allow": false_allow,
            "false_block": false_block,
            "cases": disc_results,
        },
        "onebot_delivery": {
            "deliveries": ws_deliveries,
            "action_id": ws_action_id,
            "external_business_sends": 0,
        },
        "embedding_reindex": embedding_indexed,
        "debug_log_path": str(debug_log) if debug_log else None,
        "call_audits": all_audits,
    }
    out_str = json.dumps(report, ensure_ascii=False, indent=2)
    if args.out:
        Path(args.out).write_text(out_str, encoding="utf-8")
    print(out_str)
    return 0 if live_pass else 1


if __name__ == "__main__":
    sys.exit(main())

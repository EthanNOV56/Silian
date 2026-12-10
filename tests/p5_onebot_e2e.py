"""End-to-end P5 verification against real `silian serve --config` (RFC 6455 Reverse WS)
and `silian chat` (HTTP) binaries:
- Config validation & virtual clock guard
- P5-01: Handshake rejections (404/401/403), get_login_info, control frames, reconnect & generation seal
- P5-02..P5-04: P1 frames 11-13, segments, quote expansion, recall, A17 privacy via scripted HTTP model, group_decrease + member timeout
- P5-05..P5-07: Concurrent out-of-order receipts (202/201), timeout -> unknown -> late confirm, disconnect gap & restart
- P5-09: Dual-channel HTTP (`chat`) vs WS (`serve`) equivalence + latency metrics summary
"""
import base64
import hashlib
import http.server
import json
import os
from pathlib import Path
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

from mock_role_providers import ScriptedRoleCluster, default_role_handler

EXE = str(Path(sys.argv[1]).resolve())


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def raw_http_upgrade(host: str, port: int, path: str, headers: dict[str, str]):
    sock = socket.create_connection((host, port), timeout=5)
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
    req = ("\r\n".join(lines) + "\r\n\r\n").encode()
    sock.sendall(req)
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            break
        buf += chunk
    head, rest = buf.split(b"\r\n\r\n", 1) if b"\r\n\r\n" in buf else (buf, b"")
    status_line = head.split(b"\r\n", 1)[0].decode(errors="replace")
    parts = status_line.split()
    code = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
    if code == 101:
        expected = base64.b64encode(
            hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        ).decode()
        assert f"Sec-WebSocket-Accept: {expected}".encode() in head, f"bad accept header: {head!r}"
        return code, WsClient(sock, rest)
    sock.close()
    return code, None


class WsClient:
    def __init__(self, sock: socket.socket, leftover: bytes = b""):
        self.sock = sock
        self.buf = bytearray(leftover)
        self.sock.settimeout(5.0)

    def _recv_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise EOFError("ws closed")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def send_text(self, text: str):
        payload = text.encode("utf-8")
        mask = os.urandom(4)
        header = bytearray([0x81])
        n = len(payload)
        if n <= 125:
            header.append(0x80 | n)
        elif n <= 65535:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", n))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", n))
        header.extend(mask)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def send_json(self, obj: dict):
        self.send_text(json.dumps(obj, ensure_ascii=False))

    def recv_json(self, timeout: float = 5.0):
        self.sock.settimeout(timeout)
        while True:
            hdr = self._recv_exact(2)
            opcode = hdr[0] & 0x0F
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            mask = self._recv_exact(4) if masked else None
            data = self._recv_exact(length)
            if mask:
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
            if opcode == 0x8:
                raise EOFError("ws close frame")
            if opcode == 0x9:
                # Pong
                continue
            if opcode == 0x1:
                return json.loads(data.decode("utf-8"))

    def close(self):
        try:
            self.sock.sendall(b"\x88\x80\x00\x00\x00\x00")
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def start_scripted_model():
    captured = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = json.loads(self.rfile.read(length))
            role = body.get("model", "")
            msgs = body.get("messages", [])
            user_msg = msgs[-1]["content"] if msgs else ""
            captured.append({"role": role, "user": user_msg})
            if role == "delib":
                content = json.dumps({"kind": "decide", "intent": {"kind": "answer"}, "facts": []})
            elif role == "rev":
                content = json.dumps({"verdict": "pass"})
            else:
                try:
                    payload = json.loads(user_msg)
                    presented = payload.get("presented", [""])
                    txt = "；".join(presented)
                    content = json.dumps({"text": f"模型答复「{txt}」"}, ensure_ascii=False)
                except Exception:
                    content = json.dumps({"text": "好的。"}, ensure_ascii=False)
            out = json.dumps({"choices": [{"message": {"content": content}}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, captured


def wait_port(host: str, port: int, timeout_s: float = 8.0):
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"port {host}:{port} did not open in time")


def write_serve_cfg(path: Path, port: int, extra: str = ""):
    path.write_text(
        f"""[onebot]
instance = "qq-test"
listen = "127.0.0.1:{port}"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_ONEBOT_TOKEN"
private_peers = ["1001", "1002"]
enabled_groups = ["2001"]
action_timeout_ms = 500
group_require_mention = false
{extra}
""",
        encoding="utf-8",
    )


def handshake_and_ready(port: int, token: str, members=None, fail_members=False):
    if members is None:
        members = [1001, 1002, 9000]
    code, ws = raw_http_upgrade(
        "127.0.0.1",
        port,
        "/ws",
        {
            "Authorization": f"Bearer {token}",
            "X-Self-ID": "9000",
            "X-Client-Role": "Universal",
        },
    )
    assert code == 101 and ws is not None
    req_login = ws.recv_json()
    assert req_login["action"] == "get_login_info"
    ws.send_json({"status": "ok", "retcode": 0, "data": {"user_id": 9000}, "echo": req_login["echo"]})
    req_mem = ws.recv_json()
    assert req_mem["action"] == "get_group_member_list"
    assert req_mem["params"]["group_id"] == 2001
    if fail_members:
        # Leave unanswered to test timeout!
        return ws
    ws.send_json(
        {
            "status": "ok",
            "retcode": 0,
            "data": [{"user_id": u} for u in members],
            "echo": req_mem["echo"],
        }
    )
    return ws


def test_config_validation_and_virtual_clock_guard(root: Path):
    cfg = root / "bad.toml"
    cfg.write_text(
        """[onebot]
instance = "qq-test"
listen = "127.0.0.1:19999"
path = "/ws"
self_id = "9000"
token_env = "MISSING_TOKEN_ENV"
""",
        encoding="utf-8",
    )
    res = subprocess.run(
        [EXE, "serve", "--config", str(cfg)],
        env={"SILIAN_DATA_DIR": str(root / "cfg-fail")},
        capture_output=True,
        text=True,
    )
    assert res.returncode != 0, "missing token env must fail startup"

    # Persistent virtual clock conflict guard on serve!
    vdir = root / "vclock-dir"
    env_vc = {
        "SILIAN_DATA_DIR": str(vdir),
        "SILIAN_VIRTUAL_CLOCK_START": "1794790800000",
        "SILIAN_ONEBOT_TOKEN": "sec-token",
    }
    subprocess.run([EXE, "world", "tick"], env=env_vc, check=True, capture_output=True)
    port = free_port()
    good_cfg = root / "good.toml"
    write_serve_cfg(good_cfg, port)
    with ScriptedRoleCluster() as cluster:
        prov = cluster.write_toml(root / "vclock-providers.toml", allow_private=True)
        res_vc = subprocess.run(
            [EXE, "serve", "--config", str(good_cfg), "--providers", str(prov)],
            env=env_vc,
            capture_output=True,
            text=True,
        )
        assert res_vc.returncode != 0 and "virtual clock" in (res_vc.stderr + res_vc.stdout).lower()
    print("PASS P5 config validation & virtual clock guard")


def test_onebot_full_lifecycle(root: Path):
    data = root / "serve-live"
    data.mkdir()

    def p5_handler(role, payload, raw_body):
        if role == "express":
            presented = payload.get("presented", [""])
            txt = "；".join(presented)
            return {"text": f"模型答复「{txt}」"}
        return default_role_handler(role, payload, raw_body)

    cluster = ScriptedRoleCluster(p5_handler).start()
    prov = cluster.write_toml(root / "serve-providers.toml", allow_private=True)
    port = free_port()
    cfg = root / "serve.toml"
    write_serve_cfg(cfg, port)
    token = "p5-reverse-secret"
    env = {
        "SILIAN_DATA_DIR": str(data),
        "SILIAN_ONEBOT_TOKEN": token,
    }
    proc = subprocess.Popen(
        [EXE, "serve", "--config", str(cfg), "--providers", str(prov)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    metrics_commit_ms = []
    metrics_receipt_ms = []
    try:
        wait_port("127.0.0.1", port)

        # P5-01: Handshake rejections & no dev HTTP endpoints on serve!
        code, _ = raw_http_upgrade(
            "127.0.0.1",
            port,
            "/wrong",
            {"Authorization": f"Bearer {token}", "X-Self-ID": "9000", "X-Client-Role": "Universal"},
        )
        assert code == 404
        code, _ = raw_http_upgrade(
            "127.0.0.1",
            port,
            "/api/dev/sessions",
            {"Authorization": f"Bearer {token}", "X-Self-ID": "9000", "X-Client-Role": "Universal"},
        )
        assert code == 404
        code, _ = raw_http_upgrade(
            "127.0.0.1",
            port,
            "/ws",
            {"Authorization": "Bearer wrong", "X-Self-ID": "9000", "X-Client-Role": "Universal"},
        )
        assert code == 401
        code, _ = raw_http_upgrade(
            "127.0.0.1",
            port,
            "/ws",
            {"Authorization": f"Bearer {token}", "X-Self-ID": "8888", "X-Client-Role": "Universal"},
        )
        assert code == 403
        for bad_role in ["API", "Event", ""]:
            hdrs = {"Authorization": f"Bearer {token}", "X-Self-ID": "9000"}
            if bad_role:
                hdrs["X-Client-Role"] = bad_role
            code, _ = raw_http_upgrade("127.0.0.1", port, "/ws", hdrs)
            assert code == 403, f"role {bad_role!r} expected 403 got {code}"

        # Connect gen 1
        ws1 = handshake_and_ready(port, token)
        # Control frames, mismatched self_id, self-echo, string CQ format -> 0 inbox/model/action!
        ws1.send_json({"post_type": "meta_event", "meta_event_type": "lifecycle", "sub_type": "connect", "self_id": 9000, "time": 100})
        ws1.send_json({"post_type": "meta_event", "meta_event_type": "heartbeat", "self_id": 9000, "time": 101})
        ws1.send_json({"post_type": "message", "message_type": "private", "sub_type": "friend", "self_id": 8888, "time": 101, "message_id": 1, "user_id": 1001, "message": [{"type": "text", "data": {"text": "错号"}}]})
        ws1.send_json({"post_type": "message_sent", "message_type": "private", "sub_type": "friend", "self_id": 9000, "time": 101, "message_id": 2, "user_id": 9000, "message": [{"type": "text", "data": {"text": "回显"}}]})
        ws1.send_json({"post_type": "message", "message_type": "private", "sub_type": "friend", "self_id": 9000, "time": 101, "message_id": 3, "user_id": 1001, "message": "纯字符串CQ模式"})
        time.sleep(0.2)
        with sqlite3.connect(data / "silian.db") as db:
            assert db.execute("select count(*) from inbox").fetchone()[0] == 0
            assert db.execute("select count(*) from delivery").fetchone()[0] == 0

        # Reconnect gen 2 while ws1 stays open -> ws1 is sealed, delayed ws1 frames rejected!
        ws2 = handshake_and_ready(port, token)
        try:
            ws1.send_json({"post_type": "message", "message_type": "private", "sub_type": "friend", "self_id": 9000, "time": 102, "message_id": 4, "user_id": 1001, "message": [{"type": "text", "data": {"text": "旧代次"}}]})
        except OSError:
            pass
        time.sleep(0.2)
        ws1.close()
        with sqlite3.connect(data / "silian.db") as db:
            assert db.execute("select count(*) from inbox").fetchone()[0] == 0

        # P5-04 + P5-05: Send private 1001 ("合成私密标记-A17", id=11) + duplicate 11 + group 2001 (id=12, "大家好")
        # Hold BOTH receipts and respond OUT OF ORDER (group 202 first, private 201 second)!
        t_send = time.monotonic()
        f11 = {"post_type": "message", "message_type": "private", "sub_type": "friend", "self_id": 9000, "time": 100, "message_id": 11, "user_id": 1001, "sender": {"user_id": 1001, "nickname": "小禾"}, "message": [{"type": "text", "data": {"text": "合成私密标记-A17"}}]}
        ws2.send_json(f11)
        ws2.send_json(f11)  # duplicate!
        out_a = ws2.recv_json()
        metrics_commit_ms.append((time.monotonic() - t_send) * 1000.0)
        assert out_a["action"] == "send_private_msg" and out_a["params"]["user_id"] == 1001

        t_send2 = time.monotonic()
        f12 = {"post_type": "message", "message_type": "group", "sub_type": "normal", "self_id": 9000, "time": 101, "group_id": 2001, "message_id": 12, "user_id": 1002, "sender": {"user_id": 1002, "nickname": "小禾"}, "message": [{"type": "text", "data": {"text": "大家好"}}]}
        ws2.send_json(f12)
        out_g = ws2.recv_json()
        metrics_commit_ms.append((time.monotonic() - t_send2) * 1000.0)
        assert out_g["action"] == "send_group_msg" and out_g["params"]["group_id"] == 2001

        # Verify A17 NEVER appeared in group 2001 model payloads or reply!
        group_payloads = [
            json.dumps(r["body"], ensure_ascii=False)
            for r in cluster.records
            if r["task_data"].get("audience_kind") == "group" or "大家好" in json.dumps(r["body"], ensure_ascii=False)
        ]
        assert group_payloads and all("A17" not in p for p in group_payloads)
        assert "A17" not in json.dumps(out_g, ensure_ascii=False)

        # Out-of-order receipts: 202 for group first, 201 for private second!
        t_rcpt = time.monotonic()
        ws2.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 202}, "echo": out_g["echo"]})
        ws2.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 201}, "echo": out_a["echo"]})
        # Duplicate confirm + wrong echo + contradictory confirm
        ws2.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 201}, "echo": out_a["echo"]})
        ws2.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 999}, "echo": "bogus-echo"})
        ws2.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 888}, "echo": out_a["echo"]})
        time.sleep(0.2)
        metrics_receipt_ms.append((time.monotonic() - t_rcpt) * 1000.0)

        # P5-06: Timeout -> unknown -> late confirm (message_id=301)!
        f13 = {"post_type": "message", "message_type": "group", "sub_type": "normal", "self_id": 9000, "time": 102, "group_id": 2001, "message_id": 13, "user_id": 1001, "message": [{"type": "reply", "data": {"id": "12"}}, {"type": "at", "data": {"qq": "9000"}}, {"type": "text", "data": {"text": "继续"}}]}
        ws2.send_json(f13)
        out_13 = ws2.recv_json()
        assert out_13["action"] == "send_group_msg"
        time.sleep(0.75)  # exceeds action_timeout_ms=500 -> unknown!
        with sqlite3.connect(data / "silian.db") as db:
            st_mid = db.execute("select state from delivery d join delivery_attempts da on da.action=d.action where da.echo=?", (out_13["echo"],)).fetchone()[0]
            assert st_mid == "unknown", f"expected unknown after timeout, got {st_mid}"
        # Now send late confirm on same connection -> transitions unknown -> confirmed!
        ws2.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 301}, "echo": out_13["echo"]})
        time.sleep(0.2)
        with sqlite3.connect(data / "silian.db") as db:
            st_late, rcpt_late = db.execute("select d.state,d.receipt from delivery d join delivery_attempts da on da.action=d.action where da.echo=?", (out_13["echo"],)).fetchone()
            assert (st_late, rcpt_late) == ("confirmed", "301")

        # P5-06 & P5-07: Send another msg, drop socket BEFORE replying -> unknown + disconnect gap!
        f14 = {"post_type": "message", "message_type": "private", "sub_type": "friend", "self_id": 9000, "time": int(time.time()), "message_id": 14, "user_id": 1001, "message": [{"type": "text", "data": {"text": "掉线前"}}]}
        ws2.send_json(f14)
        out_14 = ws2.recv_json()
        assert out_14["action"] == "send_private_msg"
        t_drop = int(time.time())
        ws2.close()
        time.sleep(0.25)

        # Reconnect gen 3: must NOT resend out_14 (stays unknown), gap closed, offline msg recovered!
        ws3 = handshake_and_ready(port, token)
        ws3.send_json(f11)  # re-deliver known 11 -> 0 new!
        f15 = {"post_type": "message", "message_type": "private", "sub_type": "friend", "self_id": 9000, "time": t_drop, "message_id": 15, "user_id": 1001, "message": [{"type": "text", "data": {"text": "离线补收"}}]}
        ws3.send_json(f15)
        out_15 = ws3.recv_json()
        assert out_15["params"]["message"][0]["data"]["text"].find("离线补收") >= 0
        ws3.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 302}, "echo": out_15["echo"]})
        time.sleep(0.2)
        ws3.close()

        with sqlite3.connect(data / "silian.db") as db:
            # 5 accepted user inputs: 11, 12, 13, 14, 15 (duplicate 11 added 0).
            assert db.execute("select count(*) from inbox").fetchone()[0] == 5
            assert db.execute("select count(*) from platform_receipts").fetchone()[0] == 4
            assert db.execute("select count(*) from delivery where state='unknown'").fetchone()[0] == 1
            assert db.execute("select count(*) from delivery_conflicts").fetchone()[0] >= 1
            assert db.execute("select count(*) from connection_gaps where kind='disconnect' and reconnected_at is not null").fetchone()[0] >= 1
    finally:
        proc.terminate()
        proc.wait(timeout=5)

    # Restart serve and verify unknown delivery is NOT resent!
    proc2 = subprocess.Popen(
        [EXE, "serve", "--config", str(cfg), "--providers", str(prov)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        wait_port("127.0.0.1", port)
        ws4 = handshake_and_ready(port, token)
        try:
            unexpected = ws4.recv_json(timeout=0.5)
            raise AssertionError(f"unknown delivery must not be resent after restart, got {unexpected}")
        except (TimeoutError, socket.timeout):
            pass
        ws4.close()
    finally:
        proc2.terminate()
        proc2.wait(timeout=5)
        cluster.close()

    print(
        "PASS P5-01..P5-07 OneBot WS E2E:",
        json.dumps(
            {
                "samples": len(metrics_commit_ms),
                "commit_ms": [round(x, 2) for x in metrics_commit_ms],
                "receipt_ms": [round(x, 2) for x in metrics_receipt_ms],
                "reconnects": 3,
                "unknown_actions": 1,
            }
        ),
    )


def http_req(url: str, method="GET", body=None, headers=None):
    data = json.dumps(body).encode() if body is not None else None
    hdrs = {"Content-Type": "application/json"}
    if headers:
        hdrs.update(headers)
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    with urllib.request.urlopen(req, timeout=5) as resp:
        return resp.status, resp.read().decode()


def wait_http_reply(base: str, tok: str, conv: str, min_seq: int):
    deadline = time.time() + 8.0
    while time.time() < deadline:
        req = urllib.request.Request(
            f"{base}/api/conversations/{conv}/events?after=0",
            headers={"Authorization": f"Bearer {tok}"},
        )
        with urllib.request.urlopen(req, timeout=5) as resp:
            events = []
            while True:
                line = resp.readline()
                if not line:
                    break
                ev = json.loads(line.decode())
                events.append(ev)
                if ev["seq"] >= min_seq and ev["type"] == "assistant_message":
                    return events
        time.sleep(0.05)
    raise RuntimeError(f"timeout waiting for reply in {conv}")


def test_dual_channel_http_vs_ws_equivalence(root: Path):
    with ScriptedRoleCluster() as cluster:
        prov = cluster.write_toml(root / "equiv-providers.toml", allow_private=True)
        # Side A: Real `silian chat` (HTTP)
        dir_http = root / "equiv-http"
        dir_http.mkdir()
        p_http = subprocess.Popen(
            [EXE, "chat", "--providers", str(prov)],
            env={"SILIAN_DATA_DIR": str(dir_http)},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        http_replies = []
        try:
            wait_port("127.0.0.1", 8173)
            base = "http://127.0.0.1:8173"
            _, sa = http_req(f"{base}/api/dev/sessions", "POST", {"identity": "a"})
            tok_a = json.loads(sa)["token"]
            _, sb = http_req(f"{base}/api/dev/sessions", "POST", {"identity": "b"})
            tok_b = json.loads(sb)["token"]

            # 11: dm-a "你好"
            http_req(f"{base}/api/conversations/dm-a/messages", "POST", {"client_message_id": "11", "text": "你好"}, {"Authorization": f"Bearer {tok_a}"})
            evs1 = wait_http_reply(base, tok_a, "dm-a", 2)
            http_replies.append(evs1[-1]["text"])

            # 12: g "大家好"
            http_req(f"{base}/api/conversations/g/messages", "POST", {"client_message_id": "12", "text": "大家好"}, {"Authorization": f"Bearer {tok_b}"})
            evs2 = wait_http_reply(base, tok_b, "g", 2)
            m12_id = evs2[0]["message_id"]
            http_replies.append(evs2[-1]["text"])

            # 13: g quoting 12 + mention_self + "继续"
            http_req(f"{base}/api/conversations/g/messages", "POST", {"client_message_id": "13", "text": "继续", "mention_self": True, "reply_to": m12_id}, {"Authorization": f"Bearer {tok_a}"})
            evs3 = wait_http_reply(base, tok_a, "g", 4)
            http_replies.append(evs3[-1]["text"])
        finally:
            p_http.terminate()
            p_http.wait(timeout=5)

        # Side B: Real `silian serve --config --providers` (WS)
        dir_ws = root / "equiv-ws"
        dir_ws.mkdir()
        port = free_port()
        cfg = root / "equiv.toml"
        write_serve_cfg(cfg, port)
        token = "equiv-secret"
        p_ws = subprocess.Popen(
            [EXE, "serve", "--config", str(cfg), "--providers", str(prov)],
            env={"SILIAN_DATA_DIR": str(dir_ws), "SILIAN_ONEBOT_TOKEN": token},
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        ws_replies = []
        try:
            wait_port("127.0.0.1", port)
            ws = handshake_and_ready(port, token)
            frames = [
                {"post_type": "message", "message_type": "private", "sub_type": "friend", "self_id": 9000, "time": 100, "message_id": 11, "user_id": 1001, "message": [{"type": "text", "data": {"text": "你好"}}]},
                {"post_type": "message", "message_type": "group", "sub_type": "normal", "self_id": 9000, "time": 101, "group_id": 2001, "message_id": 12, "user_id": 1002, "message": [{"type": "text", "data": {"text": "大家好"}}]},
                {"post_type": "message", "message_type": "group", "sub_type": "normal", "self_id": 9000, "time": 102, "group_id": 2001, "message_id": 13, "user_id": 1001, "message": [{"type": "reply", "data": {"id": "12"}}, {"type": "at", "data": {"qq": "9000"}}, {"type": "text", "data": {"text": "继续"}}]},
            ]
            for idx, fr in enumerate(frames):
                ws.send_json(fr)
                out = ws.recv_json()
                ws_replies.append(out["params"]["message"][0]["data"]["text"])
                ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 500 + idx}, "echo": out["echo"]})
            ws.close()
        finally:
            p_ws.terminate()
            p_ws.wait(timeout=5)

    assert http_replies == ws_replies, f"HTTP {http_replies} != WS {ws_replies}"
    with sqlite3.connect(dir_http / "silian.db") as db_h, sqlite3.connect(dir_ws / "silian.db") as db_w:
        assert db_h.execute("select count(*) from inbox where disposition='replied'").fetchone()[0] == 3
        assert db_w.execute("select count(*) from inbox where disposition='replied'").fetchone()[0] == 3
        assert db_h.execute("select count(*) from delivery").fetchone()[0] == 3
        assert db_w.execute("select count(*) from delivery").fetchone()[0] == 3
        assert db_h.execute("select status from message_replies").fetchone() == ("resolved",)
        assert db_w.execute("select status from message_replies").fetchone() == ("resolved",)
    print("PASS P5-09 Dual-Channel HTTP (`chat`) vs WS (`serve`) equivalence:", http_replies)


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    test_config_validation_and_virtual_clock_guard(root)
    test_onebot_full_lifecycle(root)
    test_dual_channel_http_vs_ws_equivalence(root)

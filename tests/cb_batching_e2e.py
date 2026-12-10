"""End-to-end offline verification for `chat-batching` (CB-01..CB-07) against real `silian serve` binary.

Zero external model calls: uses local `ScriptedRoleCluster` (six independent HTTP role endpoints)
and a local RFC 6455 WebSocket mock OneBot v11 peer.
"""
import base64
import hashlib
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time

from mock_role_providers import ScriptedRoleCluster, default_role_handler

EXE = str(Path(sys.argv[1]).resolve())


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_port(host: str, port: int, timeout_s: float = 8.0):
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.2):
                return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"port {host}:{port} did not open in time")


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
                continue
            if opcode == 0x1:
                return json.loads(data.decode("utf-8"))

    def expect_no_frame(self, duration: float):
        try:
            frame = self.recv_json(timeout=duration)
        except (TimeoutError, socket.timeout):
            return
        raise AssertionError(f"unexpected outbound WS frame: {frame}")

    def close(self):
        try:
            self.sock.sendall(b"\x88\x80\x00\x00\x00\x00")
        except OSError:
            pass
        try:
            self.sock.close()
        except OSError:
            pass


def connect_onebot(host: str, port: int, token: str, self_id: str = "9000") -> WsClient:
    sock = socket.create_connection((host, port), timeout=5)
    key = base64.b64encode(os.urandom(16)).decode()
    req = (
        f"GET /ws HTTP/1.1\r\n"
        f"Host: {host}:{port}\r\n"
        f"Upgrade: websocket\r\n"
        f"Connection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\n"
        f"Sec-WebSocket-Version: 13\r\n"
        f"Authorization: Bearer {token}\r\n"
        f"X-Self-ID: {self_id}\r\n"
        f"X-Client-Role: Universal\r\n\r\n"
    ).encode()
    sock.sendall(req)
    buf = b""
    while b"\r\n\r\n" not in buf:
        chunk = sock.recv(4096)
        if not chunk:
            break
        buf += chunk
    head, rest = buf.split(b"\r\n\r\n", 1)
    assert head.startswith(b"HTTP/1.1 101"), f"handshake failed: {head!r}"
    expected = base64.b64encode(
        hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
    ).decode()
    assert f"Sec-WebSocket-Accept: {expected}".encode() in head
    ws = WsClient(sock, rest)

    # Complete get_login_info + initial get_group_member_list handshake.
    req1 = ws.recv_json(timeout=5.0)
    assert req1["action"] == "get_login_info", req1
    ws.send_json({"status": "ok", "retcode": 0, "data": {"user_id": int(self_id)}, "echo": req1["echo"]})

    req2 = ws.recv_json(timeout=5.0)
    assert req2["action"] == "get_group_member_list", req2
    ws.send_json(
        {
            "status": "ok",
            "retcode": 0,
            "data": [{"user_id": 1001}, {"user_id": 1002}, {"user_id": 1003}, {"user_id": int(self_id)}],
            "echo": req2["echo"],
        }
    )
    return ws


def test_config_validation(tmp: Path, providers_toml: Path):
    bad_cfg = tmp / "bad.toml"
    bad_cfg.write_text(
        f"""[onebot]
instance = "qq-cb"
listen = "127.0.0.1:{free_port()}"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_ONEBOT_TOKEN"
private_peers = ["1001"]
private_debounce_ms = 3000
private_max_wait_ms = 2000
""",
        encoding="utf-8",
    )
    env = os.environ.copy()
    env["SILIAN_ONEBOT_TOKEN"] = "cb-secret"
    env["SILIAN_DATA_DIR"] = str(tmp / "bad-data")
    res = subprocess.run(
        [EXE, "serve", "--config", str(bad_cfg), "--providers", str(providers_toml)],
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert res.returncode != 0, "expected non-zero exit for invalid batching config"
    assert "private_max_wait_ms" in (res.stderr + res.stdout)


def main():
    with tempfile.TemporaryDirectory(prefix="silian-cb-e2e-") as td:
        tmp = Path(td)
        cluster = ScriptedRoleCluster(default_role_handler).start()
        try:
            providers_toml = tmp / "providers.toml"
            cluster.write_toml(providers_toml, allow_private=True)

            # 0. Config bounds rejection.
            test_config_validation(tmp, providers_toml)

            # 1. Start real `silian serve` with batching + natural join enabled.
            port = free_port()
            data_dir = tmp / "data"
            serve_cfg = tmp / "serve.toml"
            serve_cfg.write_text(
                f"""[onebot]
instance = "qq-cb"
listen = "127.0.0.1:{port}"
path = "/ws"
self_id = "9000"
token_env = "SILIAN_ONEBOT_TOKEN"
private_peers = ["1001", "1002"]
enabled_groups = ["2001"]
group_require_mention = false
group_cooldown_ms = 0
private_debounce_ms = 800
private_typing_extend_ms = 1400
private_max_wait_ms = 3200
group_batch_window_ms = 600
group_batch_max_messages = 6
group_natural_join = true
group_followup_window_ms = 90000
group_density_window_ms = 300000
group_density_max_replies = 2
group_fatigue_halflife_ms = 300000
""",
                encoding="utf-8",
            )
            env = os.environ.copy()
            env["SILIAN_ONEBOT_TOKEN"] = "cb-secret"
            env["SILIAN_DATA_DIR"] = str(data_dir)
            proc = subprocess.Popen(
                [EXE, "serve", "--config", str(serve_cfg), "--providers", str(providers_toml)],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            ws = None
            try:
                wait_port("127.0.0.1", port)
                ws = connect_onebot("127.0.0.1", port, "cb-secret")
                time.sleep(0.15)

                def deliberate_records():
                    with cluster.lock:
                        return [r for r in cluster.records if r["role"] == "deliberate"]

                # --- CB-01: input_status parsing & zero anomalies / zero inbox ---
                now_s = int(time.time())
                ws.send_json({
                    "post_type": "notice",
                    "notice_type": "notify",
                    "sub_type": "input_status",
                    "self_id": 9000,
                    "user_id": 1001,
                    "event_type": 1,
                    "status_text": "对方正在输入...",
                    "time": now_s,
                })
                ws.send_json({
                    "post_type": "notice",
                    "notice_type": "notify",
                    "sub_type": "input_status",
                    "self_id": 9000,
                    "user_id": 1001,
                    "event_type": 0,
                    "status_text": "",
                    "time": now_s,
                })
                ws.send_json({
                    "post_type": "notice",
                    "notice_type": "notify",
                    "sub_type": "input_status",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1001,
                    "event_type": 1,
                    "time": now_s,
                })
                time.sleep(0.2)
                db = sqlite3.connect(data_dir / "silian.db")
                assert db.execute("select count(*) from channel_anomalies").fetchone()[0] == 0
                assert db.execute("select count(*) from inbox").fetchone()[0] == 0
                db.close()

                # --- CB-02: Private debounce + typing extend + early stop + /command bypass ---
                before_delib = len(deliberate_records())
                ws.send_json({
                    "post_type": "message",
                    "message_type": "private",
                    "sub_type": "friend",
                    "self_id": 9000,
                    "user_id": 1001,
                    "message_id": 1001,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "买了冰美式"}}],
                })
                time.sleep(0.25)
                ws.send_json({
                    "post_type": "notice",
                    "notice_type": "notify",
                    "sub_type": "input_status",
                    "self_id": 9000,
                    "user_id": 1001,
                    "event_type": 1,
                    "time": int(time.time()),
                })
                time.sleep(0.35)
                ws.send_json({
                    "post_type": "message",
                    "message_type": "private",
                    "sub_type": "friend",
                    "self_id": 9000,
                    "user_id": 1001,
                    "message_id": 1002,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "暗号A"}}],
                })
                time.sleep(0.2)
                ws.send_json({
                    "post_type": "notice",
                    "notice_type": "notify",
                    "sub_type": "input_status",
                    "self_id": 9000,
                    "user_id": 1001,
                    "event_type": 0,
                    "time": int(time.time()),
                })
                out_priv = ws.recv_json(timeout=4.0)
                assert out_priv["action"] == "send_private_msg", out_priv
                ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 9001}, "echo": out_priv["echo"]})
                delibs = deliberate_records()[before_delib:]
                assert len(delibs) == 1, f"expected 1 batched deliberate call, got {len(delibs)}"
                assert delibs[0]["task_data"]["presented"] == ["买了冰美式", "暗号A"], delibs[0]["task_data"]

                # Slash command bypasses debounce quickly.
                t_cmd = time.time()
                ws.send_json({
                    "post_type": "message",
                    "message_type": "private",
                    "sub_type": "friend",
                    "self_id": 9000,
                    "user_id": 1001,
                    "message_id": 1003,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "/状态"}}],
                })
                out_cmd = ws.recv_json(timeout=2.0)
                assert out_cmd["action"] == "send_private_msg", out_cmd
                assert time.time() - t_cmd < 0.75, "slash command should not wait for 800ms debounce"
                ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 9002}, "echo": out_cmd["echo"]})

                # --- CB-06: Unpresented recall suppression in debounce window ---
                before_delib = len(deliberate_records())
                ws.send_json({
                    "post_type": "message",
                    "message_type": "private",
                    "sub_type": "friend",
                    "self_id": 9000,
                    "user_id": 1002,
                    "message_id": 1010,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "test-recalled"}}],
                })
                time.sleep(0.15)
                ws.send_json({
                    "post_type": "notice",
                    "notice_type": "friend_recall",
                    "self_id": 9000,
                    "user_id": 1002,
                    "message_id": 1010,
                    "time": int(time.time()),
                })
                ws.expect_no_frame(1.1)
                assert len(deliberate_records()) == before_delib, "recalled unpresented msg must invoke 0 model calls"
                db = sqlite3.connect(data_dir / "silian.db")
                row = db.execute("select disposition, wake_at from inbox where client_key='1010'").fetchone()
                assert row == ("recalled", None), f"expected ('recalled', None), got {row}"
                db.close()

                # --- CB-03: Group addressing (DirectToOther silent, ReplyToSelf responds) ---
                before_delib = len(deliberate_records())
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1001,
                    "message_id": 2001,
                    "time": int(time.time()),
                    "message": [
                        {"type": "at", "data": {"qq": "1002"}},
                        {"type": "text", "data": {"text": "五点去朋友家玩吗？"}},
                    ],
                })
                time.sleep(0.1)
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1002,
                    "message_id": 2002,
                    "time": int(time.time()),
                    "message": [
                        {"type": "reply", "data": {"id": "2001"}},
                        {"type": "text", "data": {"text": "你刚说五点去朋友家玩，我顺路"}},
                    ],
                })
                ws.expect_no_frame(0.9)
                assert len(deliberate_records()) == before_delib, "DirectToOther must trigger 0 model calls"

                # --- CB-04A: Group pure @self + follow-up text merged in 1 turn ---
                before_delib = len(deliberate_records())
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1001,
                    "message_id": 2003,
                    "time": int(time.time()),
                    "message": [{"type": "at", "data": {"qq": "9000"}}],
                })
                time.sleep(0.2)
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1001,
                    "message_id": 2004,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "明天几点？"}}],
                })
                out_g1 = ws.recv_json(timeout=3.0)
                assert out_g1["action"] == "send_group_msg", out_g1
                ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 7001}, "echo": out_g1["echo"]})
                delibs = deliberate_records()[before_delib:]
                assert len(delibs) == 1, f"expected 1 merged group deliberate call, got {len(delibs)}"
                assert delibs[0]["task_data"]["presented"] == ["明天几点？"], delibs[0]["task_data"]

                # --- CB-04B: OpenFloor steering cancel (send open question, then @other within window -> 0 replies) ---
                before_delib = len(deliberate_records())
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1002,
                    "message_id": 20045,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "有人知道路线怎么走吗？"}}],
                })
                time.sleep(0.15)
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1002,
                    "message_id": 20046,
                    "time": int(time.time()),
                    "message": [
                        {"type": "at", "data": {"qq": "1003"}},
                        {"type": "text", "data": {"text": "你记得吗"}},
                    ],
                })
                ws.expect_no_frame(0.9)
                assert len(deliberate_records()) == before_delib, "steering cancel must suppress OpenFloor candidate"

                # --- CB-05A: OpenFloor natural_join passes deliberate with trigger_kind + group_thread_context ---
                before_delib = len(deliberate_records())
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1003,
                    "message_id": 20048,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "请问明天下雨吗？"}}],
                })
                out_nj = ws.recv_json(timeout=3.0)
                assert out_nj["action"] == "send_group_msg", out_nj
                ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 7002}, "echo": out_nj["echo"]})
                nj_delibs = deliberate_records()[before_delib:]
                assert len(nj_delibs) == 1
                assert nj_delibs[0]["task_data"].get("trigger_kind") == "natural_join", nj_delibs[0]["task_data"]
                assert nj_delibs[0]["task_data"].get("group_thread_context"), nj_delibs[0]["task_data"]
                sys_prompt = nj_delibs[0]["body"]["messages"][0]["content"]
                assert "natural_join" in sys_prompt and "silent" in sys_prompt, sys_prompt

                # Reply directly to Silian's own msg 7001 (NO @self) -> ReplyToSelf responds!
                time.sleep(0.1)
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1001,
                    "message_id": 2005,
                    "time": int(time.time()),
                    "message": [
                        {"type": "reply", "data": {"id": "7001"}},
                        {"type": "text", "data": {"text": "收到，谢谢"}},
                    ],
                })
                out_g2 = ws.recv_json(timeout=3.0)
                assert out_g2["action"] == "send_group_msg", out_g2
                ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 70025}, "echo": out_g2["echo"]})

                # --- CB-05B: Density limit (>= 2 group replies in 5m -> OpenFloor blocked; @self bypasses) ---
                before_delib = len(deliberate_records())
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1003,
                    "message_id": 2006,
                    "time": int(time.time()),
                    "message": [{"type": "text", "data": {"text": "有人知道这附近哪有好吃的吗？"}}],
                })
                ws.expect_no_frame(0.9)
                assert len(deliberate_records()) == before_delib, "density cap must block 3rd open-floor topic"

                # Explicit @self bypasses density limit!
                ws.send_json({
                    "post_type": "message",
                    "message_type": "group",
                    "sub_type": "normal",
                    "self_id": 9000,
                    "group_id": 2001,
                    "user_id": 1003,
                    "message_id": 2007,
                    "time": int(time.time()),
                    "message": [
                        {"type": "at", "data": {"qq": "9000"}},
                        {"type": "text", "data": {"text": "直接叫你一下"}},
                    ],
                })
                out_g3 = ws.recv_json(timeout=3.0)
                assert out_g3["action"] == "send_group_msg", out_g3
                ws.send_json({"status": "ok", "retcode": 0, "data": {"message_id": 7003}, "echo": out_g3["echo"]})

                # --- CB-07: Graceful SIGTERM shutdown in < 2s with exit code 0 & connection_gaps ---
                t_sig = time.time()
                proc.send_signal(signal.SIGTERM)
                ret = proc.wait(timeout=2.0)
                elapsed = time.time() - t_sig
                assert ret == 0, f"expected exit code 0 on SIGTERM, got {ret} stderr={proc.stderr.read()}"
                assert elapsed < 2.0, f"shutdown took too long: {elapsed:.2f}s"

                db = sqlite3.connect(data_dir / "silian.db")
                route_state = db.execute(
                    "select state from channel_routes where instance='qq-cb' and self_id='9000'"
                ).fetchone()
                assert route_state == ("disconnected",), f"expected disconnected, got {route_state}"
                gap = db.execute(
                    "select kind, detail from connection_gaps where route_instance='qq-cb' and self_id='9000' order by id desc limit 1"
                ).fetchone()
                assert gap == ("disconnect", "server_shutdown"), f"expected server_shutdown gap, got {gap}"
                db.close()
                print(f"CB-01..CB-07 E2E PASS (SIGTERM shutdown in {elapsed*1000:.0f}ms)")
            finally:
                if ws is not None:
                    ws.close()
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5)
        finally:
            cluster.close()


if __name__ == "__main__":
    main()

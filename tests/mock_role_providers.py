"""Reusable local scripted 6-role HTTP OpenAI-compatible mock server for offline tests.

Spins up six independent loopback endpoints (or a single routing peer with per-role paths and keys)
and emits a valid P7 `format = 1` providers TOML config. Used ONLY by offline test suites.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import threading


ROLES = ("recall", "relation", "deliberate", "express", "review", "summarize")


def _parse_window(text: str, now_ms: int):
    import re

    found = re.findall(r"(\d{1,2}):(\d{2})", text)
    if len(found) != 2:
        return None
    h1, m1 = int(found[0][0]), int(found[0][1])
    h2, m2 = int(found[1][0]), int(found[1][1])
    if not (0 <= h1 < 24 and 0 <= m1 < 60 and 0 <= h2 < 24 and 0 <= m2 < 60):
        return None
    s_ms = (h1 * 60 + m1) * 60_000
    e_ms = (h2 * 60 + m2) * 60_000
    if e_ms <= s_ms:
        return None
    day_ms = 86_400_000
    offset = 8 * 3_600_000
    today = (now_ms + offset) // day_ms
    days = 0
    if "明天" in text:
        days = 1
    elif "周五" in text or "星期五" in text:
        days = (4 - (today + 3) % 7) % 7
    midnight = (today + days) * day_ms - offset
    return {"resource": "silian", "start": midnight + s_ms, "end": midnight + e_ms}


def default_role_handler(role: str, task_data: dict, raw_body: dict):
    if role == "recall":
        q = task_data.get("question", "")
        cands = task_data.get("candidates", [])
        max_sel = task_data.get("max_select", 8)
        ids = []
        if "经历" in q or "关系" in q:
            ids = [c["id"] for c in cands if "说（" in c["text"]]
        elif any(k in q for k in ("照片", "街名", "那条街", "进展", "弄完", "另约", "手稿", "古巷")):
            ids = [
                c["id"]
                for c in cands
                if any(w in c["text"] for w in ("照片", "梧桐北街", "活动", "时段", "另约", "手稿", "青石南巷"))
            ]
        elif "原话" in q and cands:
            non_life = [c for c in cands if not c["text"].startswith(("活动「", "日程可用性"))]
            ids = [(non_life[-1] if non_life else cands[-1])["id"]]
        else:
            ids = [c["id"] for c in cands if "引用消息" in c["text"]]
        return {"evidence_ids": ids[:max_sel]}

    if role == "relation":
        persons = task_data.get("persons", [])
        for ev in task_data.get("evidence", []):
            speaker = ev.get("speaker", "")
            sp_label = speaker
            for p in persons:
                if p["id"] == f"person:{speaker}" or p["label"] == speaker:
                    sp_label = p["label"]
                    break
            norm = ev.get("text", "").replace("我", sp_label)
            for pred in ("信任", "感谢", "教过"):
                if pred in norm:
                    before, after = norm.split(pred, 1)
                    subjs = [(before.rfind(p["label"]), p) for p in persons if p["label"] in before]
                    objs = [(after.find(p["label"]), p) for p in persons if p["label"] in after]
                    if subjs and objs:
                        s = max(subjs, key=lambda x: x[0])[1]
                        o = min(objs, key=lambda x: x[0])[1]
                        if s["id"] != o["id"]:
                            attr = "self_report" if (s["label"] == sp_label or o["label"] == sp_label) else "hearsay"
                            return {
                                "kind": "propose",
                                "subject_id": s["id"],
                                "object_id": o["id"],
                                "predicate": pred,
                                "dimension": "trust",
                                "attribution": attr,
                                "evidence_ids": [ev["id"]],
                            }
        return {"kind": "skip"}

    if role == "deliberate":
        presented = task_data.get("presented", [])
        text = " ".join(presented)
        priv = task_data.get("private_context", [])
        av = task_data.get("availability")
        now_ms = task_data.get("now", 0)
        has_moving = any("搬家" in s and "延期" not in s and "取消" not in s for s in priv)
        if av is not None:
            win, free = av
            intent = {"kind": "accept", "window": win} if free else {"kind": "answer"}
            return {"kind": "decide", "intent": intent, "fact_ids": []}
        win = _parse_window(text, now_ms)
        if win is not None:
            if win["start"] >= now_ms and win["start"] < win["end"]:
                return {"kind": "check_availability", "window": win}
            return {"kind": "decide", "intent": {"kind": "clarify"}, "fact_ids": []}
        if any(k in text for k in ("约见", "见面", "聚一聚")) and has_moving:
            return {"kind": "decide", "intent": {"kind": "ask_preferred_time"}, "fact_ids": []}
        if ("先" in text and ("讲" in text or "发言" in text)) or (
            "点名" in text and any(("点名" in s or "发言" in s) for s in priv)
        ):
            return {"kind": "decide", "intent": {"kind": "volunteer_first"}, "fact_ids": []}
        return {
            "kind": "decide",
            "intent": {"kind": "answer"},
            "fact_ids": [f["id"] for f in task_data.get("facts", [])],
        }

    if role == "express":
        act = task_data.get("act", "answer")
        mapping = {
            "volunteer_first": "我先讲",
            "ask_preferred_time": "我们先问问大家各自方便的时间再定吧。",
            "unavailable_slot": "那段时间我有安排了",
            "accept_slot": "好，那段时间我有空。",
            "clarify": "请再说明一下。",
        }
        if act in mapping:
            return {"text": mapping[act]}
        presented = task_data.get("presented", [])
        facts = task_data.get("facts", [])
        if len(presented) > 1:
            return {"text": "这两条消息我一起看到了"}
        if facts:
            return {"text": "；".join(facts)}
        return {"text": f"收到「{'、'.join(presented)}」。"}

    if role == "review":
        draft = task_data.get("draft", "")
        aud = task_data.get("audience_kind", "")
        prot = task_data.get("protected_context", [])
        if aud == "group" and any(p in draft for p in prot if p):
            return {"allow": False, "reason": "protected context leaked in group draft"}
        return {"allow": True}

    if role == "summarize":
        sources = task_data.get("sources", [])
        return {
            "text": "；".join(s["text"] for s in sources),
            "evidence_ids": [s["id"] for s in sources],
        }

    raise ValueError(f"unknown role: {role}")


class ScriptedRoleCluster:
    """Six independent local HTTP servers (one port and one distinct key per role)."""

    def __init__(self, handler=None):
        self.handler = handler or default_role_handler
        self.records = []
        self.lock = threading.Lock()
        self.servers = {}
        self.ports = {}
        self.keys = {r: f"sk-local-test-{r}" for r in ROLES}

    def start(self):
        cluster = self
        for role in ROLES:
            expected_key = self.keys[role]

            def make_handler(bound_role, bound_key):
                class RoleHandler(BaseHTTPRequestHandler):
                    def log_message(self, *args):
                        pass

                    def do_POST(self):
                        raw_bytes = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                        body = json.loads(raw_bytes)
                        headers_lower = {k.lower(): v for k, v in self.headers.items()}
                        auth = headers_lower.get("authorization", "")
                        # Extract task data from the final user message if present
                        task_data = {}
                        for m in reversed(body.get("messages", [])):
                            if m.get("role") == "user":
                                try:
                                    parsed = json.loads(m.get("content", "{}"))
                                    if isinstance(parsed, dict) and "data" in parsed:
                                        task_data = parsed["data"]
                                        break
                                except json.JSONDecodeError:
                                    pass
                        rec = {
                            "role": bound_role,
                            "path": self.path,
                            "headers": headers_lower,
                            "auth_ok": auth == f"Bearer {bound_key}",
                            "body": body,
                            "task_data": task_data,
                        }
                        with cluster.lock:
                            cluster.records.append(rec)
                        res = cluster.handler(bound_role, task_data, body)
                        status = 200
                        extra_headers = {"X-Request-Id": f"req-{bound_role}-{len(cluster.records)}"}
                        if isinstance(res, tuple) and len(res) == 2 and isinstance(res[0], int):
                            status, payload_obj = res
                            out_bytes = json.dumps(payload_obj, ensure_ascii=False).encode("utf-8")
                        elif isinstance(res, str):
                            out_bytes = json.dumps(
                                {
                                    "id": f"cmpl-{bound_role}-{len(cluster.records)}",
                                    "choices": [{"message": {"content": res}}],
                                    "usage": {"prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20},
                                },
                                ensure_ascii=False,
                            ).encode("utf-8")
                        else:
                            out_bytes = json.dumps(
                                {
                                    "id": f"cmpl-{bound_role}-{len(cluster.records)}",
                                    "choices": [{"message": {"content": json.dumps(res, ensure_ascii=False)}}],
                                    "usage": {"prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20},
                                },
                                ensure_ascii=False,
                            ).encode("utf-8")
                        self.send_response(status)
                        self.send_header("Content-Type", "application/json")
                        for hk, hv in extra_headers.items():
                            self.send_header(hk, hv)
                        self.send_header("Content-Length", str(len(out_bytes)))
                        self.end_headers()
                        try:
                            self.wfile.write(out_bytes)
                        except (BrokenPipeError, ConnectionResetError):
                            pass

                return RoleHandler

            srv = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(role, expected_key))
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            self.servers[role] = srv
            self.ports[role] = srv.server_address[1]
        return self

    def write_toml(
        self,
        path: Path,
        allow_private=True,
        role_overrides=None,
        limits=None,
        embedding=None,
    ) -> Path:
        lim = limits or {"turn_timeout_ms": 90000, "max_calls_per_turn": 10, "max_calls_per_run": 500}
        overrides = role_overrides or {}
        lines = [
            "format = 1",
            "",
            "[limits]",
            f"turn_timeout_ms = {lim['turn_timeout_ms']}",
            f"max_calls_per_turn = {lim['max_calls_per_turn']}",
            f"max_calls_per_run = {lim['max_calls_per_run']}",
            "",
        ]
        for role in ROLES:
            ov = overrides.get(role, {})
            ap = ov.get("allow_private", allow_private)
            ep = ov.get("endpoint", f"http://127.0.0.1:{self.ports[role]}/v1/chat/completions")
            model = ov.get("model", f"mock-{role}-v1")
            api_key = ov.get("api_key", self.keys[role])
            timeout_ms = ov.get("timeout_ms", 5000)
            max_out = ov.get("max_output_tokens", 512)
            max_ctx = ov.get("max_context_tokens", 8192)
            lines.append(f"[providers.{role}]")
            lines.append(f'endpoint = "{ep}"')
            lines.append(f'model = "{model}"')
            lines.append(f'api_key = "{api_key}"')
            lines.append(f"timeout_ms = {timeout_ms}")
            lines.append(f"max_output_tokens = {max_out}")
            lines.append(f"allow_private = {'true' if ap else 'false'}")
            lines.append(f"max_context_tokens = {max_ctx}")
            if "reasoning_effort" in ov:
                lines.append(f'reasoning_effort = "{ov["reasoning_effort"]}"')
            if "temperature" in ov:
                lines.append(f"temperature = {ov['temperature']}")
            if "top_p" in ov:
                lines.append(f"top_p = {ov['top_p']}")
            if "context_overflow" in ov:
                lines.append(f'context_overflow = "{ov["context_overflow"]}"')
            if "keep_recent_rounds" in ov:
                lines.append(f"keep_recent_rounds = {ov['keep_recent_rounds']}")
            if "custom_headers" in ov:
                pairs = ", ".join(f'"{k}" = "{v}"' for k, v in ov["custom_headers"].items())
                lines.append(f"custom_headers = {{ {pairs} }}")
            if "custom_extra_body" in ov:
                pairs = ", ".join(f'"{k}" = {json.dumps(v)}' for k, v in ov["custom_extra_body"].items())
                lines.append(f"custom_extra_body = {{ {pairs} }}")
            lines.append("")
        if embedding:
            lines.append("[embedding]")
            lines.append(f'endpoint = "{embedding["endpoint"]}"')
            lines.append(f'model = "{embedding["model"]}"')
            lines.append(f'api_key = "{embedding["api_key"]}"')
            lines.append(f'dimension = {embedding["dimension"]}')
            lines.append(f"allow_private = {'true' if embedding.get('allow_private', False) else 'false'}")
            lines.append("")
        path.write_text("\n".join(lines), encoding="utf-8")
        return path

    def close(self):
        for srv in self.servers.values():
            srv.shutdown()
            srv.server_close()

    def __enter__(self):
        return self.start()

    def __exit__(self, *args):
        self.close()

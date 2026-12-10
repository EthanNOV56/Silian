"""End-to-end HTTP verification for P3-06 (real role payloads), P3-07 (text vs HTTP /v1/embeddings
comparison report, egress denial, outage & dimension mismatch degradation, hard commitments),
and P3-09 (CLI seal tail file -> delete live dir -> restore -> reindex -> double reopen)."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
from p2_receipt_migration import chat, request
from mock_role_providers import ScriptedRoleCluster, default_role_handler

EXE = str(Path(sys.argv[1]).resolve())


def cli(directory, *args, ok=True):
    res = subprocess.run(
        [EXE, "memory", *map(str, args)],
        env={**os.environ, "SILIAN_DATA_DIR": str(directory)},
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert (res.returncode == 0) == ok, (args, res.stdout, res.stderr)
    return res.stdout.strip()


def issue(actor):
    with request("/api/dev/sessions", data={"identity": actor}) as r:
        return json.load(r)["token"]


class Window:
    def __init__(self, token, room, cursor=0):
        self.token, self.path, self.seq = token, "/api/conversations/" + room, cursor

    def say(self, text, key=None):
        cid = key or f"m-{self.seq}"
        with request(self.path + "/messages", self.token, {"client_message_id": cid, "text": text}) as r:
            assert r.status == 202
        with request(self.path + f"/events?after={self.seq}", self.token) as stream:
            user = json.loads(stream.readline())
            reply = json.loads(stream.readline())
            assert reply["seq"] == self.seq + 2
            self.seq = reply["seq"]
            return user["message_id"], reply["text"]


# ---- P3-06: Scripted OpenAI-compatible chat peer inspecting exact role payloads ----
role_calls = []


class ChatPeer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        role = body["model"]
        payload = json.loads(body["messages"][1]["content"])
        role_calls.append((role, payload))
        if role == "delib":
            text = " ".join(payload["presented"])
            facts = list(range(len(payload["public_facts"]))) if ("经历" in text or "关系" in text) else []
            out = {"kind": "decide", "intent": {"kind": "answer"}, "facts": facts}
        elif role == "expr":
            if "sources" in payload:
                out = {"text": "摘要：" + " / ".join(payload["sources"])}
            elif payload.get("facts"):
                out = {"text": "；".join(payload["facts"])}
            else:
                out = {"text": "我不清楚这件事。"}
        else:
            out = {"verdict": "pass"}
        reply = json.dumps({"choices": [{"message": {"content": json.dumps(out, ensure_ascii=False)}}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)


# ---- P3-07: OpenAI-compatible HTTP /v1/embeddings peer (64-d concept vectors) ----
DIM = 64
CONCEPTS = {
    0: ["热饮", "手冲", "耶加雪菲", "咖啡", "冲泡"],
    1: ["搭桥", "桥梁", "木桥", "工程", "搭建"],
    2: ["雨伞", "下雨", "带伞", "暴雨", "晴雨"],
    3: ["音乐", "钢琴", "弹琴", "旋律", "练琴"],
}
embed_requests = []
embed_override_dim = None


def encode_concept(text, dim=DIM):
    vec = [0.0] * dim
    for idx, words in CONCEPTS.items():
        score = sum(1.0 for w in words if w in text)
        if score > 0:
            vec[idx] = score
    norm = math.sqrt(sum(x * x for x in vec))
    if norm > 0:
        vec = [x / norm for x in vec]
    else:
        vec[dim - 1] = 1.0
    return vec


class EmbedPeer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        texts = body["input"]
        embed_requests.append((body["model"], list(texts)))
        dim = embed_override_dim or DIM
        data = [{"index": i, "embedding": encode_concept(t, dim)} for i, t in enumerate(texts)]
        reply = json.dumps({"data": data}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)


def write_providers(directory, port, allow_private=True):
    (directory / "providers.toml").write_text(
        f"""[providers.dev]
endpoint = "http://127.0.0.1:{port}/v1/chat/completions"
deliberation_model = "delib"
expression_model = "expr"
review_model = "rev"
allow_private = {"true" if allow_private else "false"}
"""
    )


def write_embeddings_toml(directory, port, model="http-semantic-64d", dim=DIM, allow_private=True):
    (directory / "embeddings.toml").write_text(
        f"""endpoint = "http://127.0.0.1:{port}/v1/embeddings"
model = "{model}"
dimension = {dim}
allow_private = {"true" if allow_private else "false"}
"""
    )


def run_p3_06_and_09():
    def handler(role, payload, raw_body):
        if role == "summarize":
            sources = payload.get("sources", [])
            return {
                "text": "摘要：" + " / ".join(s["text"] for s in sources),
                "evidence_ids": [s["id"] for s in sources],
            }
        return default_role_handler(role, payload, raw_body)

    with tempfile.TemporaryDirectory() as tmp, ScriptedRoleCluster(handler) as cluster:
        root = Path(tmp)
        live = root / "live"
        live.mkdir()
        prov = cluster.write_toml(root / "providers.toml", allow_private=True)
        with chat(EXE, live, {}, args=["--providers", str(prov)]):
            a, b = issue("a"), issue("b")
            A, G = Window(a, "dm-a"), Window(b, "g")
            ma, _ = A.say("我觉得b很信任a。甲私记-A17。")
            mg, _ = G.say("a教过我搭桥。群记-G21。")

            # Group query + private guess -> inspect every single HTTP role payload!
            before_idx = len(cluster.records)
            _, g_ans = G.say("a和b有什么经历？")
            _, g_guess = G.say("a紧张吗？")
            group_calls = cluster.records[before_idx:]
            assert len(group_calls) >= 6, group_calls
            for rec in group_calls:
                raw = json.dumps(rec["body"], ensure_ascii=False)
                assert "A17" not in raw and ma not in raw, (rec["role"], raw)
                if rec["role"] == "express":
                    assert "private_context" not in rec["task_data"]
            assert "G21" in g_ans and "A17" not in g_ans, g_ans
            assert "A17" not in g_guess, g_guess

            # Private query for A gets both mA (with attribution) and mG.
            _, a_ans = A.say("a和b有什么经历？")
            assert "A17" in a_ans and "G21" in a_ans and "a说" in a_ans, a_ans

            # Mixed-audience summary through HTTP provider triggers 0 model calls!
            before_mix = len(cluster.records)
            _, mix_ans = A.say(f"/记忆 摘要 {ma} {mg}")
            assert mix_ans == "找不到可操作的来源", mix_ans
            assert len(cluster.records) == before_mix, "mixed summary must trigger 0 model calls"

            # Same-audience summary invokes summarize + review models and expands cleanly!
            _, sum_ans = A.say(f"/记忆 摘要 {ma}")
            assert "摘要：" in sum_ans and "A17" in sum_ans, sum_ans
            _, exp_ans = A.say(f"/记忆 展开 {ma}")
            assert "seq[1..1]" in exp_ans and "A17" in exp_ans, exp_ans

            # Backup before forget (P3-09).
            bkp = root / "backup"
            bkp.mkdir()
            with sqlite3.connect(live / "silian.db") as s, sqlite3.connect(bkp / "silian.db") as d:
                s.backup(d)
            assert A.say(f"/记忆 忘记 {ma}")[1] == "已忘记。"

        # Seal tail file, DELETE live directory, and restore purely from backup + tail + seal!
        tail_file = root / "tail.json"
        seal_file = root / "seal.json"
        seal_file.write_text(cli(live, "seal", tail_file))
        for item in sorted(live.rglob("*"), reverse=True):
            if item.is_file():
                item.unlink()
            else:
                item.rmdir()
        live.rmdir()
        assert not live.exists()

        # Truncated tail must fail closed.
        bad_tail = root / "bad_tail.json"
        t_obj = json.loads(tail_file.read_text())
        t_obj["entries"].pop()
        bad_tail.write_text(json.dumps(t_obj))
        cli(root / "rejected", "restore", bkp, bad_tail, seal_file, ok=False)
        assert not (root / "rejected").exists()

        # Full tail succeeds and survives double reopen!
        restored = root / "restored"
        cli(restored, "restore", bkp, tail_file, seal_file)
        for _ in range(2):
            with chat(EXE, restored, args=["--providers", str(prov)]):
                assert A.say(f"/记忆 查看 {ma}")[1] == "找不到可操作的来源"
                assert A.say(f"/记忆 展开 {ma}")[1] == "找不到可操作的来源"
                assert "G21" in A.say(f"/记忆 查看 {mg}")[1]
    print("PASS P3-06 HTTP role payloads + P3-05 HTTP summary + P3-09 standalone sealed-tail restore")


def run_p3_07():
    global embed_override_dim
    embed_requests.clear()
    embed_override_dim = None
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), EmbedPeer) as epeer, ScriptedRoleCluster() as cluster:
        threading.Thread(target=epeer.serve_forever, daemon=True).start()
        root = Path(tmp)
        data = root / "data"
        data.mkdir()
        prov = cluster.write_toml(root / "providers.toml", allow_private=True)

        # Corpus in dm-a (3 synonym targets + 1 hard commitment) and hidden decoy in dm-b.
        queries = [
            ("喝什么热饮", "耶加雪菲"),
            ("谁会造木桥", "搭桥"),
            ("明天暴雨带什么", "雨伞"),
            ("晚饭后怎么练琴", "钢琴"),
        ]

        # 1. Seed corpus and test text-only baseline.
        with chat(EXE, data, args=["--providers", str(prov)]):
            a, b = issue("a"), issue("b")
            A, B = Window(a, "dm-a"), Window(b, "dm-b")
            A.say("甲偏爱手冲耶加雪菲，每次冲泡都很讲究。", "c1")
            A.say("丙教过工程搭建和搭桥技巧。", "c2")
            A.say("出门前记得在玄关拿晴雨两用雨伞。", "c3")
            A.say("每天晚上八点弹半小时钢琴旋律。", "c4")
            A.say("明天 19:00-20:00 一起核对桥梁图纸", "commit1")
            # Hidden exact-match decoy in B's private chat!
            B.say("喝什么热饮？谁会造木桥？明天暴雨带什么？晚饭后怎么练琴？DECOY-B99", "decoy")

            text_hits = []
            for idx, (q, expected) in enumerate(queries):
                _, ans = A.say(f"/记忆 搜索 {q}", f"tq-{idx}")
                assert "DECOY-B99" not in ans, ans
                assert "硬承诺" in ans, ans
                text_hits.append((q, expected, expected in ans))

        # 2. Configure DENIED remote embedder (allow_private = false) -> 0 private payloads sent!
        write_embeddings_toml(data, epeer.server_port, model="denied-remote-64d", dim=DIM, allow_private=False)
        embed_requests.clear()
        out_denied = cli(data, "reindex")
        assert out_denied == "indexed=0", out_denied
        with chat(EXE, data, args=["--providers", str(prov)]):
            _, ans = A.say("/记忆 搜索 喝什么热饮", "denied-q")
            assert "DECOY-B99" not in ans and "硬承诺" in ans
        assert len(embed_requests) == 0, f"denied endpoint received private texts: {embed_requests}"

        # 3. Configure APPROVED HTTP embedder (allow_private = true), reindex, and compare hit rates!
        write_embeddings_toml(data, epeer.server_port, model="http-semantic-64d", dim=DIM, allow_private=True)
        embed_requests.clear()
        out_idx = cli(data, "reindex")
        assert int(out_idx.split("=")[1]) >= 4, out_idx
        emb_hits = []
        with chat(EXE, data, args=["--providers", str(prov)]):
            for idx, (q, expected) in enumerate(queries):
                _, ans = A.say(f"/记忆 搜索 {q}", f"eq-{idx}")
                assert "DECOY-B99" not in ans, ans
                assert "硬承诺" in ans, ans
                parts = ans.split("；")
                rank = next((i + 1 for i, p in enumerate(parts) if expected in p), None)
                emb_hits.append((q, expected, rank))
        assert all(rank is not None for _, _, rank in emb_hits), emb_hits

        # 4. Dimension mismatch (server returns 32d while config expects 64d) -> graceful fallback!
        embed_override_dim = 32
        with chat(EXE, data, args=["--providers", str(prov)]):
            _, ans_dim = A.say("/记忆 搜索 耶加雪菲", "dim-q")
            assert "硬承诺" in ans_dim and "耶加雪菲" in ans_dim and "DECOY-B99" not in ans_dim, ans_dim

        # 5. Outage (shutdown and close embedding server) -> graceful fallback to text + hard commitments!
        epeer.shutdown()
        epeer.server_close()
        with chat(EXE, data, args=["--providers", str(prov)]):
            _, ans_down = A.say("/记忆 搜索 耶加雪菲", "down-q")
            assert "硬承诺" in ans_down and "耶加雪菲" in ans_down and "DECOY-B99" not in ans_down, ans_down

        report = {
            "model": "http-semantic-64d",
            "dimension": DIM,
            "k": 5,
            "text_only_hit_rate": sum(1 for _, _, ok in text_hits if ok) / len(queries),
            "text_plus_embed_hit_rate": sum(1 for _, _, r in emb_hits if r is not None) / len(queries),
            "per_query": [
                {"query": q, "expected": exp, "text_hit": t_ok, "embed_rank": e_rank}
                for (q, exp, t_ok), (_, _, e_rank) in zip(text_hits, emb_hits)
            ],
            "cross_domain_hits": 0,
            "denied_egress_calls": 0,
            "false_refusals": 0,
        }
        print("P3-07 REPORT:", json.dumps(report, ensure_ascii=False))


if __name__ == "__main__":
    run_p3_06_and_09()
    run_p3_07()

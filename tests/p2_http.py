"""Run against the built chat binary and an isolated 6-role recording HTTP peer cluster."""
import contextlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

from mock_role_providers import ScriptedRoleCluster, default_role_handler

binary = sys.argv[1]
base = "http://127.0.0.1:8173"
arrived = threading.Event()
release = threading.Event()
review_blocked = threading.Event()
resume_review = threading.Event()
start = int(time.time() * 1000) + 3600000
window = dict(resource="silian", start=start, end=start + 3600000)


def handler(role, data, raw_body):
    if role == "deliberate":
        if not arrived.is_set():
            arrived.set()
            assert release.wait(6)
        first_msg = data["presented"][0]
        if "预约" in first_msg:
            av = data["availability"]
            if av is None:
                return dict(kind="check_availability", window=window)
            intent = dict(kind="accept", window=window) if av[1] else dict(kind="answer")
            return dict(kind="decide", intent=intent, fact_ids=[])
        if "开放问题" in first_msg:
            return dict(kind="decide", intent=dict(kind="answer"), fact_ids=[])
        if "工具" in first_msg:
            return dict(kind="external_search", query="forbidden")
        return dict(kind="decide", intent=dict(kind="volunteer_first"), fact_ids=[])
    if role == "express":
        first_msg = data["presented"][0]
        if "中断" in first_msg:
            return dict(text="挂起的审核")
        if "开放问题" in first_msg:
            return dict(text="我想去湖边看看候鸟。")
        if data["act"] == "accept_slot":
            return dict(text="好，那段时间我有空。")
        if data["act"] == "unavailable_slot":
            return dict(text="那段时间我有安排了")
        if data["audience_kind"] == "group":
            return dict(text="我先讲")
        return dict(text=data["act"])
    if role == "review":
        if data["draft"] == "挂起的审核" and not resume_review.is_set():
            review_blocked.set()
            resume_review.wait(6)
        return dict(allow=True)
    return default_role_handler(role, data, raw_body)


def request(path, token=None, data=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    return urllib.request.urlopen(
        urllib.request.Request(
            base + path,
            headers=headers,
            data=json.dumps(data).encode() if data is not None else None,
        ),
        timeout=5,
    )


def post(path, token, data, status):
    with request(path, token, data) as response:
        assert response.status == status
        return json.load(response)


@contextlib.contextmanager
def chat(directory, providers_toml):
    process = subprocess.Popen(
        [binary, "chat", "--providers", str(providers_toml)],
        env={**os.environ, "SILIAN_DATA_DIR": str(directory)},
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        line = process.stdout.readline()
        assert base in line, (line, process.stderr.read())
        yield process
    finally:
        process.terminate()
        process.communicate(timeout=5)


def submit(actor, room, key, text):
    return post("/api/conversations/" + room + "/messages", actor, dict(client_message_id=key, text=text), 202)


def event(token, room, after):
    with request(f"/api/conversations/{room}/events?after={after}", token) as response:
        assert response.headers.get_content_type() == "application/x-ndjson"
        return json.loads(response.readline())


with tempfile.TemporaryDirectory() as directory, ScriptedRoleCluster(handler) as cluster:
    root = Path(directory)
    (root / "memory-internal-grants.json").write_text(json.dumps({"g": ["dm-a"]}))
    cfg_allow = cluster.write_toml(root / "allow.toml", allow_private=True)
    cfg_deny = cluster.write_toml(root / "deny.toml", allow_private=False)

    with chat(root, cfg_allow):
        a, b = [post("/api/dev/sessions", None, dict(identity=x), 201)["token"] for x in "ab"]
        for path, status in [("/api/conversations/dm-a/events", 404), ("/api/conversations/g/events?after=-1", 400)]:
            try:
                request(path, b)
                raise AssertionError("unexpected access")
            except urllib.error.HTTPError as error:
                assert error.code == status
        first = submit(a, "dm-a", "a", "预约 私密标记A17 怕被点名")
        assert arrived.wait(3)
        submit(b, "dm-b", "b", "预约")
        assert first == submit(a, "dm-a", "a", "预约 私密标记A17 怕被点名")
        release.set()
        reply = event(a, "dm-a", 1)
        assert reply["seq"] == 2 and reply["action_id"]
        assert event(b, "dm-b", 1)["text"] == "那段时间我有安排了"
        b_recs = [r for r in cluster.records if r["task_data"].get("presented") == ["预约"]]
        assert "A17" not in json.dumps(b_recs, ensure_ascii=False)

        submit(b, "g", "g", "我猜是有人怕被点名？")
        assert event(b, "g", 1)["text"] == "我先讲"
        delib_last = [r for r in cluster.records if r["role"] == "deliberate"][-1]
        expr_last = [r for r in cluster.records if r["role"] == "express"][-1]
        assert "A17" in json.dumps(delib_last["task_data"], ensure_ascii=False)
        assert "A17" not in json.dumps(expr_last["task_data"], ensure_ascii=False)

        submit(a, "dm-a", "open", "开放问题，你想去哪里？")
        assert event(a, "dm-a", 3)["text"] == "我想去湖边看看候鸟。"

        submit(a, "dm-a", "bad", "工具")
        with sqlite3.connect(root / "silian.db") as db:
            for _ in range(100):
                if db.execute("select disposition from inbox where client_key='bad'").fetchone() == ("silent",):
                    break
                time.sleep(0.025)
            else:
                raise AssertionError("unknown tool did not terminate silently")
            assert db.execute("select count(*) from reservations").fetchone() == (1,)

    count = len(cluster.records)
    with chat(root, cfg_allow):
        assert event(a, "dm-a", 1) == reply and len(cluster.records) == count

    with chat(root, cfg_deny):
        submit(a, "dm-a", "denied", "私密请求")
        submit(b, "g", "public", "开放问题")
        assert event(b, "g", 3)["text"] == "我想去湖边看看候鸟。"
        assert "A17" not in json.dumps(cluster.records[count:], ensure_ascii=False)

    # Legacy --provider rejected cleanly with P7 migration hint
    result = subprocess.run(
        [binary, "chat", "--provider", "unknown"],
        env={**os.environ, "SILIAN_DATA_DIR": str(root)},
        capture_output=True,
        timeout=5,
    )
    assert result.returncode != 0

    with chat(root, cfg_allow) as process:
        submit(a, "dm-a", "interrupt", "中断")
        assert review_blocked.wait(4)
        process.kill()
        process.wait(4)
    with sqlite3.connect(root / "silian.db") as db:
        turn = db.execute("select id from turns where state='open'").fetchone()[0]
        assert (
            db.execute(
                "select count(*) from events join inbox using(input_id) where client_key='interrupt' and kind='assistant_message'"
            ).fetchone()
            == (0,)
        )
    resume_review.set()
    with chat(root, cfg_allow):
        assert event(a, "dm-a", 7)["text"] == "挂起的审核"
        with sqlite3.connect(root / "silian.db") as db:
            assert db.execute("select state,attempt from turns where id=?", (turn,)).fetchone() == ("replied", 2)

print("PASS: P2 HTTP regression over 6 independent P7 role endpoints")

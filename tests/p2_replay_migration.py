"""Migrate a snapshot produced entirely through the independent v1 chat HTTP endpoint."""
import json
from pathlib import Path
import sqlite3
import sys
import tempfile
from urllib.error import HTTPError

from mock_role_providers import ScriptedRoleCluster
from p2_receipt_migration import chat, request


def issue(actor):
    with request("/api/dev/sessions", data={"identity":actor}) as response:
        return json.load(response)["token"]


def send(token, key):
    with request("/api/conversations/dm-a/messages", token,
                 {"client_message_id":key, "text":"合成输入 " + key}) as response:
        assert response.status == 202
        return json.load(response)["input_id"]


def event(token, after):
    with request(f"/api/conversations/dm-a/events?after={after}", token) as response:
        return json.loads(response.readline())


def verify_private(token):
    try:
        event(token, 0)
    except HTTPError as error:
        assert error.code == 404
    else:
        raise AssertionError("another identity read the private conversation")


def main(old, new):
    with tempfile.TemporaryDirectory() as tmp:
        source = Path(tmp, "source")
        copy = Path(tmp, "copy")
        copy.mkdir()
        with chat(old, source):
            a, b = issue("a"), issue("b")
            answered = send(a, "first")
            first, reply = event(a, 0), event(a, 1)
            assert first["input_id"] == reply["input_id"] == answered
            assert reply["seq"] == 2 and reply["text"] == "收到「合成输入 first」（此前已回复 0 次）。"
        # Start a fresh decision interval so the snapshot precedes the next wakeup.
        with chat(old, source, {"SILIAN_REPLAY_INTERVAL_MS":"60000"}):
            verify_private(b)
            assert event(a, 1) == reply
            pending = send(a, "second")
            with sqlite3.connect(source/"silian.db") as src, sqlite3.connect(copy/"silian.db") as dst:
                assert src.execute("pragma user_version").fetchone() == (1,)
                assert src.execute("select disposition,known_at from inbox where input_id=?", (pending,)).fetchone() == ("pending", None)
                turn = src.execute("select id from replay_turns where input=? and reply=?", (answered,reply["message_id"])).fetchone()[0]
                original_events = src.execute("select * from events order by seq").fetchall()
                original_readers = src.execute("select * from event_readers order by message_id,actor").fetchall()
                assert len(original_events) == len(original_readers) == 3
                assert src.execute("select action from local_outbox").fetchone() == (reply["action_id"],)
                src.backup(dst)

        last = None
        with ScriptedRoleCluster() as cluster:
            prov = cluster.write_toml(Path(tmp, "providers.toml"), allow_private=True)
            for _ in range(2):
                with chat(new, copy, args=("--providers", str(prov))):
                    assert event(a, 0) == first and event(a, 1) == reply
                    verify_private(b)
                    assert send(a, "first") == answered and send(a, "second") == pending
                    completed = event(a, 3)
                    assert (completed["seq"],completed["input_id"]) == (4,pending)
                    assert last is None or completed == last
                    last = completed
                    with sqlite3.connect(copy/"silian.db") as db:
                        assert db.execute("pragma user_version").fetchone() == (7,)
                        assert db.execute("select * from events where seq<=3 order by seq").fetchall() == original_events
                        assert db.execute("select r.* from event_readers r join events using(message_id) where seq<=3 order by message_id,actor").fetchall() == original_readers
                        assert db.execute("select id,reply from turns where input=?", (answered,)).fetchone() == (turn,reply["message_id"])
                        assert db.execute("select state,number from delivery where action=?", (reply["action_id"],)).fetchone() == ("local",0)
                        assert db.execute("select count(*) from calls where turn=?", (turn,)).fetchone() == (0,)
                        assert db.execute("select count(*) from calls").fetchone()[0] >= 3
                        assert db.execute("select count(*) from events where kind='assistant_message' and input_id=?", (pending,)).fetchone() == (1,)
        print(f"PASS v1 replay turn={turn} original={reply['message_id']} action={reply['action_id']} "
              f"pending={pending} resumed={last['message_id']} cursors=1,3 old_calls=0 old_sends=0")


if __name__=="__main__":
    main(*sys.argv[1:])

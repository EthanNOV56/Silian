"""Exercise two independent chat executables against a copy of a real receipt-only v1 database."""
import contextlib
import json
import os
from pathlib import Path
import select
import sqlite3
import subprocess
import sys
import tempfile
import urllib.request

from mock_role_providers import ScriptedRoleCluster


@contextlib.contextmanager
def chat(exe, directory, extra_env=None, args=()):
    with subprocess.Popen([exe, "chat", *args], env={**os.environ, **(extra_env or {}), "SILIAN_DATA_DIR": str(directory)},
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc:
        try:
            assert select.select([proc.stdout], [], [], 5)[0], f"startup timeout: {proc.stderr.read()}"
            assert "127.0.0.1:8173" in proc.stdout.readline(), f"chat startup failed: {proc.stderr.read()}"
            yield
        finally:
            proc.terminate()
            proc.wait(timeout=5)


def request(path, token=None, data=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    return urllib.request.urlopen(urllib.request.Request("http://127.0.0.1:8173" + path,
        headers=headers, data=None if data is None else json.dumps(data).encode()), timeout=5)


def immutable(db):
    return [
        db.execute(sql).fetchall() for sql in (
            "select digest,actor,revoked from credentials order by actor",
            "select input_id,instance,actor,conversation,client_key,received_at,payload from inbox",
            "select * from events where kind='user_message'",
            "select r.* from event_readers r join events using(message_id) where kind='user_message'",
        )
    ]


def main(old, new):
    with tempfile.TemporaryDirectory() as tmp:
        original = Path(tmp, "original")
        copy = Path(tmp, "copy")
        copy.mkdir()
        path = "/api/conversations/dm-a"
        message = {"client_message_id": "legacy-k", "text": "合成迁移用例"}
        with chat(old, original):
            with request("/api/dev/sessions", data={"identity": "a"}) as r:
                token = json.load(r)["token"]
            with request(path + "/messages", token, message) as r:
                assert r.status == 202
                input_id = json.load(r)["input_id"]
        with sqlite3.connect(original / "silian.db") as src, sqlite3.connect(copy / "silian.db") as dest:
            assert src.execute("pragma user_version").fetchone() == (1,)
            assert src.execute("select disposition,known_at from inbox").fetchone() == ("pending", None)
            before = immutable(src)
            original_message, cursor = src.execute("select message_id,seq from events").fetchone()
            assert cursor == 1 and before[3] == [(original_message, "a")]
            src.backup(dest)
        committed = None
        with ScriptedRoleCluster() as cluster:
            prov = cluster.write_toml(Path(tmp, "providers.toml"), allow_private=True)
            for _ in range(2):
                with chat(new, copy, args=("--providers", str(prov))):
                    with request(path + "/messages", token, message) as r:
                        assert r.status == 202 and json.load(r)["input_id"] == input_id
                    with request(path + "/events?after=0", token) as stream:
                        user = json.loads(stream.readline())
                        assert (user["seq"], user["message_id"]) == (cursor, original_message)
                    with request(path + f"/events?after={cursor}", token) as stream:
                        reply = json.loads(stream.readline())
                        assert (reply["seq"], reply["input_id"]) == (2, input_id)
                    with sqlite3.connect(copy / "silian.db") as db:
                        assert db.execute("pragma user_version").fetchone() == (7,)
                        assert immutable(db) == before
                        assert db.execute("select disposition from inbox").fetchall() == [("replied",)]
                        assert db.execute("select count(*) from calls").fetchone()[0] >= 3
                        assert db.execute("select action,number from delivery").fetchall() == [(reply["action_id"], 0)]
                        if committed is not None:
                            assert committed == reply
                        committed = reply
        print(f"PASS 7a0abcf input={input_id} user={original_message} reader=a cursor={cursor} "
              f"reply={committed['message_id']} action={committed['action_id']} seq=2 sends=0")


if __name__ == "__main__":
    main(*sys.argv[1:])

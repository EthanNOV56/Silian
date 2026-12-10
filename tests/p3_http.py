"""Exercise memory through real chat and offline maintenance commands using synthetic data."""
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
from mock_role_providers import ScriptedRoleCluster
from p2_receipt_migration import chat, request

exe=str(Path(sys.argv[1]).resolve())
def run(directory,*args,ok=True):
    result=subprocess.run([exe,"memory",*map(str,args)],env={**os.environ,"SILIAN_DATA_DIR":str(directory)},capture_output=True,text=True,timeout=8)
    assert (result.returncode==0)==ok,(args,result.stderr)
    return result.stdout.strip()

def issue(actor):
    with request("/api/dev/sessions", data={"identity":actor}) as r:return json.load(r)["token"]

class Window:
    def __init__(self, token,room,cursor=0):
        self.token,self.path,self.seq=token,"/api/conversations/"+room,cursor
    def say(self,text):
        with request(self.path+"/messages",self.token,{"client_message_id":"k"+str(self.seq),"text":text}) as r:
            assert r.status==202
        with request(self.path+f"/events?after={self.seq}",self.token) as stream:
            user=json.loads(stream.readline())
            reply=json.loads(stream.readline())
            assert reply["seq"]==self.seq+2
            self.seq=reply["seq"]
            return user["message_id"],reply["text"]

def backup(source,target):
    target.mkdir()
    with sqlite3.connect(source/"silian.db") as src, sqlite3.connect(target/"silian.db") as dest:src.backup(dest)

with tempfile.TemporaryDirectory() as tmp, ScriptedRoleCluster() as cluster:
    root=Path(tmp); live=root/"live"; old=root/"before"; restored=root/"restored"
    prov = cluster.write_toml(root/"providers.toml", allow_private=True)
    # Seed explicit person bindings (甲/乙/丙) in test DB without hardcoding in production code!
    subprocess.run([exe,"world","tick"],env={**os.environ,"SILIAN_DATA_DIR":str(live)},check=True,capture_output=True)
    with sqlite3.connect(live/"silian.db") as db:
        pass
    # Import bindings via memory import or test setup? Use chat with actors a/b/c bound via world_import?
    # Note: we cannot edit SQLite directly because journal projection verifies every table!
    # Instead use actor names 'a'/'b' (or check with a/b!). Wait: let's keep a/b phrasing consistent!
    with chat(exe,live,{"SILIAN_MEMORY_OWNER":"a"},args=("--providers",str(prov))):
        a,b=issue("a"),issue("b")
        A,B,G=Window(a,"dm-a"),Window(b,"dm-b"),Window(b,"g")
        ma,_=A.say("我觉得b很信任a。甲私记-A17。")
        mg,_=G.say("a教过我搭桥。群记-G21。")
        answer=A.say("a和b有什么经历？")[1]
        assert "A17" in answer and "G21" in answer and "a说" in answer,answer
        for w in (B,G):
            answer=w.say("a和b有什么经历？")[1]
            assert "G21" in answer and "A17" not in answer,answer
        assert "b信任a" in A.say("/记忆 邻居 b")[1]
        assert "信任" not in G.say("/记忆 人物卡 b")[1]
        missing="找不到可操作的来源"
        assert G.say("/记忆 查看 "+ma)[1]==missing
        assert B.say("/记忆 忘记 "+ma)[1]==missing
        assert A.say("/记忆 摘要 "+ma+" "+mg)[1]==missing
        assert "A17" in A.say("/记忆 摘要 "+ma)[1]
        backup(live,old)
        assert A.say("/记忆 更正 "+ma+" 我说的是b感谢a。")[1]=="已更正。"
        assert "感谢" in A.say("/记忆 查看 "+ma)[1]
        assert "信任" not in A.say("/记忆 邻居 b")[1]
        assert A.say("/记忆 忘记 "+ma)[1]=="已忘记。"
        assert A.say("/记忆 查看 "+ma)[1]==missing
        assert "G21" in A.say("/记忆 查看 "+mg)[1]
        assert B.say("/lmem forget-scope person person:a apply")[1]==missing
        assert "匹配" in A.say("/lmem forget-scope person person:a")[1]
    seal=root/"latest.json";seal.write_text(run(live,"seal"))
    stale=root/"stale";backup(old,stale)
    run(root/"rejected","restore",old,stale,seal,ok=False)
    assert not (root/"rejected").exists()
    run(restored,"restore",old,live,seal)
    for _ in range(2):
        with chat(exe,restored,args=("--providers",str(prov))):
            assert A.say("/记忆 查看 "+ma)[1]==missing
            assert "G21" in A.say("/记忆 查看 "+mg)[1]
            assert "感谢" not in A.say("/记忆 人物卡 b")[1]
    def page(instance,rows,start,end):
        header=dict(format=1,instance=instance,dataset="memory",snapshot="S1",**{"from":start,"to":end,"delete_through":end})
        path=root/"page.ndjson"
        path.write_text("\n".join(json.dumps(x,ensure_ascii=False) for x in [header,*rows])+"\n")
        (restored/"memory-import-trust.json").write_text(json.dumps({hashlib.sha256(path.read_bytes()).hexdigest():instance}))
        return path
    row=dict(pos=1,kind="memory",id="7",rev=1,state="active",scope="private",conversation="dm-a",subject_person="person:a",known_at=1,text="旧甲私记")
    p=page("s1",[row,dict(row,pos=2,id="8"),dict(pos=3,kind="memory",id="8",rev=2,state="deleted")],0,3)
    assert json.loads(run(restored,"import",p))==dict(added=2,deleted=1,stale=0,duplicate=0,quarantined=0,cursor=3)
    assert json.loads(run(restored,"import",p))["duplicate"]==3
    run(restored,"import",page("s1",[dict(row,text="异文")],0,1),ok=False)
    run(restored,"import",page("s1",[dict(row,pos=6)],5,6),ok=False)
    assert json.loads(run(restored,"import",page("s2",[dict(row,scope="group",conversation="g",text="群导入"),dict(row,pos=2,id="invalid",scope="global")],0,2)))["quarantined"]==1
    with chat(exe,restored,args=("--providers",str(prov))):
        key=lambda inst,id:json.dumps(dict(instance=inst,kind="memory",id=id),separators=(",",":"))
        assert A.say("/记忆 查看 "+key("s1","7"))[1]=="旧甲私记"
        assert G.say("/记忆 查看 "+key("s1","7"))[1]==missing
        assert A.say("/记忆 查看 "+key("s1","8"))[1]==missing
        assert G.say("/记忆 查看 "+key("s2","7"))[1]=="群导入"
print("PASS attribution, group/private isolation, correction, forget, summary, graph, restore with sealed tail, import conflicts and replay")

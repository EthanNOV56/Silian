CREATE TABLE memory_sources(
 instance TEXT NOT NULL,kind TEXT NOT NULL,id TEXT NOT NULL,rev INTEGER NOT NULL CHECK(rev>0),
 scope TEXT NOT NULL,room TEXT,speaker TEXT,person TEXT,known_at INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('active','deleted','quarantined')),text TEXT,
 PRIMARY KEY(instance,kind,id)
);
CREATE TABLE memory_revisions(
 instance TEXT NOT NULL,kind TEXT NOT NULL,id TEXT NOT NULL,rev INTEGER NOT NULL CHECK(rev>0),
 text TEXT,basis_input TEXT,occurred_at INTEGER NOT NULL,
 PRIMARY KEY(instance,kind,id,rev)
);
CREATE TABLE memory_dependencies(action TEXT REFERENCES delivery(action),instance TEXT,kind TEXT,id TEXT,rev INTEGER NOT NULL,PRIMARY KEY(action,instance,kind,id));
CREATE TABLE memory_imports(instance TEXT,dataset TEXT,snapshot TEXT NOT NULL,cursor INTEGER NOT NULL,delete_through INTEGER NOT NULL,PRIMARY KEY(instance,dataset));
CREATE TABLE memory_positions(instance TEXT,dataset TEXT,pos INTEGER,digest TEXT NOT NULL,PRIMARY KEY(instance,dataset,pos));
CREATE TABLE memory_versions(instance TEXT,kind TEXT,id TEXT,rev INTEGER,digest TEXT NOT NULL,PRIMARY KEY(instance,kind,id,rev));
CREATE TABLE memory_operations(op TEXT PRIMARY KEY,input TEXT REFERENCES inbox(input_id),kind TEXT NOT NULL,target TEXT NOT NULL,rev INTEGER NOT NULL,digest TEXT NOT NULL,watermark INTEGER NOT NULL);
CREATE TABLE memory_delete_watermarks(domain TEXT PRIMARY KEY,watermark INTEGER NOT NULL);
CREATE TABLE memory_truncated_domains(instance TEXT,kind TEXT,id TEXT,rev INTEGER,domain TEXT,delete_watermark INTEGER NOT NULL,PRIMARY KEY(instance,kind,id,rev,domain));
CREATE TRIGGER memory_changed AFTER UPDATE ON memory_sources BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER memory_added AFTER INSERT ON memory_sources BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER memory_watermark_added AFTER INSERT ON memory_delete_watermarks BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER memory_watermark_changed AFTER UPDATE ON memory_delete_watermarks BEGIN UPDATE revisions SET basis=basis+1; END;
PRAGMA user_version=3;
CREATE TABLE memory_relations(instance TEXT,kind TEXT,id TEXT,rev INTEGER,subject TEXT,predicate TEXT,object TEXT,asserted_by TEXT,attribution TEXT,
 PRIMARY KEY(instance,kind,id,rev,subject,predicate,object));
CREATE TABLE memory_summaries(id TEXT PRIMARY KEY,room TEXT NOT NULL,first_seq INTEGER,last_seq INTEGER,text TEXT NOT NULL);
CREATE TABLE memory_leaves(summary TEXT REFERENCES memory_summaries,instance TEXT,kind TEXT,id TEXT,rev INTEGER,PRIMARY KEY(summary,instance,kind,id));
CREATE TABLE memory_bindings(actor TEXT PRIMARY KEY REFERENCES actors,person TEXT NOT NULL);
CREATE TRIGGER binding_added AFTER INSERT ON memory_bindings BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER binding_changed AFTER UPDATE ON memory_bindings BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER binding_removed AFTER DELETE ON memory_bindings BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TABLE memory_policy_epoch(id INTEGER PRIMARY KEY CHECK(id=1),rev INTEGER NOT NULL);
CREATE TABLE memory_action_policy(action TEXT PRIMARY KEY REFERENCES delivery,rev INTEGER NOT NULL,valid_until INTEGER);
CREATE TRIGGER memory_policy_members_INSERT AFTER INSERT ON members BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TRIGGER memory_policy_members_DELETE AFTER DELETE ON members BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TRIGGER memory_policy_members_UPDATE AFTER UPDATE ON members BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TRIGGER memory_policy_memory_bindings_INSERT AFTER INSERT ON memory_bindings BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TRIGGER memory_policy_memory_bindings_DELETE AFTER DELETE ON memory_bindings BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TRIGGER memory_policy_memory_bindings_UPDATE AFTER UPDATE ON memory_bindings BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TRIGGER memory_policy_event_readers_DELETE AFTER DELETE ON event_readers BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TRIGGER memory_policy_event_readers_UPDATE AFTER UPDATE ON event_readers BEGIN INSERT INTO memory_policy_epoch VALUES(1,1) ON CONFLICT(id) DO UPDATE SET rev=rev+1; END;
CREATE TABLE memory_vectors(instance TEXT,kind TEXT,id TEXT,rev INTEGER,model TEXT,dimension INTEGER,vector TEXT,PRIMARY KEY(instance,kind,id));
CREATE INDEX memory_scope_time ON memory_sources(scope,room,known_at);
CREATE INDEX memory_person_time ON memory_sources(scope,person,known_at);
CREATE TRIGGER memory_vector_stale AFTER UPDATE ON memory_sources BEGIN DELETE FROM memory_vectors WHERE instance=NEW.instance AND kind=NEW.kind AND id=NEW.id; END;
CREATE TABLE memory_times(instance TEXT,kind TEXT,id TEXT,occurred_at INTEGER,valid_from INTEGER,valid_until INTEGER,PRIMARY KEY(instance,kind,id));
CREATE TABLE memory_supports(instance TEXT,kind TEXT,id TEXT,rev INTEGER,leaf_instance TEXT,leaf_kind TEXT,leaf_id TEXT,leaf_rev INTEGER,
 PRIMARY KEY(instance,kind,id,rev,leaf_instance,leaf_kind,leaf_id));

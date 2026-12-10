CREATE TABLE turns(id TEXT PRIMARY KEY,input TEXT NOT NULL UNIQUE REFERENCES inbox(input_id),attempt INTEGER NOT NULL DEFAULT 0,state TEXT NOT NULL DEFAULT 'open',reply TEXT REFERENCES events(message_id));
CREATE UNIQUE INDEX active_turn ON turns(state) WHERE state='open';
CREATE TABLE calls(id TEXT PRIMARY KEY,turn TEXT NOT NULL REFERENCES turns,attempt INTEGER NOT NULL,role TEXT NOT NULL,route TEXT NOT NULL,started INTEGER NOT NULL,deadline INTEGER NOT NULL,state TEXT NOT NULL DEFAULT 'running');
CREATE TABLE reservations(turn TEXT PRIMARY KEY REFERENCES turns,resource TEXT NOT NULL,start INTEGER NOT NULL,end INTEGER NOT NULL,CHECK(start<end));
CREATE INDEX occupied ON reservations(resource,start);
CREATE TABLE delivery(action TEXT PRIMARY KEY,message TEXT NOT NULL UNIQUE REFERENCES events(message_id),state TEXT NOT NULL,number INTEGER NOT NULL DEFAULT 0,receipt TEXT);
CREATE TABLE journal(seq INTEGER PRIMARY KEY,payload TEXT NOT NULL,digest BLOB NOT NULL);
CREATE TABLE watermark(id INTEGER PRIMARY KEY CHECK(id=1),seq INTEGER NOT NULL,digest BLOB NOT NULL);
INSERT INTO watermark VALUES(1,0,zeroblob(32));
CREATE TABLE snapshot(id INTEGER PRIMARY KEY CHECK(id=1),seq INTEGER NOT NULL,payload TEXT NOT NULL,checksum BLOB NOT NULL);
CREATE TRIGGER audience_insert AFTER INSERT ON members BEGIN UPDATE conversations SET audience_version=audience_version+1 WHERE id=NEW.conversation; END;
CREATE TRIGGER audience_delete AFTER DELETE ON members BEGIN UPDATE conversations SET audience_version=audience_version+1 WHERE id=OLD.conversation; END;
CREATE TRIGGER audience_update AFTER UPDATE ON members BEGIN UPDATE conversations SET audience_version=audience_version+1 WHERE id IN (OLD.conversation,NEW.conversation); END;
CREATE TABLE turn_inputs(turn TEXT REFERENCES turns,input TEXT UNIQUE REFERENCES inbox(input_id),position INTEGER NOT NULL,PRIMARY KEY(turn,position));
CREATE TABLE revisions(id INTEGER PRIMARY KEY CHECK(id=1),basis INTEGER NOT NULL);
INSERT INTO revisions VALUES(1,0);
CREATE TRIGGER facts_changed AFTER UPDATE OF payload ON inbox BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER facts_removed AFTER DELETE ON inbox BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER policy_changed AFTER UPDATE OF audience_version ON conversations BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER readers_removed AFTER DELETE ON event_readers BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER reserved AFTER INSERT ON reservations BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER moved AFTER UPDATE ON reservations BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TRIGGER released AFTER DELETE ON reservations BEGIN UPDATE revisions SET basis=basis+1; END;
CREATE TABLE attempts(turn TEXT REFERENCES turns,number INTEGER NOT NULL,term INTEGER NOT NULL,started INTEGER NOT NULL,PRIMARY KEY(turn,number));
ALTER TABLE turns ADD COLUMN decision_version INTEGER;
CREATE TABLE delivery_conflicts(
    action TEXT NOT NULL REFERENCES delivery(action),
    number INTEGER NOT NULL,
    current_state TEXT NOT NULL,
    reported_state TEXT NOT NULL,
    proof TEXT NOT NULL,
    PRIMARY KEY(action,number,current_state,reported_state,proof)
);
PRAGMA user_version=2;

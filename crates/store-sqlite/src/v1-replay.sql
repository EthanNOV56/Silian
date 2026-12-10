-- Supplement to the receipt-only v1 schema for a local replay export.
CREATE TABLE replay_turns(id TEXT PRIMARY KEY,input TEXT NOT NULL UNIQUE REFERENCES inbox(input_id),state TEXT NOT NULL,reply TEXT REFERENCES events(message_id));
CREATE TABLE replay_inputs(turn TEXT REFERENCES replay_turns,input TEXT UNIQUE REFERENCES inbox(input_id),position INTEGER NOT NULL,PRIMARY KEY(turn,position));
CREATE TABLE local_outbox(action TEXT PRIMARY KEY,message TEXT NOT NULL UNIQUE REFERENCES events(message_id));

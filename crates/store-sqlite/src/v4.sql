CREATE TABLE events_v4(
 message_id TEXT PRIMARY KEY,
 conversation TEXT NOT NULL REFERENCES conversations,
 seq INTEGER NOT NULL,
 input_id TEXT REFERENCES inbox(input_id),
 kind TEXT NOT NULL,
 body TEXT NOT NULL,
 occurred_at INTEGER NOT NULL,
 audience_version INTEGER NOT NULL,
 format INTEGER NOT NULL DEFAULT 1,
 UNIQUE(conversation,seq)
);
INSERT INTO events_v4(rowid,message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version,format)
 SELECT rowid,message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version,format FROM events;
DROP TABLE events;
ALTER TABLE events_v4 RENAME TO events;
CREATE UNIQUE INDEX one_user_event ON events(input_id) WHERE kind='user_message';
CREATE TABLE inbox_meta(input_id TEXT PRIMARY KEY REFERENCES inbox(input_id),mention_self INTEGER NOT NULL DEFAULT 0);
CREATE TABLE world_head(
 id INTEGER PRIMARY KEY CHECK(id=1),
 persona_id TEXT NOT NULL,
 display_name TEXT NOT NULL,
 origin_version INTEGER NOT NULL,
 world_kind TEXT NOT NULL,
 rules_version INTEGER NOT NULL,
 timezone TEXT NOT NULL,
 tz_offset_ms INTEGER NOT NULL,
 world_rev INTEGER NOT NULL DEFAULT 1,
 last_settled_at INTEGER NOT NULL DEFAULT 0,
 virtual_clock INTEGER
);
CREATE TABLE world_materials(
 instance TEXT NOT NULL,
 kind TEXT NOT NULL,
 id TEXT NOT NULL,
 rev INTEGER NOT NULL CHECK(rev>0),
 scope TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('active','quarantined','retracted')),
 payload TEXT NOT NULL,
 digest TEXT NOT NULL,
 imported_at INTEGER NOT NULL,
 PRIMARY KEY(instance,kind,id)
);
CREATE TABLE world_material_versions(
 instance TEXT NOT NULL,
 kind TEXT NOT NULL,
 id TEXT NOT NULL,
 rev INTEGER NOT NULL CHECK(rev>0),
 digest TEXT NOT NULL,
 PRIMARY KEY(instance,kind,id,rev)
);
CREATE TABLE world_goals(
 id TEXT PRIMARY KEY,
 motive_ref TEXT NOT NULL,
 title TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('brewing','active','paused','completed','abandoned')),
 updated_at INTEGER NOT NULL
);
CREATE TABLE world_activities(
 id TEXT PRIMARY KEY,
 goal TEXT NOT NULL REFERENCES world_goals(id),
 kind TEXT NOT NULL,
 title TEXT NOT NULL,
 phase TEXT NOT NULL CHECK(phase IN ('planned','running','paused','completed','failed','canceled')),
 step INTEGER NOT NULL,
 spent_ms INTEGER NOT NULL,
 running_since INTEGER,
 rule_rev INTEGER NOT NULL,
 share TEXT NOT NULL DEFAULT 'public',
 summary_source_id TEXT
);
CREATE TABLE world_life_events(
 id TEXT PRIMARY KEY,
 cause_key TEXT NOT NULL UNIQUE,
 prev_id TEXT,
 kind TEXT NOT NULL,
 occurred_at INTEGER NOT NULL,
 known_at INTEGER NOT NULL,
 scope TEXT NOT NULL,
 result_json TEXT NOT NULL
);
CREATE TABLE world_wakes(
 wake_key TEXT PRIMARY KEY,
 owner TEXT NOT NULL,
 kind TEXT NOT NULL,
 rev INTEGER NOT NULL,
 due_at INTEGER NOT NULL,
 deadline_at INTEGER,
 state TEXT NOT NULL CHECK(state IN ('pending','consumed','missed','canceled')),
 updated_at INTEGER NOT NULL
);
CREATE TABLE world_turns(
 id TEXT PRIMARY KEY,
 wake_key TEXT NOT NULL UNIQUE,
 state TEXT NOT NULL,
 reply TEXT REFERENCES events(message_id),
 decision_version INTEGER,
 occurred_at INTEGER NOT NULL
);
CREATE TABLE world_commitments(
 id TEXT PRIMARY KEY,
 turn TEXT,
 beneficiary TEXT NOT NULL,
 conversation TEXT NOT NULL REFERENCES conversations(id),
 resource TEXT NOT NULL,
 start INTEGER NOT NULL,
 end INTEGER NOT NULL,
 condition_text TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('proposed','made','fulfilled','negotiating','released','overdue')),
 updated_at INTEGER NOT NULL
);
CREATE TABLE social_baselines(
 person_id TEXT NOT NULL,
 audience TEXT NOT NULL CHECK(audience IN ('private','group')),
 group_scope TEXT NOT NULL DEFAULT '',
 familiarity INTEGER NOT NULL,
 trust INTEGER NOT NULL,
 warmth INTEGER NOT NULL,
 tension INTEGER NOT NULL,
 asserted_by TEXT NOT NULL,
 review_state TEXT NOT NULL,
 rev INTEGER NOT NULL,
 source_ref TEXT NOT NULL,
 updated_at INTEGER NOT NULL,
 PRIMARY KEY(person_id,audience,group_scope)
);
CREATE TABLE social_observations(
 id TEXT PRIMARY KEY,
 person_id TEXT NOT NULL,
 audience TEXT NOT NULL CHECK(audience IN ('private','group')),
 group_scope TEXT NOT NULL DEFAULT '',
 kind TEXT NOT NULL,
 valence INTEGER NOT NULL,
 intensity INTEGER NOT NULL,
 judgment TEXT NOT NULL,
 asserted_by TEXT NOT NULL,
 review_state TEXT NOT NULL,
 support_ref TEXT NOT NULL,
 counter_ref TEXT,
 valid_until INTEGER,
 superseded_by TEXT,
 retracted INTEGER NOT NULL DEFAULT 0,
 occurred_at INTEGER NOT NULL
);
CREATE TABLE social_states(
 person_id TEXT NOT NULL,
 audience TEXT NOT NULL CHECK(audience IN ('private','group')),
 group_scope TEXT NOT NULL DEFAULT '',
 familiarity INTEGER NOT NULL,
 trust INTEGER NOT NULL,
 warmth INTEGER NOT NULL,
 tension INTEGER NOT NULL,
 caution_habit INTEGER NOT NULL DEFAULT 0,
 revision INTEGER NOT NULL DEFAULT 1,
 last_observation_at INTEGER,
 PRIMARY KEY(person_id,audience,group_scope)
);
CREATE TABLE group_policies(
 conversation TEXT PRIMARY KEY REFERENCES conversations(id),
 enabled INTEGER NOT NULL DEFAULT 1,
 require_mention INTEGER NOT NULL DEFAULT 0,
 cooldown_ms INTEGER NOT NULL DEFAULT 0,
 last_reply_at INTEGER
);
CREATE TABLE proactive_config(
 id INTEGER PRIMARY KEY CHECK(id=1),
 mode TEXT NOT NULL DEFAULT 'off' CHECK(mode IN ('off','shadow','send')),
 target_conversation TEXT,
 target_actor TEXT,
 quiet_start_hour INTEGER NOT NULL DEFAULT 23,
 quiet_end_hour INTEGER NOT NULL DEFAULT 7,
 min_interval_ms INTEGER NOT NULL DEFAULT 3600000,
 daily_budget INTEGER NOT NULL DEFAULT 3,
 last_sent_at INTEGER,
 sent_day INTEGER,
 sent_count INTEGER NOT NULL DEFAULT 0,
 shadow_day INTEGER,
 shadow_count INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE proactive_reasons(
 reason_key TEXT PRIMARY KEY,
 target_conversation TEXT NOT NULL,
 target_actor TEXT NOT NULL,
 topic TEXT NOT NULL,
 text TEXT NOT NULL,
 source_instance TEXT,
 source_kind TEXT,
 source_id TEXT,
 source_rev INTEGER,
 due_at INTEGER NOT NULL,
 expires_at INTEGER NOT NULL,
 rev INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('pending','shadowed','submitted','delivered','consumed_by_inbound','expired','suppressed')),
 action_id TEXT,
 updated_at INTEGER NOT NULL
);
CREATE TRIGGER world_goals_changed AFTER UPDATE ON world_goals BEGIN UPDATE revisions SET basis=basis+1; UPDATE world_head SET world_rev=world_rev+1 WHERE id=1; END;
CREATE TRIGGER world_activities_changed AFTER UPDATE ON world_activities BEGIN UPDATE revisions SET basis=basis+1; UPDATE world_head SET world_rev=world_rev+1 WHERE id=1; END;
CREATE TRIGGER social_states_added AFTER INSERT ON social_states BEGIN UPDATE revisions SET basis=basis+1; UPDATE world_head SET world_rev=world_rev+1 WHERE id=1; END;
CREATE TRIGGER social_states_changed AFTER UPDATE ON social_states BEGIN UPDATE revisions SET basis=basis+1; UPDATE world_head SET world_rev=world_rev+1 WHERE id=1; END;
CREATE TRIGGER group_policies_changed AFTER UPDATE ON group_policies BEGIN UPDATE revisions SET basis=basis+1; UPDATE world_head SET world_rev=world_rev+1 WHERE id=1; END;
CREATE TRIGGER proactive_reasons_changed AFTER UPDATE ON proactive_reasons BEGIN UPDATE revisions SET basis=basis+1; UPDATE world_head SET world_rev=world_rev+1 WHERE id=1; END;
CREATE TRIGGER world_commitments_changed AFTER UPDATE ON world_commitments BEGIN UPDATE revisions SET basis=basis+1; UPDATE world_head SET world_rev=world_rev+1 WHERE id=1; END;
PRAGMA user_version=4;

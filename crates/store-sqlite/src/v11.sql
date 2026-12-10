-- v10 -> v11 additive schema extension: global person-unique social state,
-- cross-chat policy config, and graded memory disclosure classification.
-- Authoritative tables tracked in history.rs::V11_TABLES:
--   global_social_baselines, global_social_states, global_social_config, memory_disclosure

CREATE TABLE global_social_baselines(
  person_id TEXT PRIMARY KEY,
  familiarity INTEGER NOT NULL CHECK(familiarity BETWEEN 0 AND 10000),
  trust INTEGER NOT NULL CHECK(trust BETWEEN 0 AND 10000),
  warmth INTEGER NOT NULL CHECK(warmth BETWEEN 0 AND 10000),
  tension INTEGER NOT NULL CHECK(tension BETWEEN 0 AND 10000),
  asserted_by TEXT NOT NULL,
  review_state TEXT NOT NULL,
  rev INTEGER NOT NULL DEFAULT 1,
  source_ref TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE global_social_states(
  person_id TEXT PRIMARY KEY,
  familiarity INTEGER NOT NULL CHECK(familiarity BETWEEN 0 AND 10000),
  trust INTEGER NOT NULL CHECK(trust BETWEEN 0 AND 10000),
  warmth INTEGER NOT NULL CHECK(warmth BETWEEN 0 AND 10000),
  tension INTEGER NOT NULL CHECK(tension BETWEEN 0 AND 10000),
  caution_habit INTEGER NOT NULL DEFAULT 0 CHECK(caution_habit IN (0, 1)),
  revision INTEGER NOT NULL DEFAULT 1,
  last_observation_at INTEGER,
  private_interactions INTEGER NOT NULL DEFAULT 0 CHECK(private_interactions >= 0),
  group_interactions INTEGER NOT NULL DEFAULT 0 CHECK(group_interactions >= 0),
  last_audience TEXT,
  last_group_scope TEXT
);

CREATE TRIGGER global_social_states_added AFTER INSERT ON global_social_states
BEGIN
  UPDATE revisions SET basis=basis+1;
  UPDATE world_head SET world_rev=world_rev+1 WHERE id=1;
END;

CREATE TRIGGER global_social_states_changed AFTER UPDATE ON global_social_states
BEGIN
  UPDATE revisions SET basis=basis+1;
  UPDATE world_head SET world_rev=world_rev+1 WHERE id=1;
END;

CREATE TABLE global_social_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE memory_disclosure(
  instance TEXT NOT NULL,
  kind TEXT NOT NULL,
  id TEXT NOT NULL,
  person_id TEXT NOT NULL,
  disclosure_level TEXT NOT NULL DEFAULT 'private_strict'
    CHECK(disclosure_level IN ('private_strict','shareable_profile','public_room')),
  category TEXT NOT NULL DEFAULT 'general'
    CHECK(category IN ('nickname','preference','hobby','public_trait','general')),
  classified_by TEXT NOT NULL DEFAULT 'system'
    CHECK(classified_by IN ('system','deliberate','summarize','admin','user')),
  updated_at INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(instance, kind, id)
);
CREATE INDEX memory_disclosure_person_level
  ON memory_disclosure(person_id, disclosure_level, updated_at);

PRAGMA user_version=11;

-- v13 -> v14 additive schema extension:
-- persona-neutral world map, physiological sleep & life state, external reality anchors,
-- external activity locks, cross-persona shared world events, and presence deferral audit.
-- Authoritative tables tracked in history.rs::V14_TABLES:
--   world_life_config, world_maps, world_life_state, world_external_anchors,
--   world_external_locks, world_shared_events, inbox_presence_deferrals

CREATE TABLE world_life_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE world_maps(
  world_id TEXT PRIMARY KEY,
  world_rev INTEGER NOT NULL CHECK(world_rev >= 1),
  map_json TEXT NOT NULL,
  map_digest TEXT NOT NULL,
  profile_json TEXT,
  profile_digest TEXT,
  updated_at INTEGER NOT NULL
);

CREATE TABLE world_life_state(
  id INTEGER PRIMARY KEY CHECK(id=1),
  world_id TEXT NOT NULL,
  state_json TEXT NOT NULL,
  state_rev INTEGER NOT NULL DEFAULT 1,
  last_settled_ms INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);

CREATE TABLE world_external_anchors(
  anchor_key TEXT PRIMARY KEY,
  world_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('weather','calendar')),
  source TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  fetched_at_ms INTEGER NOT NULL,
  valid_until_ms INTEGER NOT NULL
);
CREATE INDEX world_external_anchors_world ON world_external_anchors(world_id, kind);

CREATE TABLE world_external_locks(
  lock_id TEXT PRIMARY KEY,
  source TEXT NOT NULL,
  title TEXT NOT NULL,
  location_id TEXT,
  interruptibility TEXT NOT NULL CHECK(interruptibility IN ('soft_busy','hard_busy')),
  share_summary TEXT NOT NULL DEFAULT '',
  acquired_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER NOT NULL,
  released_at_ms INTEGER,
  state TEXT NOT NULL CHECK(state IN ('active','released','expired'))
);
CREATE INDEX world_external_locks_active ON world_external_locks(state, expires_at_ms);

CREATE TABLE world_shared_events(
  event_id TEXT PRIMARY KEY,
  world_id TEXT NOT NULL,
  origin_persona_id TEXT NOT NULL,
  location_id TEXT NOT NULL,
  event_kind TEXT NOT NULL,
  summary TEXT NOT NULL,
  visibility TEXT NOT NULL CHECK(visibility IN ('world_public','location_local')),
  occurred_at_ms INTEGER NOT NULL,
  imported_at_ms INTEGER NOT NULL
);
CREATE INDEX world_shared_events_world_time ON world_shared_events(world_id, occurred_at_ms DESC);

CREATE TABLE inbox_presence_deferrals(
  input_id TEXT PRIMARY KEY REFERENCES inbox(input_id),
  conversation TEXT NOT NULL REFERENCES conversations(id),
  actor TEXT NOT NULL,
  received_at_ms INTEGER NOT NULL,
  deferred_until_ms INTEGER NOT NULL,
  reason_code TEXT NOT NULL,
  activity_summary TEXT NOT NULL,
  interrupted_at_ms INTEGER,
  interruption_kind TEXT,
  interruption_note TEXT,
  state TEXT NOT NULL CHECK(state IN ('deferred','woken_due','woken_interrupted','woken_manual','canceled')),
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX inbox_presence_deferrals_conv ON inbox_presence_deferrals(conversation, state, deferred_until_ms);

PRAGMA user_version=14;

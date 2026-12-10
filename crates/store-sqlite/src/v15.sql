-- v14 -> v15 additive schema extension:
-- multi-source restrained proactive companion config, per-peer backoff state, and candidate/shadow log.
-- Authoritative tables tracked in history.rs::V15_TABLES:
--   proactive_companion_config, proactive_peer_state, proactive_candidates

CREATE TABLE proactive_companion_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE proactive_peer_state(
  peer_id TEXT PRIMARY KEY,
  conversation TEXT NOT NULL,
  unreplied_streak INTEGER NOT NULL DEFAULT 0,
  last_proactive_at_ms INTEGER,
  last_inbound_at_ms INTEGER,
  sent_day INTEGER,
  sent_count INTEGER NOT NULL DEFAULT 0,
  shadow_day INTEGER,
  shadow_count INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE proactive_candidates(
  candidate_id TEXT PRIMARY KEY,
  dedup_key TEXT NOT NULL UNIQUE,
  peer_id TEXT NOT NULL,
  conversation TEXT NOT NULL REFERENCES conversations(id),
  trigger_kind TEXT NOT NULL
    CHECK(trigger_kind IN ('follow_up','life_spillover','commitment_reminder','idle_checkin')),
  topic TEXT NOT NULL,
  context_fact TEXT NOT NULL,
  source_ref TEXT,
  due_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER NOT NULL,
  state TEXT NOT NULL
    CHECK(state IN ('pending','shadowed','sent','suppressed_concurrent','expired','blocked_review','canceled')),
  draft_text TEXT,
  action_id TEXT,
  outcome_reason TEXT,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX proactive_candidates_due ON proactive_candidates(state, due_at_ms);
CREATE INDEX proactive_candidates_peer ON proactive_candidates(peer_id, updated_at_ms DESC);

PRAGMA user_version=15;

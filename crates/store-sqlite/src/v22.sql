-- v21 -> v22 additive schema extension:
-- 1. `group_metadata`: cached OneBot group names, aliases, and member counts for cross-group grounding.
-- 2. `event_origins`: explicit reply origin tagging (`llm_chat`/`command`/`debug`/`summary`/`proactive`)
--    to exclude command/debug outputs and triggers from conversational history rounds.
-- Authoritative tables tracked in history.rs::V22_TABLES:
--   group_metadata, event_origins

CREATE TABLE group_metadata(
  route_instance TEXT NOT NULL,
  self_id TEXT NOT NULL,
  group_id TEXT NOT NULL,
  group_name TEXT NOT NULL DEFAULT '',
  aliases_json TEXT NOT NULL DEFAULT '[]',
  member_count INTEGER,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'onebot',
  PRIMARY KEY(route_instance, self_id, group_id)
);

CREATE TABLE event_origins(
  message_id TEXT PRIMARY KEY,
  input_id TEXT,
  origin TEXT NOT NULL CHECK(origin IN ('llm_chat','command','debug','summary','proactive')),
  created_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_event_origins_input ON event_origins(input_id) WHERE input_id IS NOT NULL;

PRAGMA user_version=22;

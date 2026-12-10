-- v11 -> v12 additive schema extension: tool runtime config & body-free tool audits.
-- Authoritative tables tracked in history.rs::V12_TABLES:
--   tools_config, tool_audits

CREATE TABLE tools_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE tool_audits(
  audit_id TEXT PRIMARY KEY,
  turn TEXT NOT NULL,
  attempt INTEGER NOT NULL,
  conversation TEXT NOT NULL,
  audience_kind TEXT NOT NULL,
  person_id TEXT NOT NULL,
  tool_name TEXT NOT NULL,
  side_effect TEXT NOT NULL
    CHECK(side_effect IN ('read_only_local','read_only_external','external_write')),
  via TEXT NOT NULL
    CHECK(via IN ('tool','command')),
  status TEXT NOT NULL,
  provider TEXT,
  endpoint TEXT,
  http_status INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0,
  result_count INTEGER NOT NULL DEFAULT 0,
  elapsed_ms INTEGER NOT NULL DEFAULT 0,
  input_len INTEGER NOT NULL DEFAULT 0,
  input_sha256 TEXT NOT NULL DEFAULT '',
  result_hosts_json TEXT NOT NULL DEFAULT '[]',
  reason TEXT,
  created_at INTEGER NOT NULL
);
CREATE INDEX tool_audits_turn ON tool_audits(turn, attempt, created_at);
CREATE INDEX tool_audits_created ON tool_audits(created_at DESC);
CREATE INDEX tool_audits_tool_status ON tool_audits(tool_name, status, created_at DESC);

PRAGMA user_version=12;

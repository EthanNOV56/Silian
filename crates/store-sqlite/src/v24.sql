-- v23 -> v24 additive schema extension:
-- Generic domain knowledge base (persona-neutral, namespace-isolated).
-- Authoritative tables (tracked in history.rs::V24_TABLES):
--   kb_notes, kb_note_revisions
-- Derived table (excluded from history.rs, rebuilt deterministically after restore):
--   kb_notes_fts

CREATE TABLE kb_notes(
  note_id TEXT PRIMARY KEY,
  namespace TEXT NOT NULL,
  slug TEXT NOT NULL,
  title TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '',
  body TEXT NOT NULL,
  tags_json TEXT NOT NULL DEFAULT '[]',
  source TEXT NOT NULL DEFAULT 'self',          -- 'self' | 'owner' | 'plugin:<id>' | 'admin'
  confidence TEXT NOT NULL DEFAULT 'tentative', -- 'tentative' | 'verified' | 'deprecated'
  version INTEGER NOT NULL DEFAULT 1,
  pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0,1)),
  use_count INTEGER NOT NULL DEFAULT 0,
  last_used_at INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0,1))
);
CREATE UNIQUE INDEX idx_kb_notes_ns_slug_active
  ON kb_notes(namespace, slug) WHERE deleted = 0;
CREATE INDEX idx_kb_notes_ns_updated
  ON kb_notes(namespace, deleted, pinned DESC, updated_at DESC);

CREATE TABLE kb_note_revisions(
  revision_id TEXT PRIMARY KEY,
  note_id TEXT NOT NULL REFERENCES kb_notes(note_id) ON DELETE CASCADE,
  namespace TEXT NOT NULL,
  version INTEGER NOT NULL,
  title TEXT NOT NULL,
  summary TEXT NOT NULL,
  body TEXT NOT NULL,
  tags_json TEXT NOT NULL,
  confidence TEXT NOT NULL,
  change_reason TEXT NOT NULL DEFAULT '',
  updated_by TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX idx_kb_note_revisions_note_ver
  ON kb_note_revisions(note_id, version DESC);

CREATE VIRTUAL TABLE kb_notes_fts USING fts5(
  note_id UNINDEXED,
  namespace UNINDEXED,
  tokens,
  tokenize='unicode61'
);

PRAGMA user_version=24;

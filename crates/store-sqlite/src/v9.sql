-- v8 -> v9 additive memory infrastructure upgrade:
-- Authoritative tables (tracked in history.rs::V9_TABLES):
--   memory_meta, memory_graph_nodes, memory_relation_meta
-- Derived tables/columns (excluded from history.rs, rebuilt deterministically after restore):
--   memory_vectors.vec_blob, memory_fts, memory_graph_fts, memory_index_state

CREATE TABLE memory_meta(
  instance TEXT NOT NULL,
  kind TEXT NOT NULL,
  id TEXT NOT NULL,
  atom_type TEXT NOT NULL DEFAULT 'unknown'
    CHECK(atom_type IN ('episodic','factual','relational','preference','planned','summary','unknown')),
  importance_bp INTEGER NOT NULL DEFAULT 5000 CHECK(importance_bp BETWEEN 0 AND 10000),
  confidence_bp INTEGER NOT NULL DEFAULT 7000 CHECK(confidence_bp BETWEEN 0 AND 10000),
  decay_type TEXT NOT NULL DEFAULT 'exponential'
    CHECK(decay_type IN ('exponential','linear','step')),
  ttl_days INTEGER NOT NULL DEFAULT 30 CHECK(ttl_days >= 1),
  status TEXT NOT NULL DEFAULT 'active'
    CHECK(status IN ('active','dormant','archived','expired','superseded')),
  reinforcement_count INTEGER NOT NULL DEFAULT 0 CHECK(reinforcement_count >= 0),
  last_accessed_at INTEGER NOT NULL DEFAULT 0,
  last_reinforced_at INTEGER,
  last_decayed_at INTEGER,
  pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0, 1)),
  parent_instance TEXT,
  parent_kind TEXT,
  parent_id TEXT,
  entities_json TEXT NOT NULL DEFAULT '[]',
  topics_json TEXT NOT NULL DEFAULT '[]',
  PRIMARY KEY(instance, kind, id)
);
CREATE INDEX memory_meta_status_access ON memory_meta(status, last_accessed_at);
CREATE INDEX memory_meta_parent ON memory_meta(parent_instance, parent_kind, parent_id);

CREATE TABLE memory_graph_nodes(
  node_key TEXT PRIMARY KEY,
  node_type TEXT NOT NULL DEFAULT 'entity',
  canonical_value TEXT NOT NULL,
  display_value TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX memory_graph_nodes_canonical ON memory_graph_nodes(canonical_value);

CREATE TABLE memory_relation_meta(
  instance TEXT NOT NULL,
  kind TEXT NOT NULL,
  id TEXT NOT NULL,
  rev INTEGER NOT NULL,
  subject TEXT NOT NULL,
  predicate TEXT NOT NULL,
  object TEXT NOT NULL,
  subject_node_key TEXT NOT NULL REFERENCES memory_graph_nodes(node_key),
  object_node_key TEXT NOT NULL REFERENCES memory_graph_nodes(node_key),
  weight_bp INTEGER NOT NULL DEFAULT 10000 CHECK(weight_bp BETWEEN 0 AND 10000),
  confidence_bp INTEGER NOT NULL DEFAULT 8000 CHECK(confidence_bp BETWEEN 0 AND 10000),
  status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','superseded','deleted')),
  PRIMARY KEY(instance, kind, id, rev, subject, predicate, object)
);
CREATE INDEX memory_rel_meta_subj ON memory_relation_meta(subject_node_key, status);
CREATE INDEX memory_rel_meta_obj ON memory_relation_meta(object_node_key, status);

ALTER TABLE memory_vectors ADD COLUMN vec_blob BLOB;

CREATE VIRTUAL TABLE memory_fts USING fts5(
  tokens,
  instance UNINDEXED,
  kind UNINDEXED,
  id UNINDEXED,
  tokenize='unicode61'
);

CREATE TRIGGER memory_fts_stale AFTER UPDATE ON memory_sources
WHEN NEW.state <> 'active' OR NEW.text IS NOT OLD.text
BEGIN
  DELETE FROM memory_fts WHERE instance=OLD.instance AND kind=OLD.kind AND id=OLD.id;
END;

CREATE VIRTUAL TABLE memory_graph_fts USING fts5(
  tokens,
  instance UNINDEXED,
  kind UNINDEXED,
  id UNINDEXED,
  rev UNINDEXED,
  subject UNINDEXED,
  predicate UNINDEXED,
  object UNINDEXED,
  tokenize='unicode61'
);

CREATE TABLE memory_index_state(
  index_name TEXT PRIMARY KEY,
  model_fingerprint TEXT NOT NULL DEFAULT '',
  dimension INTEGER NOT NULL DEFAULT 0,
  cursor_rowid INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'idle'
    CHECK(state IN ('idle','running','completed','failed')),
  processed_count INTEGER NOT NULL DEFAULT 0,
  total_count INTEGER NOT NULL DEFAULT 0,
  last_error TEXT,
  updated_at INTEGER NOT NULL DEFAULT 0
);

PRAGMA user_version=9;

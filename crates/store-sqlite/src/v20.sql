-- v19 -> v20 additive schema extension:
-- Persistent global mood with inertia/decay, independent social protection gates,
-- autonomous Living Self evolution with immutable version snapshots & evidence inbox,
-- and structured visual reference asset library.
-- Authoritative tables tracked in history.rs::V20_TABLES:
--   persona_mood_state, social_protection_gates, persona_living_self,
--   persona_living_self_versions, persona_evolution_evidence, visual_reference_assets

CREATE TABLE persona_mood_state(
  id INTEGER PRIMARY KEY CHECK(id=1),
  valence_bp INTEGER NOT NULL DEFAULT 1500 CHECK(valence_bp BETWEEN -10000 AND 10000),
  arousal_bp INTEGER NOT NULL DEFAULT 4500 CHECK(arousal_bp BETWEEN 0 AND 10000),
  stress_carry_bp INTEGER NOT NULL DEFAULT 1000 CHECK(stress_carry_bp BETWEEN 0 AND 10000),
  last_event_tag TEXT NOT NULL DEFAULT 'init',
  updated_at_ms INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE social_protection_gates(
  person_id TEXT PRIMARY KEY,
  gate_level TEXT NOT NULL DEFAULT 'none' CHECK(gate_level IN ('none','warning','firm','disengage','block')),
  strike_points INTEGER NOT NULL DEFAULT 0 CHECK(strike_points >= 0),
  reason TEXT NOT NULL DEFAULT '',
  source TEXT NOT NULL DEFAULT 'auto' CHECK(source IN ('auto','admin')),
  escalated_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX social_protection_gates_level ON social_protection_gates(gate_level, updated_at_ms DESC);

CREATE TABLE persona_living_self(
  id INTEGER PRIMARY KEY CHECK(id=1),
  active_version INTEGER NOT NULL DEFAULT 0 CHECK(active_version >= 0),
  state_json TEXT NOT NULL DEFAULT '{}',
  pinned_keys_json TEXT NOT NULL DEFAULT '[]',
  last_auto_evolved_day TEXT NOT NULL DEFAULT '',
  updated_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'init'
);

CREATE TABLE persona_living_self_versions(
  version INTEGER PRIMARY KEY AUTOINCREMENT,
  parent_version INTEGER NOT NULL DEFAULT 0,
  origin TEXT NOT NULL CHECK(origin IN ('init','auto','manual','rollback','pin')),
  state_json TEXT NOT NULL,
  diff_json TEXT NOT NULL DEFAULT '{}',
  evidence_refs_json TEXT NOT NULL DEFAULT '[]',
  summary TEXT NOT NULL DEFAULT '',
  created_at_ms INTEGER NOT NULL DEFAULT 0,
  created_by TEXT NOT NULL DEFAULT 'system'
);

CREATE TABLE persona_evolution_evidence(
  evidence_id TEXT PRIMARY KEY,
  source_kind TEXT NOT NULL CHECK(source_kind IN ('life_diary','media_life','reflect_memory')),
  source_ref TEXT NOT NULL DEFAULT '',
  speaker_person_id TEXT NOT NULL DEFAULT '',
  speaker_tier TEXT NOT NULL DEFAULT 'self' CHECK(speaker_tier IN ('self','owner','close','acquaintance','stranger','guarded')),
  is_adversarial INTEGER NOT NULL DEFAULT 0 CHECK(is_adversarial IN (0,1)),
  content TEXT NOT NULL,
  consumed_version INTEGER,
  created_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX persona_evolution_evidence_pending ON persona_evolution_evidence(consumed_version, created_at_ms DESC);

CREATE TABLE visual_reference_assets(
  asset_id TEXT PRIMARY KEY,
  category TEXT NOT NULL CHECK(category IN ('body_3view','face_sheet','hairstyle','outfit','prop','scene')),
  variant TEXT NOT NULL DEFAULT '',
  display_name TEXT NOT NULL,
  caption_template TEXT NOT NULL DEFAULT '',
  tags_json TEXT NOT NULL DEFAULT '[]',
  priority INTEGER NOT NULL DEFAULT 100,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
  sha256 TEXT NOT NULL,
  mime_type TEXT NOT NULL,
  byte_size INTEGER NOT NULL CHECK(byte_size > 0),
  file_rel_path TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX visual_reference_assets_cat ON visual_reference_assets(category, enabled, priority DESC);

PRAGMA user_version=20;

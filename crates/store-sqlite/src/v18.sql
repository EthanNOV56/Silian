-- v17 -> v18 additive schema extension:
-- physiological hunger/meal planning with independent LLM budget, daily loose intentions,
-- yesterday ledger diary & highlights, and group keyword/probability light gate config.
-- Authoritative tables tracked in history.rs::V18_TABLES:
--   life_llm_budget, life_meals, life_intentions, life_diaries,
--   group_gate_config, group_gate_overrides

CREATE TABLE life_llm_budget(
  budget_day TEXT NOT NULL,
  bucket TEXT NOT NULL CHECK(bucket IN ('daily_life','meal')),
  used_calls INTEGER NOT NULL DEFAULT 0 CHECK(used_calls >= 0),
  updated_at_ms INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(budget_day, bucket)
);

CREATE TABLE life_meals(
  meal_id TEXT PRIMARY KEY,
  local_date TEXT NOT NULL,
  meal_key TEXT NOT NULL CHECK(meal_key IN ('breakfast','lunch','dinner')),
  block_id TEXT,
  dish_name TEXT NOT NULL,
  description TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN ('homemade','takeout','simple')),
  taste_text TEXT NOT NULL DEFAULT '',
  hunger_before_bp INTEGER NOT NULL DEFAULT 0,
  used_fallback INTEGER NOT NULL DEFAULT 0 CHECK(used_fallback IN (0,1)),
  planned_at_ms INTEGER NOT NULL
);
CREATE INDEX life_meals_date_time ON life_meals(local_date, planned_at_ms DESC);

CREATE TABLE life_intentions(
  intention_id TEXT PRIMARY KEY,
  local_date TEXT NOT NULL,
  text TEXT NOT NULL,
  window TEXT NOT NULL CHECK(window IN ('morning','afternoon','evening','any')),
  affordance_hint TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL CHECK(status IN ('open','done','skipped')),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX life_intentions_date ON life_intentions(local_date, status);

CREATE TABLE life_diaries(
  local_date TEXT PRIMARY KEY,
  diary_text TEXT NOT NULL,
  highlights_json TEXT NOT NULL DEFAULT '[]',
  used_fallback INTEGER NOT NULL DEFAULT 0 CHECK(used_fallback IN (0,1)),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);

CREATE TABLE group_gate_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE group_gate_overrides(
  route_instance TEXT NOT NULL,
  self_id TEXT NOT NULL,
  group_id TEXT NOT NULL,
  override_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'admin',
  PRIMARY KEY(route_instance, self_id, group_id)
);

PRAGMA user_version=18;

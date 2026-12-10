-- v20 -> v21 additive schema extension:
-- Persisted runtime settings overrides for [memory], [onebot] behavioral tuning,
-- [logging] runtime level/wire_debug, and [outbound_media] policy switches.
-- Authoritative table tracked in history.rs::V21_TABLES:
--   runtime_settings

CREATE TABLE runtime_settings(
  section TEXT PRIMARY KEY CHECK(section IN ('memory','onebot','logging','outbound_media')),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

PRAGMA user_version=21;

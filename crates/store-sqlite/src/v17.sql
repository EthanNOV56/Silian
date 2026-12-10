-- v16 -> v17 additive schema extension:
-- hybrid plugin runtime configs, live plugin supervision state, and body-free plugin audits.
-- Authoritative tables tracked in history.rs::V17_TABLES:
--   plugin_configs, plugin_state, plugin_audits

CREATE TABLE plugin_configs(
  plugin_id TEXT PRIMARY KEY,
  enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
  requires_feature TEXT,
  timeout_ms INTEGER NOT NULL,
  context_hook_enabled INTEGER NOT NULL CHECK(context_hook_enabled IN (0,1)),
  context_timeout_ms INTEGER NOT NULL,
  tick_interval_ms INTEGER NOT NULL,
  settings_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE plugin_state(
  plugin_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK(kind IN ('native','sidecar')),
  transport TEXT NOT NULL CHECK(transport IN ('in_process','managed_stdio','managed_uds','external_uds','external_http')),
  status TEXT NOT NULL CHECK(status IN ('stopped','starting','running','degraded','circuit_open','failed')),
  pid INTEGER,
  restart_count INTEGER NOT NULL DEFAULT 0,
  last_health_ms INTEGER NOT NULL DEFAULT 0,
  last_error TEXT,
  updated_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE plugin_audits(
  audit_id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL,
  event TEXT NOT NULL CHECK(event IN (
    'start','stop','restart','crash','circuit_open','health_fail',
    'command','context_hook','host_callback','config_update'
  )),
  status TEXT NOT NULL,
  detail TEXT NOT NULL DEFAULT '',
  elapsed_ms INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
);
CREATE INDEX plugin_audits_plugin_time ON plugin_audits(plugin_id, created_at DESC);
CREATE INDEX plugin_audits_time ON plugin_audits(created_at DESC);

PRAGMA user_version=17;

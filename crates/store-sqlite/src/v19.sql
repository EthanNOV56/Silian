-- v18 -> v19 additive schema extension:
-- Two-layer Provider Hub (provider_sources -> model_instances), slot routing matrix,
-- and explicit global network proxy configuration.
-- Authoritative tables tracked in history.rs::V19_TABLES:
--   provider_sources, model_instances, model_routing_slots, network_proxy_config

CREATE TABLE provider_sources(
  source_id TEXT PRIMARY KEY,
  display_name TEXT NOT NULL,
  protocol TEXT NOT NULL CHECK(protocol IN (
    'openai_compatible',
    'rerank_http',
    'search_deepseek',
    'minimax_image',
    'openai_image',
    'gemini_compatible'
  )),
  base_url TEXT NOT NULL,
  auth_mode TEXT NOT NULL CHECK(auth_mode IN ('none', 'env_ref', 'encrypted')),
  api_key_env TEXT NOT NULL DEFAULT '',
  api_key_ciphertext BLOB,
  api_key_nonce BLOB,
  api_key_hint TEXT NOT NULL DEFAULT '',
  proxy_mode TEXT NOT NULL DEFAULT 'inherit' CHECK(proxy_mode IN ('inherit', 'direct', 'env', 'explicit')),
  proxy_url TEXT NOT NULL DEFAULT '',
  allow_private_endpoint INTEGER NOT NULL DEFAULT 0 CHECK(allow_private_endpoint IN (0,1)),
  allow_private_data INTEGER NOT NULL DEFAULT 0 CHECK(allow_private_data IN (0,1)),
  default_timeout_ms INTEGER NOT NULL DEFAULT 30000 CHECK(default_timeout_ms BETWEEN 1000 AND 900000),
  custom_headers_json TEXT NOT NULL DEFAULT '{}',
  enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
  created_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE model_instances(
  model_id TEXT PRIMARY KEY,
  source_id TEXT NOT NULL REFERENCES provider_sources(source_id) ON DELETE RESTRICT,
  display_name TEXT NOT NULL,
  remote_model TEXT NOT NULL,
  capability TEXT NOT NULL CHECK(capability IN (
    'chat',
    'vision',
    'embedding',
    'rerank',
    'web_search',
    'image_gen',
    'omni',
    'audio',
    'video'
  )),
  max_context_tokens INTEGER NOT NULL DEFAULT 0 CHECK(max_context_tokens >= 0),
  max_output_tokens INTEGER NOT NULL DEFAULT 2048 CHECK(max_output_tokens >= 0),
  embedding_dimension INTEGER NOT NULL DEFAULT 0 CHECK(embedding_dimension >= 0),
  default_params_json TEXT NOT NULL DEFAULT '{}',
  enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
  created_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX model_instances_source ON model_instances(source_id, capability);

CREATE TABLE model_routing_slots(
  slot_key TEXT PRIMARY KEY,
  binding_mode TEXT NOT NULL CHECK(binding_mode IN ('explicit', 'inherit', 'disabled')),
  model_id TEXT REFERENCES model_instances(model_id) ON DELETE RESTRICT,
  overrides_json TEXT NOT NULL DEFAULT '{}',
  updated_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'admin'
);

CREATE TABLE network_proxy_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  default_proxy_mode TEXT NOT NULL DEFAULT 'direct' CHECK(default_proxy_mode IN ('direct', 'env', 'explicit')),
  default_proxy_url TEXT NOT NULL DEFAULT '',
  no_proxy TEXT NOT NULL DEFAULT '127.0.0.1,localhost,::1,host.docker.internal',
  sidecar_forward_env INTEGER NOT NULL DEFAULT 1 CHECK(sidecar_forward_env IN (0,1)),
  updated_at_ms INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'admin'
);

PRAGMA user_version=19;

-- v12 -> v13 additive schema extension: vision config, media assets cache, message media links, and vision audits.
-- Authoritative tables tracked in history.rs::V13_TABLES:
--   vision_config, media_assets, message_media, vision_audits

CREATE TABLE vision_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE media_assets(
  asset_id TEXT PRIMARY KEY,
  cache_scope TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  dhash TEXT,
  md5 TEXT,
  mime TEXT NOT NULL,
  byte_size INTEGER NOT NULL,
  width INTEGER,
  height INTEGER,
  is_sticker INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL
    CHECK(status IN ('ready','failed','denied_private','deleted')),
  caption TEXT,
  ocr_text TEXT,
  tags_json TEXT NOT NULL DEFAULT '[]',
  mood TEXT,
  provider_id TEXT,
  model TEXT,
  hit_count INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  last_hit_at INTEGER NOT NULL,
  UNIQUE(cache_scope, sha256)
);
CREATE INDEX media_assets_scope_sha ON media_assets(cache_scope, sha256);
CREATE INDEX media_assets_scope_dhash ON media_assets(cache_scope, dhash, last_hit_at DESC);
CREATE INDEX media_assets_scope_md5 ON media_assets(cache_scope, md5);
CREATE INDEX media_assets_created ON media_assets(created_at DESC);

CREATE TABLE message_media(
  media_id TEXT PRIMARY KEY,
  input_id TEXT NOT NULL REFERENCES inbox(input_id),
  message_id TEXT NOT NULL REFERENCES events(message_id),
  conversation TEXT NOT NULL REFERENCES conversations(id),
  segment_index INTEGER NOT NULL,
  file_ref TEXT NOT NULL,
  md5 TEXT,
  media_ref TEXT,
  url TEXT,
  local_path TEXT,
  sub_type INTEGER NOT NULL DEFAULT 0,
  asset_id TEXT REFERENCES media_assets(asset_id),
  cache_hit TEXT NOT NULL DEFAULT 'none'
    CHECK(cache_hit IN ('none','exact_md5','exact_sha256','dhash_similar')),
  dhash_distance INTEGER,
  status TEXT NOT NULL
    CHECK(status IN ('pending','ready','failed','denied_private','skipped_limit','deleted')),
  error_detail TEXT,
  memory_source_id TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  UNIQUE(input_id, segment_index)
);
CREATE INDEX message_media_input ON message_media(input_id, segment_index);
CREATE INDEX message_media_message ON message_media(message_id);
CREATE INDEX message_media_conv ON message_media(conversation, created_at DESC);
CREATE INDEX message_media_asset ON message_media(asset_id);

CREATE TABLE vision_audits(
  audit_id TEXT PRIMARY KEY,
  turn TEXT NOT NULL,
  attempt INTEGER NOT NULL,
  conversation TEXT NOT NULL,
  audience_kind TEXT NOT NULL,
  person_id TEXT NOT NULL,
  media_id TEXT NOT NULL,
  asset_id TEXT,
  cache_hit TEXT NOT NULL
    CHECK(cache_hit IN ('none','exact_md5','exact_sha256','dhash_similar')),
  dhash_distance INTEGER,
  status TEXT NOT NULL,
  provider_id TEXT,
  model TEXT,
  http_status INTEGER,
  byte_size INTEGER NOT NULL DEFAULT 0,
  elapsed_ms INTEGER NOT NULL DEFAULT 0,
  reason TEXT,
  created_at INTEGER NOT NULL
);
CREATE INDEX vision_audits_turn ON vision_audits(turn, attempt, created_at);
CREATE INDEX vision_audits_created ON vision_audits(created_at DESC);
CREATE INDEX vision_audits_status ON vision_audits(status, cache_hit, created_at DESC);

PRAGMA user_version=13;

-- v7 -> v8 additive schema extension: dynamic access control, pending access requests,
-- persisted persona profiles, and per-actor safety cooldown/blocklist.
CREATE TABLE access_policy(
  id INTEGER PRIMARY KEY CHECK(id=1),
  private_chat_enabled INTEGER NOT NULL DEFAULT 1,
  auto_record_pending INTEGER NOT NULL DEFAULT 1,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'system'
);

CREATE TABLE private_allowlist(
  route_instance TEXT NOT NULL,
  self_id TEXT NOT NULL,
  user_id TEXT NOT NULL,
  feature TEXT NOT NULL DEFAULT 'chat',
  enabled INTEGER NOT NULL DEFAULT 1,
  note TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL,
  PRIMARY KEY(route_instance, self_id, user_id, feature)
);

CREATE TABLE group_allowlist(
  route_instance TEXT NOT NULL,
  self_id TEXT NOT NULL,
  group_id TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  require_mention INTEGER NOT NULL DEFAULT 0,
  natural_join INTEGER NOT NULL DEFAULT 1,
  cooldown_ms INTEGER NOT NULL DEFAULT 0,
  note TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL,
  PRIMARY KEY(route_instance, self_id, group_id)
);

CREATE TABLE access_requests(
  route_instance TEXT NOT NULL,
  self_id TEXT NOT NULL,
  peer_kind TEXT NOT NULL CHECK(peer_kind IN ('private','group')),
  peer_id TEXT NOT NULL,
  last_sender_id TEXT NOT NULL,
  first_seen_at INTEGER NOT NULL,
  last_seen_at INTEGER NOT NULL,
  hit_count INTEGER NOT NULL DEFAULT 1,
  status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending','approved','ignored')),
  PRIMARY KEY(route_instance, self_id, peer_kind, peer_id)
);

CREATE TABLE persona_profiles(
  id INTEGER PRIMARY KEY CHECK(id=1),
  persona_id TEXT NOT NULL,
  display_name TEXT NOT NULL,
  profile_json TEXT NOT NULL,
  source_digest TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL
);

CREATE TABLE actor_safety(
  route_instance TEXT NOT NULL,
  self_id TEXT NOT NULL,
  actor_id TEXT NOT NULL,
  blocked INTEGER NOT NULL DEFAULT 0,
  cooldown_until INTEGER,
  strike_count INTEGER NOT NULL DEFAULT 0,
  last_strike_at INTEGER,
  last_reason TEXT NOT NULL DEFAULT '',
  note TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  PRIMARY KEY(route_instance, self_id, actor_id)
);

PRAGMA user_version=8;

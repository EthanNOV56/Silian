-- v15 -> v16 additive schema extension:
-- outbound rich segments, group member role cache, qq-admin config/audits, and qzone config/audits.
-- Authoritative tables tracked in history.rs::V16_TABLES:
--   outbound_segments, group_member_roles, qq_admin_config, qq_admin_audits,
--   qzone_config, qzone_posts_audit

CREATE TABLE outbound_segments(
  action TEXT PRIMARY KEY REFERENCES delivery(action),
  segments_json TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE group_member_roles(
  conversation TEXT NOT NULL REFERENCES conversations(id),
  user_id TEXT NOT NULL,
  role TEXT NOT NULL CHECK(role IN ('owner','admin','member')),
  nick TEXT NOT NULL DEFAULT '',
  card TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL,
  PRIMARY KEY(conversation, user_id)
);
CREATE INDEX group_member_roles_conv ON group_member_roles(conversation, role);

CREATE TABLE qq_admin_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE qq_admin_audits(
  audit_id TEXT PRIMARY KEY,
  conversation TEXT NOT NULL,
  group_id TEXT NOT NULL,
  action_kind TEXT NOT NULL
    CHECK(action_kind IN ('mute','unmute','whole_ban','kick','recall','set_card')),
  via TEXT NOT NULL CHECK(via IN ('ai_proactive','ai_requested','command','admin')),
  requester_id TEXT NOT NULL,
  target_id TEXT NOT NULL,
  duration_sec INTEGER,
  reason TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL,
  created_at INTEGER NOT NULL
);
CREATE INDEX qq_admin_audits_group_time ON qq_admin_audits(group_id, action_kind, via, created_at DESC);

CREATE TABLE qzone_config(
  id INTEGER PRIMARY KEY CHECK(id=1),
  config_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL DEFAULT 0,
  updated_by TEXT NOT NULL DEFAULT 'config'
);

CREATE TABLE qzone_posts_audit(
  record_id TEXT PRIMARY KEY,
  tid TEXT,
  trigger_kind TEXT NOT NULL CHECK(trigger_kind IN ('auto','command_preview','command_draft','command_direct','reply_comment','delete')),
  status TEXT NOT NULL CHECK(status IN ('dry_run','pending','published','blocked_review','failed','deleted')),
  content_preview TEXT NOT NULL DEFAULT '',
  review_reason TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX qzone_posts_audit_time ON qzone_posts_audit(created_at DESC);

PRAGMA user_version=16;

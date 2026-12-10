-- v22 -> v23 additive schema extension:
-- `admin_sessions`: persisted Admin WebUI login sessions (stores only SHA-256 hashes of
-- session IDs and admin token fingerprints, never plaintext secrets).
-- Intentionally excluded from `history.rs` domain replay journal so ephemeral local auth
-- sessions never enter backup replay streams or carry over across restored hosts.

CREATE TABLE admin_sessions(
  sid_hash TEXT PRIMARY KEY,
  token_fingerprint TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  last_seen_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_admin_sessions_expires ON admin_sessions(expires_at_ms);

PRAGMA user_version=23;

//! Persisted Admin WebUI login sessions (`v23` `admin_sessions` table).
//! Stores only SHA-256 digests (`sid_hash`, `token_fingerprint`), never plaintext cookies or tokens.
//! Intentionally excluded from `history.rs` domain journal tracking.
use super::*;

impl Store {
    /// Insert a new persisted admin session, pruning expired/mismatched sessions and enforcing `max_sessions`.
    pub fn insert_admin_session(
        &self,
        rec: &AdminSessionRecord,
        max_sessions: usize,
        now_ms: i64,
    ) -> Result<(), Error> {
        if rec.sid_hash.trim().is_empty()
            || rec.token_fingerprint.trim().is_empty()
            || rec.expires_at_ms <= now_ms
            || max_sessions == 0
        {
            return Err(Error::Invalid);
        }
        let mut guard = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| Error::Unavailable)?;
        tx.execute(
            "DELETE FROM admin_sessions WHERE expires_at_ms <= ?1 OR token_fingerprint <> ?2",
            params![now_ms, rec.token_fingerprint],
        )
        .map_err(|_| Error::Unavailable)?;
        tx.execute(
            "INSERT OR REPLACE INTO admin_sessions(sid_hash, token_fingerprint, created_at_ms, last_seen_at_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                rec.sid_hash,
                rec.token_fingerprint,
                rec.created_at_ms,
                rec.last_seen_at_ms,
                rec.expires_at_ms,
            ],
        )
        .map_err(|_| Error::Unavailable)?;
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM admin_sessions", [], |r| r.get(0))
            .map_err(|_| Error::Unavailable)?;
        let max_i64 = i64::try_from(max_sessions).unwrap_or(i64::MAX);
        if count > max_i64 {
            let excess = count.saturating_sub(max_i64);
            tx.execute(
                "DELETE FROM admin_sessions WHERE sid_hash IN (
                    SELECT sid_hash FROM admin_sessions
                    ORDER BY last_seen_at_ms ASC, created_at_ms ASC
                    LIMIT ?1
                 )",
                params![excess],
            )
            .map_err(|_| Error::Unavailable)?;
        }
        tx.commit().map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    /// Verify a session by `sid_hash` and `token_fingerprint`.
    /// Returns:
    /// - `Ok(None)` if missing, expired, or token fingerprint does not match (and cleans up the stale row).
    /// - `Ok(Some(false))` if valid and does not yet need sliding renewal.
    /// - `Ok(Some(true))` if valid and sliding renewal updated `last_seen_at_ms` / `expires_at_ms`.
    pub fn verify_and_touch_admin_session(
        &self,
        sid_hash: &str,
        token_fingerprint: &str,
        now_ms: i64,
        renew_interval_ms: i64,
        ttl_ms: i64,
    ) -> Result<Option<bool>, Error> {
        if sid_hash.trim().is_empty() || token_fingerprint.trim().is_empty() || ttl_ms <= 0 {
            return Ok(None);
        }
        let guard = self.db.lock().map_err(|_| Error::Unavailable)?;
        let row: Option<(String, i64, i64)> = guard
            .query_row(
                "SELECT token_fingerprint, last_seen_at_ms, expires_at_ms
                 FROM admin_sessions WHERE sid_hash = ?1",
                params![sid_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|_| Error::Unavailable)?;
        let Some((stored_fp, last_seen_at_ms, expires_at_ms)) = row else {
            return Ok(None);
        };
        if expires_at_ms <= now_ms
            || !constant_time_eq(stored_fp.as_bytes(), token_fingerprint.as_bytes())
        {
            let _ = guard.execute(
                "DELETE FROM admin_sessions WHERE sid_hash = ?1",
                params![sid_hash],
            );
            return Ok(None);
        }
        let elapsed = now_ms.saturating_sub(last_seen_at_ms);
        if elapsed >= renew_interval_ms.max(0) {
            let new_expires = now_ms.saturating_add(ttl_ms);
            guard
                .execute(
                    "UPDATE admin_sessions SET last_seen_at_ms = ?1, expires_at_ms = ?2 WHERE sid_hash = ?3",
                    params![now_ms, new_expires, sid_hash],
                )
                .map_err(|_| Error::Unavailable)?;
            return Ok(Some(true));
        }
        Ok(Some(false))
    }

    /// Delete a persisted admin session by `sid_hash` (idempotent).
    pub fn delete_admin_session(&self, sid_hash: &str) -> Result<(), Error> {
        if sid_hash.trim().is_empty() {
            return Ok(());
        }
        let guard = self.db.lock().map_err(|_| Error::Unavailable)?;
        guard
            .execute(
                "DELETE FROM admin_sessions WHERE sid_hash = ?1",
                params![sid_hash],
            )
            .map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    /// Remove all expired sessions or sessions bound to a different admin token fingerprint.
    pub fn prune_admin_sessions(
        &self,
        now_ms: i64,
        token_fingerprint: &str,
    ) -> Result<usize, Error> {
        let guard = self.db.lock().map_err(|_| Error::Unavailable)?;
        let removed = guard
            .execute(
                "DELETE FROM admin_sessions WHERE expires_at_ms <= ?1 OR token_fingerprint <> ?2",
                params![now_ms, token_fingerprint],
            )
            .map_err(|_| Error::Unavailable)?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("silian-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn v23_admin_sessions_lifecycle_sliding_renewal_rotation_and_cap() {
        let dir = temp_dir("v23-admin-sessions");
        let store = Store::open(&dir).unwrap();
        let ver: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("pragma user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, CURRENT_SCHEMA_VERSION);

        let journal_before: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("select count(*) from journal", [], |r| r.get(0))
            .unwrap();

        let now = 1_800_000_000_000_i64;
        let ttl = 30 * 24 * 60 * 60 * 1000_i64;
        let renew = 24 * 60 * 60 * 1000_i64;
        let fp1 = "fp-token-1";
        let fp2 = "fp-token-2";

        let rec = AdminSessionRecord {
            sid_hash: "sid-hash-a".into(),
            token_fingerprint: fp1.into(),
            created_at_ms: now,
            last_seen_at_ms: now,
            expires_at_ms: now + ttl,
        };
        store.insert_admin_session(&rec, 128, now).unwrap();

        // Within renew interval -> valid, no renewal.
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-hash-a", fp1, now + 10_000, renew, ttl)
                .unwrap(),
            Some(false)
        );
        // Past renew interval -> valid and triggers sliding renewal.
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-hash-a", fp1, now + renew + 1, renew, ttl)
                .unwrap(),
            Some(true)
        );
        // Immediately after renewal -> no renewal needed again.
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-hash-a", fp1, now + renew + 2, renew, ttl)
                .unwrap(),
            Some(false)
        );
        // Wrong token fingerprint -> rejected and evicted.
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-hash-a", fp2, now + renew + 3, renew, ttl)
                .unwrap(),
            None
        );
        // Re-check with original fp1 -> evicted row is gone.
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-hash-a", fp1, now + renew + 4, renew, ttl)
                .unwrap(),
            None
        );

        // Enforce max_sessions capacity (LRU eviction by last_seen_at_ms).
        for i in 0..10_i64 {
            let r = AdminSessionRecord {
                sid_hash: format!("sid-{i:02}"),
                token_fingerprint: fp1.into(),
                created_at_ms: now + i,
                last_seen_at_ms: now + i,
                expires_at_ms: now + ttl,
            };
            store.insert_admin_session(&r, 5, now + i).unwrap();
        }
        let count: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("select count(*) from admin_sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 5);
        // Oldest 5 evicted, newest 5 kept.
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-00", fp1, now + 20, renew, ttl)
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-09", fp1, now + 20, renew, ttl)
                .unwrap(),
            Some(false)
        );

        // Delete single session & prune with rotated token fingerprint.
        store.delete_admin_session("sid-09").unwrap();
        assert_eq!(
            store
                .verify_and_touch_admin_session("sid-09", fp1, now + 21, renew, ttl)
                .unwrap(),
            None
        );
        let pruned = store.prune_admin_sessions(now + 22, fp2).unwrap();
        assert_eq!(pruned, 4);

        // admin_sessions must NEVER pollute the domain replay journal.
        let journal_after: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row("select count(*) from journal", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal_before, journal_after);

        // Reopen persists active sessions cleanly.
        let reopen_rec = AdminSessionRecord {
            sid_hash: "sid-persist".into(),
            token_fingerprint: fp2.into(),
            created_at_ms: now + 30,
            last_seen_at_ms: now + 30,
            expires_at_ms: now + 30 + ttl,
        };
        store
            .insert_admin_session(&reopen_rec, 128, now + 30)
            .unwrap();
        drop(store);

        let reopened = Store::open(&dir).unwrap();
        assert_eq!(
            reopened
                .verify_and_touch_admin_session("sid-persist", fp2, now + 60, renew, ttl)
                .unwrap(),
            Some(false)
        );
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

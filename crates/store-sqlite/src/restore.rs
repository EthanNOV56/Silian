use super::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
struct SealedTail {
    format: u32,
    end: (i64, String),
    entries: Vec<(i64, String, String)>,
}

fn watermark(c: &Connection) -> rusqlite::Result<(i64, String)> {
    c.query_row(
        "select seq,hex(digest) from watermark where id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02X}");
    }
    s
}

fn hex_decode(s: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    if !s.len().is_multiple_of(2) {
        return Err("invalid hex digest".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().as_chunks::<2>().0 {
        out.push(u8::from_str_radix(std::str::from_utf8(chunk)?, 16)?);
    }
    Ok(out)
}

fn chain_digest(previous: &[u8], payload: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(previous);
    h.update(payload.as_bytes());
    h.finalize().to_vec()
}

impl Store {
    /// Emit the trusted end watermark. When `tail_out` is supplied, also seal the complete
    /// journal sequence to an independent file so backups can be restored without the live directory.
    pub fn seal_memory(
        dir: &Path,
        tail_out: Option<&Path>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let store = Store::open(dir)?;
        let c = store.db.lock().map_err(|_| "lock")?;
        let head = watermark(&c)?;
        if let Some(out_path) = tail_out {
            let mut stmt = c.prepare("select seq,payload,hex(digest) from journal order by seq")?;
            let entries: Vec<(i64, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            let tail = SealedTail {
                format: 1,
                end: head.clone(),
                entries,
            };
            std::fs::write(out_path, serde_json::to_vec(&tail)?)?;
        }
        Ok(serde_json::to_string(&head)?)
    }

    /// Restore into a new directory from a historical v3/v4 backup plus an independently retained
    /// deletion/journal tail (either a sealed tail file or an independent authority directory)
    /// and trusted end watermark. Handles v3->v4 layout transitions in the tail, replays all
    /// authoritative mutations onto the backup copy, and drops derived vectors & stale snapshots.
    pub fn restore_memory(
        target: &Path,
        backup: &Path,
        authority_or_tail: &Path,
        seal: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if target.exists() {
            return Err("restore destination must be new".into());
        }
        if authority_or_tail.is_dir()
            && std::fs::canonicalize(backup)? == std::fs::canonicalize(authority_or_tail)?
        {
            return Err("independent authority required".into());
        }
        let sealed: (i64, String) = serde_json::from_slice(&std::fs::read(seal)?)?;
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let staging = parent.join(format!(".restore-{}", uid()));
        std::fs::create_dir(&staging)?;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let src = Connection::open_with_flags(
                backup.join("silian.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let backup_ver: i64 = src.query_row("pragma user_version", [], |r| r.get(0))?;
            if !matches!(backup_ver, 3..=24) {
                return Err("expected v3..=v24 backup".into());
            }
            let staging_db = staging.join("silian.db");
            src.backup(
                rusqlite::MAIN_DB,
                &staging_db,
                None::<fn(rusqlite::backup::Progress)>,
            )?;
            drop(src);

            // Verify backup's own journal integrity before replay, then re-copy pristine backup.
            let old_head: (i64, Vec<u8>) = {
                let verified = Store::open(&staging)?;
                drop(verified);
                let src = Connection::open_with_flags(
                    backup.join("silian.db"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                let _ = std::fs::remove_file(&staging_db);
                let _ = std::fs::remove_file(staging.join("silian.db-wal"));
                let _ = std::fs::remove_file(staging.join("silian.db-shm"));
                src.backup(
                    rusqlite::MAIN_DB,
                    &staging_db,
                    None::<fn(rusqlite::backup::Progress)>,
                )?;
                let head =
                    src.query_row("select seq,digest from watermark where id=1", [], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
                    })?;
                drop(src);
                head
            };

            if sealed.0 < old_head.0 {
                return Err("trusted end watermark precedes backup".into());
            }

            let tail_entries: Vec<(i64, String, String)> = if authority_or_tail.is_file() {
                let parsed: SealedTail =
                    serde_json::from_slice(&std::fs::read(authority_or_tail)?)?;
                if parsed.format != 1 {
                    return Err("unsupported sealed tail format".into());
                }
                if let Some(anchor) = parsed.entries.iter().find(|(s, _, _)| *s == old_head.0)
                    && anchor.2 != hex_encode(&old_head.1)
                {
                    return Err("backup and tail journal lineage mismatch".into());
                }
                parsed
                    .entries
                    .into_iter()
                    .filter(|(seq, _, _)| *seq > old_head.0 && *seq <= sealed.0)
                    .collect()
            } else {
                let auth = Connection::open_with_flags(
                    authority_or_tail.join("silian.db"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                let anchor_digest: Vec<u8> = auth
                    .query_row(
                        "select digest from journal where seq=?",
                        [old_head.0],
                        |r| r.get(0),
                    )
                    .map_err(|_| "backup lineage missing from authority")?;
                if anchor_digest != old_head.1 {
                    return Err("backup and authority journal lineage mismatch".into());
                }
                let mut stmt = auth.prepare(
                    "select seq,payload,hex(digest) from journal where seq>?1 and seq<=?2 order by seq",
                )?;
                stmt.query_map(params![old_head.0, sealed.0], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
            };

            // Verify unbroken cryptographic chain from backup head through the trusted end seal.
            let mut cur_seq = old_head.0;
            let mut cur_digest = old_head.1.clone();
            for (seq, payload, digest_hex) in &tail_entries {
                if *seq != cur_seq + 1 {
                    return Err("incomplete or discontinuous deletion tail".into());
                }
                let expected = chain_digest(&cur_digest, payload);
                let provided = hex_decode(digest_hex)?;
                if expected != provided {
                    return Err("corrupted deletion tail digest".into());
                }
                cur_seq = *seq;
                cur_digest = expected;
            }
            if (cur_seq, hex_encode(&cur_digest)) != sealed {
                return Err("trusted end watermark mismatch".into());
            }

            // Replay all authoritative deltas (and schema migration steps) onto the backup copy
            // without trigger interference, then drop stale snapshots & derived vector indices.
            let mut conn = Connection::open(&staging_db)?;
            let mut triggers: Vec<(String, String)> = {
                let mut stmt = conn.prepare(
                    "select name,sql from sqlite_schema where type='trigger' and sql is not null order by name",
                )?;
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            conn.execute_batch("pragma foreign_keys=off;")?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (name, _) in &triggers {
                tx.execute_batch(&format!("drop trigger if exists \"{name}\";"))?;
            }
            for (seq, payload, digest_hex) in &tail_entries {
                let event: Value = serde_json::from_str(payload)?;
                if event.get("migration").and_then(|v| v.as_i64()) == Some(4) {
                    tx.execute_batch(include_str!("v4.sql"))?;
                    // Capture newly added v4 triggers and drop them until delta replay finishes.
                    let mut stmt = tx.prepare(
                        "select name,sql from sqlite_schema where type='trigger' and sql is not null order by name",
                    )?;
                    let v4_trigs: Vec<(String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    drop(stmt);
                    for (name, sql) in v4_trigs {
                        tx.execute_batch(&format!("drop trigger if exists \"{name}\";"))?;
                        if !triggers.iter().any(|(n, _)| n == &name) {
                            triggers.push((name, sql));
                        }
                    }
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(5) {
                    tx.execute_batch(include_str!("v5.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(6) {
                    tx.execute_batch(include_str!("v6.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(7) {
                    tx.execute_batch(include_str!("v7.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(8) {
                    tx.execute_batch(include_str!("v8.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(9) {
                    tx.execute_batch(include_str!("v9.sql"))?;
                    let mut stmt = tx.prepare(
                        "select name,sql from sqlite_schema where type='trigger' and sql is not null order by name",
                    )?;
                    let v9_trigs: Vec<(String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    drop(stmt);
                    for (name, sql) in v9_trigs {
                        tx.execute_batch(&format!("drop trigger if exists \"{name}\";"))?;
                        if !triggers.iter().any(|(n, _)| n == &name) {
                            triggers.push((name, sql));
                        }
                    }
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(10) {
                    tx.execute_batch(include_str!("v10.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(11) {
                    tx.execute_batch(include_str!("v11.sql"))?;
                    let mut stmt = tx.prepare(
                        "select name,sql from sqlite_schema where type='trigger' and sql is not null order by name",
                    )?;
                    let v11_trigs: Vec<(String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    drop(stmt);
                    for (name, sql) in v11_trigs {
                        tx.execute_batch(&format!("drop trigger if exists \"{name}\";"))?;
                        if !triggers.iter().any(|(n, _)| n == &name) {
                            triggers.push((name, sql));
                        }
                    }
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(12) {
                    tx.execute_batch(include_str!("v12.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(13) {
                    tx.execute_batch(include_str!("v13.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(14) {
                    tx.execute_batch(include_str!("v14.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(15) {
                    tx.execute_batch(include_str!("v15.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(16) {
                    tx.execute_batch(include_str!("v16.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(17) {
                    tx.execute_batch(include_str!("v17.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(18) {
                    tx.execute_batch(include_str!("v18.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(19) {
                    tx.execute_batch(include_str!("v19.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(20) {
                    tx.execute_batch(include_str!("v20.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(21) {
                    tx.execute_batch(include_str!("v21.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(22) {
                    tx.execute_batch(include_str!("v22.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(23) {
                    tx.execute_batch(include_str!("v23.sql"))?;
                }
                if event.get("migration").and_then(|v| v.as_i64()) == Some(24) {
                    tx.execute_batch(include_str!("v24.sql"))?;
                }
                if let Some(delta) = event.get("delta") {
                    let rows: Vec<(String, i64, Value)> = serde_json::from_value(delta.clone())?;
                    history::apply_delta(&tx, &rows)?;
                }
                tx.execute(
                    "insert into journal values(?,?,?)",
                    params![seq, payload, hex_decode(digest_hex)?],
                )?;
            }
            tx.execute(
                "update watermark set seq=?,digest=? where id=1",
                params![cur_seq, cur_digest],
            )?;
            tx.execute("delete from snapshot", [])?;
            tx.execute("delete from memory_vectors", [])?;
            let final_ver: i64 = tx.query_row("pragma user_version", [], |r| r.get(0))?;
            if final_ver >= 9 {
                tx.execute("delete from memory_fts", [])?;
                tx.execute("delete from memory_graph_fts", [])?;
                tx.execute("delete from memory_index_state", [])?;
            }
            if final_ver >= 24 {
                tx.execute("delete from kb_notes_fts", [])?;
            }
            for (_, sql) in &triggers {
                tx.execute_batch(sql)?;
            }
            tx.commit()?;
            drop(conn);

            // Final full integrity, foreign-key, journal-chain and projection check before publish.
            let verified = Store::open(&staging)?;
            // Deterministically rebuild derived FTS indices from restored authoritative tables (0 network I/O).
            verified
                .rebuild_fts_all(0)
                .map_err(|e| format!("restore FTS rebuild failed: {e:?}"))?;
            drop(verified);
            std::fs::rename(&staging, target)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(staging);
        }
        result
    }
}

//! Independent SQLite WAL persistence (`media_life.db`) with 100% backward compatibility
//! for existing v0.1..v0.3 databases and idempotent additive migrations.

use crate::types::{MediaAnnotationRecord, MediaItemRecord, MediaRecentRow};
use rusqlite::{Connection, OptionalExtension, params};
use silian_plugin_api::PluginError;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub struct MediaLifeStore {
    db_path: PathBuf,
    conn: Mutex<Connection>,
}

impl MediaLifeStore {
    pub fn open(data_dir: &Path) -> Result<Self, PluginError> {
        ensure_private_dir(data_dir)?;
        let db_path = data_dir.join("media_life.db");
        let conn = Connection::open(&db_path)
            .map_err(|e| PluginError::Execution(format!("open media_life.db failed: {e}")))?;
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=3000;",
        )
        .map_err(|e| PluginError::Execution(format!("init media_life.db pragmas failed: {e}")))?;
        init_schema(&conn)?;
        secure_sqlite_files(&db_path);
        Ok(Self {
            db_path,
            conn: Mutex::new(conn),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn upsert_item(&self, item: &MediaItemRecord) -> Result<(), PluginError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO media_items(
                source, item_id, kind, title, creator, duration_seconds,
                transcript, segments_json, mode, url, cover_url, media_url,
                images_json, audio_coverage, fetch_status, updated_at
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(source, item_id) DO UPDATE SET
                title=excluded.title,
                creator=CASE WHEN excluded.creator<>'' THEN excluded.creator ELSE media_items.creator END,
                duration_seconds=CASE WHEN excluded.duration_seconds>0 THEN excluded.duration_seconds ELSE media_items.duration_seconds END,
                transcript=CASE WHEN excluded.transcript<>'' THEN excluded.transcript ELSE media_items.transcript END,
                segments_json=CASE WHEN excluded.segments_json<>'[]' THEN excluded.segments_json ELSE media_items.segments_json END,
                mode=CASE WHEN excluded.mode<>'' THEN excluded.mode ELSE media_items.mode END,
                url=CASE WHEN excluded.url<>'' THEN excluded.url ELSE media_items.url END,
                cover_url=CASE WHEN excluded.cover_url<>'' THEN excluded.cover_url ELSE media_items.cover_url END,
                media_url=CASE WHEN excluded.media_url<>'' THEN excluded.media_url ELSE media_items.media_url END,
                images_json=CASE WHEN excluded.images_json<>'[]' THEN excluded.images_json ELSE media_items.images_json END,
                audio_coverage=CASE WHEN excluded.audio_coverage<>'' THEN excluded.audio_coverage ELSE media_items.audio_coverage END,
                fetch_status=CASE WHEN excluded.fetch_status<>'' THEN excluded.fetch_status ELSE media_items.fetch_status END,
                updated_at=excluded.updated_at",
            params![
                item.source,
                item.item_id,
                item.kind,
                item.title,
                item.creator,
                i64::from(item.duration_seconds),
                item.transcript,
                item.segments_json,
                item.mode,
                item.url,
                item.cover_url,
                item.media_url,
                item.images_json,
                item.audio_coverage,
                item.fetch_status,
                item.updated_at,
            ],
        )
        .map_err(|e| PluginError::Execution(format!("upsert media_items failed: {e}")))?;
        Ok(())
    }

    pub fn get_item(
        &self,
        source: &str,
        item_id: &str,
    ) -> Result<Option<MediaItemRecord>, PluginError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT source, item_id, kind, title, creator, duration_seconds,
                    transcript, segments_json, mode, url, cover_url, media_url,
                    images_json, audio_coverage, fetch_status, updated_at
             FROM media_items
             WHERE source = ?1 AND item_id = ?2",
            params![source, item_id],
            |row| {
                Ok(MediaItemRecord {
                    source: row.get(0)?,
                    item_id: row.get(1)?,
                    kind: row.get(2)?,
                    title: row.get(3)?,
                    creator: row.get(4)?,
                    duration_seconds: row.get::<_, i64>(5).unwrap_or(0).max(0) as u32,
                    transcript: row.get(6)?,
                    segments_json: row.get(7)?,
                    mode: row.get(8)?,
                    url: row.get(9)?,
                    cover_url: row.get(10)?,
                    media_url: row.get(11)?,
                    images_json: row.get(12)?,
                    audio_coverage: row.get(13)?,
                    fetch_status: row.get(14)?,
                    updated_at: row.get(15)?,
                })
            },
        )
        .optional()
        .map_err(|e| PluginError::Execution(format!("query media_items failed: {e}")))
    }

    pub fn get_cached_annotation(
        &self,
        source: &str,
        item_id: &str,
        content_hash: &str,
        prompt_version: &str,
    ) -> Result<Option<MediaAnnotationRecord>, PluginError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT source, item_id, content_hash, prompt_version,
                    pass_a_summary, pass_b_summary, feeling_note, model, created_at
             FROM media_annotations
             WHERE source = ?1 AND item_id = ?2 AND content_hash = ?3 AND prompt_version = ?4",
            params![source, item_id, content_hash, prompt_version],
            |row| {
                Ok(MediaAnnotationRecord {
                    source: row.get(0)?,
                    item_id: row.get(1)?,
                    content_hash: row.get(2)?,
                    prompt_version: row.get(3)?,
                    pass_a_summary: row.get(4)?,
                    pass_b_summary: row.get(5)?,
                    feeling_note: row.get(6)?,
                    model: row.get(7)?,
                    created_at: row.get(8)?,
                    proactive_enqueued: false,
                })
            },
        )
        .optional()
        .map_err(|e| PluginError::Execution(format!("query media_annotations failed: {e}")))
    }

    pub fn save_annotation_and_feeling(
        &self,
        ann: &MediaAnnotationRecord,
    ) -> Result<(), PluginError> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn
            .transaction()
            .map_err(|e| PluginError::Execution(format!("begin annotation tx failed: {e}")))?;
        tx.execute(
            "INSERT OR REPLACE INTO media_annotations(
                source, item_id, content_hash, prompt_version,
                pass_a_summary, pass_b_summary, feeling_note, model, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                ann.source,
                ann.item_id,
                ann.content_hash,
                ann.prompt_version,
                ann.pass_a_summary,
                ann.pass_b_summary,
                ann.feeling_note,
                ann.model,
                ann.created_at,
            ],
        )
        .map_err(|e| PluginError::Execution(format!("insert media_annotations failed: {e}")))?;
        tx.execute(
            "INSERT INTO media_feelings(source, item_id, feeling_note, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![ann.source, ann.item_id, ann.feeling_note, ann.created_at],
        )
        .map_err(|e| PluginError::Execution(format!("insert media_feelings failed: {e}")))?;
        tx.commit()
            .map_err(|e| PluginError::Execution(format!("commit annotation tx failed: {e}")))?;
        Ok(())
    }

    pub fn list_recent(&self, limit: usize) -> Result<Vec<MediaRecentRow>, PluginError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn
            .prepare(
                "SELECT i.source, i.item_id, i.title, i.creator, i.updated_at,
                        coalesce(
                            (
                                SELECT a.feeling_note
                                FROM media_annotations a
                                WHERE a.source = i.source AND a.item_id = i.item_id
                                ORDER BY a.created_at DESC
                                LIMIT 1
                            ),
                            ''
                        ) AS feeling_note
                 FROM media_items i
                 ORDER BY i.updated_at DESC
                 LIMIT ?1",
            )
            .map_err(|e| PluginError::Execution(format!("prepare recent query failed: {e}")))?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(MediaRecentRow {
                    source: row.get(0)?,
                    item_id: row.get(1)?,
                    title: row.get(2)?,
                    creator: row.get(3)?,
                    updated_at: row.get(4)?,
                    feeling_note: row.get(5)?,
                })
            })
            .map_err(|e| PluginError::Execution(format!("query recent failed: {e}")))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(
                r.map_err(|e| PluginError::Execution(format!("read recent row failed: {e}")))?,
            );
        }
        Ok(out)
    }

    pub fn list_for_l4(&self, limit: usize) -> Result<Vec<MediaRecentRow>, PluginError> {
        self.list_recent(limit)
    }

    pub fn upsert_credential(
        &self,
        platform: &str,
        ciphertext: &str,
        updated_at: &str,
    ) -> Result<(), PluginError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO media_credentials(platform, ciphertext, updated_at)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(platform) DO UPDATE SET
                ciphertext=excluded.ciphertext,
                updated_at=excluded.updated_at",
            params![platform, ciphertext, updated_at],
        )
        .map_err(|e| PluginError::Execution(format!("upsert media_credentials failed: {e}")))?;
        Ok(())
    }

    pub fn get_credential(&self, platform: &str) -> Result<Option<String>, PluginError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT ciphertext FROM media_credentials WHERE platform = ?1",
            params![platform],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| PluginError::Execution(format!("query media_credentials failed: {e}")))
    }

    pub fn delete_credential(&self, platform: &str) -> Result<bool, PluginError> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let affected = conn
            .execute(
                "DELETE FROM media_credentials WHERE platform = ?1",
                params![platform],
            )
            .map_err(|e| PluginError::Execution(format!("delete media_credentials failed: {e}")))?;
        Ok(affected > 0)
    }
}

fn init_schema(conn: &Connection) -> Result<(), PluginError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS media_items (
            source TEXT NOT NULL,
            item_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            creator TEXT NOT NULL DEFAULT '',
            duration_seconds INTEGER NOT NULL DEFAULT 0,
            transcript TEXT NOT NULL DEFAULT '',
            segments_json TEXT NOT NULL DEFAULT '[]',
            mode TEXT NOT NULL DEFAULT '',
            url TEXT NOT NULL DEFAULT '',
            cover_url TEXT NOT NULL DEFAULT '',
            media_url TEXT NOT NULL DEFAULT '',
            images_json TEXT NOT NULL DEFAULT '[]',
            audio_coverage TEXT NOT NULL DEFAULT '',
            fetch_status TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL,
            PRIMARY KEY (source, item_id)
        );
        CREATE TABLE IF NOT EXISTS media_annotations (
            source TEXT NOT NULL,
            item_id TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            prompt_version TEXT NOT NULL,
            pass_a_summary TEXT NOT NULL DEFAULT '',
            pass_b_summary TEXT NOT NULL DEFAULT '',
            feeling_note TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            PRIMARY KEY (source, item_id, content_hash, prompt_version)
        );
        CREATE TABLE IF NOT EXISTS media_feelings (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source TEXT NOT NULL,
            item_id TEXT NOT NULL,
            feeling_note TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS media_credentials (
            platform TEXT PRIMARY KEY,
            ciphertext TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );",
    )
    .map_err(|e| PluginError::Execution(format!("create media_life schema failed: {e}")))?;

    // Additive column migration for pre-0.4 media_life.db files.
    let mut existing_cols = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare("PRAGMA table_info(media_items)")
            .map_err(|e| PluginError::Execution(format!("pragma table_info failed: {e}")))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| PluginError::Execution(format!("query table_info failed: {e}")))?;
        for name in rows.flatten() {
            existing_cols.insert(name);
        }
    }
    for (col_name, col_def) in [
        ("segments_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("mode", "TEXT NOT NULL DEFAULT ''"),
        ("url", "TEXT NOT NULL DEFAULT ''"),
        ("cover_url", "TEXT NOT NULL DEFAULT ''"),
        ("media_url", "TEXT NOT NULL DEFAULT ''"),
        ("images_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("audio_coverage", "TEXT NOT NULL DEFAULT ''"),
        ("fetch_status", "TEXT NOT NULL DEFAULT ''"),
    ] {
        if !existing_cols.contains(col_name) {
            let sql = format!("ALTER TABLE media_items ADD COLUMN {col_name} {col_def}");
            conn.execute(&sql, []).map_err(|e| {
                PluginError::Execution(format!("migrate column {col_name} failed: {e}"))
            })?;
        }
    }
    Ok(())
}

pub fn ensure_private_dir(dir: &Path) -> Result<(), PluginError> {
    fs::create_dir_all(dir)
        .map_err(|e| PluginError::Execution(format!("create plugin dir failed: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn secure_sqlite_files(db_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let base = db_path.to_string_lossy();
        for candidate in [
            db_path.to_path_buf(),
            PathBuf::from(format!("{base}-wal")),
            PathBuf::from(format!("{base}-shm")),
        ] {
            if candidate.exists() {
                let _ = fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600));
            }
        }
    }
}

//! WAL-safe online SQLite backup snapshot & offline integrity verification engine (`OPS-01`).
//!
//! Uses `rusqlite::backup::Backup` (SQLite Online Backup API) so live WAL-mode databases
//! (`silian.db` and every plugin SQLite DB under `plugins/data/`) can be snapshotted without
//! stopping the service or risking torn pages, followed by `PRAGMA integrity_check` and
//! deterministic SHA-256 manifest generation.

use rusqlite::{Connection, OpenFlags, backup::Backup};
use serde::{Deserialize, Serialize};
use silian_memory::sha256_hex;
use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const BACKUP_FORMAT_VERSION: u32 = 1;
/// Copy up to 65536 pages (~256 MiB) per step with 1ms pause, eliminating
/// multi-step restart livelock on active >100MB WAL databases while never blocking writers.
const BACKUP_PAGES_PER_STEP: i32 = 65_536;
const BACKUP_STEP_PAUSE_MS: u64 = 1;

#[derive(Clone, Debug, Default)]
pub struct BackupSnapshotOptions {
    pub config_dir: Option<PathBuf>,
    pub include_secrets: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifestFile {
    pub path: String,
    pub kind: String,
    pub bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_check: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilianDbSealSummary {
    pub user_version: i64,
    pub journal_rows: i64,
    pub journal_head_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_head_digest_hex: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format_version: u32,
    pub created_at_ms: i64,
    pub sqlite_count: usize,
    pub file_count: usize,
    pub total_bytes: u64,
    #[serde(default)]
    pub includes_secrets: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silian_db_seal: Option<SilianDbSealSummary>,
    pub files: Vec<BackupManifestFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupVerifyReport {
    pub ok: bool,
    pub format_version: u32,
    pub checked_files: usize,
    pub checked_sqlite: usize,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silian_db_seal: Option<SilianDbSealSummary>,
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn is_sqlite_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "db" | "sqlite" | "sqlite3"
            )
        })
}

fn is_sqlite_sidecar(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.ends_with("-wal")
            || n.ends_with("-shm")
            || n.ends_with("-journal")
            || n == "store.lock"
            || n.ends_with(".lock")
    })
}

fn is_skipped_dir_name(name: &str) -> bool {
    matches!(
        name,
        "cache" | "media_cache" | "tmp" | "temp" | "__pycache__" | ".git" | "logs"
    )
}

fn sha256_file(path: &Path) -> Result<(u64, String), Box<dyn std::error::Error>> {
    let mut f = fs::File::open(path)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let len = u64::try_from(buf.len()).map_err(|_| "file length overflow")?;
    Ok((len, sha256_hex(&buf)))
}

fn set_owner_only_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn set_owner_only_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn run_integrity_check(db_path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let mut stmt = conn.prepare("PRAGMA integrity_check")?;
    let rows: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let joined = rows.join("; ");
    if rows.len() == 1 && rows.first().map(String::as_str) == Some("ok") {
        Ok("ok".into())
    } else {
        Err(format!(
            "SQLite integrity_check failed for {}: {}",
            db_path.display(),
            joined
        )
        .into())
    }
}

fn read_silian_db_seal(db_path: &Path) -> Result<SilianDbSealSummary, Box<dyn std::error::Error>> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let has_journal: bool = conn.query_row(
        "select exists(select 1 from sqlite_master where type='table' and name='journal')",
        [],
        |r| r.get(0),
    )?;
    if !has_journal {
        return Ok(SilianDbSealSummary {
            user_version,
            journal_rows: 0,
            journal_head_seq: 0,
            journal_head_digest_hex: None,
        });
    }
    let (journal_rows, journal_head_seq): (i64, i64) = conn.query_row(
        "select count(*), coalesce(max(seq), 0) from journal",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let digest_hex: Option<String> = if journal_head_seq > 0 {
        conn.query_row(
            "select lower(hex(digest)) from journal where seq=?1",
            [journal_head_seq],
            |r| r.get(0),
        )
        .ok()
    } else {
        None
    };
    Ok(SilianDbSealSummary {
        user_version,
        journal_rows,
        journal_head_seq,
        journal_head_digest_hex: digest_hex,
    })
}

fn online_backup_sqlite(src: &Path, dst: &Path) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if dst.exists() {
        fs::remove_file(dst)?;
    }
    let src_conn = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    src_conn.busy_timeout(Duration::from_secs(5))?;
    let mut dst_conn = Connection::open(dst)?;
    dst_conn.busy_timeout(Duration::from_secs(5))?;
    // Fresh temporary backup file: disable journaling/fsync during copy, then verify via PRAGMA integrity_check.
    dst_conn.execute_batch(
        "PRAGMA synchronous=OFF; PRAGMA journal_mode=OFF; PRAGMA temp_store=MEMORY;",
    )?;
    {
        let backup = Backup::new(&src_conn, &mut dst_conn)?;
        backup.run_to_completion(
            BACKUP_PAGES_PER_STEP,
            Duration::from_millis(BACKUP_STEP_PAUSE_MS),
            None,
        )?;
    }
    drop(dst_conn);
    drop(src_conn);
    set_owner_only_file(dst);
    run_integrity_check(dst)
}

fn push_manifest_entry(
    out_root: &Path,
    dst: &Path,
    kind: &str,
    integrity_check: Option<String>,
    entries: &mut Vec<BackupManifestFile>,
) -> Result<(), Box<dyn std::error::Error>> {
    let rel = dst
        .strip_prefix(out_root)
        .map_err(|_| "backup file outside output root")?;
    let rel_str = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    let (bytes, sha256) = sha256_file(dst)?;
    entries.push(BackupManifestFile {
        path: rel_str,
        kind: kind.to_owned(),
        bytes,
        sha256,
        integrity_check,
    });
    Ok(())
}

fn walk_plugin_data_dir(
    src_root: &Path,
    src_dir: &Path,
    dst_root: &Path,
    out_root: &Path,
    entries: &mut Vec<BackupManifestFile>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut dir_entries: Vec<PathBuf> = fs::read_dir(src_dir)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|e| e.path())
        .collect();
    dir_entries.sort();
    for path in dir_entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if meta.is_dir() {
            if is_skipped_dir_name(name) {
                continue;
            }
            walk_plugin_data_dir(src_root, &path, dst_root, out_root, entries)?;
        } else if meta.is_file() {
            if is_sqlite_sidecar(&path) {
                continue;
            }
            let rel = path
                .strip_prefix(src_root)
                .map_err(|_| "plugin file outside plugin root")?;
            let dst = dst_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if is_sqlite_path(&path) {
                let ic = online_backup_sqlite(&path, &dst)?;
                push_manifest_entry(out_root, &dst, "sqlite", Some(ic), entries)?;
            } else {
                fs::copy(&path, &dst)?;
                set_owner_only_file(&dst);
                push_manifest_entry(out_root, &dst, "asset", None, entries)?;
            }
        }
    }
    Ok(())
}

fn copy_dir_tree_files(
    src_root: &Path,
    src_dir: &Path,
    dst_root: &Path,
    out_root: &Path,
    kind: &str,
    entries: &mut Vec<BackupManifestFile>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut dir_entries: Vec<PathBuf> = fs::read_dir(src_dir)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|e| e.path())
        .collect();
    dir_entries.sort();
    for path in dir_entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if meta.is_dir() {
            if is_skipped_dir_name(name) {
                continue;
            }
            copy_dir_tree_files(src_root, &path, dst_root, out_root, kind, entries)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(src_root)
                .map_err(|_| "asset outside source root")?;
            let dst = dst_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&path, &dst)?;
            set_owner_only_file(&dst);
            push_manifest_entry(out_root, &dst, kind, None, entries)?;
        }
    }
    Ok(())
}

fn copy_knowledge_md_files(
    src_root: &Path,
    src_dir: &Path,
    dst_root: &Path,
    out_root: &Path,
    entries: &mut Vec<BackupManifestFile>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut dir_entries: Vec<PathBuf> = fs::read_dir(src_dir)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|e| e.path())
        .collect();
    dir_entries.sort();
    for path in dir_entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if meta.is_dir() {
            if name.starts_with('.') || is_skipped_dir_name(name) {
                continue;
            }
            copy_knowledge_md_files(src_root, &path, dst_root, out_root, entries)?;
        } else if meta.is_file() {
            if name.starts_with('.') || name.to_ascii_lowercase().ends_with(".tmp") {
                continue;
            }
            let is_md = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"));
            if !is_md {
                continue;
            }
            let rel = path
                .strip_prefix(src_root)
                .map_err(|_| "knowledge file outside knowledge root")?;
            let dst = dst_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&path, &dst)?;
            set_owner_only_file(&dst);
            push_manifest_entry(out_root, &dst, "knowledge", None, entries)?;
        }
    }
    Ok(())
}

fn validate_relative_manifest_path(rel: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let p = Path::new(rel);
    if p.is_absolute() || rel.trim().is_empty() {
        return Err(format!("invalid manifest path: {rel}").into());
    }
    let mut clean = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            _ => return Err(format!("unsafe manifest path traversal: {rel}").into()),
        }
    }
    Ok(clean)
}

/// Create a WAL-safe, integrity-checked snapshot of a Silian data directory (and optional config dir).
pub fn create_backup_snapshot(
    data_dir: &Path,
    out_dir: &Path,
    opts: &BackupSnapshotOptions,
) -> Result<BackupManifest, Box<dyn std::error::Error>> {
    if out_dir.exists() {
        let mut iter = fs::read_dir(out_dir)?;
        if iter.next().is_some() {
            return Err(format!(
                "backup output directory must be empty or non-existent: {}",
                out_dir.display()
            )
            .into());
        }
    } else {
        fs::create_dir_all(out_dir)?;
    }
    set_owner_only_dir(out_dir);

    let main_src = data_dir.join("silian.db");
    if !main_src.is_file() {
        return Err(format!("missing silian.db in {}", data_dir.display()).into());
    }

    let mut entries: Vec<BackupManifestFile> = Vec::new();

    // 1. WAL-safe online backup of authoritative silian.db + integrity check + journal seal summary.
    let main_dst = out_dir.join("silian-db").join("silian.db");
    let main_ic = online_backup_sqlite(&main_src, &main_dst)?;
    let seal = read_silian_db_seal(&main_dst)?;
    push_manifest_entry(out_dir, &main_dst, "sqlite", Some(main_ic), &mut entries)?;

    // 2. WAL-safe online backup of all plugin SQLite DBs and non-cache plugin assets.
    let plugins_src = data_dir.join("plugins").join("data");
    if plugins_src.is_dir() {
        let plugins_dst = out_dir.join("silian-db").join("plugins").join("data");
        walk_plugin_data_dir(
            &plugins_src,
            &plugins_src,
            &plugins_dst,
            out_dir,
            &mut entries,
        )?;
    }

    // 2b. External read-only knowledge base markdown rule files (`knowledge/**/*.md`, excluding `.tmp`).
    let knowledge_src = data_dir.join("knowledge");
    if let Ok(meta) = fs::symlink_metadata(&knowledge_src)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        let knowledge_dst = out_dir.join("silian-db").join("knowledge");
        copy_knowledge_md_files(
            &knowledge_src,
            &knowledge_src,
            &knowledge_dst,
            out_dir,
            &mut entries,
        )?;
    }

    // 3. Optional master.key secret isolation: strictly excluded unless opts.include_secrets == true.
    let master_key_src = data_dir.join("master.key");
    if opts.include_secrets
        && let Ok(meta) = fs::symlink_metadata(&master_key_src)
        && !meta.file_type().is_symlink()
        && meta.is_file()
    {
        let secrets_dst = out_dir.join("secrets");
        fs::create_dir_all(&secrets_dst)?;
        set_owner_only_dir(&secrets_dst);
        let mk_dst = secrets_dst.join("master.key");
        fs::copy(&master_key_src, &mk_dst)?;
        set_owner_only_file(&mk_dst);
        push_manifest_entry(out_dir, &mk_dst, "secret", None, &mut entries)?;
    }

    // 4. Optional instance config & asset snapshot (excludes .env secrets unless explicitly opted in).
    if let Some(cfg_dir) = &opts.config_dir
        && cfg_dir.is_dir()
    {
        let cfg_dst = out_dir.join("config");
        let mut top_entries: Vec<PathBuf> = fs::read_dir(cfg_dir)?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|e| e.path())
            .collect();
        top_entries.sort();
        for path in top_entries {
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if meta.is_file() {
                let is_toml = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
                let is_secret_env = name == ".env" || name.ends_with(".env");
                if is_toml || (opts.include_secrets && is_secret_env) {
                    fs::create_dir_all(&cfg_dst)?;
                    let dst = cfg_dst.join(name);
                    fs::copy(&path, &dst)?;
                    set_owner_only_file(&dst);
                    let kind = if is_secret_env { "secret" } else { "config" };
                    push_manifest_entry(out_dir, &dst, kind, None, &mut entries)?;
                }
            } else if meta.is_dir() && (name == "assets" || name == "personas" || name == "worlds")
            {
                let sub_dst = out_dir.join(name);
                copy_dir_tree_files(&path, &path, &sub_dst, out_dir, "asset", &mut entries)?;
            }
        }
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let sqlite_count = entries.iter().filter(|e| e.kind == "sqlite").count();
    let total_bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    let manifest = BackupManifest {
        format_version: BACKUP_FORMAT_VERSION,
        created_at_ms: now_unix_ms(),
        sqlite_count,
        file_count: entries.len(),
        total_bytes,
        includes_secrets: opts.include_secrets,
        silian_db_seal: Some(seal),
        files: entries,
    };

    let manifest_path = out_dir.join("manifest.json");
    let raw = serde_json::to_string_pretty(&manifest)?;
    fs::write(&manifest_path, raw)?;
    set_owner_only_file(&manifest_path);

    Ok(manifest)
}

/// Verify an existing snapshot directory against its `manifest.json` (SHA-256 + byte size + SQLite integrity_check).
pub fn verify_backup_snapshot(
    snapshot_dir: &Path,
) -> Result<BackupVerifyReport, Box<dyn std::error::Error>> {
    let manifest_path = snapshot_dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path)?;
    let manifest: BackupManifest = serde_json::from_str(&raw)?;
    if manifest.format_version != BACKUP_FORMAT_VERSION {
        return Err(format!(
            "unsupported backup manifest format_version: {}",
            manifest.format_version
        )
        .into());
    }

    let mut checked_files = 0usize;
    let mut checked_sqlite = 0usize;
    let mut total_bytes = 0u64;

    for item in &manifest.files {
        let rel = validate_relative_manifest_path(&item.path)?;
        let full = snapshot_dir.join(rel);
        if !full.is_file() {
            return Err(format!("missing file in snapshot: {}", item.path).into());
        }
        let (actual_bytes, actual_sha) = sha256_file(&full)?;
        if actual_bytes != item.bytes {
            return Err(format!(
                "size mismatch for {}: expected {}, got {}",
                item.path, item.bytes, actual_bytes
            )
            .into());
        }
        if actual_sha != item.sha256 {
            return Err(format!(
                "sha256 mismatch for {}: expected {}, got {}",
                item.path, item.sha256, actual_sha
            )
            .into());
        }
        if item.kind == "sqlite" {
            let _ = run_integrity_check(&full)?;
            checked_sqlite += 1;
        }
        checked_files += 1;
        total_bytes = total_bytes.saturating_add(actual_bytes);
    }

    if checked_files != manifest.file_count || checked_sqlite != manifest.sqlite_count {
        return Err("manifest file/sqlite count mismatch".into());
    }

    Ok(BackupVerifyReport {
        ok: true,
        format_version: manifest.format_version,
        checked_files,
        checked_sqlite,
        total_bytes,
        silian_db_seal: manifest.silian_db_seal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    #[test]
    fn ops_01_wal_online_backup_snapshot_verify_and_tamper_detection() {
        let root =
            std::env::temp_dir().join(format!("silian-ops01-{}", uuid::Uuid::new_v4().simple()));
        let data_dir = root.join("silian-db");
        let cfg_dir = root.join("config");
        fs::create_dir_all(data_dir.join("plugins/data/plugin-demo")).unwrap();
        fs::create_dir_all(data_dir.join("plugins/data/plugin-draw/drawings")).unwrap();
        fs::create_dir_all(data_dir.join("plugins/data/plugin-draw/cache")).unwrap();
        fs::create_dir_all(&cfg_dir).unwrap();

        // Keep Store open so silian.db is actively held in WAL mode during backup!
        let _store = Store::open(&data_dir).unwrap();

        // Create a live WAL-mode plugin SQLite DB with uncommitted WAL data.
        let plug_db = data_dir.join("plugins/data/plugin-demo/demo.db");
        let pconn = Connection::open(&plug_db).unwrap();
        pconn
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE bindings(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                 INSERT INTO bindings VALUES(1, 'test-role');",
            )
            .unwrap();
        fs::write(
            data_dir.join("plugins/data/plugin-draw/drawings/sample.png"),
            b"png-bytes",
        )
        .unwrap();
        fs::write(
            data_dir.join("plugins/data/plugin-draw/cache/skip.tmp"),
            b"ephemeral",
        )
        .unwrap();
        fs::write(cfg_dir.join("silian.toml"), "enabled = true\n").unwrap();
        fs::write(cfg_dir.join(".env"), "SECRET_KEY=supersecret\n").unwrap();

        // 1. Default snapshot excludes .env secrets and cache/, backs up both live WAL SQLite DBs.
        let snap1 = root.join("snap-no-secrets");
        let m1 = create_backup_snapshot(
            &data_dir,
            &snap1,
            &BackupSnapshotOptions {
                config_dir: Some(cfg_dir.clone()),
                include_secrets: false,
            },
        )
        .unwrap();
        assert_eq!(m1.sqlite_count, 2);
        assert!(
            m1.silian_db_seal
                .as_ref()
                .is_some_and(|s| s.user_version >= 18)
        );
        assert!(m1.files.iter().any(|f| f.path == "silian-db/silian.db"));
        assert!(
            m1.files
                .iter()
                .any(|f| f.path == "silian-db/plugins/data/plugin-demo/demo.db")
        );
        assert!(
            m1.files
                .iter()
                .any(|f| f.path == "silian-db/plugins/data/plugin-draw/drawings/sample.png")
        );
        assert!(m1.files.iter().any(|f| f.path == "config/silian.toml"));
        assert!(
            !m1.files.iter().any(|f| f.path.contains(".env")),
            "secrets must be excluded when include_secrets=false"
        );
        assert!(
            !m1.files.iter().any(|f| f.path.contains("cache")),
            "ephemeral cache dir must be excluded"
        );

        // Verify backed-up plugin DB actually contains WAL-inserted row!
        let check_conn =
            Connection::open(snap1.join("silian-db/plugins/data/plugin-demo/demo.db")).unwrap();
        let role_name: String = check_conn
            .query_row("select name from bindings where id=1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(role_name, "test-role");
        drop(check_conn);

        // 2. Offline verify succeeds cleanly.
        let rep = verify_backup_snapshot(&snap1).unwrap();
        assert!(rep.ok);
        assert_eq!(rep.checked_sqlite, 2);
        assert_eq!(rep.checked_files, m1.file_count);

        // 3. Tampering with any file MUST fail verify!
        fs::write(snap1.join("config/silian.toml"), "enabled = false\n").unwrap();
        assert!(
            verify_backup_snapshot(&snap1).is_err(),
            "tampered snapshot file must fail SHA-256 verification"
        );

        // 4. Opt-in include_secrets=true includes .env as kind='secret'.
        let snap2 = root.join("snap-with-secrets");
        let m2 = create_backup_snapshot(
            &data_dir,
            &snap2,
            &BackupSnapshotOptions {
                config_dir: Some(cfg_dir),
                include_secrets: true,
            },
        )
        .unwrap();
        assert!(
            m2.files
                .iter()
                .any(|f| f.path == "config/.env" && f.kind == "secret")
        );
        assert!(verify_backup_snapshot(&snap2).unwrap().ok);

        drop(pconn);
        drop(_store);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn m1_ac2_backup_excludes_master_key_by_default_and_includes_with_opt_in() {
        let root = std::env::temp_dir().join(format!(
            "silian-m1-mk-backup-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let data_dir = root.join("silian-db");
        fs::create_dir_all(&data_dir).unwrap();
        let _store = Store::open(&data_dir).unwrap();
        fs::write(
            data_dir.join("master.key"),
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n",
        )
        .unwrap();

        let snap_default = root.join("snap-default");
        let m_def = create_backup_snapshot(
            &data_dir,
            &snap_default,
            &BackupSnapshotOptions {
                config_dir: None,
                include_secrets: false,
            },
        )
        .unwrap();
        assert!(!m_def.includes_secrets);
        assert!(!snap_default.join("secrets/master.key").exists());
        assert!(!m_def.files.iter().any(|f| f.path.contains("master.key")));
        assert!(verify_backup_snapshot(&snap_default).unwrap().ok);

        let snap_sec = root.join("snap-secrets");
        let m_sec = create_backup_snapshot(
            &data_dir,
            &snap_sec,
            &BackupSnapshotOptions {
                config_dir: None,
                include_secrets: true,
            },
        )
        .unwrap();
        assert!(m_sec.includes_secrets);
        assert!(snap_sec.join("secrets/master.key").is_file());
        assert!(
            m_sec
                .files
                .iter()
                .any(|f| f.path == "secrets/master.key" && f.kind == "secret")
        );
        assert!(verify_backup_snapshot(&snap_sec).unwrap().ok);

        drop(_store);
        let _ = fs::remove_dir_all(&root);
    }
}

//! Offline acceptance tests for Phase B `plugin-runtime` (`v17`):
//! - PL-01: v16 -> v17 additive migration, zero ALTER TABLE, history/restore roundtrip,
//!   `plugin_configs` admin override preservation, `plugin_state`, `plugin_audits`,
//!   generic `is_plugin_feature_enabled`, and `presence_snapshot_for_plugin`.

use super::*;
use rusqlite::Connection;
use serde_json::json;
use silian_protocol::{
    AdminPluginAuditsQuery, ExternalActivityLockReq, PluginEntryConfig, PluginHotConfigUpdate,
    PluginKind, PluginTransport,
};
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "silian-pl-store-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn scalar<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    let c = store.db.lock().unwrap();
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// PL-01: Existing v16 DB upgrades losslessly to v17 with zero ALTER TABLE / DROP TABLE,
/// tracks all 3 new tables in `V17_TABLES`, and survives `seal_memory` + `restore_memory`.
#[test]
fn pl_01_v16_to_v17_migration_and_restore_roundtrip() {
    let v17_sql = include_str!("v17.sql");
    let upper = v17_sql.to_ascii_uppercase();
    assert!(
        !upper.contains("ALTER TABLE"),
        "v17.sql must be strictly additive (zero ALTER TABLE)"
    );
    assert!(
        !upper.contains("DROP TABLE"),
        "v17.sql must be strictly additive (zero DROP TABLE)"
    );

    let dir = temp_dir("mig");
    let db_path = dir.join("silian.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("schema.sql")).unwrap();
        for sql in [
            include_str!("v2.sql"),
            include_str!("v3.sql"),
            include_str!("v4.sql"),
            include_str!("v5.sql"),
            include_str!("v6.sql"),
            include_str!("v7.sql"),
            include_str!("v8.sql"),
            include_str!("v9.sql"),
            include_str!("v10.sql"),
            include_str!("v11.sql"),
            include_str!("v12.sql"),
            include_str!("v13.sql"),
            include_str!("v14.sql"),
            include_str!("v15.sql"),
            include_str!("v16.sql"),
        ] {
            conn.execute_batch(sql).unwrap();
        }
        let tx = conn.unchecked_transaction().unwrap();
        history::baseline(&tx).unwrap();
        tx.commit().unwrap();
        let ver: i64 = conn
            .query_row("pragma user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 16);
    }

    let backup_v16 = temp_dir("backup-v16");
    std::fs::copy(&db_path, backup_v16.join("silian.db")).unwrap();

    let store = Store::open(&dir).unwrap();
    assert_eq!(
        scalar::<i64>(&store, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );
    for tbl in ["plugin_configs", "plugin_state", "plugin_audits"] {
        let exists: i64 = store
            .db
            .lock()
            .unwrap()
            .query_row(
                "select exists(select 1 from sqlite_master where type='table' and name=?1)",
                [tbl],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(exists, 1, "missing v17 table {tbl}");
    }

    // Seed from startup config, then hot-override via admin; re-seeding from startup must preserve admin override!
    let startup_entry = PluginEntryConfig {
        id: "demo-sidecar".into(),
        enabled: true,
        kind: PluginKind::Sidecar,
        transport: PluginTransport::ManagedStdio,
        command: Some("python3".into()),
        timeout_ms: 8_000,
        settings: json!({ "mode": "initial" }),
        ..PluginEntryConfig::default()
    };
    let seeded = store
        .seed_plugin_config_from_startup(&startup_entry, 1_000)
        .unwrap();
    assert_eq!(seeded.updated_by, "config");
    assert_eq!(seeded.timeout_ms, 8_000);

    let admin_patch = PluginHotConfigUpdate {
        enabled: true,
        requires_feature: Some("demo_feat".into()),
        timeout_ms: 12_000,
        context_hook_enabled: true,
        context_timeout_ms: 1_200,
        tick_interval_ms: 30_000,
        settings: json!({ "mode": "admin_override" }),
    };
    let saved = store
        .save_plugin_hot_config("demo-sidecar", &admin_patch, "admin", 2_000)
        .unwrap();
    assert_eq!(saved.updated_by, "admin");
    assert_eq!(saved.timeout_ms, 12_000);

    let after_reseed = store
        .seed_plugin_config_from_startup(&startup_entry, 3_000)
        .unwrap();
    assert_eq!(after_reseed.updated_by, "admin");
    assert_eq!(after_reseed.timeout_ms, 12_000);
    assert_eq!(after_reseed.settings["mode"], json!("admin_override"));

    store
        .upsert_plugin_state(&PluginStateRow {
            plugin_id: "demo-sidecar".into(),
            kind: "sidecar".into(),
            transport: "managed_stdio".into(),
            status: "running".into(),
            pid: Some(4242),
            restart_count: 1,
            last_health_ms: 3_500,
            last_error: None,
            updated_at: 3_500,
        })
        .unwrap();
    store
        .record_plugin_audit(&PluginAuditEntry {
            audit_id: "pa-restore-1".into(),
            plugin_id: "demo-sidecar".into(),
            event: "start".into(),
            status: "ok".into(),
            detail: "tools=2 cmds=1".into(),
            elapsed_ms: 45,
            created_at: 3_500,
        })
        .unwrap();

    // Generic feature gate lookup: absent -> fail-closed false; global '*' -> fallback; local overrides global.
    assert!(
        !store
            .is_plugin_feature_enabled("dm-a", "demo_feat")
            .unwrap()
    );
    store
        .set_feature_gate_for_conv("*", "demo_feat", true, 4_000)
        .unwrap();
    assert!(
        store
            .is_plugin_feature_enabled("dm-a", "demo_feat")
            .unwrap()
    );
    store
        .set_feature_gate_for_conv("dm-a", "demo_feat", false, 4_100)
        .unwrap();
    assert!(
        !store
            .is_plugin_feature_enabled("dm-a", "demo_feat")
            .unwrap()
    );
    assert!(
        store
            .is_plugin_feature_enabled("dm-b", "demo_feat")
            .unwrap()
    );

    // Presence snapshot reflects active external activity lock.
    let snap_idle = store.presence_snapshot_for_plugin(5_000).unwrap();
    assert_eq!(snap_idle.presence, "idle");
    assert!(snap_idle.active_external_lock.is_none());

    store
        .admin_acquire_external_activity_lock(
            &ExternalActivityLockReq {
                lock_id: "lock-pl-1".into(),
                source: "plugin:demo-sidecar".into(),
                title: "sandbox_session".into(),
                location_id: None,
                interruptibility: "hard_busy".into(),
                ttl_ms: 60_000,
                share_summary: "忙着处理任务".into(),
            },
            5_100,
        )
        .unwrap();
    let snap_busy = store.presence_snapshot_for_plugin(5_200).unwrap();
    assert_eq!(snap_busy.presence, "hard_busy");
    assert_eq!(snap_busy.active_external_lock.as_deref(), Some("lock-pl-1"));
    assert_eq!(
        snap_busy.current_activity.as_deref(),
        Some("sandbox_session")
    );

    drop(store);

    // Seal & restore from v16 backup + tail + seal -> v17 authoritative rows preserved!
    let tail_dir = temp_dir("tail");
    let tail = tail_dir.join("tail.ndjson");
    let seal = tail_dir.join("seal.json");
    let seal_json = Store::seal_memory(&dir, Some(&tail)).unwrap();
    std::fs::write(&seal, &seal_json).unwrap();

    let restore_dir = temp_dir("restore");
    let _ = std::fs::remove_dir_all(&restore_dir);
    Store::restore_memory(&restore_dir, &backup_v16, &tail, &seal).unwrap();
    let rstore = Store::open(&restore_dir).unwrap();
    assert_eq!(
        scalar::<i64>(&rstore, "pragma user_version"),
        CURRENT_SCHEMA_VERSION
    );

    let rcfg = rstore.load_plugin_config("demo-sidecar").unwrap().unwrap();
    assert_eq!(rcfg.timeout_ms, 12_000);
    assert_eq!(rcfg.updated_by, "admin");
    assert_eq!(rcfg.settings["mode"], json!("admin_override"));

    let states = rstore.list_plugin_states().unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].pid, Some(4242));
    assert_eq!(states[0].restart_count, 1);

    let audits = rstore
        .query_plugin_audits(&AdminPluginAuditsQuery {
            plugin_id: Some("demo-sidecar".into()),
            event: Some("start".into()),
            limit: Some(10),
        })
        .unwrap();
    assert_eq!(audits["audits"].as_array().unwrap().len(), 1);
    assert_eq!(audits["audits"][0]["audit_id"], json!("pa-restore-1"));

    drop(rstore);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(backup_v16);
    let _ = std::fs::remove_dir_all(tail_dir);
    let _ = std::fs::remove_dir_all(restore_dir);
}

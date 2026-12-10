mod admin_sessions;
mod admin_store;
mod backup;
mod channel_native;
mod delivery;
mod group_metadata;
mod history;
mod import;
mod knowledge;
mod life_parity;
mod living_self;
mod memory;
mod memory_infra;
mod migration;
mod mood_protection;
mod onebot;
mod plugin;
mod proactive_companion;
mod providers;
mod restore;
mod runtime_settings;
mod vision;
mod visual_assets;
mod world;
mod world_life;

pub use backup::{
    BackupManifest, BackupManifestFile, BackupSnapshotOptions, BackupVerifyReport,
    SilianDbSealSummary, create_backup_snapshot, verify_backup_snapshot,
};
pub use channel_native::{ChannelAdminAuditEntry, SocialFeedAuditEntry};
pub use group_metadata::GroupMetadataRecord;
pub use history::JournalCompactionReport;
pub use knowledge::KbStoreError;
pub use life_parity::LifeParityStepOutcome;
pub use memory_infra::{ConsolidationCandidate, DecayMaintenanceStats, ReindexStepResult};
pub use plugin::{
    PluginAuditEntry, PluginCommandContext, PluginCommandMentionRow, PluginConfigRow,
    PluginStateRow, StorePresenceSnapshot,
};
pub use proactive_companion::ProactiveStepOutcome;
pub use runtime_settings::RuntimeSettingRow;
pub use vision::RecentConversationMediaRow;
pub use visual_assets::StoreVisualReference;
pub use world_life::WeatherRefreshTarget;

/// Returns whether a slash command is handled as a built-in business command
/// (such as owner feature toggles `/占卜 开|关|状态`, `/群管 开|关|状态`, `/开启`, `/关闭`).
pub fn is_business_command_text(text: &str) -> bool {
    migration::is_business_command(text)
}

mod decision;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use silian_kernel::InboxStore;
use silian_protocol::*;
use std::{
    fs::File,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use uuid::Uuid;

pub struct Store {
    internal_grants: std::collections::BTreeMap<String, Vec<String>>,
    membership: Option<Arc<dyn silian_policy::Membership + Send + Sync>>,
    group_sync: Mutex<std::collections::BTreeMap<String, onebot::GroupSyncState>>,
    onebot_routes: Mutex<std::collections::BTreeMap<Route, onebot::OneBotRoutePolicy>>,
    typing_status: Mutex<std::collections::BTreeMap<String, (bool, i64)>>,
    group_decline_until: Mutex<std::collections::BTreeMap<String, i64>>,
    input_addressing: Mutex<std::collections::BTreeMap<String, silian_world::GroupAddressing>>,
    actor_rate_window: Mutex<std::collections::BTreeMap<(String, String), Vec<i64>>>,
    private_nicks: Mutex<std::collections::BTreeMap<String, String>>,
    heartbeat_last_persisted: Mutex<std::collections::BTreeMap<(String, String, u64), i64>>,
    unauth_last_recorded: Mutex<std::collections::BTreeMap<(String, String, String, String), i64>>,
    unauth_req_last_recorded:
        Mutex<std::collections::BTreeMap<(String, String, String, String), i64>>,
    delivery_retry_after: Mutex<std::collections::BTreeMap<String, i64>>,
    pending_member_refreshes: Mutex<Vec<String>>,
    debug_conversations: Mutex<std::collections::BTreeSet<String>>,
    hybrid_prefilter_k: AtomicUsize,
    memory_cfg: Mutex<MemoryInfraConfig>,
    cache: Mutex<memory::MemoryCache>,
    db: Mutex<Connection>,
    data_dir: std::path::PathBuf,
    term: i64,
    _lock: File,
}
fn db<T>(r: rusqlite::Result<T>) -> Result<T, Error> {
    r.map_err(|_| Error::Unavailable)
}
fn uid() -> String {
    Uuid::new_v4().to_string()
}
impl Store {
    pub(crate) fn record_private_nick(&self, actor: &str, nick: &str) {
        let trimmed = nick.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(mut map) = self.private_nicks.lock() {
            if map.len() >= 4096 && !map.contains_key(actor) {
                map.clear();
            }
            map.insert(actor.to_owned(), trimmed.to_owned());
        }
    }

    pub(crate) fn lookup_private_nick(&self, actor: &str) -> Option<String> {
        self.private_nicks
            .lock()
            .ok()
            .and_then(|m| m.get(actor).cloned())
    }

    /// Return the active typing deadline for `conv` when `typing == true`, `event_ts <= now`,
    /// and `now - event_ts < extend_ms.max(3_500)`. Returns `None` if inactive or expired.
    pub fn active_typing_deadline(&self, conv: &str, now: i64, extend_ms: i64) -> Option<i64> {
        let ttl = extend_ms.max(3_500);
        let (typing, event_ts) = self
            .typing_status
            .lock()
            .ok()
            .and_then(|map| map.get(conv).copied())?;
        if typing && event_ts <= now && now.saturating_sub(event_ts) < ttl {
            Some(event_ts.saturating_add(ttl))
        } else {
            None
        }
    }

    /// Snapshot all currently active (`typing == true`) conversation typing timestamps
    /// (`conv -> event_ts`). Call BEFORE opening a SQLite write transaction so the
    /// `typing_status` lock is never nested inside the DB lock.
    pub fn snapshot_active_typing(&self) -> std::collections::BTreeMap<String, i64> {
        self.typing_status
            .lock()
            .map(|map| {
                map.iter()
                    .filter(|&(_, &(typing, _))| typing)
                    .map(|(conv, &(_, ts))| (conv.clone(), ts))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn with_membership(
        mut self,
        verifier: Arc<dyn silian_policy::Membership + Send + Sync>,
    ) -> Self {
        self.membership = Some(verifier);
        self
    }

    pub fn open(dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(dir)?;
        let internal_grants = match std::fs::read(dir.join("memory-internal-grants.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e.into()),
        };
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("writer.lock"))?;
        lock.try_lock()?;
        let mut conn = Connection::open(dir.join("silian.db"))?;
        conn.execute_batch("pragma busy_timeout=5000;")?;
        let version: i64 = conn.query_row("pragma user_version", [], |r| r.get(0))?;
        let empty: bool =
            conn.query_row("select not exists(select 1 from sqlite_schema)", [], |r| {
                r.get(0)
            })?;
        if !(matches!(version, 1..=24) || version == 0 && empty) {
            return Err("unsupported database format".into());
        }
        if conn.query_row("pragma integrity_check", [], |r| r.get::<_, String>(0))? != "ok" {
            return Err("database integrity check failed".into());
        }
        if version == 0 && empty {
            conn.execute_batch("pragma auto_vacuum=incremental;")?;
        }
        // v4 migration rebuilds `events` to allow nullable input_id for proactive messages while
        // preserving rowids; SQLite requires foreign_keys=off outside the transaction for table drop,
        // and we enforce pragma_foreign_key_check before committing and re-enable foreign_keys=on after.
        if version < 4 {
            conn.execute_batch("pragma foreign_keys=off;")?;
        } else {
            conn.execute_batch("pragma foreign_keys=on;")?;
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if version == 0 {
            tx.execute_batch(include_str!("schema.sql"))?;
        }
        let reference = Connection::open_in_memory()?;
        reference.execute_batch(include_str!("schema.sql"))?;
        fn schema(c: &Connection) -> rusqlite::Result<Vec<String>> {
            c.prepare("select sql from sqlite_schema where sql is not null order by type,name")?
                .query_map([], |r| r.get(0))?
                .collect()
        }
        if version < 2 {
            let replay = schema(&tx)? != schema(&reference)?;
            if replay {
                reference.execute_batch(include_str!("v1-replay.sql"))?;
                if schema(&tx)? != schema(&reference)? {
                    return Err("unsupported v1 schema".into());
                }
            }
            let invalid: bool = tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)
                or exists(select 1 from inbox i where not exists(select 1 from events e
                    where e.input_id=i.input_id and e.conversation=i.conversation and e.kind='user_message'))
                or exists(select 1 from conversations c where c.head<>(select count(*) from events e where e.conversation=c.id)
                    or c.head<>coalesce((select max(seq) from events e where e.conversation=c.id),0))
                or exists(select 1 from events where seq<1)",
                [],
                |r| r.get(0),
            )?;
            if invalid {
                return Err("Corrupt: v1 event references".into());
            }
            tx.execute_batch(include_str!("v2.sql"))?;
            if replay {
                tx.execute_batch(
                    "insert into turns(id,input,state,reply,decision_version) select id,input,state,reply,rowid from replay_turns;
                    update revisions set basis=(select coalesce(max(decision_version),0) from turns);
                    insert into turn_inputs select * from replay_inputs;
                    insert into delivery(action,message,state) select action,message,'local' from local_outbox;
                    drop table local_outbox;drop table replay_inputs;drop table replay_turns;",
                )?;
            }
            history::baseline(&tx)?;
        } else {
            reference.execute_batch(include_str!("v2.sql"))?;
            if version >= 3 {
                reference.execute_batch(include_str!("v3.sql"))?;
            }
            if version >= 4 {
                reference.execute_batch(include_str!("v4.sql"))?;
            }
            if version >= 5 {
                reference.execute_batch(include_str!("v5.sql"))?;
            }
            if version >= 6 {
                reference.execute_batch(include_str!("v6.sql"))?;
            }
            if version >= 7 {
                reference.execute_batch(include_str!("v7.sql"))?;
            }
            if version >= 8 {
                reference.execute_batch(include_str!("v8.sql"))?;
            }
            if version >= 9 {
                reference.execute_batch(include_str!("v9.sql"))?;
            }
            if version >= 10 {
                reference.execute_batch(include_str!("v10.sql"))?;
            }
            if version >= 11 {
                reference.execute_batch(include_str!("v11.sql"))?;
            }
            if version >= 12 {
                reference.execute_batch(include_str!("v12.sql"))?;
            }
            if version >= 13 {
                reference.execute_batch(include_str!("v13.sql"))?;
            }
            if version >= 14 {
                reference.execute_batch(include_str!("v14.sql"))?;
            }
            if version >= 15 {
                reference.execute_batch(include_str!("v15.sql"))?;
            }
            if version >= 16 {
                reference.execute_batch(include_str!("v16.sql"))?;
            }
            if version >= 17 {
                reference.execute_batch(include_str!("v17.sql"))?;
            }
            if version >= 18 {
                reference.execute_batch(include_str!("v18.sql"))?;
            }
            if version >= 19 {
                reference.execute_batch(include_str!("v19.sql"))?;
            }
            if version >= 20 {
                reference.execute_batch(include_str!("v20.sql"))?;
            }
            if version >= 21 {
                reference.execute_batch(include_str!("v21.sql"))?;
            }
            if version >= 22 {
                reference.execute_batch(include_str!("v22.sql"))?;
            }
            if version >= 23 {
                reference.execute_batch(include_str!("v23.sql"))?;
            }
            if version >= 24 {
                reference.execute_batch(include_str!("v24.sql"))?;
            }
            if schema(&tx)? != schema(&reference)? {
                return Err("unsupported database schema".into());
            }
        }
        if tx.query_row(
            "select exists(select 1 from pragma_foreign_key_check)",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Err("Corrupt: foreign key".into());
        }
        let needs_space_reclaim = decision::recover(&tx)?;
        if version < 3 {
            tx.execute_batch(include_str!("v3.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":3,"instance":uid()}))
                .map_err(|_| "memory migration journal failed")?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("v4.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":4,"instance":uid()}))
                .map_err(|_| "world migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v4 foreign key".into());
            }
        }
        if version < 5 {
            tx.execute_batch(include_str!("v5.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":5,"instance":uid()}))
                .map_err(|_| "onebot migration journal failed")?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("v6.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":6,"instance":uid()}))
                .map_err(|_| "p6 migration journal failed")?;
        }
        if version < 7 {
            tx.execute_batch(include_str!("v7.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":7,"instance":uid()}))
                .map_err(|_| "p7 migration journal failed")?;
        }
        if version < 8 {
            tx.execute_batch(include_str!("v8.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":8,"instance":uid()}))
                .map_err(|_| "v8 migration journal failed")?;
        }
        if version < 9 {
            tx.execute_batch(include_str!("v9.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":9,"instance":uid()}))
                .map_err(|_| "v9 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v9 foreign key".into());
            }
        }
        if version < 10 {
            tx.execute_batch(include_str!("v10.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":10,"instance":uid()}))
                .map_err(|_| "v10 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v10 foreign key".into());
            }
        }
        if version < 11 {
            tx.execute_batch(include_str!("v11.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":11,"instance":uid()}))
                .map_err(|_| "v11 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v11 foreign key".into());
            }
        }
        if version < 12 {
            tx.execute_batch(include_str!("v12.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":12,"instance":uid()}))
                .map_err(|_| "v12 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v12 foreign key".into());
            }
        }
        if version < 13 {
            tx.execute_batch(include_str!("v13.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":13,"instance":uid()}))
                .map_err(|_| "v13 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v13 foreign key".into());
            }
        }
        if version < 14 {
            tx.execute_batch(include_str!("v14.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":14,"instance":uid()}))
                .map_err(|_| "v14 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v14 foreign key".into());
            }
        }
        if version < 15 {
            tx.execute_batch(include_str!("v15.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":15,"instance":uid()}))
                .map_err(|_| "v15 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v15 foreign key".into());
            }
        }
        if version < 16 {
            tx.execute_batch(include_str!("v16.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":16,"instance":uid()}))
                .map_err(|_| "v16 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v16 foreign key".into());
            }
        }
        if version < 17 {
            tx.execute_batch(include_str!("v17.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":17,"instance":uid()}))
                .map_err(|_| "v17 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v17 foreign key".into());
            }
        }
        if version < 18 {
            tx.execute_batch(include_str!("v18.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":18,"instance":uid()}))
                .map_err(|_| "v18 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v18 foreign key".into());
            }
        }
        if version < 19 {
            tx.execute_batch(include_str!("v19.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":19,"instance":uid()}))
                .map_err(|_| "v19 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v19 foreign key".into());
            }
        }
        if version < 20 {
            tx.execute_batch(include_str!("v20.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":20,"instance":uid()}))
                .map_err(|_| "v20 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v20 foreign key".into());
            }
        }
        if version < 21 {
            tx.execute_batch(include_str!("v21.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":21,"instance":uid()}))
                .map_err(|_| "v21 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v21 foreign key".into());
            }
        }
        if version < 22 {
            tx.execute_batch(include_str!("v22.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":22,"instance":uid()}))
                .map_err(|_| "v22 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v22 foreign key".into());
            }
        }
        if version < 23 {
            tx.execute_batch(include_str!("v23.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":23,"instance":uid()}))
                .map_err(|_| "v23 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v23 foreign key".into());
            }
        }
        if version < 24 {
            tx.execute_batch(include_str!("v24.sql"))?;
            decision::append(&tx, serde_json::json!({"migration":24,"instance":uid()}))
                .map_err(|_| "v24 migration journal failed")?;
            if tx.query_row(
                "select exists(select 1 from pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )? {
                return Err("Corrupt: v24 foreign key".into());
            }
        }
        history::track(&tx)?;
        if version < 5 {
            Self::backfill_v5_routes(&tx).map_err(|e| format!("v5 backfill failed: {e:?}"))?;
        }
        if version < 9 {
            memory_infra::backfill_v9_in_tx(&tx, 0)
                .map_err(|e| format!("v9 backfill failed: {e:?}"))?;
        }
        if version < 11 {
            world::backfill_v11_in_tx(&tx, 0).map_err(|e| format!("v11 backfill failed: {e:?}"))?;
        }
        let is_migrated: bool = tx.query_row(
            "select exists(select 1 from migration_state where id=1)",
            [],
            |r| r.get(0),
        )?;
        if !is_migrated {
            world::ensure_genesis(&tx).map_err(|e| format!("genesis failed: {e:?}"))?;
        }
        // Recover durable delivery_parts before settling parent delivery rows:
        // - Unsent 'claimed' parts return to 'pending'
        // - In-flight 'sending' parts become 'unknown' (never auto-resent ambiguously)
        // - Segmented parents with no 'unknown' parts keep 'sending' so remaining pending parts resume cleanly!
        tx.execute(
            "update delivery_parts set state='pending' where state='claimed'",
            [],
        )?;
        tx.execute(
            "update delivery_parts set state='unknown' where state='sending'",
            [],
        )?;
        tx.execute(
            "update delivery set state='unknown'
             where state='sending'
               and exists(select 1 from delivery_parts dp where dp.action=delivery.action and dp.state='unknown')",
            [],
        )?;
        tx.execute(
            "update delivery set state='pending'
             where state='claimed'
               and not exists(select 1 from delivery_parts dp where dp.action=delivery.action)",
            [],
        )?;
        tx.execute(
            "update delivery set state='unknown'
             where state='sending'
               and not exists(select 1 from delivery_parts dp where dp.action=delivery.action)",
            [],
        )?;
        let term = tx.query_row(
            "update metadata set writer_term=writer_term+1 where domain='local' returning writer_term",
            [],
            |r| r.get(0),
        )?;
        history::flush(&tx).map_err(|_| "recovery journal failed")?;
        tx.commit()?;
        conn.execute_batch(
            "pragma foreign_keys=on; pragma journal_mode=wal; pragma synchronous=normal; pragma busy_timeout=5000;",
        )?;
        if needs_space_reclaim {
            let _ = reclaim_space_on_conn(&conn, 1_024);
        }
        Ok(Self {
            internal_grants,
            membership: None,
            group_sync: Mutex::new(Default::default()),
            onebot_routes: Mutex::new(Default::default()),
            typing_status: Mutex::new(Default::default()),
            group_decline_until: Mutex::new(Default::default()),
            input_addressing: Mutex::new(Default::default()),
            actor_rate_window: Mutex::new(Default::default()),
            private_nicks: Mutex::new(Default::default()),
            heartbeat_last_persisted: Mutex::new(Default::default()),
            unauth_last_recorded: Mutex::new(Default::default()),
            unauth_req_last_recorded: Mutex::new(Default::default()),
            delivery_retry_after: Mutex::new(Default::default()),
            pending_member_refreshes: Mutex::new(Vec::new()),
            debug_conversations: Mutex::new(Default::default()),
            hybrid_prefilter_k: AtomicUsize::new(24),
            memory_cfg: Mutex::new(MemoryInfraConfig::default()),
            cache: Mutex::new(memory::MemoryCache::default()),
            db: Mutex::new(conn),
            data_dir: dir.to_path_buf(),
            term,
            _lock: lock,
        })
    }

    /// Safely compact the journal by writing a verified compact v3 snapshot at the current head
    /// and pruning journal rows older than `head - retain_tail` (always keeping at least the anchor
    /// row at `head`), followed by space reclamation (`incremental_vacuum` / one-time upgrade to
    /// `auto_vacuum=INCREMENTAL`) and `wal_checkpoint(TRUNCATE)`.
    pub fn compact_journal(
        &self,
        retain_tail: i64,
    ) -> Result<JournalCompactionReport, Box<dyn std::error::Error>> {
        let mut c = self.db.lock().map_err(|_| "store lock poisoned")?;
        compact_journal_on_conn(&mut c, self.term, retain_tail, 1)
    }

    pub fn set_memory_config(&self, cfg: MemoryInfraConfig) {
        self.hybrid_prefilter_k
            .store(cfg.hybrid_prefilter_k.clamp(4, 64), Ordering::SeqCst);
        if let Ok(mut guard) = self.memory_cfg.lock() {
            *guard = cfg;
        }
    }

    pub fn memory_config(&self) -> MemoryInfraConfig {
        let mut cfg = self.memory_cfg.lock().map(|g| *g).unwrap_or_default();
        cfg.hybrid_prefilter_k = self.hybrid_prefilter_k.load(Ordering::SeqCst);
        cfg
    }

    pub fn set_hybrid_prefilter_k(&self, k: usize) {
        let clamped = k.clamp(4, 64);
        self.hybrid_prefilter_k.store(clamped, Ordering::SeqCst);
        if let Ok(mut guard) = self.memory_cfg.lock() {
            guard.hybrid_prefilter_k = clamped;
        }
    }

    pub fn hybrid_prefilter_k(&self) -> usize {
        self.hybrid_prefilter_k.load(Ordering::SeqCst)
    }

    pub fn take_pending_member_refreshes(&self) -> Vec<String> {
        self.pending_member_refreshes
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
    }

    pub(crate) fn queue_member_refresh(&self, group_id: String) {
        if let Ok(mut v) = self.pending_member_refreshes.lock()
            && !v.iter().any(|g| g == &group_id)
        {
            v.push(group_id);
        }
    }

    pub fn is_debug_conversation(&self, conv: &str) -> bool {
        self.debug_conversations
            .lock()
            .map(|set| set.contains(conv))
            .unwrap_or(false)
    }

    pub fn set_debug_conversation(&self, conv: &str, enabled: bool) {
        if let Ok(mut set) = self.debug_conversations.lock() {
            if enabled {
                set.insert(conv.to_owned());
            } else {
                set.remove(conv);
            }
        }
    }
    fn write<T>(&self, f: impl FnOnce(&Transaction) -> Result<T, Error>) -> Result<T, Error> {
        let mut c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(c.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let current: i64 = db(tx.query_row(
            "select writer_term from metadata where domain='local'",
            [],
            |r| r.get(0),
        ))?;
        if current != self.term {
            return Err(Error::Unavailable);
        }
        let result = f(&tx)?;
        let flushed_seq = history::flush(&tx)?;
        db(tx.commit())?;
        if flushed_seq.is_some_and(|s| s > 0 && s % RUNTIME_COMPACT_CHECK_INTERVAL < 4) {
            let should_compact = c
                .query_row("select min(seq), max(seq) from journal", [], |r| {
                    Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
                })
                .ok()
                .and_then(|(lo, hi)| Some(hi?.saturating_sub(lo?).saturating_add(1)))
                .is_some_and(|span| span >= history::AUTO_COMPACT_MIN_ROWS);
            if should_compact {
                match compact_journal_on_conn(
                    &mut c,
                    self.term,
                    history::AUTO_COMPACT_RETAIN_TAIL,
                    1_024,
                ) {
                    Ok(report) if report.compacted => {
                        tracing::info!(
                            deleted_rows = report.deleted_rows,
                            retained_rows = report.retained_rows,
                            floor_seq = report.floor_seq,
                            head_seq = report.head_seq,
                            snapshot_bytes = report.snapshot_bytes,
                            reclaimed_pages = report.reclaimed_pages,
                            "runtime journal compaction completed"
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "runtime journal compaction skipped due to error");
                    }
                }
            }
        }
        Ok(result)
    }
}

const RUNTIME_COMPACT_CHECK_INTERVAL: i64 = 512;

fn compact_journal_on_conn(
    conn: &mut Connection,
    expected_term: i64,
    retain_tail: i64,
    vacuum_min_freelist_pages: i64,
) -> Result<JournalCompactionReport, Box<dyn std::error::Error>> {
    let mut report = {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: i64 = tx.query_row(
            "select writer_term from metadata where domain='local'",
            [],
            |r| r.get(0),
        )?;
        if current != expected_term {
            return Err("writer term mismatch during journal compaction".into());
        }
        let report = history::compact_in_tx(&tx, retain_tail)?;
        tx.commit()?;
        report
    };
    report.reclaimed_pages = reclaim_space_on_conn(conn, vacuum_min_freelist_pages);
    Ok(report)
}

fn reclaim_space_on_conn(conn: &Connection, vacuum_min_freelist_pages: i64) -> i64 {
    let before_pages: i64 = conn
        .query_row("pragma page_count", [], |r| r.get(0))
        .unwrap_or(0);
    let auto_vacuum: i64 = conn
        .query_row("pragma auto_vacuum", [], |r| r.get(0))
        .unwrap_or(0);
    let freelist: i64 = conn
        .query_row("pragma freelist_count", [], |r| r.get(0))
        .unwrap_or(0);

    if auto_vacuum == 2 {
        if freelist > 0
            && let Err(e) = conn.execute_batch("pragma incremental_vacuum;")
        {
            tracing::warn!(error = %e, "SQLite incremental_vacuum failed");
        }
    } else if auto_vacuum == 0 && freelist >= vacuum_min_freelist_pages.max(1) {
        if let Err(e) = conn.execute_batch("pragma auto_vacuum=incremental; vacuum;") {
            tracing::warn!(error = %e, "SQLite one-time incremental auto_vacuum migration failed");
        } else {
            let _ = conn.execute_batch(
                "pragma foreign_keys=on; pragma journal_mode=wal; pragma synchronous=normal; pragma busy_timeout=5000;",
            );
        }
    }

    if let Err(e) = conn.execute_batch("pragma wal_checkpoint(truncate);") {
        tracing::warn!(error = %e, "SQLite wal_checkpoint(truncate) failed");
    }

    let after_pages: i64 = conn
        .query_row("pragma page_count", [], |r| r.get(0))
        .unwrap_or(before_pages);
    before_pages.saturating_sub(after_pages).max(0)
}
fn actor(c: &Connection, token: &str) -> Result<String, Error> {
    db(c.query_row(
        "select actor from credentials where digest=? and revoked=0",
        [&Sha256::digest(token.as_bytes())[..]],
        |r| r.get(0),
    )
    .optional())?
    .ok_or(Error::Unauthorized)
}
impl InboxStore for Store {
    fn issue(&self, actor: ActorId) -> Result<Session, Error> {
        self.write(|tx| {
            let exists: bool = db(tx.query_row(
                "select exists(select 1 from actors where id=?)",
                [&actor.0],
                |r| r.get(0),
            ))?;
            if !exists {
                return Err(Error::Invalid);
            }
            let token = uid();
            db(tx.execute(
                "insert into credentials(digest,actor) values(?,?)",
                params![&Sha256::digest(token.as_bytes())[..], actor.0],
            ))?;
            Ok(Session {
                token,
                actor_id: actor,
            })
        })
    }
    fn conversations(&self, token: &str, now: i64) -> Result<Vec<Conversation>, Error> {
        let c = self.db.lock().map_err(|_| Error::Unavailable)?;
        let actor = actor(&c, token)?;
        let mut stmt = db(c.prepare(
            "select distinct c.id,c.kind from conversations c join members m on c.id=m.conversation where actor=?1 and since<=?2 and (until is null or until>?2) order by c.id",
        ))?;
        db(db(stmt.query_map(params![actor, now], |r| {
            Ok(Conversation {
                id: ConversationId(r.get(0)?),
                kind: if r.get::<_, String>(1)? == "private" {
                    Kind::Private
                } else {
                    Kind::Group
                },
            })
        }))?
        .collect())
    }
    fn events(
        &self,
        token: &str,
        id: &ConversationId,
        after: i64,
        now: i64,
    ) -> Result<Vec<Event>, Error> {
        if after < 0 {
            return Err(Error::Invalid);
        }
        let mut conn = self.db.lock().map_err(|_| Error::Unavailable)?;
        let tx = db(conn.transaction())?;
        let reader = actor(&tx, token)?;
        let member: bool = db(tx.query_row(
            "select exists(select 1 from members where actor=?1 and conversation=?2 and since<=?3 and (until is null or until>?3))",
            params![reader, id.0, now],
            |r| r.get(0),
        ))?;
        if !member {
            return Err(Error::Missing);
        }
        let mut stmt = db(tx.prepare(
            "select e.seq,e.kind,e.message_id,e.input_id,i.actor,e.body,d.action
            from events e left join delivery d on d.message=e.message_id join event_readers r using(message_id) left join inbox i using(input_id)
            where e.conversation=?1 and r.actor=?2 and e.seq>?3 order by e.seq limit 64",
        ))?;
        db(db(stmt.query_map(params![id.0, reader, after], |r| {
            let kind: String = r.get(1)?;
            let input_id: Option<String> = r.get(3)?;
            let actor_opt: Option<String> = r.get(4)?;
            Ok(Event {
                seq: r.get(0)?,
                actor_id: if kind == "user_message" {
                    actor_opt.map(ActorId)
                } else {
                    None
                },
                kind,
                message_id: r.get(2)?,
                input_id: input_id.map(InputId),
                action_id: r.get(6)?,
                text: r.get(5)?,
            })
        }))?
        .collect())
    }
    fn receive(
        &self,
        token: &str,
        id: ConversationId,
        m: Message,
        now: i64,
    ) -> Result<InputId, Error> {
        self.write(|tx| {
            let actor = actor(tx, token)?;
            let member: bool = db(tx.query_row(
                "select exists(select 1 from members where actor=?1 and conversation=?2 and since<=?3 and (until is null or until>?3))",
                params![actor, id.0, now],
                |r| r.get(0),
            ))?;
            if !member {
                return Err(Error::Missing);
            }
            if let Some((input, text)) = db(tx
                .query_row(
                    "select input_id,payload from inbox where instance='local:dev' and actor=? and conversation=? and client_key=?",
                    params![actor, id.0, m.client_message_id],
                    |r| Ok((r.get(0)?, r.get::<_, String>(1)?)),
                )
                .optional())?
            {
                return if text == m.text {
                    Ok(InputId(input))
                } else {
                    Err(Error::Conflict)
                };
            }
            let input = uid();
            let event = uid();
            db(tx.execute(
                "insert into inbox(input_id,instance,actor,conversation,client_key,payload,received_at) values(?,'local:dev',?,?,?,?,?)",
                params![input, actor, id.0, m.client_message_id, m.text, now],
            ))?;
            if m.mention_self {
                db(tx.execute(
                    "insert into inbox_meta values(?,1)",
                    [&input],
                ))?;
            }
            db(tx.execute(
                "update conversations set head=head+1 where id=?",
                [&id.0],
            ))?;
            db(tx.execute(
                "insert into events(message_id,conversation,seq,input_id,kind,body,occurred_at,audience_version) select ?,id,head,?,'user_message',?,?,audience_version from conversations where id=?",
                params![event, input, m.text, now, id.0],
            ))?;
            db(tx.execute(
                "insert into event_readers select distinct ?1,actor from members where conversation=?2 and since<=?3 and (until is null or until>?3)",
                params![event, id.0, now],
            ))?;
            if let Some(reply_mid) = &m.reply_to {
                let valid_target: Option<String> = db(tx
                    .query_row(
                        "select e.message_id from events e
                         where e.message_id=?1 and e.conversation=?2
                           and exists(select 1 from event_readers r where r.message_id=e.message_id and r.actor=?3)",
                        params![reply_mid, id.0, actor],
                        |r| r.get(0),
                    )
                    .optional())?;
                let status = if valid_target.is_some() {
                    "resolved"
                } else {
                    "unexpandable"
                };
                db(tx.execute(
                    "insert into message_replies(message_id,conversation,target_message_id,target_platform_id,status)
                     values(?1,?2,?3,null,?4)",
                    params![event, id.0, valid_target, status],
                ))?;
            }
            Ok(InputId(input))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn submit(store: &Store, token: &str, text: &str) -> Result<InputId, Error> {
        store.receive(
            token,
            ConversationId("dm-a".into()),
            Message {
                client_message_id: "k".into(),
                text: text.into(),
                mention_self: false,
                reply_to: None,
            },
            100,
        )
    }
    #[test]
    fn durable_authorized_receipt() {
        let dir = std::env::temp_dir().join(uid());
        let store = Store::open(&dir).unwrap();
        assert!(Store::open(&dir).is_err());
        let a = store.issue(ActorId("a".into())).unwrap().token;
        let b = store.issue(ActorId("b".into())).unwrap().token;
        assert_eq!(submit(&store, &b, "secret"), Err(Error::Missing));
        let id = std::thread::scope(|scope| {
            let first = scope.spawn(|| submit(&store, &a, " secret ").unwrap());
            let second = submit(&store, &a, " secret ").unwrap();
            assert_eq!(first.join().unwrap(), second);
            second
        });
        assert_eq!(submit(&store, &a, "secret"), Err(Error::Conflict));
        let dm = ConversationId("dm-a".into());
        let history = store.events(&a, &dm, 0, 100).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].input_id, Some(id.clone()));
        assert_eq!(history[0].text, " secret ");
        assert_eq!(history[0].seq, 1);
        assert!(store.events(&a, &dm, 1, 100).unwrap().is_empty());
        assert_eq!(store.events(&b, &dm, 0, 100).unwrap_err(), Error::Missing);
        drop(store);
        let reopened = Store::open(&dir).unwrap();
        assert_eq!(submit(&reopened, &a, " secret ").unwrap(), id);
        assert_eq!(
            reopened.events(&a, &dm, 0, 101).unwrap()[0].message_id,
            history[0].message_id
        );
        reopened
            .db
            .lock()
            .unwrap()
            .execute(
                "update members set until=102 where actor='a' and conversation='dm-a'",
                [],
            )
            .unwrap();
        assert_eq!(
            reopened.events(&a, &dm, 1, 102).unwrap_err(),
            Error::Missing
        );
        let counts: (i64, i64, i64) = reopened
            .db
            .lock()
            .unwrap()
            .query_row(
                "select (select count(*) from inbox),(select count(*) from events),(select count(*) from event_readers)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 1, 1));
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
#[cfg(test)]
mod cb_tests;
#[cfg(test)]
mod gs_tests;
#[cfg(test)]
mod ld_tests;
#[cfg(test)]
mod m4_migration_tests;
#[cfg(test)]
mod mi_tests;
#[cfg(test)]
mod nf_tests;
#[cfg(test)]
mod p2_tests;
#[cfg(test)]
mod p3_tests;
#[cfg(test)]
mod p4_tests;
#[cfg(test)]
mod p5_tests;
#[cfg(test)]
mod p6_tests;
#[cfg(test)]
mod p7_tests;
#[cfg(test)]
mod pc_tests;
#[cfg(test)]
mod pl_tests;
#[cfg(test)]
mod qn_tests;
#[cfg(test)]
mod sr_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod ts_tests;
#[cfg(test)]
mod v2_tests;
#[cfg(test)]
mod vm_tests;
#[cfg(test)]
mod wl_tests;

#[cfg(test)]
mod prod_readiness_tests {
    use super::*;

    #[test]
    fn store_open_enforces_production_sqlite_pragmas() {
        let dir = std::env::temp_dir().join(format!("silian-pragma-test-{}", Uuid::new_v4()));
        let store = Store::open(&dir).unwrap();
        let c = store.db.lock().unwrap();
        let fk: i64 = c
            .query_row("pragma foreign_keys", [], |r| r.get(0))
            .unwrap();
        let jm: String = c
            .query_row("pragma journal_mode", [], |r| r.get(0))
            .unwrap();
        let sync: i64 = c.query_row("pragma synchronous", [], |r| r.get(0)).unwrap();
        let busy: i64 = c
            .query_row("pragma busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        assert_eq!(jm.to_ascii_lowercase(), "wal");
        assert_eq!(sync, 1); // NORMAL
        assert_eq!(busy, 5000);
        drop(c);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
